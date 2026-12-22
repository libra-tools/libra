//! Branch storage layer.
//!
//! All branch state for a Libra repository lives in the SQLite `reference` table
//! (kind = `Branch`). This module is the only place that should mutate that table
//! for branch-shaped rows; callers go through `Branch::find_branch`,
//! `Branch::update_branch`, etc.
//!
//! The public API comes in two flavours:
//! - **Lossy wrappers** (e.g. `find_branch`, `list_branches`) — collapse storage
//!   errors into `None` / empty results, suitable for decoration paths where the
//!   alternative would be to abort a `git log` rendering.
//! - **`*_result` and `*_with_conn` variants** — return [`BranchStoreError`] so that
//!   transactional callers (`update_branch_with_conn` inside a `db.transaction(...)`)
//!   can roll back on failure. See the block comment above [`Branch`] for the
//!   `_with_conn` deadlock rule.
//!
//! Concurrency: SQLite serialises writers, so update/delete operations include
//! a bounded retry loop (`SQLITE_BUSY_MAX_RETRIES`) for transient `database is
//! locked` errors that show up under multi-task contention.

use std::time::Duration;

use git_internal::hash::ObjectHash;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DbErr, EntityTrait,
    QueryFilter, Statement,
};
use tokio::time::sleep;

use crate::internal::{db::get_db_conn_instance, model::reference};

/// The default trunk branch. Created on `libra init` and treated as a locked
/// branch (cannot be deleted while it is HEAD).
pub const DEFAULT_BRANCH: &str = "main";
/// Reserved branch used by the AI agent runtime to stage planner output (the
/// "intent" graph) before merging back to a working branch.
pub const INTENT_BRANCH: &str = "intent";
/// Reserved branch used by the external-agent capture subsystem (CEX-EntireIO)
/// to record session and checkpoint trailers on `refs/libra/traces`.
/// Treated as locked in the same sense as [`INTENT_BRANCH`]: the CLI must not
/// let `restore` / `reset` / `switch` / `checkout` move user work onto it.
pub const TRACES_BRANCH: &str = "traces";

/// Legacy name for [`TRACES_BRANCH`] (`refs/libra/agent-traces`). Repositories
/// created before the rename store the capture catalogue under this name; the
/// `2026062301_rename_agent_traces_branch` schema migration renames the row to
/// `traces`. The name is kept locked and AI-managed so any not-yet-migrated ref
/// (e.g. a repo that has not run `libra db upgrade`) keeps its destructive-op
/// protection.
pub const LEGACY_TRACES_BRANCH: &str = "agent-traces";

/// Return `true` for branches that the CLI protects from selected destructive
/// operations.
///
/// Functional scope: covers [`DEFAULT_BRANCH`], [`INTENT_BRANCH`],
/// [`TRACES_BRANCH`], and its legacy alias [`LEGACY_TRACES_BRANCH`]. The check
/// is purely syntactic — it does not consult the storage layer. Branch creation,
/// copy, and rename use the narrower [`is_ai_managed_branch`] policy instead.
pub fn is_locked_branch(name: &str) -> bool {
    name == DEFAULT_BRANCH
        || name == INTENT_BRANCH
        || name == TRACES_BRANCH
        || name == LEGACY_TRACES_BRANCH
}

/// Return `true` for Libra-owned AI branches whose checked-out worktree must
/// not be used for ordinary user edits.
///
/// This deliberately excludes [`DEFAULT_BRANCH`]. `main` retains selected
/// destructive-operation protection, but it remains the normal user worktree
/// branch and can be created, copied, or renamed like other ordinary branches.
pub fn is_ai_managed_branch(name: &str) -> bool {
    name == INTENT_BRANCH || name == TRACES_BRANCH || name == LEGACY_TRACES_BRANCH
}

/// Return `true` if the user-supplied revision string targets a Libra-owned
/// AI branch (`intent`, `traces`, or legacy `agent-traces`) — including via
/// revision suffixes (`traces~1`, `intent^`, `traces@{0}`).
///
/// Boundary condition: this strips the first occurrence of any of `~`, `^`,
/// or `@` from `rev`, then runs [`is_ai_managed_branch`] on the prefix. Unlike
/// [`is_locked_branch`], this deliberately excludes [`DEFAULT_BRANCH`] (`main`)
/// so ordinary user branches remain valid `reset` targets.
pub fn is_ai_managed_revision(rev: &str) -> bool {
    let head = rev.split(['~', '^', '@']).next().unwrap_or(rev);
    is_ai_managed_branch(head)
}

/// Return `true` if the user-supplied revision string targets a locked
/// AI-managed branch — including via revision suffixes (`traces~1`,
/// `intent^`, `traces@{0}`).
///
/// Boundary condition: delegates to [`is_ai_managed_revision`] so ordinary
/// branches like `main` remain valid targets while AI-managed branches stay
/// protected.
pub fn is_locked_revision(rev: &str) -> bool {
    is_ai_managed_revision(rev)
}

/// Detect whether creating or renaming a branch named `candidate` would collide
/// with any existing branch in Git's hierarchical ref namespace (D/F conflict:
/// e.g. `o` vs `o/p`, or `o/p` vs `o`).
///
/// Any existing branch matching `exclude` (such as the source branch in
/// `branch -m m m/m`) is ignored, as is an exact match on `candidate` itself
/// (which is governed by `AlreadyExists` / `-f`).
///
/// Returns the lexicographically smallest conflicting branch name, or `None`
/// if no D/F conflict exists.
pub fn find_df_conflict_branch<'a, I>(
    candidate: &str,
    existing_branches: I,
    exclude: Option<&str>,
) -> Option<String>
where
    I: IntoIterator<Item = &'a str>,
{
    let candidate_prefix = format!("{candidate}/");
    let mut conflicts: Vec<&str> = existing_branches
        .into_iter()
        .filter(|name| Some(*name) != exclude && *name != candidate)
        .filter(|name| {
            name.starts_with(&candidate_prefix)
                || candidate
                    .strip_prefix(*name)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
        .collect();
    conflicts.sort_unstable();
    conflicts.into_iter().next().map(str::to_string)
}

/// In-memory branch view materialised from a [`reference::Model`] row.
///
/// `commit` is parsed into a typed [`ObjectHash`]; rows that are missing a
/// commit (just-created stubs) are filtered out before this struct is built.
#[derive(Debug)]
pub struct Branch {
    /// Short branch name, without `refs/heads/` or remote prefixes.
    pub name: String,
    /// The commit pointed to by the branch tip.
    pub commit: ObjectHash,
    /// `None` for local branches; `Some("origin")` etc. for remote-tracking
    /// branches. Forms a `(name, remote)` composite key.
    pub remote: Option<String>,
}

/// Storage-layer error surfaced by the `*_result` family of functions.
///
/// Boundary condition: all variants carry user-friendly context (`name`, `detail`)
/// so they can be displayed via `anyhow::Context` chains without leaking raw
/// sea-orm errors.
#[derive(Debug, thiserror::Error)]
pub enum BranchStoreError {
    /// Underlying SQLite query failed (connection, syntax, schema mismatch).
    #[error("failed to query branch storage: {0}")]
    Query(String),
    /// A row was found but could not be decoded into a [`Branch`] (e.g. the
    /// `commit` column held a non-hex string). Indicates database corruption
    /// or a schema/version mismatch.
    #[error("stored branch reference '{name}' is corrupt: {detail}")]
    Corrupt { name: String, detail: String },
    /// Lookup or delete targeted a branch that does not exist.
    #[error("branch '{0}' not found")]
    NotFound(String),
    /// An EXCLUSIVE create found the name already taken. Distinct from a
    /// generic write failure because the caller's contract differs: `stash
    /// branch` must refuse rather than move someone else's tip.
    #[error("branch '{0}' already exists")]
    AlreadyExists(String),
    /// Delete failed at the storage layer (FK violation, locked).
    #[error("failed to delete branch '{name}': {detail}")]
    Delete { name: String, detail: String },
    /// §C.4.4: the branch is checked out in ANOTHER worktree, so attaching a
    /// second HEAD to it (or deleting it) is refused.
    ///
    /// This is a distinct variant rather than a `Corrupt`/`Delete` with a
    /// descriptive message because the stable error code depends on it:
    /// §C.13 requires `LBR-CONFLICT-002` for a checkout collision, and every
    /// writer boundary derives its code from the variant. Folding it into a
    /// generic storage failure reported the repository as corrupt for what is
    /// an ordinary, recoverable conflict.
    ///
    /// The message deliberately uses [`CHECKED_OUT_ELSEWHERE_PHRASE`] verbatim,
    /// so a boundary that only ever sees the error as TEXT (after sea_orm or
    /// an intermediate wrapper has erased the type) still classifies it
    /// correctly.
    #[error(
        "branch '{name}' is checked out at worktree '{worktree}'; one branch is never checked \
         out in two worktrees"
    )]
    CheckedOutElsewhere { name: String, worktree: String },
}

/// The one phrase by which a checkout collision survives sea_orm's transaction
/// plumbing (plan-20260714 §C.13).
///
/// `Branch::update_branch_with_conn` is called from inside `with_reflog`
/// closures, whose error type sea_orm fixes at [`DbErr`] — a typed enum
/// cannot pass through it, and by the time the failure reaches a command it
/// has been wrapped twice more. So the collision is encoded ONCE, by
/// [`checked_out_elsewhere_db_err`], and recognised ONCE, by
/// [`checked_out_elsewhere_cli_error`]: no call site formats this text and no
/// call site matches on it. The phrase is deliberately the natural
/// user-facing wording rather than an internal tag, so nothing has to be
/// stripped before display, and it is the same wording the command-level
/// preflight already uses for the same condition.
pub const CHECKED_OUT_ELSEWHERE_PHRASE: &str = "is checked out at worktree";

/// Build the [`DbErr`] carrier for a checkout collision.
pub fn checked_out_elsewhere_db_err(branch_name: &str, worktree: &str) -> DbErr {
    DbErr::Custom(format!(
        "branch '{branch_name}' {CHECKED_OUT_ELSEWHERE_PHRASE} '{worktree}', so moving it here \
         would silently diverge that worktree's working tree from its own branch; run `libra \
         worktree list` to inspect, then switch one of them to another branch"
    ))
}

/// Boundary helper (§C.13): if `error` — at any wrapping depth — is a
/// checkout collision, produce the `LBR-CONFLICT-002` error it must be
/// reported as. Returns `None` for every other failure, so a caller keeps its
/// own mapping with `unwrap_or_else`.
///
/// A collision is not corruption and not an I/O fault: the repository is
/// intact, and the user has a next step. Reporting it with a storage code
/// sends them looking for damage that does not exist, and escalates in any
/// tooling keyed on the code.
pub fn checked_out_elsewhere_cli_error(
    error: &impl std::fmt::Display,
) -> Option<crate::utils::error::CliError> {
    let text = error.to_string();
    if !text.contains(CHECKED_OUT_ELSEWHERE_PHRASE) {
        return None;
    }
    Some(
        crate::utils::error::CliError::fatal(text)
            .with_stable_code(crate::utils::error::StableErrorCode::ConflictOperationBlocked)
            .with_hint("switch that worktree to another branch first, or run the command there"),
    )
}

/// Decode a raw `reference::Model` row into a [`Branch`].
///
/// Boundary conditions:
/// - Returns `Ok(None)` when the row has no `commit` (a transient "stub" row
///   that exists only to register a branch name). Callers treat this as
///   "branch exists but has no tip yet".
/// - Returns [`BranchStoreError::Corrupt`] when the `commit` column holds a
///   value that does not parse as an [`ObjectHash`], or when `name` is null.
/// - Otherwise returns `Ok(Some(branch))` with name/commit/remote populated.
fn branch_from_model(model: reference::Model) -> Result<Option<Branch>, BranchStoreError> {
    let Some(name) = model.name.clone() else {
        return Err(BranchStoreError::Corrupt {
            name: "<unknown>".to_string(),
            detail: "missing name field".to_string(),
        });
    };
    let Some(commit_str) = model.commit.as_ref() else {
        return Ok(None);
    };
    let commit = crate::internal::object_format::parse_repo_oid(commit_str).map_err(|e| {
        BranchStoreError::Corrupt {
            name: name.clone(),
            detail: e.to_string(),
        }
    })?;
    // A well-formed id of the WRONG algorithm parses cleanly and only fails
    // much later, inside object loading, as a panic. Fail closed at the read
    // boundary instead.
    let repo_kind = git_internal::hash::get_hash_kind();
    if commit.kind() != repo_kind {
        return Err(BranchStoreError::Corrupt {
            name: name.clone(),
            detail: format!(
                "commit hash is {:?} but this repository uses {:?}",
                commit.kind(),
                repo_kind
            ),
        });
    }
    Ok(Some(Branch {
        name,
        commit,
        remote: model.remote.clone(),
    }))
}

/// Fetch the raw `reference` row for `(branch_name, remote)` if it exists.
///
/// Boundary conditions:
/// - Filters explicitly on `kind = Branch` so tag/HEAD rows cannot be returned.
/// - When `remote` is `None`, filters on `remote IS NULL` (local branch).
/// - Returns `Ok(None)` if no row matches.
async fn query_symbolic_ref_target<C>(db: &C, name: &str) -> Result<Option<String>, sea_orm::DbErr>
where
    C: ConnectionTrait,
{
    let canonical = db
        .query_one_raw(Statement::from_sql_and_values(
            db.get_database_backend(),
            "SELECT target FROM symbolic_reference WHERE name = ? AND worktree_id IS NULL LIMIT 1",
            [name.into()],
        ))
        .await;
    match canonical {
        Ok(Some(row)) => return Ok(row.try_get::<String>("", "target").ok()),
        Ok(None) => {}
        Err(err)
            if err
                .to_string()
                .contains("no such table: symbolic_reference") => {}
        Err(err) => return Err(err),
    }

    let legacy = db
        .query_one_raw(Statement::from_sql_and_values(
            db.get_database_backend(),
            "SELECT target FROM symbolic_ref WHERE name = ? LIMIT 1",
            [name.into()],
        ))
        .await;
    match legacy {
        Ok(row) => Ok(row.and_then(|row| row.try_get::<String>("", "target").ok())),
        Err(err) if err.to_string().contains("no such table: symbolic_ref") => Ok(None),
        Err(err) => Err(err),
    }
}

/// Validate a `reference` `Branch` row name against SY-09 / SY-14 canonical
/// invariants and Git `check-ref-format` rules (mirroring `2026120301` and
/// `2026120302` across SQLite and Redb).
pub fn validate_branch_storage_name(branch_name: &str, remote: Option<&str>) -> Result<(), String> {
    if branch_name.is_empty() {
        return Err(
            "SY-14 guard: non-canonical Branch refname is forbidden in reference".to_string(),
        );
    }
    match remote {
        None => {
            if branch_name.starts_with("refs/heads/") || branch_name.starts_with("refs/tags/") {
                return Err(
                    "SY-14 guard: non-canonical Branch refname is forbidden in reference"
                        .to_string(),
                );
            }
            let valid = if branch_name.starts_with("refs/") {
                crate::utils::util::is_valid_refname(branch_name)
            } else {
                crate::utils::util::is_valid_refname(&format!("refs/heads/{branch_name}"))
            };
            if !valid {
                return Err(
                    "SY-14 guard: non-canonical Branch refname is forbidden in reference"
                        .to_string(),
                );
            }
            Ok(())
        }
        Some(r) => remote_branch_name_variants(branch_name, r).map(|_| ()),
    }
}

/// Validate and normalize a remote-tracking branch name for `remote`, returning
/// `(canonical_short_name, full_ref_name)`.
///
/// - `"refs/remotes/<remote>/<short>"` -> `Ok(("<short>", "refs/remotes/<remote>/<short>"))`
/// - `"<short>"` (not starting with `"refs/"`) -> `Ok(("<short>", "refs/remotes/<remote>/<short>"))`
/// - Any malformed or Git-invalid spelling (`refs/heads/*`, mismatched remote,
///   nested `refs/` suffix, `..`, `.hidden`, spaces, control chars, `.lock`,
///   `@{`, `:`, `\`, `~`, `^`, `?`, `*`, `[`, leading/trailing `/`, `//`, or
///   empty) returns `Err("SY-14 guard: non-canonical Branch refname is forbidden in reference")`
///   so both SQLite and Redb reject invalid names before lookup or mutation.
pub fn remote_branch_name_variants(
    branch_name: &str,
    remote: &str,
) -> Result<(String, String), String> {
    if remote.trim().is_empty() || branch_name.is_empty() {
        return Err(
            "SY-14 guard: non-canonical Branch refname is forbidden in reference".to_string(),
        );
    }
    let prefix = format!("refs/remotes/{remote}/");
    let (short, full) = if let Some(short) = branch_name.strip_prefix(&prefix) {
        if short.starts_with("refs/") {
            return Err(
                "SY-14 guard: non-canonical Branch refname is forbidden in reference".to_string(),
            );
        }
        (short.to_string(), branch_name.to_string())
    } else if branch_name.starts_with("refs/") {
        return Err(
            "SY-14 guard: non-canonical Branch refname is forbidden in reference".to_string(),
        );
    } else {
        (branch_name.to_string(), format!("{prefix}{branch_name}"))
    };
    if !crate::utils::util::is_valid_refname(&format!("refs/heads/{short}")) {
        return Err(
            "SY-14 guard: non-canonical Branch refname is forbidden in reference".to_string(),
        );
    }
    Ok((short, full))
}

async fn resolve_branch_key_with_store(
    store: &dyn crate::storage::GitStore,
    branch_name: &str,
    remote: Option<&str>,
) -> Result<(crate::storage::RefKey, Option<crate::storage::RefTarget>), BranchStoreError> {
    let Some(r) = remote else {
        validate_branch_storage_name(branch_name, None).map_err(BranchStoreError::Query)?;
        let key = crate::storage::RefKey::LocalBranch {
            name: branch_name.to_string(),
        };
        let target = store
            .get_ref(&key)
            .await
            .map_err(|err| BranchStoreError::Query(err.to_string()))?;
        return Ok((key, target));
    };

    let (short, full) =
        remote_branch_name_variants(branch_name, r).map_err(BranchStoreError::Query)?;
    let short_key = crate::storage::RefKey::RemoteBranch {
        remote: r.to_string(),
        name: short,
    };
    let short_target = store
        .get_ref(&short_key)
        .await
        .map_err(|err| BranchStoreError::Query(err.to_string()))?;
    let full_key = crate::storage::RefKey::RemoteBranch {
        remote: r.to_string(),
        name: full.clone(),
    };
    let full_target = store
        .get_ref(&full_key)
        .await
        .map_err(|err| BranchStoreError::Query(err.to_string()))?;
    match (short_target, full_target) {
        (Some(_), Some(_)) => Err(BranchStoreError::Corrupt {
            name: full,
            detail: "duplicate short and full remote branch rows in reference store".to_string(),
        }),
        (Some(target), None) => Ok((short_key, Some(target))),
        (None, Some(target)) => Ok((full_key, Some(target))),
        (None, None) => Ok((short_key, None)),
    }
}

async fn query_reference_with_conn<C>(
    db: &C,
    branch_name: &str,
    remote: Option<&str>,
) -> Result<Option<reference::Model>, DbErr>
where
    C: ConnectionTrait,
{
    let Some(remote) = remote else {
        validate_branch_storage_name(branch_name, None).map_err(DbErr::Custom)?;
        return reference::Entity::find()
            .filter(reference::Column::Name.eq(branch_name))
            .filter(reference::Column::Kind.eq(reference::ConfigKind::Branch))
            .filter(reference::Column::Remote.is_null())
            .one(db)
            .await;
    };

    let (short, full) = remote_branch_name_variants(branch_name, remote).map_err(DbErr::Custom)?;
    let mut rows = reference::Entity::find()
        .filter(reference::Column::Kind.eq(reference::ConfigKind::Branch))
        .filter(reference::Column::Remote.eq(remote))
        .filter(reference::Column::Name.is_in([short, full.clone()]))
        .all(db)
        .await?;
    match rows.len() {
        0 => Ok(None),
        1 => Ok(rows.pop()),
        _ => Err(DbErr::Custom(format!(
            "corrupt reference table: duplicate short and full remote branch rows for '{full}'"
        ))),
    }
}

/// Maximum number of retry attempts when SQLite reports `database is locked`.
const SQLITE_BUSY_MAX_RETRIES: usize = 15;
/// Base back-off multiplier in milliseconds for the busy-retry loop.
/// The actual sleep grows linearly with attempt number.
const SQLITE_BUSY_RETRY_BASE_MS: u64 = 100;

/// Heuristic: detect a `DbErr` that corresponds to a transient SQLite lock.
///
/// SQLite surfaces `SQLITE_BUSY` and schema lock conditions through the message
/// string (sqlx wraps them in a generic `DbErr::Exec`). Pattern-matching on the
/// message keeps the retry logic provider-agnostic.
fn is_sqlite_busy(err: &DbErr) -> bool {
    let message = err.to_string();
    message.contains("database is locked") || message.contains("database schema is locked")
}

/*
 * =================================================================================
 * NOTE: Transaction Safety Pattern (`_with_conn`)
 * =================================================================================
 *
 * This module follows the `_with_conn` pattern for transaction safety.
 *
 * - Public functions (e.g., `find_branch`, `update_branch`) acquire a new database
 *   connection from the pool and are suitable for single, non-transactional operations.
 *
 * - `*_with_conn` variants (e.g., `find_branch_with_conn`, `update_branch_with_conn`)
 *   accept an existing connection or transaction handle (`&C where C: ConnectionTrait`).
 *
 * **WARNING**: To use these functions within a database transaction (e.g., inside
 * a `db.transaction(|txn| { ... })` block), you MUST call the `*_with_conn`
 * variant, passing the transaction handle `txn`. Calling a public version from
 * inside a transaction will try to acquire a second connection from the pool,
 * leading to a deadlock.
 *
 * Correct Usage (in a transaction): `Branch::update_branch_with_conn(txn, ...).await;`
 * Incorrect Usage (in a transaction): `Branch::update_branch(...).await;` // DEADLOCK!
 */
impl Branch {
    /// List every branch row scoped to a given remote, returning a
    /// [`BranchStoreError`] on storage or decode failures.
    ///
    /// Boundary conditions:
    /// - `remote = None` lists local branches; `remote = Some("origin")`
    ///   lists remote-tracking branches for that remote.
    /// - Rows that decode to `Ok(None)` (no commit yet) are skipped silently.
    /// - On the first decode error, the function returns the error and the
    ///   remaining rows are not inspected.
    pub async fn list_branches_result_with_conn<C>(
        db: &C,
        remote: Option<&str>,
    ) -> Result<Vec<Self>, BranchStoreError>
    where
        C: ConnectionTrait,
    {
        let branches = reference::Entity::find()
            .filter(reference::Column::Kind.eq(reference::ConfigKind::Branch))
            .filter(match remote {
                Some(remote) => reference::Column::Remote.eq(remote),
                None => reference::Column::Remote.is_null(),
            })
            .all(db)
            .await
            .map_err(|err| BranchStoreError::Query(err.to_string()))?;

        let mut resolved = Vec::new();
        for branch in branches {
            if let Some(branch) = branch_from_model(branch)? {
                resolved.push(branch);
            }
        }
        Ok(resolved)
    }

    /// List all arbitrary `refs/*` generic direct references stored in the
    /// dedicated `generic_reference` table on an open SQLite connection/transaction
    /// (`RBT-02`, `RBT-03`).
    pub async fn list_generic_refs_result_with_conn<C>(
        db: &C,
    ) -> Result<Vec<(String, ObjectHash)>, BranchStoreError>
    where
        C: ConnectionTrait,
    {
        let stmt = Statement::from_string(
            db.get_database_backend(),
            "SELECT name, target_oid FROM generic_reference ORDER BY name ASC".to_string(),
        );
        let rows = match db.query_all_raw(stmt).await {
            Ok(rows) => rows,
            Err(err) if err.to_string().contains("no such table: generic_reference") => {
                return Ok(Vec::new());
            }
            Err(err) => return Err(BranchStoreError::Query(err.to_string())),
        };

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let name: String = row
                .try_get_by_index(0)
                .map_err(|err| BranchStoreError::Query(err.to_string()))?;
            let commit_str: String = row
                .try_get_by_index(1)
                .map_err(|err| BranchStoreError::Query(err.to_string()))?;
            let commit =
                crate::internal::object_format::parse_repo_oid(&commit_str).map_err(|err| {
                    BranchStoreError::Corrupt {
                        name: name.clone(),
                        detail: err.to_string(),
                    }
                })?;
            out.push((name, commit));
        }
        Ok(out)
    }

    /// List all arbitrary `refs/*` generic direct references from a [`crate::storage::GitStore`].
    pub async fn list_generic_refs_result_with_store(
        store: &dyn crate::storage::GitStore,
    ) -> Result<Vec<(String, ObjectHash)>, BranchStoreError> {
        let rows = store
            .list_generic_refs()
            .await
            .map_err(|err| BranchStoreError::Query(err.to_string()))?;
        let mut out = Vec::with_capacity(rows.len());
        for (name, commit_str) in rows {
            let commit =
                crate::internal::object_format::parse_repo_oid(&commit_str).map_err(|err| {
                    BranchStoreError::Corrupt {
                        name: name.clone(),
                        detail: err.to_string(),
                    }
                })?;
            out.push((name, commit));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    /// List all arbitrary `refs/*` generic direct references across both SQLite and Redb.
    pub async fn list_generic_refs_result() -> Result<Vec<(String, ObjectHash)>, BranchStoreError> {
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| BranchStoreError::Query(err.to_string()))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db_conn = get_db_conn_instance().await;
                Self::list_generic_refs_result_with_conn(&db_conn).await
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                Self::list_generic_refs_result_with_store(store.as_ref()).await
            }
        }
    }

    /// Point-lookup one generic `refs/*` direct reference on an open SQLite connection.
    pub async fn find_generic_ref_result_with_conn<C>(
        db: &C,
        name: &str,
    ) -> Result<Option<ObjectHash>, BranchStoreError>
    where
        C: ConnectionTrait,
    {
        let stmt = Statement::from_sql_and_values(
            db.get_database_backend(),
            "SELECT target_oid FROM generic_reference WHERE name = ? LIMIT 1",
            [name.into()],
        );
        let row = match db.query_one_raw(stmt).await {
            Ok(row) => row,
            Err(err) if err.to_string().contains("no such table: generic_reference") => {
                return Ok(None);
            }
            Err(err) => return Err(BranchStoreError::Query(err.to_string())),
        };
        let Some(row) = row else {
            return Ok(None);
        };
        let commit_str: String = row
            .try_get_by_index(0)
            .map_err(|err| BranchStoreError::Query(err.to_string()))?;
        let commit =
            crate::internal::object_format::parse_repo_oid(&commit_str).map_err(|err| {
                BranchStoreError::Corrupt {
                    name: name.to_string(),
                    detail: err.to_string(),
                }
            })?;
        Ok(Some(commit))
    }

    /// Point-lookup one generic `refs/*` direct reference from a [`crate::storage::GitStore`].
    pub async fn find_generic_ref_result_with_store(
        store: &dyn crate::storage::GitStore,
        name: &str,
    ) -> Result<Option<ObjectHash>, BranchStoreError> {
        let Some(commit_str) = store
            .get_generic_ref(name)
            .await
            .map_err(|err| BranchStoreError::Query(err.to_string()))?
        else {
            return Ok(None);
        };
        let commit =
            crate::internal::object_format::parse_repo_oid(&commit_str).map_err(|err| {
                BranchStoreError::Corrupt {
                    name: name.to_string(),
                    detail: err.to_string(),
                }
            })?;
        Ok(Some(commit))
    }

    /// Point-lookup one generic `refs/*` direct reference across both SQLite and Redb.
    pub async fn find_generic_ref_result(
        name: &str,
    ) -> Result<Option<ObjectHash>, BranchStoreError> {
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| BranchStoreError::Query(err.to_string()))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db_conn = get_db_conn_instance().await;
                Self::find_generic_ref_result_with_conn(&db_conn, name).await
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                Self::find_generic_ref_result_with_store(store.as_ref(), name).await
            }
        }
    }

    /// List ALL remote-tracking branches across every remote present in the ref
    /// store (including remotes that have no `remote.<name>.*` config entry,
    /// e.g. created via `libra update-ref refs/remotes/<r>/<branch> <oid>`).
    pub async fn list_all_remote_branches_result_with_conn<C>(
        db: &C,
    ) -> Result<Vec<Self>, BranchStoreError>
    where
        C: ConnectionTrait,
    {
        let rows = reference::Entity::find()
            .filter(reference::Column::Kind.eq(reference::ConfigKind::Branch))
            .filter(reference::Column::Remote.is_not_null())
            .all(db)
            .await
            .map_err(|err| BranchStoreError::Query(err.to_string()))?;

        let mut resolved = Vec::new();
        for row in rows {
            if let Some(branch) = branch_from_model(row)? {
                resolved.push(branch);
            }
        }
        Ok(resolved)
    }

    /// List ALL remote-tracking branches across every remote from a [`crate::storage::GitStore`].
    pub async fn list_all_remote_branches_result_with_store(
        store: &dyn crate::storage::GitStore,
    ) -> Result<Vec<Self>, BranchStoreError> {
        let records = store
            .list_refs(None)
            .await
            .map_err(|err| BranchStoreError::Query(err.to_string()))?;
        let mut out = Vec::new();
        for rec in records {
            let crate::storage::RefKey::RemoteBranch { remote, name } = rec.key else {
                continue;
            };
            let crate::storage::RefTarget::Direct(commit_str) = rec.target else {
                continue;
            };
            let commit =
                crate::internal::object_format::parse_repo_oid(&commit_str).map_err(|err| {
                    BranchStoreError::Corrupt {
                        name: name.clone(),
                        detail: err.to_string(),
                    }
                })?;
            out.push(Self {
                name,
                commit,
                remote: Some(remote),
            });
        }
        Ok(out)
    }

    /// List ALL remote-tracking branches across every remote (configured or
    /// unconfigured) across both SQLite and Redb.
    pub async fn list_all_remote_branches_result() -> Result<Vec<Self>, BranchStoreError> {
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| BranchStoreError::Query(err.to_string()))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db_conn = get_db_conn_instance().await;
                Self::list_all_remote_branches_result_with_conn(&db_conn).await
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                Self::list_all_remote_branches_result_with_store(store.as_ref()).await
            }
        }
    }

    /// Check whether `candidate` has a D/F ref-namespace conflict with any
    /// existing branch in the same `(remote)` namespace on an open SQLite
    /// connection/transaction.
    pub async fn find_df_conflict_with_conn<C>(
        db: &C,
        candidate: &str,
        remote: Option<&str>,
        exclude: Option<&str>,
    ) -> Result<Option<String>, BranchStoreError>
    where
        C: ConnectionTrait,
    {
        let rows = reference::Entity::find()
            .filter(reference::Column::Kind.eq(reference::ConfigKind::Branch))
            .filter(match remote {
                Some(remote) => reference::Column::Remote.eq(remote),
                None => reference::Column::Remote.is_null(),
            })
            .all(db)
            .await
            .map_err(|err| BranchStoreError::Query(err.to_string()))?;
        let names: Vec<&str> = rows.iter().filter_map(|row| row.name.as_deref()).collect();
        Ok(find_df_conflict_branch(candidate, names, exclude))
    }

    /// Check whether `candidate` has a D/F ref-namespace conflict with any
    /// existing branch in the same `(remote)` namespace on a [`crate::storage::GitStore`].
    pub async fn find_df_conflict_with_store(
        store: &dyn crate::storage::GitStore,
        candidate: &str,
        remote: Option<&str>,
        exclude: Option<&str>,
    ) -> Result<Option<String>, BranchStoreError> {
        let records = store
            .list_refs(None)
            .await
            .map_err(|err| BranchStoreError::Query(err.to_string()))?;
        let names: Vec<String> = records
            .into_iter()
            .filter_map(|rec| match rec.key {
                crate::storage::RefKey::LocalBranch { name } if remote.is_none() => Some(name),
                crate::storage::RefKey::RemoteBranch { remote: r, name }
                    if remote == Some(r.as_str()) =>
                {
                    Some(name)
                }
                _ => None,
            })
            .collect();
        Ok(find_df_conflict_branch(
            candidate,
            names.iter().map(String::as_str),
            exclude,
        ))
    }

    /// Pool/store-acquiring D/F ref-namespace conflict check for `candidate`.
    pub async fn find_df_conflict_result(
        candidate: &str,
        remote: Option<&str>,
        exclude: Option<&str>,
    ) -> Result<Option<String>, BranchStoreError> {
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| BranchStoreError::Query(err.to_string()))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                Self::find_df_conflict_with_conn(&db, candidate, remote, exclude).await
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                Self::find_df_conflict_with_store(store.as_ref(), candidate, remote, exclude).await
            }
        }
    }

    /// Best-effort branch listing that skips corrupt rows instead of failing
    /// the entire query. Useful for decoration metadata (log/show refs) where
    /// partial results are more valuable than an empty set.
    pub async fn list_branches_best_effort(remote: Option<&str>) -> Vec<Self> {
        match crate::storage::runtime::detect_current_repo_backend() {
            Ok(crate::storage::StorageBackendKind::Redb) => {
                let store = match crate::storage::runtime::open_current_git_store_read_only().await
                {
                    Ok(store) => store,
                    Err(error) => {
                        tracing::warn!(
                            error = %error,
                            "failed to open redb GitStore for decoration"
                        );
                        return Vec::new();
                    }
                };
                let records = match store.list_refs(None).await {
                    Ok(rows) => rows,
                    Err(error) => {
                        tracing::warn!(
                            error = %error,
                            "failed to query branches for decoration"
                        );
                        return Vec::new();
                    }
                };
                let mut resolved = Vec::new();
                for rec in records {
                    let (name, rec_remote) = match rec.key {
                        crate::storage::RefKey::LocalBranch { name } if remote.is_none() => {
                            (name, None)
                        }
                        crate::storage::RefKey::RemoteBranch { remote: r, name }
                            if remote == Some(r.as_str()) =>
                        {
                            (name, Some(r))
                        }
                        _ => continue,
                    };
                    let crate::storage::RefTarget::Direct(commit_str) = rec.target else {
                        continue;
                    };
                    match crate::internal::object_format::parse_repo_oid(&commit_str) {
                        Ok(commit) => resolved.push(Self {
                            name,
                            commit,
                            remote: rec_remote,
                        }),
                        Err(error) => {
                            tracing::warn!(
                                error = %error,
                                branch = %name,
                                "skipping corrupt branch row in decoration"
                            );
                        }
                    }
                }
                resolved
            }
            Ok(crate::storage::StorageBackendKind::Sqlite) => {
                let db_conn = get_db_conn_instance().await;
                let branches = match reference::Entity::find()
                    .filter(reference::Column::Kind.eq(reference::ConfigKind::Branch))
                    .filter(match remote {
                        Some(r) => reference::Column::Remote.eq(r),
                        None => reference::Column::Remote.is_null(),
                    })
                    .all(&db_conn)
                    .await
                {
                    Ok(rows) => rows,
                    Err(error) => {
                        tracing::warn!(
                            error = %error,
                            "failed to query branches for decoration"
                        );
                        return Vec::new();
                    }
                };

                let mut resolved = Vec::new();
                for branch in branches {
                    match branch_from_model(branch) {
                        Ok(Some(branch)) => {
                            resolved.push(branch);
                        }
                        Ok(None) => {}
                        Err(error) => {
                            tracing::warn!(
                                error = %error,
                                "skipping corrupt branch row in decoration"
                            );
                        }
                    }
                }
                resolved
            }
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "failed to detect repository backend for branch decoration"
                );
                Vec::new()
            }
        }
    }

    pub async fn list_branches_result_with_store(
        store: &dyn crate::storage::GitStore,
        remote: Option<&str>,
    ) -> Result<Vec<Self>, BranchStoreError> {
        let records = store
            .list_refs(None)
            .await
            .map_err(|err| BranchStoreError::Query(err.to_string()))?;
        let mut out = Vec::new();
        for rec in records {
            let (name, rec_remote) = match rec.key {
                crate::storage::RefKey::LocalBranch { name } if remote.is_none() => (name, None),
                crate::storage::RefKey::RemoteBranch { remote: r, name }
                    if remote == Some(r.as_str()) =>
                {
                    (name, Some(r))
                }
                _ => continue,
            };
            let crate::storage::RefTarget::Direct(commit_str) = rec.target else {
                continue;
            };
            let commit =
                crate::internal::object_format::parse_repo_oid(&commit_str).map_err(|err| {
                    BranchStoreError::Corrupt {
                        name: name.clone(),
                        detail: err.to_string(),
                    }
                })?;
            out.push(Self {
                name,
                commit,
                remote: rec_remote,
            });
        }
        Ok(out)
    }

    pub async fn exists_result_with_store(
        store: &dyn crate::storage::GitStore,
        branch_name: &str,
        remote: Option<&str>,
    ) -> Result<bool, BranchStoreError> {
        if validate_branch_storage_name(branch_name, remote).is_err() {
            return Ok(false);
        }
        resolve_branch_key_with_store(store, branch_name, remote)
            .await
            .map(|(_, opt)| opt.is_some())
    }

    pub async fn find_branch_result_with_store(
        store: &dyn crate::storage::GitStore,
        branch_name: &str,
        remote: Option<&str>,
    ) -> Result<Option<Self>, BranchStoreError> {
        if validate_branch_storage_name(branch_name, remote).is_err() {
            return Ok(None);
        }
        let (key, Some(target)) = resolve_branch_key_with_store(store, branch_name, remote).await?
        else {
            return Ok(None);
        };
        let resolved_name = match &key {
            crate::storage::RefKey::LocalBranch { name }
            | crate::storage::RefKey::RemoteBranch { name, .. } => name.clone(),
            _ => branch_name.to_string(),
        };
        match target {
            crate::storage::RefTarget::Direct(commit_str) => {
                let commit =
                    crate::internal::object_format::parse_repo_oid(&commit_str).map_err(|err| {
                        BranchStoreError::Corrupt {
                            name: resolved_name.clone(),
                            detail: err.to_string(),
                        }
                    })?;
                Ok(Some(Self {
                    name: resolved_name,
                    commit,
                    remote: remote.map(ToOwned::to_owned),
                }))
            }
            crate::storage::RefTarget::Symbolic(_) => Ok(None),
        }
    }

    pub async fn search_branch_result_with_store(
        store: &dyn crate::storage::GitStore,
        branch_name: &str,
    ) -> Result<Vec<Self>, BranchStoreError> {
        if branch_name.is_empty() {
            return Ok(Vec::new());
        }
        let mut results = Vec::new();
        if let Some(local) = Self::find_branch_result_with_store(store, branch_name, None).await? {
            results.push(local);
        }
        let mut offset = 0usize;
        while let Some(rel) = branch_name[offset..].find('/') {
            let split_idx = offset + rel;
            let remote_part = &branch_name[..split_idx];
            let branch_part = &branch_name[split_idx + 1..];
            if !remote_part.is_empty()
                && !branch_part.is_empty()
                && let Some(found) =
                    Self::find_branch_result_with_store(store, branch_part, Some(remote_part))
                        .await?
            {
                results.push(found);
            }
            offset = split_idx + 1;
        }
        Ok(results)
    }

    pub async fn update_branch_with_store(
        store: &dyn crate::storage::GitStore,
        branch_name: &str,
        commit_hash: &str,
        remote: Option<&str>,
    ) -> Result<(), BranchStoreError> {
        validate_branch_storage_name(branch_name, remote).map_err(BranchStoreError::Query)?;
        if remote.is_none() {
            let scope = crate::internal::worktree_scope::WorktreeScope::current();
            if let Some(other) =
                crate::internal::head::Head::branch_checked_out_elsewhere_for_scope_result_with_store(
                    store,
                    branch_name,
                    &scope,
                )
                .await?
            {
                return Err(BranchStoreError::CheckedOutElsewhere {
                    name: branch_name.to_string(),
                    worktree: other,
                });
            }
        }
        let target = crate::storage::RefTarget::Direct(commit_hash.to_string());
        for _ in 0..8 {
            let (key, current) = resolve_branch_key_with_store(store, branch_name, remote).await?;
            match store
                .update_ref_cas(&key, current.as_ref(), Some(&target), &[])
                .await
                .map_err(|err| BranchStoreError::Query(err.to_string()))?
            {
                crate::storage::RefCasOutcome::Applied { .. } => return Ok(()),
                crate::storage::RefCasOutcome::CasConflict { .. } => continue,
            }
        }
        Err(BranchStoreError::Query(
            "failed to update branch after CAS retries".to_string(),
        ))
    }

    pub async fn create_branch_exclusive_with_store(
        store: &dyn crate::storage::GitStore,
        branch_name: &str,
        commit_hash: &str,
        remote: Option<&str>,
    ) -> Result<(), BranchStoreError> {
        let (key, existing) = resolve_branch_key_with_store(store, branch_name, remote).await?;
        if existing.is_some() {
            return Err(BranchStoreError::AlreadyExists(branch_name.to_string()));
        }
        if remote.is_none() {
            let scope = crate::internal::worktree_scope::WorktreeScope::current();
            if let Some(other) =
                crate::internal::head::Head::branch_checked_out_elsewhere_for_scope_result_with_store(
                    store,
                    branch_name,
                    &scope,
                )
                .await?
            {
                return Err(BranchStoreError::CheckedOutElsewhere {
                    name: branch_name.to_string(),
                    worktree: other,
                });
            }
        }
        let target = crate::storage::RefTarget::Direct(commit_hash.to_string());
        match store
            .update_ref_cas(&key, None, Some(&target), &[])
            .await
            .map_err(|err| BranchStoreError::Query(err.to_string()))?
        {
            crate::storage::RefCasOutcome::Applied { .. } => Ok(()),
            crate::storage::RefCasOutcome::CasConflict { .. } => {
                Err(BranchStoreError::AlreadyExists(branch_name.to_string()))
            }
        }
    }

    pub async fn delete_branch_result_with_store(
        store: &dyn crate::storage::GitStore,
        branch_name: &str,
        remote: Option<&str>,
    ) -> Result<(), BranchStoreError> {
        validate_branch_storage_name(branch_name, remote).map_err(BranchStoreError::Query)?;
        if remote.is_none() {
            let scope = crate::internal::worktree_scope::WorktreeScope::current();
            if let Some(other) =
                crate::internal::head::Head::branch_checked_out_elsewhere_for_scope_result_with_store(
                    store,
                    branch_name,
                    &scope,
                )
                .await?
            {
                return Err(BranchStoreError::CheckedOutElsewhere {
                    name: branch_name.to_string(),
                    worktree: other,
                });
            }
        }
        for _ in 0..8 {
            let (key, Some(current)) =
                resolve_branch_key_with_store(store, branch_name, remote).await?
            else {
                return Err(BranchStoreError::NotFound(branch_name.to_string()));
            };
            match store
                .update_ref_cas(&key, Some(&current), None, &[])
                .await
                .map_err(|err| BranchStoreError::Delete {
                    name: branch_name.to_string(),
                    detail: err.to_string(),
                })? {
                crate::storage::RefCasOutcome::Applied { .. } => return Ok(()),
                crate::storage::RefCasOutcome::CasConflict { .. } => continue,
            }
        }
        Err(BranchStoreError::Delete {
            name: branch_name.to_string(),
            detail: "failed to delete branch after CAS retries".to_string(),
        })
    }

    /// Result-returning variant of `list_branches_result_with_conn` that
    /// acquires its own connection from the pool. Use the `_with_conn` form
    /// inside transactions.
    pub async fn list_branches_result(remote: Option<&str>) -> Result<Vec<Self>, BranchStoreError> {
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| BranchStoreError::Query(err.to_string()))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db_conn = get_db_conn_instance().await;
                Self::list_branches_result_with_conn(&db_conn, remote).await
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                Self::list_branches_result_with_store(store.as_ref(), remote).await
            }
        }
    }

    /// Result-returning existence check.
    ///
    /// Returns `Ok(true)` when a row matching `(branch_name, remote)` exists,
    /// `Ok(false)` when none does, and a [`BranchStoreError::Query`] on storage
    /// failures. Unlike `Branch::exists_with_conn`, a corrupt row still counts
    /// as existing (it is not decoded here).
    pub async fn exists_result_with_conn<C>(
        db: &C,
        branch_name: &str,
        remote: Option<&str>,
    ) -> Result<bool, BranchStoreError>
    where
        C: ConnectionTrait,
    {
        if validate_branch_storage_name(branch_name, remote).is_err() {
            return Ok(false);
        }
        query_reference_with_conn(db, branch_name, remote)
            .await
            .map(|branch| branch.is_some())
            .map_err(|err| BranchStoreError::Query(err.to_string()))
    }

    /// Pool-acquiring counterpart of [`Branch::exists_result_with_conn`].
    pub async fn exists_result(
        branch_name: &str,
        remote: Option<&str>,
    ) -> Result<bool, BranchStoreError> {
        if validate_branch_storage_name(branch_name, remote).is_err() {
            return Ok(false);
        }
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| BranchStoreError::Query(err.to_string()))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db_conn = get_db_conn_instance().await;
                Self::exists_result_with_conn(&db_conn, branch_name, remote).await
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                Self::exists_result_with_store(store.as_ref(), branch_name, remote).await
            }
        }
    }

    /// Result-returning branch lookup keyed by `(name, remote)`.
    ///
    /// Boundary conditions:
    /// - Returns `Ok(None)` for missing rows or rows where `commit IS NULL`.
    /// - Returns [`BranchStoreError::Corrupt`] if the row exists but its
    ///   `commit` cannot be parsed into an [`ObjectHash`].
    pub async fn find_branch_result_with_conn<C>(
        db: &C,
        branch_name: &str,
        remote: Option<&str>,
    ) -> Result<Option<Self>, BranchStoreError>
    where
        C: ConnectionTrait,
    {
        if validate_branch_storage_name(branch_name, remote).is_err() {
            return Ok(None);
        }
        let branch = query_reference_with_conn(db, branch_name, remote)
            .await
            .map_err(|err| BranchStoreError::Query(err.to_string()))?;
        match branch {
            Some(branch) => branch_from_model(branch),
            None => Ok(None),
        }
    }

    /// Branch lookup that falls back to a one-level `refs/heads/<name>`
    /// Resolve any canonical `refs/...` name (direct branch, remote branch,
    /// remote HEAD, tag, generic `refs/*`, or multi-hop symbolic ref chain up
    /// to 32 hops) to its target object hash on an open SQLite connection.
    ///
    /// Dangling or cyclic symbolic refs return `Ok(None)`.
    pub async fn resolve_full_ref_oid_result_with_conn<C>(
        db: &C,
        full_ref: &str,
    ) -> Result<Option<ObjectHash>, BranchStoreError>
    where
        C: ConnectionTrait,
    {
        if !full_ref.starts_with("refs/") {
            return Ok(None);
        }
        let mut cur = full_ref.to_string();
        let mut visited = std::collections::HashSet::new();
        for _ in 0..32 {
            if !visited.insert(cur.clone()) {
                return Ok(None);
            }
            if let Some(target) = query_symbolic_ref_target(db, &cur)
                .await
                .map_err(|err| BranchStoreError::Query(err.to_string()))?
            {
                cur = target;
                continue;
            }
            if let Some(local) = cur.strip_prefix("refs/heads/") {
                return Ok(Self::find_branch_result_with_conn(db, local, None)
                    .await?
                    .map(|b| b.commit));
            }
            if let Some(rest) = cur.strip_prefix("refs/remotes/") {
                if let Some((target_remote, target_branch)) = rest.split_once('/') {
                    if target_branch == "HEAD" && !target_remote.is_empty() {
                        match crate::internal::head::Head::remote_current_result_with_conn(
                            db,
                            target_remote,
                        )
                        .await?
                        {
                            Some(crate::internal::head::Head::Detached(oid)) => {
                                return Ok(Some(oid));
                            }
                            Some(crate::internal::head::Head::Branch(next_branch)) => {
                                cur = if next_branch.starts_with("refs/") {
                                    next_branch
                                } else {
                                    format!("refs/remotes/{target_remote}/{next_branch}")
                                };
                                continue;
                            }
                            None => return Ok(None),
                        }
                    }
                    // Also check direct remote branch (including multi-segment remote names).
                    if let Some(b) =
                        Self::find_branch_result_with_conn(db, target_branch, Some(target_remote))
                            .await?
                    {
                        return Ok(Some(b.commit));
                    }
                }
                return Self::find_generic_ref_result_with_conn(db, &cur).await;
            }
            if cur.starts_with("refs/tags/") {
                if let Some(row) = reference::Entity::find()
                    .filter(reference::Column::Kind.eq(reference::ConfigKind::Tag))
                    .filter(reference::Column::Remote.is_null())
                    .filter(reference::Column::Name.eq(cur.as_str()))
                    .one(db)
                    .await
                    .map_err(|err| BranchStoreError::Query(err.to_string()))?
                {
                    let Some(commit_str) = row.commit else {
                        return Ok(None);
                    };
                    let oid = crate::internal::object_format::parse_repo_oid(&commit_str).map_err(
                        |err| BranchStoreError::Corrupt {
                            name: cur.clone(),
                            detail: err.to_string(),
                        },
                    )?;
                    return Ok(Some(oid));
                }
                return Ok(None);
            }
            return Self::find_generic_ref_result_with_conn(db, &cur).await;
        }
        Ok(None)
    }

    /// Dual-backend counterpart of [`Branch::resolve_full_ref_oid_result_with_conn`].
    pub async fn resolve_full_ref_oid_result(
        full_ref: &str,
    ) -> Result<Option<ObjectHash>, BranchStoreError> {
        if !full_ref.starts_with("refs/") {
            return Ok(None);
        }
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| BranchStoreError::Query(err.to_string()))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db_conn = get_db_conn_instance().await;
                Self::resolve_full_ref_oid_result_with_conn(&db_conn, full_ref).await
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                let mut cur = full_ref.to_string();
                let mut visited = std::collections::HashSet::new();
                let sym_map: std::collections::HashMap<String, String> = store
                    .list_symbolic_refs(None)
                    .await
                    .map_err(|err| BranchStoreError::Query(err.to_string()))?
                    .into_iter()
                    .collect();
                for _ in 0..32 {
                    if !visited.insert(cur.clone()) {
                        return Ok(None);
                    }
                    if let Some(target) = sym_map.get(&cur) {
                        cur = target.clone();
                        continue;
                    }
                    if let Some(local) = cur.strip_prefix("refs/heads/") {
                        return Ok(Self::find_branch_result_with_store(
                            store.as_ref(),
                            local,
                            None,
                        )
                        .await?
                        .map(|b| b.commit));
                    }
                    if let Some(rest) = cur.strip_prefix("refs/remotes/") {
                        if let Some((target_remote, target_branch)) = rest.split_once('/') {
                            if target_branch == "HEAD" && !target_remote.is_empty() {
                                match crate::internal::head::Head::remote_current_result_with_store(
                                    store.as_ref(),
                                    target_remote,
                                )
                                .await?
                                {
                                    Some(crate::internal::head::Head::Detached(oid)) => {
                                        return Ok(Some(oid));
                                    }
                                    Some(crate::internal::head::Head::Branch(next_branch)) => {
                                        cur = if next_branch.starts_with("refs/") {
                                            next_branch
                                        } else {
                                            format!("refs/remotes/{target_remote}/{next_branch}")
                                        };
                                        continue;
                                    }
                                    None => return Ok(None),
                                }
                            }
                            if let Some(b) = Self::find_branch_result_with_store(
                                store.as_ref(),
                                target_branch,
                                Some(target_remote),
                            )
                            .await?
                            {
                                return Ok(Some(b.commit));
                            }
                        }
                        if let Some(raw_oid) = store
                            .get_generic_ref(&cur)
                            .await
                            .map_err(|err| BranchStoreError::Query(err.to_string()))?
                        {
                            let oid = crate::internal::object_format::parse_repo_oid(&raw_oid)
                                .map_err(|err| BranchStoreError::Corrupt {
                                    name: cur.clone(),
                                    detail: err.to_string(),
                                })?;
                            return Ok(Some(oid));
                        }
                        return Ok(None);
                    }
                    if cur.starts_with("refs/tags/") {
                        let key = crate::storage::RefKey::Tag { name: cur.clone() };
                        if let Some(crate::storage::RefTarget::Direct(raw_oid)) = store
                            .get_ref(&key)
                            .await
                            .map_err(|err| BranchStoreError::Query(err.to_string()))?
                        {
                            let oid = crate::internal::object_format::parse_repo_oid(&raw_oid)
                                .map_err(|err| BranchStoreError::Corrupt {
                                    name: cur.clone(),
                                    detail: err.to_string(),
                                })?;
                            return Ok(Some(oid));
                        }
                        return Ok(None);
                    }
                    if let Some(raw_oid) = store
                        .get_generic_ref(&cur)
                        .await
                        .map_err(|err| BranchStoreError::Query(err.to_string()))?
                    {
                        let oid = crate::internal::object_format::parse_repo_oid(&raw_oid)
                            .map_err(|err| BranchStoreError::Corrupt {
                                name: cur.clone(),
                                detail: err.to_string(),
                            })?;
                        return Ok(Some(oid));
                    }
                    return Ok(None);
                }
                Ok(None)
            }
        }
    }

    /// Branch lookup that falls back to a `refs/heads/<name>` symbolic
    /// reference chain (up to 32 hops across local branches, remote-tracking
    /// branches, remote HEAD, and generic `refs/*`), used by `checkout`.
    pub async fn find_branch_or_symref_result_with_conn<C>(
        db: &C,
        branch_name: &str,
        remote: Option<&str>,
    ) -> Result<Option<Self>, BranchStoreError>
    where
        C: ConnectionTrait,
    {
        if let Some(branch) = Self::find_branch_result_with_conn(db, branch_name, remote).await? {
            return Ok(Some(branch));
        }
        if remote.is_some() {
            return Ok(None);
        }
        let full_ref = format!("refs/heads/{branch_name}");
        let Some(target) = query_symbolic_ref_target(db, &full_ref)
            .await
            .map_err(|err| BranchStoreError::Query(err.to_string()))?
        else {
            return Ok(None);
        };
        let Some(commit) = Self::resolve_full_ref_oid_result_with_conn(db, &target).await? else {
            return Ok(None);
        };
        Ok(Some(Self {
            name: branch_name.to_string(),
            commit,
            remote: None,
        }))
    }

    /// Pool-acquiring counterpart of
    /// [`Branch::find_branch_or_symref_result_with_conn`].
    pub async fn find_branch_or_symref_result(
        branch_name: &str,
        remote: Option<&str>,
    ) -> Result<Option<Self>, BranchStoreError> {
        if let Some(branch) = Self::find_branch_result(branch_name, remote).await? {
            return Ok(Some(branch));
        }
        if remote.is_some() {
            return Ok(None);
        }
        let full_ref = format!("refs/heads/{branch_name}");
        let Some(commit) = Self::resolve_full_ref_oid_result(&full_ref).await? else {
            return Ok(None);
        };
        Ok(Some(Self {
            name: branch_name.to_string(),
            commit,
            remote: None,
        }))
    }

    /// Pool-acquiring counterpart of [`Branch::find_branch_result_with_conn`].
    pub async fn find_branch_result(
        branch_name: &str,
        remote: Option<&str>,
    ) -> Result<Option<Self>, BranchStoreError> {
        if validate_branch_storage_name(branch_name, remote).is_err() {
            return Ok(None);
        }
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| BranchStoreError::Query(err.to_string()))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db_conn = get_db_conn_instance().await;
                Self::find_branch_result_with_conn(&db_conn, branch_name, remote).await
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                Self::find_branch_result_with_store(store.as_ref(), branch_name, remote).await
            }
        }
    }

    /// Walk every `(remote, branch)` split of an ambiguous slash-delimited name
    /// and collect every existing match.
    ///
    /// Functional scope:
    /// - For a query like `"a/b/c"`, this checks: local `"a/b/c"`, then
    ///   `(remote = "a", branch = "b/c")`, then `(remote = "a/b", branch = "c")`.
    /// - The result preserves discovery order (most-specific local match first).
    ///
    /// Boundary conditions:
    /// - The empty input yields an empty `Vec`.
    /// - Returns `Ok(vec![])` when no split matches anything.
    /// - The internal `strip_prefix('/')` should always succeed because we
    ///   discovered the index via `find('/')`; if that invariant breaks the
    ///   error surfaces as [`BranchStoreError::Corrupt`].
    ///
    /// See: `tests::test_search_branch` for the multi-segment scenario.
    pub async fn search_branch_result_with_conn<C>(
        db: &C,
        branch_name: &str,
    ) -> Result<Vec<Self>, BranchStoreError>
    where
        C: ConnectionTrait,
    {
        let mut branch_name_str = branch_name.to_string();
        let mut remote = String::new();

        let mut branches = vec![];
        // First attempt: treat the entire input as a local branch name.
        if let Some(branch) = Self::find_branch_result_with_conn(db, &branch_name_str, None).await?
        {
            branches.push(branch)
        }

        // Iteratively peel off one path segment at a time and treat the prefix
        // as a remote name, the suffix as the branch under that remote.
        while let Some(index) = branch_name_str.find('/') {
            let (remote_segment, remainder) = branch_name_str.split_at(index);
            let remainder =
                remainder
                    .strip_prefix('/')
                    .ok_or_else(|| BranchStoreError::Corrupt {
                        name: branch_name.to_string(),
                        detail: format!("failed to split branch search path '{branch_name_str}'"),
                    })?;
            // Accumulate the consumed segment into the running `remote` path.
            if !remote.is_empty() {
                remote += "/";
            }
            remote += remote_segment;
            branch_name_str = remainder.to_string();
            if let Some(branch) =
                Self::find_branch_result_with_conn(db, &branch_name_str, Some(&remote)).await?
            {
                branches.push(branch);
            }
        }
        Ok(branches)
    }

    /// Pool-acquiring counterpart of [`Branch::search_branch_result_with_conn`].
    pub async fn search_branch_result(branch_name: &str) -> Result<Vec<Self>, BranchStoreError> {
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| BranchStoreError::Query(err.to_string()))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db_conn = get_db_conn_instance().await;
                Self::search_branch_result_with_conn(&db_conn, branch_name).await
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                Self::search_branch_result_with_store(store.as_ref(), branch_name).await
            }
        }
    }

    /// Upsert a branch tip with retry-on-busy semantics.
    ///
    /// Functional scope:
    /// - If a row exists for `(branch_name, remote)`, updates its `commit`.
    /// - Otherwise inserts a new `Branch`-kind row.
    /// - Each storage call is wrapped in a bounded retry loop that backs off
    ///   linearly when SQLite reports `SQLITE_BUSY` (`SQLITE_BUSY_MAX_RETRIES`
    ///   attempts at `SQLITE_BUSY_RETRY_BASE_MS` base delay).
    ///
    /// Boundary conditions:
    /// - `commit_hash` is stored verbatim; this function does not validate it
    ///   as a real [`ObjectHash`]. Garbage in, garbage out.
    /// - Returns the underlying `DbErr` if the retry loop is exhausted or a
    ///   non-busy error is returned.
    /// - The trailing `unreachable!` panic guards against a logic error in
    ///   the loop bounds and should never fire in production.
    pub async fn update_branch_with_conn<C>(
        db: &C,
        branch_name: &str,
        commit_hash: &str,
        remote: Option<&str>,
    ) -> Result<(), DbErr>
    where
        C: ConnectionTrait,
    {
        Self::update_branch_with_conn_impl(db, branch_name, commit_hash, remote, None)
            .await
            .map(|_| ())
    }

    /// Update only when the branch still has the caller's expected tip.
    pub async fn update_branch_if_current_with_conn<C>(
        db: &C,
        branch_name: &str,
        commit_hash: &str,
        remote: Option<&str>,
        expected_commit: Option<&str>,
    ) -> Result<bool, DbErr>
    where
        C: ConnectionTrait,
    {
        Self::update_branch_with_conn_impl(
            db,
            branch_name,
            commit_hash,
            remote,
            Some(expected_commit),
        )
        .await
    }

    async fn update_branch_with_conn_impl<C>(
        db: &C,
        branch_name: &str,
        commit_hash: &str,
        remote: Option<&str>,
        expected_commit: Option<Option<&str>>,
    ) -> Result<bool, DbErr>
    where
        C: ConnectionTrait,
    {
        // plan-20260714 §C.4.4: THE cross-worktree guard, on the writer's own
        // connection, immediately before the write.
        //
        // It lives here rather than in each caller because "each caller"
        // turned out to mean `merge`, `rebase`, `cherry-pick`, `revert`,
        // `am`, `reset`, `commit`, `pull`, `fetch`, `fast-import`,
        // `update-ref`, `branch` and `op restore` — and six of them had no
        // guard at all while the rest checked BEFORE opening their
        // transaction, leaving a window for another worktree to attach in
        // between. Every local branch ref write in the process funnels
        // through this function, so guarding it closes both holes at once
        // and makes a future writer safe by default.
        //
        // Remote-tracking refs are exempt: nothing checks them out, and
        // `branch_checked_out_elsewhere_result_with_conn` filters
        // `remote IS NULL` anyway.
        validate_branch_storage_name(branch_name, remote).map_err(DbErr::Custom)?;
        if remote.is_none()
            && let Some(other) =
                crate::internal::head::Head::branch_checked_out_elsewhere_result_with_conn(
                    db,
                    branch_name,
                )
                .await?
        {
            return Err(checked_out_elsewhere_db_err(branch_name, &other));
        }
        for attempt in 0..=SQLITE_BUSY_MAX_RETRIES {
            let branch = match query_reference_with_conn(db, branch_name, remote).await {
                Ok(branch) => branch,
                Err(err) if is_sqlite_busy(&err) && attempt < SQLITE_BUSY_MAX_RETRIES => {
                    sleep(Duration::from_millis(
                        SQLITE_BUSY_RETRY_BASE_MS * (attempt as u64 + 1),
                    ))
                    .await;
                    continue;
                }
                Err(err) => return Err(err),
            };

            if let Some(expected) = expected_commit
                && branch.as_ref().and_then(|row| row.commit.as_deref()) != expected
            {
                return Ok(false);
            }

            let write_result = match branch {
                Some(branch) => {
                    let mut branch: reference::ActiveModel = branch.into();
                    branch.commit = Set(Some(commit_hash.to_owned()));
                    branch.update(db).await.map(|_| ())
                }
                None => {
                    let insert_name = match remote {
                        Some(r) => {
                            remote_branch_name_variants(branch_name, r)
                                .map_err(DbErr::Custom)?
                                .0
                        }
                        None => branch_name.to_owned(),
                    };
                    reference::ActiveModel {
                        name: Set(Some(insert_name)),
                        kind: Set(reference::ConfigKind::Branch),
                        commit: Set(Some(commit_hash.to_owned())),
                        remote: Set(remote.map(|s| s.to_owned())),
                        ..Default::default()
                    }
                    .insert(db)
                    .await
                    .map(|_| ())
                }
            };

            match write_result {
                Ok(()) => return Ok(true),
                Err(err) if is_sqlite_busy(&err) && attempt < SQLITE_BUSY_MAX_RETRIES => {
                    sleep(Duration::from_millis(
                        SQLITE_BUSY_RETRY_BASE_MS * (attempt as u64 + 1),
                    ))
                    .await;
                }
                Err(err) => return Err(err),
            }
        }
        unreachable!("sqlite retry loop must return")
    }

    /// Create a branch that must NOT already exist (W2 §C.4.3).
    ///
    /// [`Branch::update_branch`] is an UPSERT: it moves an existing tip. A
    /// caller like `stash branch`, whose contract is "create this branch or
    /// refuse", cannot use it — checking existence first leaves a window in
    /// which another worktree creates the name and this call silently
    /// overwrites its tip. The existence check and the insert therefore run in
    /// ONE write-locked transaction, so a concurrent creator either loses the
    /// lock (and this call refuses it) or wins it (and this call refuses).
    pub async fn create_branch_exclusive(
        branch_name: &str,
        commit_hash: &str,
        remote: Option<&str>,
        provenance_key: Option<&str>,
    ) -> Result<(), BranchStoreError> {
        validate_branch_storage_name(branch_name, remote).map_err(BranchStoreError::Query)?;
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|error| BranchStoreError::Query(error.to_string()))?
        {
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_write()
                    .await
                    .map_err(|error| BranchStoreError::Query(error.to_string()))?;
                Self::create_branch_exclusive_with_store(
                    store.as_ref(),
                    branch_name,
                    commit_hash,
                    remote,
                )
                .await?;
                if let Some(provenance_key) = provenance_key {
                    let canonical_name = match remote {
                        Some(r) => {
                            remote_branch_name_variants(branch_name, r)
                                .map_err(BranchStoreError::Query)?
                                .0
                        }
                        None => branch_name.to_string(),
                    };
                    let encoded = serde_json::to_string(&(remote, canonical_name.as_str()))
                        .map_err(|error| BranchStoreError::Query(error.to_string()))?;
                    let meta =
                        match crate::storage::runtime::open_current_repo_metadata_store_read_write()
                            .await
                        {
                            Ok(meta) => meta,
                            Err(error) => {
                                let key = match remote {
                                    Some(r) => crate::storage::RefKey::RemoteBranch {
                                        remote: r.to_string(),
                                        name: canonical_name.clone(),
                                    },
                                    None => crate::storage::RefKey::LocalBranch {
                                        name: canonical_name.clone(),
                                    },
                                };
                                let target =
                                    crate::storage::RefTarget::Direct(commit_hash.to_string());
                                let _ = store.update_ref_cas(&key, Some(&target), None, &[]).await;
                                return Err(BranchStoreError::Query(error.to_string()));
                            }
                        };
                    if let Err(error) = meta
                        .set_metadata(
                            "stash_branch_journal",
                            provenance_key,
                            "reference_id",
                            &encoded,
                            "text",
                        )
                        .await
                    {
                        let key = match remote {
                            Some(r) => crate::storage::RefKey::RemoteBranch {
                                remote: r.to_string(),
                                name: canonical_name.clone(),
                            },
                            None => crate::storage::RefKey::LocalBranch {
                                name: canonical_name,
                            },
                        };
                        let target = crate::storage::RefTarget::Direct(commit_hash.to_string());
                        let _ = store.update_ref_cas(&key, Some(&target), None, &[]).await;
                        return Err(BranchStoreError::Query(error.to_string()));
                    }
                }
                Ok(())
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db_conn = get_db_conn_instance().await;
                let txn = crate::internal::db::begin_write_transaction(&db_conn)
                    .await
                    .map_err(|error| BranchStoreError::Query(error.to_string()))?;
                let existing = query_reference_with_conn(&txn, branch_name, remote)
                    .await
                    .map_err(|error| BranchStoreError::Query(error.to_string()));
                let existing = match existing {
                    Ok(existing) => existing,
                    Err(error) => {
                        let _ = txn.rollback().await;
                        return Err(error);
                    }
                };
                if existing.is_some() {
                    let _ = txn.rollback().await;
                    return Err(BranchStoreError::AlreadyExists(branch_name.to_string()));
                }
                if remote.is_none() {
                    match crate::internal::head::Head::branch_checked_out_elsewhere_result_with_conn(
                        &txn,
                        branch_name,
                    )
                    .await
                    {
                        Ok(Some(other)) => {
                            let _ = txn.rollback().await;
                            return Err(BranchStoreError::CheckedOutElsewhere {
                                name: branch_name.to_string(),
                                worktree: other,
                            });
                        }
                        Ok(None) => {}
                        Err(error) => {
                            let _ = txn.rollback().await;
                            return Err(BranchStoreError::Query(error.to_string()));
                        }
                    }
                }
                let insert_name = match remote {
                    Some(r) => match remote_branch_name_variants(branch_name, r) {
                        Ok((short, _)) => short,
                        Err(err) => {
                            let _ = txn.rollback().await;
                            return Err(BranchStoreError::Query(err));
                        }
                    },
                    None => branch_name.to_owned(),
                };
                let insert = reference::ActiveModel {
                    name: Set(Some(insert_name)),
                    kind: Set(reference::ConfigKind::Branch),
                    commit: Set(Some(commit_hash.to_owned())),
                    remote: Set(remote.map(|value| value.to_owned())),
                    ..Default::default()
                }
                .insert(&txn)
                .await;
                let inserted = match insert {
                    Ok(inserted) => inserted,
                    Err(error) => {
                        let _ = txn.rollback().await;
                        return Err(BranchStoreError::Query(error.to_string()));
                    }
                };
                // Provenance, committed ATOMICALLY with the creation (W2 r7 #1): the
                // caller's crash-recovery must know whether THIS create ever
                // committed, and a file written before or after the transaction
                // cannot say that. The row also records the created reference's ID,
                // so a later rollback deletes exactly the row this create made —
                // never a same-name same-tip branch the user recreated (r7 #2).
                if let Some(provenance_key) = provenance_key {
                    use sea_orm::{ConnectionTrait, Statement};
                    let recorded = txn
                        .execute_raw(Statement::from_sql_and_values(
                            sea_orm::DatabaseBackend::Sqlite,
                            "INSERT INTO metadata_kv \
                             (scope, target, key, value, value_type, created_at, updated_at) \
                             VALUES ('stash_branch_journal', ?, 'reference_id', ?, 'text', \
                             datetime('now'), datetime('now'))",
                            [provenance_key.into(), inserted.id.to_string().into()],
                        ))
                        .await;
                    if let Err(error) = recorded {
                        let _ = txn.rollback().await;
                        return Err(BranchStoreError::Query(error.to_string()));
                    }
                }
                txn.commit()
                    .await
                    .map_err(|error| BranchStoreError::Query(error.to_string()))
            }
        }
    }

    /// The fate a journaled `stash branch` creation is concluded to, by
    /// PROVENANCE rather than by name+tip (W2 r7 #1/#2).
    ///
    /// One write-locked transaction reads the provenance row and, when it
    /// exists, deletes the branch BY ITS RECORDED ROW ID, conditional on the
    /// tip still being the journaled base — then removes the provenance row.
    /// A branch the user deleted and recreated at the same base has a
    /// DIFFERENT row id, so it is kept: name and tip are reusable, a rowid is
    /// not.
    pub async fn conclude_journaled_branch(
        provenance_key: &str,
        base_tip: &str,
    ) -> Result<JournaledBranchFate, BranchStoreError> {
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|error| BranchStoreError::Query(error.to_string()))?
        {
            crate::storage::StorageBackendKind::Redb => {
                let meta = crate::storage::runtime::open_current_repo_metadata_store_read_write()
                    .await
                    .map_err(|error| BranchStoreError::Query(error.to_string()))?;
                let Some(entry) = meta
                    .get_metadata("stash_branch_journal", provenance_key, "reference_id")
                    .await
                    .map_err(|error| BranchStoreError::Query(error.to_string()))?
                else {
                    return Ok(JournaledBranchFate::NeverCreated);
                };
                let (remote_opt, branch_name): (Option<String>, String) =
                    serde_json::from_str(&entry.value)
                        .map_err(|error| BranchStoreError::Query(error.to_string()))?;
                let store = crate::storage::runtime::open_current_git_store_read_write()
                    .await
                    .map_err(|error| BranchStoreError::Query(error.to_string()))?;
                let key = match &remote_opt {
                    Some(r) => crate::storage::RefKey::RemoteBranch {
                        remote: r.clone(),
                        name: branch_name.clone(),
                    },
                    None => crate::storage::RefKey::LocalBranch {
                        name: branch_name.clone(),
                    },
                };
                let expected = crate::storage::RefTarget::Direct(base_tip.to_string());
                let fate = match store
                    .update_ref_cas(&key, Some(&expected), None, &[])
                    .await
                    .map_err(|error| BranchStoreError::Query(error.to_string()))?
                {
                    crate::storage::RefCasOutcome::Applied { .. } => {
                        if remote_opt.is_none() {
                            let _ = meta.delete_metadata_target("branch", &branch_name).await;
                        }
                        JournaledBranchFate::Deleted
                    }
                    crate::storage::RefCasOutcome::CasConflict { .. } => {
                        JournaledBranchFate::KeptOrGone
                    }
                };
                meta.delete_metadata_target("stash_branch_journal", provenance_key)
                    .await
                    .map_err(|error| BranchStoreError::Query(error.to_string()))?;
                Ok(fate)
            }
            crate::storage::StorageBackendKind::Sqlite => {
                use sea_orm::{ConnectionTrait, Statement};
                let db_conn = get_db_conn_instance().await;
                let txn = crate::internal::db::begin_write_transaction(&db_conn)
                    .await
                    .map_err(|error| BranchStoreError::Query(error.to_string()))?;
                let row = txn
                    .query_one_raw(Statement::from_sql_and_values(
                        sea_orm::DatabaseBackend::Sqlite,
                        "SELECT value FROM metadata_kv WHERE scope = 'stash_branch_journal' \
                         AND target = ? AND key = 'reference_id'",
                        [provenance_key.into()],
                    ))
                    .await
                    .map_err(|error| BranchStoreError::Query(error.to_string()))?;
                let Some(row) = row else {
                    // The create never COMMITTED: there is nothing of ours to remove.
                    let _ = txn.rollback().await;
                    return Ok(JournaledBranchFate::NeverCreated);
                };
                let reference_id: String = row
                    .try_get_by_index(0)
                    .map_err(|error| BranchStoreError::Query(error.to_string()))?;
                let deleted = txn
                    .execute_raw(Statement::from_sql_and_values(
                        sea_orm::DatabaseBackend::Sqlite,
                        "DELETE FROM reference WHERE id = ? AND kind = 'Branch' AND `commit` = ?",
                        [reference_id.clone().into(), base_tip.into()],
                    ))
                    .await
                    .map_err(|error| BranchStoreError::Query(error.to_string()))?;
                let fate = if deleted.rows_affected() > 0 {
                    JournaledBranchFate::Deleted
                } else {
                    // Row gone (user deleted it) or its tip moved (user committed):
                    // either way it is not ours to touch any more.
                    JournaledBranchFate::KeptOrGone
                };
                let cleared = txn
                    .execute_raw(Statement::from_sql_and_values(
                        sea_orm::DatabaseBackend::Sqlite,
                        "DELETE FROM metadata_kv WHERE scope = 'stash_branch_journal' AND target = ?",
                        [provenance_key.into()],
                    ))
                    .await;
                if let Err(error) = cleared {
                    let _ = txn.rollback().await;
                    return Err(BranchStoreError::Query(error.to_string()));
                }
                txn.commit()
                    .await
                    .map_err(|error| BranchStoreError::Query(error.to_string()))?;
                Ok(fate)
            }
        }
    }

    /// Whether a journaled creation's provenance row EXISTS — the read-only
    /// probe recovery runs before touching anything (W2 r8 #1): no row means
    /// the create never committed, and recovery must then leave HEAD alone
    /// too (the branch the user might be standing on is not ours).
    pub async fn journaled_provenance_exists(
        provenance_key: &str,
    ) -> Result<bool, BranchStoreError> {
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|error| BranchStoreError::Query(error.to_string()))?
        {
            crate::storage::StorageBackendKind::Redb => {
                let meta = crate::storage::runtime::open_current_repo_metadata_store_read_only()
                    .await
                    .map_err(|error| BranchStoreError::Query(error.to_string()))?;
                let entry = meta
                    .get_metadata("stash_branch_journal", provenance_key, "reference_id")
                    .await
                    .map_err(|error| BranchStoreError::Query(error.to_string()))?;
                Ok(entry.is_some())
            }
            crate::storage::StorageBackendKind::Sqlite => {
                use sea_orm::{ConnectionTrait, Statement};
                let db_conn = get_db_conn_instance().await;
                let row = db_conn
                    .query_one_raw(Statement::from_sql_and_values(
                        sea_orm::DatabaseBackend::Sqlite,
                        "SELECT 1 FROM metadata_kv WHERE scope = 'stash_branch_journal' \
                         AND target = ? AND key = 'reference_id'",
                        [provenance_key.into()],
                    ))
                    .await
                    .map_err(|error| BranchStoreError::Query(error.to_string()))?;
                Ok(row.is_some())
            }
        }
    }

    /// Remove a journaled creation's provenance row WITHOUT touching the
    /// branch — the success path's conclusion (the branch is the user's).
    pub async fn clear_journaled_branch_provenance(
        provenance_key: &str,
    ) -> Result<(), BranchStoreError> {
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|error| BranchStoreError::Query(error.to_string()))?
        {
            crate::storage::StorageBackendKind::Redb => {
                let meta = crate::storage::runtime::open_current_repo_metadata_store_read_write()
                    .await
                    .map_err(|error| BranchStoreError::Query(error.to_string()))?;
                meta.delete_metadata_target("stash_branch_journal", provenance_key)
                    .await
                    .map_err(|error| BranchStoreError::Query(error.to_string()))?;
                Ok(())
            }
            crate::storage::StorageBackendKind::Sqlite => {
                use sea_orm::{ConnectionTrait, Statement};
                let db_conn = get_db_conn_instance().await;
                db_conn
                    .execute_raw(Statement::from_sql_and_values(
                        sea_orm::DatabaseBackend::Sqlite,
                        "DELETE FROM metadata_kv WHERE scope = 'stash_branch_journal' AND target = ?",
                        [provenance_key.into()],
                    ))
                    .await
                    .map_err(|error| BranchStoreError::Query(error.to_string()))?;
                Ok(())
            }
        }
    }

    /// Pool-acquiring counterpart of [`Branch::update_branch_with_conn`].
    /// Must NOT be called from within an active transaction (would deadlock —
    /// see the block comment near the top of `impl Branch`).
    pub async fn update_branch(
        branch_name: &str,
        commit_hash: &str,
        remote: Option<&str>,
    ) -> Result<(), DbErr> {
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| DbErr::Custom(err.to_string()))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db_conn = get_db_conn_instance().await;
                let txn = crate::internal::db::begin_write_transaction(&db_conn).await?;
                Self::update_branch_with_conn(&txn, branch_name, commit_hash, remote).await?;
                txn.commit().await
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_write()
                    .await
                    .map_err(|err| DbErr::Custom(err.to_string()))?;
                Self::update_branch_with_store(store.as_ref(), branch_name, commit_hash, remote)
                    .await
                    .map_err(|err| DbErr::Custom(err.to_string()))
            }
        }
    }

    /// Result-returning branch delete.
    ///
    /// Boundary conditions:
    /// - Returns [`BranchStoreError::NotFound`] when no row matches.
    /// - Returns [`BranchStoreError::Query`] if the lookup itself fails, or
    ///   [`BranchStoreError::Delete`] if the row is found but deletion fails.
    /// - Does not check `is_locked_branch` — that policy lives in the CLI layer.
    pub async fn delete_branch_result_with_conn<C>(
        db: &C,
        branch_name: &str,
        remote: Option<&str>,
    ) -> Result<(), BranchStoreError>
    where
        C: ConnectionTrait,
    {
        validate_branch_storage_name(branch_name, remote).map_err(BranchStoreError::Query)?;
        // §C.4.4: deleting a branch another worktree has checked out leaves
        // that worktree's HEAD dangling. `switch -C` reached here directly —
        // deleting first and recreating after — so the guard on the UPDATE
        // path alone let the delete through and then failed the recreate,
        // which is the worst of both.
        if remote.is_none()
            && let Some(other) =
                crate::internal::head::Head::branch_checked_out_elsewhere_result_with_conn(
                    db,
                    branch_name,
                )
                .await
                .map_err(|err| BranchStoreError::Query(err.to_string()))?
        {
            return Err(BranchStoreError::CheckedOutElsewhere {
                name: branch_name.to_string(),
                worktree: other,
            });
        }
        let branch = query_reference_with_conn(db, branch_name, remote)
            .await
            .map_err(|err| BranchStoreError::Query(err.to_string()))?;
        let Some(branch) = branch else {
            return Err(BranchStoreError::NotFound(branch_name.to_string()));
        };
        let branch: reference::ActiveModel = branch.into();
        branch
            .delete(db)
            .await
            .map(|_| ())
            .map_err(|err| BranchStoreError::Delete {
                name: branch_name.to_string(),
                detail: err.to_string(),
            })?;
        // Cascade branch metadata (lore.md §1.5) for LOCAL branches only —
        // pruning a remote-tracking ref (remote=Some) must never wipe the
        // same-named local branch's metadata. On a pool connection the ref
        // delete and this cascade are two implicit transactions; a crash
        // between them can orphan rows, which are inert (all reads are
        // target-keyed) and swept up if the branch name is ever reused.
        if remote.is_none() {
            crate::internal::metadata::MetadataKv::delete_all_for_target_with_conn(
                db,
                crate::internal::metadata::MetadataScope::Branch,
                branch_name,
            )
            .await
            .map_err(|err| BranchStoreError::Delete {
                name: branch_name.to_string(),
                detail: format!("branch deleted but metadata cascade failed: {err}"),
            })?;
        }
        Ok(())
    }

    /// Pool-acquiring counterpart of [`Branch::delete_branch_result_with_conn`].
    ///
    /// Must NOT be called from within an active transaction (would deadlock —
    /// see the block comment near the top of `impl Branch`).
    pub async fn delete_branch_result(
        branch_name: &str,
        remote: Option<&str>,
    ) -> Result<(), BranchStoreError> {
        validate_branch_storage_name(branch_name, remote).map_err(BranchStoreError::Query)?;
        match crate::storage::runtime::detect_current_repo_backend().map_err(|err| {
            BranchStoreError::Delete {
                name: branch_name.to_string(),
                detail: err.to_string(),
            }
        })? {
            crate::storage::StorageBackendKind::Sqlite => {
                let db_conn = get_db_conn_instance().await;
                let txn = crate::internal::db::begin_write_transaction(&db_conn)
                    .await
                    .map_err(|e| BranchStoreError::Delete {
                        name: branch_name.to_string(),
                        detail: e.to_string(),
                    })?;
                Self::delete_branch_result_with_conn(&txn, branch_name, remote).await?;
                txn.commit().await.map_err(|e| BranchStoreError::Delete {
                    name: branch_name.to_string(),
                    detail: e.to_string(),
                })
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_write()
                    .await
                    .map_err(|err| BranchStoreError::Delete {
                        name: branch_name.to_string(),
                        detail: err.to_string(),
                    })?;
                Self::delete_branch_result_with_store(store.as_ref(), branch_name, remote).await?;
                if remote.is_none()
                    && let Ok(meta) =
                        crate::storage::runtime::open_current_repo_metadata_store_read_write().await
                {
                    let _ = meta.delete_metadata_target("branch", branch_name).await;
                }
                Ok(())
            }
        }
    }

    /// Atomically delete a remote-tracking branch row and all of its shared
    /// reflog entries (`ref_name = reflog_name, worktree_id IS NULL`) inside a
    /// single storage write transaction (BR-22 / #866).
    ///
    /// Never touches `metadata_kv` or `config_kv` so same-named local branches
    /// keep their metadata and config untouched. Any failure during reference
    /// or reflog deletion rolls back the entire transaction atomically.
    pub async fn delete_remote_branch_with_reflog_result(
        storage_name: &str,
        remote: Option<&str>,
        reflog_name: &str,
    ) -> Result<(), BranchStoreError> {
        validate_branch_storage_name(storage_name, remote).map_err(BranchStoreError::Query)?;
        match crate::storage::runtime::detect_current_repo_backend().map_err(|err| {
            BranchStoreError::Delete {
                name: storage_name.to_string(),
                detail: err.to_string(),
            }
        })? {
            crate::storage::StorageBackendKind::Sqlite => {
                let db_conn = get_db_conn_instance().await;
                let txn = crate::internal::db::begin_write_transaction(&db_conn)
                    .await
                    .map_err(|e| BranchStoreError::Delete {
                        name: storage_name.to_string(),
                        detail: e.to_string(),
                    })?;
                let res: Result<(), BranchStoreError> = async {
                    let branch = query_reference_with_conn(&txn, storage_name, remote)
                        .await
                        .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                    let Some(branch) = branch else {
                        return Err(BranchStoreError::NotFound(storage_name.to_string()));
                    };
                    let active: reference::ActiveModel = branch.into();
                    active.delete(&txn).await.map(|_| ()).map_err(|err| {
                        BranchStoreError::Delete {
                            name: storage_name.to_string(),
                            detail: err.to_string(),
                        }
                    })?;
                    crate::internal::model::reflog::Entity::delete_many()
                        .filter(crate::internal::model::reflog::Column::RefName.eq(reflog_name))
                        .filter(crate::internal::model::reflog::Column::WorktreeId.is_null())
                        .exec(&txn)
                        .await
                        .map_err(|err| BranchStoreError::Delete {
                            name: storage_name.to_string(),
                            detail: format!("failed to delete reflog for '{reflog_name}': {err}"),
                        })?;
                    Ok(())
                }
                .await;
                match res {
                    Ok(()) => txn.commit().await.map_err(|e| BranchStoreError::Delete {
                        name: storage_name.to_string(),
                        detail: e.to_string(),
                    }),
                    Err(err) => {
                        let _ = txn.rollback().await;
                        Err(err)
                    }
                }
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_write()
                    .await
                    .map_err(|err| BranchStoreError::Delete {
                        name: storage_name.to_string(),
                        detail: err.to_string(),
                    })?;
                let (key, existing) =
                    resolve_branch_key_with_store(store.as_ref(), storage_name, remote).await?;
                if existing.is_none() {
                    return Err(BranchStoreError::NotFound(storage_name.to_string()));
                }
                store
                    .delete_refs_with_reflogs_batch_atomic(
                        &[(key, Some(reflog_name.to_string()))],
                        None,
                    )
                    .await
                    .map_err(|err| {
                        let detail = err.to_string();
                        if detail.contains("not found") {
                            BranchStoreError::NotFound(storage_name.to_string())
                        } else {
                            BranchStoreError::Delete {
                                name: storage_name.to_string(),
                                detail,
                            }
                        }
                    })
            }
        }
    }

    /// ATOMIC tip-conditional delete (W2 §C.4.3 `stash branch` rollback):
    /// the tip check and the delete run in ONE transaction, so a branch a
    /// concurrent writer moved between "looks unchanged" and "delete" can
    /// never be destroyed — the whole check-then-delete either sees the
    /// moved tip (and keeps the branch) or deletes the unmoved one.
    pub async fn delete_branch_if_tip_result(
        branch_name: &str,
        expected_tip: &git_internal::hash::ObjectHash,
    ) -> Result<ConditionalDeleteOutcome, BranchStoreError> {
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| BranchStoreError::Query(err.to_string()))?
        {
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_write()
                    .await
                    .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                let key = crate::storage::RefKey::LocalBranch {
                    name: branch_name.to_string(),
                };
                let expected_target = crate::storage::RefTarget::Direct(expected_tip.to_string());
                match store
                    .get_ref(&key)
                    .await
                    .map_err(|err| BranchStoreError::Query(err.to_string()))?
                {
                    None => return Ok(ConditionalDeleteOutcome::NotFound),
                    Some(ref current) if current != &expected_target => {
                        return Ok(ConditionalDeleteOutcome::TipMoved);
                    }
                    Some(_) => {}
                }
                let scope = crate::internal::worktree_scope::WorktreeScope::current();
                if let Some(other) =
                    crate::internal::head::Head::branch_checked_out_elsewhere_for_scope_result_with_store(
                        store.as_ref(),
                        branch_name,
                        &scope,
                    )
                    .await?
                {
                    return Err(BranchStoreError::CheckedOutElsewhere {
                        name: branch_name.to_string(),
                        worktree: other,
                    });
                }
                match store
                    .update_ref_cas(&key, Some(&expected_target), None, &[])
                    .await
                    .map_err(|err| BranchStoreError::Delete {
                        name: branch_name.to_string(),
                        detail: err.to_string(),
                    })? {
                    crate::storage::RefCasOutcome::Applied { .. } => {
                        if let Ok(meta) =
                            crate::storage::runtime::open_current_repo_metadata_store_read_write()
                                .await
                        {
                            let _ = meta.delete_metadata_target("branch", branch_name).await;
                        }
                        Ok(ConditionalDeleteOutcome::Deleted)
                    }
                    crate::storage::RefCasOutcome::CasConflict { actual: None } => {
                        Ok(ConditionalDeleteOutcome::NotFound)
                    }
                    crate::storage::RefCasOutcome::CasConflict { actual: Some(_) } => {
                        Ok(ConditionalDeleteOutcome::TipMoved)
                    }
                }
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db_conn = get_db_conn_instance().await;
                // Compare-and-swap on the tip: reads the row, then deletes it.
                let txn = crate::internal::db::begin_write_transaction(&db_conn)
                    .await
                    .map_err(|e| BranchStoreError::Query(e.to_string()))?;
                let found = Self::find_branch_result_with_conn(&txn, branch_name, None).await?;
                let outcome = match found {
                    None => ConditionalDeleteOutcome::NotFound,
                    Some(branch) if branch.commit != *expected_tip => {
                        ConditionalDeleteOutcome::TipMoved
                    }
                    Some(_) => {
                        Self::delete_branch_result_with_conn(&txn, branch_name, None).await?;
                        ConditionalDeleteOutcome::Deleted
                    }
                };
                txn.commit()
                    .await
                    .map_err(|e| BranchStoreError::Query(e.to_string()))?;
                Ok(outcome)
            }
        }
    }
}

/// What [`Branch::conclude_journaled_branch`] found (W2 r7 #1/#2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournaledBranchFate {
    /// No provenance row: the journaled create never committed.
    NeverCreated,
    /// The provenance-recorded row still sat at the journaled base — deleted.
    Deleted,
    /// The recorded row is gone or its tip moved: the user's now, untouched.
    KeptOrGone,
}

/// Outcome of [`Branch::delete_branch_if_tip_result`].
#[derive(Debug, PartialEq, Eq)]
pub enum ConditionalDeleteOutcome {
    /// The branch still pointed at the expected tip and was deleted.
    Deleted,
    /// The branch tip moved concurrently — left in place.
    TipMoved,
    /// No branch of that name exists (already gone).
    NotFound,
}

#[cfg(test)]
mod tests {
    use git_internal::hash::{HashKind, set_hash_kind_for_test};
    use serial_test::serial;
    use tempfile::tempdir;

    use super::*;
    use crate::utils::test;

    /// A ref mutation QUEUES behind a concurrent writer instead of failing.
    ///
    /// Both `Branch::update_branch` and `Head::update_result` read the current
    /// row before replacing it. A deferred transaction that upgrades read→write
    /// gets `SQLITE_BUSY` immediately — SQLite does not run the busy handler
    /// for that case — so before `db::begin_write_transaction` a second writer
    /// anywhere in the repository made these fail outright rather than wait.
    #[cfg(feature = "storage-sqlite")]
    #[tokio::test]
    #[serial(cwd, env)]
    async fn a_ref_mutation_waits_for_a_concurrent_writer() {
        use std::time::Duration;

        let temp_path = tempdir().unwrap();
        test::setup_with_new_libra_in(temp_path.path()).await;
        let _guard = test::ChangeDirGuard::new(temp_path.path());

        // A SECOND connection to the same file, as another process would have.
        let db_path = crate::utils::path::database();
        let holder = crate::internal::db::establish_connection(db_path.to_str().expect("utf-8"))
            .await
            .expect("second connection");
        let held = crate::internal::db::begin_write_transaction(&holder)
            .await
            .expect("hold the write lock");
        held.execute_unprepared("INSERT INTO `config_kv` (`key`, `value`) VALUES ('holder', '1')")
            .await
            .expect("write under the held lock");

        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            held.commit().await.expect("release the lock");
        });

        let tip = ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string();
        let started = std::time::Instant::now();
        Branch::update_branch("queued", &tip, None)
            .await
            .expect("the branch write waits for the other writer instead of failing");
        crate::internal::head::Head::update_result(
            crate::internal::head::Head::Branch("queued".to_string()),
            None,
        )
        .await
        .expect("and so does the HEAD write");
        assert!(
            started.elapsed() >= Duration::from_millis(250),
            "it WAITED rather than racing past the holder"
        );
        release.await.expect("holder task");

        assert!(
            Branch::find_branch_result("queued", None)
                .await
                .expect("read back the branch")
                .is_some(),
            "and the write landed"
        );
    }

    /// W2 §C.4.3: the tip-conditional delete is ATOMIC — a branch whose tip
    /// moved is kept (TipMoved), an unmoved one is deleted, a missing one
    /// reports NotFound; no query→delete window exists (single txn).
    #[tokio::test]
    #[serial(cwd, env)]
    async fn conditional_delete_only_removes_the_unmoved_tip() {
        let temp_path = tempdir().unwrap();
        test::setup_with_new_libra_in(temp_path.path()).await;
        let _guard = test::ChangeDirGuard::new(temp_path.path());

        let base = ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string();
        Branch::update_branch("rb", &base, None)
            .await
            .expect("create branch");
        let base_hash = crate::internal::object_format::parse_repo_oid(&base).unwrap();
        let moved_hash = {
            // Any different valid hash.
            let mut hex = base.clone();
            hex.replace_range(0..2, "aa");
            crate::internal::object_format::parse_repo_oid(&hex).unwrap()
        };

        // Wrong expected tip → kept.
        let outcome = Branch::delete_branch_if_tip_result("rb", &moved_hash)
            .await
            .expect("conditional delete");
        assert_eq!(outcome, ConditionalDeleteOutcome::TipMoved);
        assert!(
            Branch::find_branch_result("rb", None)
                .await
                .expect("find")
                .is_some(),
            "moved-tip branch survives"
        );

        // Matching tip → deleted; second call reports NotFound.
        let outcome = Branch::delete_branch_if_tip_result("rb", &base_hash)
            .await
            .expect("conditional delete");
        assert_eq!(outcome, ConditionalDeleteOutcome::Deleted);
        let outcome = Branch::delete_branch_if_tip_result("rb", &base_hash)
            .await
            .expect("conditional delete");
        assert_eq!(outcome, ConditionalDeleteOutcome::NotFound);
    }

    /// Scenario: a branch name like `"upstream/origin/master"` is ambiguous —
    /// it could be a local name, or any of three `(remote, branch)` splits.
    /// This test seeds three matching rows and one decoy that shares a prefix
    /// but a non-matching branch suffix, then asserts that
    /// [`Branch::search_branch_result`] returns exactly the three real matches.
    #[tokio::test]
    #[serial(cwd, env)]
    async fn test_search_branch() {
        let _guard = set_hash_kind_for_test(HashKind::Sha256);
        let temp_path = tempdir().unwrap();
        test::setup_with_new_libra_in(temp_path.path()).await;
        let _guard = test::ChangeDirGuard::new(temp_path.path());

        let commit_hash = ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string();
        Branch::update_branch("upstream/origin/master", &commit_hash, None)
            .await
            .unwrap(); // should match
        Branch::update_branch("origin/master", &commit_hash, Some("upstream"))
            .await
            .unwrap(); // should match
        Branch::update_branch("master", &commit_hash, Some("upstream/origin"))
            .await
            .unwrap(); // should match
        Branch::update_branch("feature", &commit_hash, Some("upstream/origin/master"))
            .await
            .unwrap(); // should not match

        let branches = Branch::search_branch_result("upstream/origin/master")
            .await
            .expect("search_branch_result should not fail on a freshly-seeded test DB");
        assert_eq!(branches.len(), 3);
    }

    /// Pin the `Display` format contract for [`BranchStoreError`].
    /// The variants are produced via `thiserror` `#[error(...)]`
    /// attributes and feed `LBR-REPO-002` / `LBR-REPO-003` mappings
    /// at the CLI boundary (see `src/utils/error.rs`). The exact
    /// strings are also used by the `--json` envelope so they form
    /// part of the public output contract.
    #[test]
    fn branch_store_error_display_pins_each_variant() {
        let query = BranchStoreError::Query("connection lost".to_string());
        assert_eq!(
            query.to_string(),
            "failed to query branch storage: connection lost",
        );

        let corrupt = BranchStoreError::Corrupt {
            name: "refs/heads/main".to_string(),
            detail: "invalid object id".to_string(),
        };
        assert_eq!(
            corrupt.to_string(),
            "stored branch reference 'refs/heads/main' is corrupt: invalid object id",
        );

        let not_found = BranchStoreError::NotFound("topic/x".to_string());
        assert_eq!(not_found.to_string(), "branch 'topic/x' not found");

        let delete = BranchStoreError::Delete {
            name: "feature/y".to_string(),
            detail: "FK violation".to_string(),
        };
        assert_eq!(
            delete.to_string(),
            "failed to delete branch 'feature/y': FK violation",
        );
    }

    /// CEX-EntireIO: regression — `is_locked_branch` must include the capture
    /// ref `traces` (and its legacy `agent-traces` alias) so `restore`,
    /// `reset`, `switch`, and `checkout` reject it as a target.
    #[test]
    fn is_locked_branch_covers_traces() {
        assert!(is_locked_branch(DEFAULT_BRANCH));
        assert!(is_locked_branch(INTENT_BRANCH));
        assert!(is_locked_branch(TRACES_BRANCH));
        assert!(is_locked_branch(LEGACY_TRACES_BRANCH));
        assert!(!is_locked_branch("traces-feature"));
        assert!(!is_locked_branch("agent-traces-feature"));
        assert!(!is_locked_branch("not-locked"));
        assert!(!is_locked_branch(""));
    }

    #[test]
    fn is_ai_managed_branch_excludes_main() {
        assert!(!is_ai_managed_branch(DEFAULT_BRANCH));
        assert!(is_ai_managed_branch(INTENT_BRANCH));
        assert!(is_ai_managed_branch(TRACES_BRANCH));
        assert!(is_ai_managed_branch(LEGACY_TRACES_BRANCH));
        assert!(!is_ai_managed_branch("traces-feature"));
        assert!(!is_ai_managed_branch("agent-traces-feature"));
        assert!(!is_ai_managed_branch(""));
    }

    /// CEX-EntireIO: `is_locked_revision` must strip `~` / `^` / `@`
    /// suffixes before lockup so a bypass like `traces~1` is still
    /// rejected. Codex review P1 #1, plus round-2 expansions for
    /// double suffixes, upstream shortcuts, and reflog selectors.
    #[test]
    fn is_locked_revision_strips_suffixes() {
        // Bare locked names (canonical + legacy alias).
        assert!(is_locked_revision("traces"));
        assert!(is_locked_revision("agent-traces"));
        assert!(is_locked_revision("intent"));
        assert!(!is_locked_revision(DEFAULT_BRANCH));

        // Single-suffix variants.
        assert!(is_locked_revision("traces~1"));
        assert!(is_locked_revision("traces^"));
        assert!(is_locked_revision("traces^^"));
        assert!(is_locked_revision("agent-traces~1"));
        assert!(is_locked_revision("intent~1"));
        assert!(is_locked_revision("intent^2"));

        // Double-suffix and reordered combinations (round-2 BLOCK #1).
        assert!(is_locked_revision("traces~1^2"));
        assert!(is_locked_revision("traces^1~3"));
        assert!(is_locked_revision("intent~10^"));

        // Reflog / upstream / negative selectors.
        assert!(is_locked_revision("traces@{0}"));
        assert!(is_locked_revision("traces@{upstream}"));
        assert!(is_locked_revision("traces@{push}"));
        assert!(is_locked_revision("traces@{-1}"));
        assert!(is_locked_revision("intent@{1.day.ago}"));

        // Negative controls — nothing to do with locked branches.
        assert!(!is_locked_revision("HEAD~1"));
        assert!(!is_locked_revision("HEAD@{0}"));
        assert!(!is_locked_revision("feature/x~1"));
        assert!(!is_locked_revision("traces-feature"));
        assert!(!is_locked_revision("agent-traces-feature"));
        assert!(!is_locked_revision("agent-traces-feature^"));
        assert!(!is_locked_revision("not-locked@{0}"));
        assert!(!is_locked_revision(""));
    }

    #[test]
    fn is_ai_managed_revision_strips_suffixes() {
        assert!(is_ai_managed_revision("traces"));
        assert!(is_ai_managed_revision("agent-traces"));
        assert!(is_ai_managed_revision("intent"));
        assert!(is_ai_managed_revision("traces~1"));
        assert!(is_ai_managed_revision("traces^"));
        assert!(is_ai_managed_revision("traces^^"));
        assert!(is_ai_managed_revision("agent-traces~1"));
        assert!(is_ai_managed_revision("intent~1"));
        assert!(is_ai_managed_revision("intent^2"));
        assert!(is_ai_managed_revision("traces~1^2"));
        assert!(is_ai_managed_revision("traces@{0}"));
        assert!(is_ai_managed_revision("traces@{upstream}"));
        assert!(is_ai_managed_revision("traces@{push}"));
        assert!(is_ai_managed_revision("traces@{-1}"));
        assert!(is_ai_managed_revision("intent@{1.day.ago}"));

        // Ordinary branches including `main` are not AI-managed.
        assert!(!is_ai_managed_revision(DEFAULT_BRANCH));
        assert!(!is_ai_managed_revision("main~1"));
        assert!(!is_ai_managed_revision("main^"));
        assert!(!is_ai_managed_revision("main@{0}"));
        assert!(!is_ai_managed_revision("HEAD~1"));
        assert!(!is_ai_managed_revision("feature/x~1"));
        assert!(!is_ai_managed_revision("traces-feature"));
        assert!(!is_ai_managed_revision(""));
    }

    #[test]
    fn find_df_conflict_branch_detects_parent_and_child_collisions() {
        // Existing child `o/p` blocks creating parent `o`.
        assert_eq!(
            find_df_conflict_branch("o", ["main", "o/p"], None),
            Some("o/p".to_string())
        );
        // Existing parent `o` blocks creating child `o/p`.
        assert_eq!(
            find_df_conflict_branch("o/p", ["main", "o"], None),
            Some("o".to_string())
        );
        // Deep descendant blocks ancestor and vice versa.
        assert_eq!(
            find_df_conflict_branch("o/p/q", ["main", "o"], None),
            Some("o".to_string())
        );
        assert_eq!(
            find_df_conflict_branch("o", ["main", "o/p/q"], None),
            Some("o/p/q".to_string())
        );
        // Prefix without `/` boundary is NOT a conflict (`o` vs `other`).
        assert_eq!(
            find_df_conflict_branch("o", ["main", "other", "o-p"], None),
            None
        );
        assert_eq!(find_df_conflict_branch("other", ["main", "o"], None), None);
        // Exact same name is not a D/F conflict (handled by AlreadyExists).
        assert_eq!(find_df_conflict_branch("o", ["main", "o"], None), None);
        // Excluded source branch (e.g. `branch -m m m/m`) is ignored.
        assert_eq!(
            find_df_conflict_branch("m/m", ["main", "m"], Some("m")),
            None
        );
        // Multiple conflicting children return deterministic lexicographical first.
        assert_eq!(
            find_df_conflict_branch("o", ["o/z", "o/a", "main"], None),
            Some("o/a".to_string())
        );
    }
}
