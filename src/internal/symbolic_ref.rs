//! Internal storage helpers, input validation, `WorktreeScope` binding, and
//! unified cross-store chain resolution (`RefHop`) for the Repository-only
//! `symbolic_reference` table (Issue #556, SY-12, SY-07, ADR-SY-02, ADR-SY-03).
//!
//! Local `HEAD` and `refs/remotes/<remote>/HEAD` remain stored in `reference`
//! (`Head` rows), and the six historical pseudo-refs stay projected by
//! [`crate::internal::pseudo_ref::WorktreePseudoRefs`].

use std::{collections::HashSet, fmt};

use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, DbErr, EntityTrait,
    QueryFilter, Set, TransactionTrait,
};

use crate::internal::{
    branch::BranchStoreError,
    head::Head,
    model::{reference, reflog, symbolic_reference},
    pseudo_ref::PseudoRef,
    worktree_scope::WorktreeScope,
};

/// Maximum number of symbolic hops traversed by [`resolve_symbolic_ref_with_conn`]
/// before terminating with [`SymbolicRefResolveError::MaxDepthExceeded`] (ADR-SY-03).
pub const MAX_SYMBOLIC_REF_DEPTH: usize = 32;

/// Classification of a validated generic symbolic reference name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolicRefNameKind {
    /// Shared repository ref (`refs/...`), always persisted with `worktree_id = NULL`.
    SharedRef,
    /// Worktree-scoped root-level symbolic ref (e.g., `DANGLING_HEAD`), bound to
    /// an explicit [`WorktreeScope`].
    RootRef,
}

/// Errors produced by `symbolic_reference` validation, scope binding, and persistence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SymbolicRefError {
    InvalidName {
        name: String,
        reason: String,
    },
    ReservedName {
        name: String,
        reason: String,
    },
    InvalidTarget {
        target: String,
        reason: String,
    },
    InvalidScope {
        name: String,
        reason: String,
    },
    AlreadyExists {
        name: String,
        worktree_id: Option<String>,
    },
    NotFound {
        name: String,
        worktree_id: Option<String>,
    },
    Conflict {
        name: String,
        detail: String,
    },
    Database(String),
}

impl fmt::Display for SymbolicRefError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName { name, reason } => {
                write!(f, "invalid symbolic ref name '{name}': {reason}")
            }
            Self::ReservedName { name, reason } => {
                write!(f, "reserved symbolic ref name '{name}': {reason}")
            }
            Self::InvalidTarget { target, reason } => {
                write!(f, "invalid symbolic ref target '{target}': {reason}")
            }
            Self::InvalidScope { name, reason } => {
                write!(f, "invalid scope for symbolic ref '{name}': {reason}")
            }
            Self::AlreadyExists { name, worktree_id } => match worktree_id {
                Some(id) => write!(
                    f,
                    "symbolic ref '{name}' already exists in worktree scope '{id}'"
                ),
                None => write!(
                    f,
                    "symbolic ref '{name}' already exists in shared/main scope"
                ),
            },
            Self::NotFound { name, worktree_id } => match worktree_id {
                Some(id) => write!(
                    f,
                    "symbolic ref '{name}' not found in worktree scope '{id}'"
                ),
                None => write!(f, "symbolic ref '{name}' not found in shared/main scope"),
            },
            Self::Conflict { name, detail } => {
                write!(
                    f,
                    "symbolic ref '{name}' conflicts with existing ref: {detail}"
                )
            }
            Self::Database(detail) => write!(f, "symbolic_reference database error: {detail}"),
        }
    }
}

impl std::error::Error for SymbolicRefError {}

const RESERVED_HISTORICAL_PSEUDO_REFS: [PseudoRef; 6] = [
    PseudoRef::OrigHead,
    PseudoRef::MergeHead,
    PseudoRef::CherryPickHead,
    PseudoRef::RevertHead,
    PseudoRef::RebaseHead,
    PseudoRef::FetchHead,
];

fn is_remote_head_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("refs/remotes/") else {
        return false;
    };
    let Some(remote) = rest.strip_suffix("/HEAD") else {
        return false;
    };
    !remote.is_empty() && !remote.contains('/')
}

fn validate_ref_path_components(value: &str) -> Result<(), &'static str> {
    if value.is_empty() {
        return Err("must not be empty");
    }
    if value.starts_with('/') || value.ends_with('/') {
        return Err("must not begin or end with '/'");
    }
    if value.ends_with('.') {
        return Err("must not end with '.'");
    }
    if value.contains("..") {
        return Err("must not contain '..'");
    }
    if value.contains("//") {
        return Err("must not contain consecutive '/'");
    }
    if value.contains("@{") {
        return Err("must not contain '@{'");
    }
    for byte in value.bytes() {
        if byte == 0 {
            return Err("must not contain NUL");
        }
        if byte < 0x20 || byte == 0x7f {
            return Err("must not contain control characters");
        }
        if matches!(
            byte,
            b' ' | b'\t' | b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\'
        ) {
            return Err("contains forbidden refname character");
        }
    }
    for component in value.split('/') {
        if component.is_empty() {
            return Err("contains empty path component");
        }
        if component == "." || component == ".." {
            return Err("contains '.' or '..' component");
        }
        if component.starts_with('.') {
            return Err("component must not start with '.'");
        }
        if component.ends_with(".lock") {
            return Err("component must not end with '.lock'");
        }
    }
    Ok(())
}

/// Validate a generic `symbolic_reference.name` per ADR-SY-02.
pub fn validate_symbolic_ref_name(name: &str) -> Result<SymbolicRefNameKind, SymbolicRefError> {
    if name.is_empty() {
        return Err(SymbolicRefError::InvalidName {
            name: name.to_string(),
            reason: "name must not be empty".to_string(),
        });
    }
    if name == "HEAD" {
        return Err(SymbolicRefError::ReservedName {
            name: name.to_string(),
            reason: "HEAD is stored in reference Head rows, not symbolic_reference".to_string(),
        });
    }
    if is_remote_head_name(name) {
        return Err(SymbolicRefError::ReservedName {
            name: name.to_string(),
            reason: "remote HEAD is stored in reference remote Head rows, not symbolic_reference"
                .to_string(),
        });
    }
    if RESERVED_HISTORICAL_PSEUDO_REFS
        .iter()
        .any(|pseudo| pseudo.name() == name)
    {
        return Err(SymbolicRefError::ReservedName {
            name: name.to_string(),
            reason: "historical pseudo-ref is projected from sequencer/sidecar state".to_string(),
        });
    }

    if let Some(rest) = name.strip_prefix("refs/") {
        if rest.is_empty() {
            return Err(SymbolicRefError::InvalidName {
                name: name.to_string(),
                reason: "refs/ name must include a sub-path".to_string(),
            });
        }
        if let Err(reason) = validate_ref_path_components(name) {
            return Err(SymbolicRefError::InvalidName {
                name: name.to_string(),
                reason: reason.to_string(),
            });
        }
        return Ok(SymbolicRefNameKind::SharedRef);
    }

    // Root-level symbolic ref name: Git pseudoref syntax (non-empty ASCII
    // uppercase letters, digits, '_' or '-', starting with uppercase ASCII).
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return Err(SymbolicRefError::InvalidName {
            name: name.to_string(),
            reason: "name must not be empty".to_string(),
        });
    };
    if !first.is_ascii_uppercase()
        || !bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        return Err(SymbolicRefError::InvalidName {
            name: name.to_string(),
            reason: "root-level symbolic ref name must match Git uppercase pseudoref syntax"
                .to_string(),
        });
    }
    Ok(SymbolicRefNameKind::RootRef)
}

/// Validate a generic `symbolic_reference.target` per ADR-SY-02.
///
/// Targets are stored verbatim and need not exist or start with `refs/` (for
/// example `nowhere` and self-references are valid), while empty strings, NUL,
/// newlines, control characters, and path-traversal/malformed ref shapes are
/// rejected.
pub fn validate_symbolic_ref_target(target: &str) -> Result<(), SymbolicRefError> {
    if target.is_empty() {
        return Err(SymbolicRefError::InvalidTarget {
            target: target.to_string(),
            reason: "target must not be empty".to_string(),
        });
    }
    if target == "@" {
        return Err(SymbolicRefError::InvalidTarget {
            target: target.to_string(),
            reason: "target must not be bare '@'".to_string(),
        });
    }
    validate_ref_path_components(target).map_err(|reason| SymbolicRefError::InvalidTarget {
        target: target.to_string(),
        reason: reason.to_string(),
    })
}

/// Compute the database `worktree_id` column value for `(name, scope)` per ADR-SY-02.
///
/// - `refs/*` names ALWAYS bind to the shared scope (`None` / SQL `NULL`).
/// - Root-level names bind to the explicit [`WorktreeScope`] (`None` for
///   [`WorktreeScope::Main`], `Some(id)` for [`WorktreeScope::Linked`]).
/// - An empty linked worktree ID is rejected fail-closed so it cannot alias
///   onto `COALESCE(worktree_id, '')` for main.
pub fn bind_worktree_scope(
    name: &str,
    scope: &WorktreeScope,
) -> Result<(SymbolicRefNameKind, Option<String>), SymbolicRefError> {
    let kind = validate_symbolic_ref_name(name)?;
    let worktree_id = match kind {
        SymbolicRefNameKind::SharedRef => None,
        SymbolicRefNameKind::RootRef => match scope {
            WorktreeScope::Main => None,
            WorktreeScope::Linked(id) => {
                if id.is_empty() {
                    return Err(SymbolicRefError::InvalidScope {
                        name: name.to_string(),
                        reason: "linked worktree_id must not be empty".to_string(),
                    });
                }
                Some(id.clone())
            }
        },
    };
    Ok((kind, worktree_id))
}

/// Validate an explicit raw `worktree_id` against `name` (rejecting non-NULL
/// `worktree_id` for `refs/*` and empty string `worktree_id` for root refs).
pub fn validate_explicit_scope(
    name: &str,
    worktree_id: Option<&str>,
) -> Result<(SymbolicRefNameKind, Option<String>), SymbolicRefError> {
    let kind = validate_symbolic_ref_name(name)?;
    match (kind, worktree_id) {
        (SymbolicRefNameKind::SharedRef, Some(_)) => Err(SymbolicRefError::InvalidScope {
            name: name.to_string(),
            reason: "refs/* symbolic references require shared scope (worktree_id IS NULL)"
                .to_string(),
        }),
        (SymbolicRefNameKind::SharedRef, None) => Ok((kind, None)),
        (SymbolicRefNameKind::RootRef, None) => Ok((kind, None)),
        (SymbolicRefNameKind::RootRef, Some("")) => Err(SymbolicRefError::InvalidScope {
            name: name.to_string(),
            reason: "worktree_id must be NULL for main or a non-empty linked id".to_string(),
        }),
        (SymbolicRefNameKind::RootRef, Some(id)) => Ok((kind, Some(id.to_string()))),
    }
}

fn is_conflict_trigger_error(err: &DbErr) -> bool {
    err.to_string().contains("SY-14 guard:")
}

fn is_unique_constraint_error(err: &DbErr) -> bool {
    let text = err.to_string();
    text.contains("UNIQUE constraint failed")
        || text.contains("idx_symbolic_reference_name_scope")
        || text.contains("constraint failed")
}

/// Insert a new row into `symbolic_reference` on `conn`.
///
/// Fails closed with [`SymbolicRefError::AlreadyExists`] if a row with the same
/// `(name, scope)` already exists; never overwrites an existing row.
pub async fn create_with_conn<C: ConnectionTrait>(
    conn: &C,
    name: &str,
    target: &str,
    scope: &WorktreeScope,
) -> Result<symbolic_reference::Model, SymbolicRefError> {
    let (_, worktree_id) = bind_worktree_scope(name, scope)?;
    validate_symbolic_ref_target(target)?;

    let active = symbolic_reference::ActiveModel {
        name: Set(name.to_string()),
        target: Set(target.to_string()),
        worktree_id: Set(worktree_id.clone()),
        ..Default::default()
    };

    match active.insert(conn).await {
        Ok(model) => Ok(model),
        Err(err) if is_conflict_trigger_error(&err) => Err(SymbolicRefError::Conflict {
            name: name.to_string(),
            detail: err.to_string(),
        }),
        Err(err) if is_unique_constraint_error(&err) => Err(SymbolicRefError::AlreadyExists {
            name: name.to_string(),
            worktree_id,
        }),
        Err(err) => Err(SymbolicRefError::Database(err.to_string())),
    }
}

/// Insert or update a row in `symbolic_reference` on `conn`.
///
/// Enforces SY-12 name/target/scope validation and relies on the SY-14 SQLite
/// triggers to reject any exact or `/` parent/child conflict with direct refs
/// or sibling symbolic refs.
pub async fn upsert_with_conn<C: ConnectionTrait>(
    conn: &C,
    name: &str,
    target: &str,
    scope: &WorktreeScope,
) -> Result<symbolic_reference::Model, SymbolicRefError> {
    let (_, worktree_id) = bind_worktree_scope(name, scope)?;
    validate_symbolic_ref_target(target)?;

    if let Some(existing) = find_with_conn(conn, name, scope).await? {
        let mut active: symbolic_reference::ActiveModel = existing.into();
        active.target = Set(target.to_string());
        match active.update(conn).await {
            Ok(model) => Ok(model),
            Err(err) if is_conflict_trigger_error(&err) => Err(SymbolicRefError::Conflict {
                name: name.to_string(),
                detail: err.to_string(),
            }),
            Err(err) => Err(SymbolicRefError::Database(err.to_string())),
        }
    } else {
        let active = symbolic_reference::ActiveModel {
            name: Set(name.to_string()),
            target: Set(target.to_string()),
            worktree_id: Set(worktree_id),
            ..Default::default()
        };
        match active.insert(conn).await {
            Ok(model) => Ok(model),
            Err(err) if is_conflict_trigger_error(&err) => Err(SymbolicRefError::Conflict {
                name: name.to_string(),
                detail: err.to_string(),
            }),
            Err(err) => Err(SymbolicRefError::Database(err.to_string())),
        }
    }
}

/// Point-lookup one row in `symbolic_reference` for `(name, scope)`.
pub async fn find_with_conn<C: ConnectionTrait>(
    conn: &C,
    name: &str,
    scope: &WorktreeScope,
) -> Result<Option<symbolic_reference::Model>, SymbolicRefError> {
    let (_, worktree_id) = bind_worktree_scope(name, scope)?;
    let query =
        symbolic_reference::Entity::find().filter(symbolic_reference::Column::Name.eq(name));
    let query = match &worktree_id {
        Some(id) => query.filter(symbolic_reference::Column::WorktreeId.eq(id.as_str())),
        None => query.filter(symbolic_reference::Column::WorktreeId.is_null()),
    };
    query
        .one(conn)
        .await
        .map_err(|err| SymbolicRefError::Database(err.to_string()))
}

/// Update an existing `symbolic_reference` row's target for `(name, scope)`.
pub async fn update_target_with_conn<C: ConnectionTrait>(
    conn: &C,
    name: &str,
    target: &str,
    scope: &WorktreeScope,
) -> Result<symbolic_reference::Model, SymbolicRefError> {
    let (_, worktree_id) = bind_worktree_scope(name, scope)?;
    validate_symbolic_ref_target(target)?;

    let Some(existing) = find_with_conn(conn, name, scope).await? else {
        return Err(SymbolicRefError::NotFound {
            name: name.to_string(),
            worktree_id,
        });
    };
    let mut active: symbolic_reference::ActiveModel = existing.into();
    active.target = Set(target.to_string());
    match active.update(conn).await {
        Ok(model) => Ok(model),
        Err(err) if is_conflict_trigger_error(&err) => Err(SymbolicRefError::Conflict {
            name: name.to_string(),
            detail: err.to_string(),
        }),
        Err(err) => Err(SymbolicRefError::Database(err.to_string())),
    }
}

/// Delete an existing `symbolic_reference` row for `(name, scope)`.
/// Returns `Ok(true)` if a row was deleted, `Ok(false)` if none existed.
pub async fn delete_with_conn<C: ConnectionTrait>(
    conn: &C,
    name: &str,
    scope: &WorktreeScope,
) -> Result<bool, SymbolicRefError> {
    let (_, worktree_id) = bind_worktree_scope(name, scope)?;
    let query =
        symbolic_reference::Entity::delete_many().filter(symbolic_reference::Column::Name.eq(name));
    let query = match &worktree_id {
        Some(id) => query.filter(symbolic_reference::Column::WorktreeId.eq(id.as_str())),
        None => query.filter(symbolic_reference::Column::WorktreeId.is_null()),
    };
    let result = query
        .exec(conn)
        .await
        .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
    Ok(result.rows_affected > 0)
}

// =========================================================================
// SY-07: Unified cross-store `RefHop` resolver & dual-backend facades
// =========================================================================

/// Classification of one hop during cross-store symbolic reference resolution
/// (ADR-SY-03, `SY-07`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefHop {
    /// Symbolic entry pointing to `target` (from `symbolic_reference`, local
    /// `Head::Branch`, or remote `Head::Branch`).
    Symbolic { target: String },
    /// Direct ref (`Branch` or `Tag`) present in `reference`.
    Direct { canonical_name: String },
    /// Detached local `HEAD` or detached `refs/remotes/<remote>/HEAD` storing a
    /// direct commit OID rather than a symbolic ref.
    DetachedHead,
    /// No symbolic or direct ref exists at this hop name (dangling target or
    /// non-existent ref).
    Missing,
}

/// Resolved target produced by [`resolve_symbolic_ref_with_conn`] /
/// [`resolve_symbolic_ref`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSymbolicRef {
    /// Direct target stored at hop 1 (returned directly under `--no-recurse`).
    pub immediate_target: String,
    /// Final non-symbolic target after following up to [`MAX_SYMBOLIC_REF_DEPTH`]
    /// hops (or `immediate_target` when `recurse == false`).
    pub final_target: String,
    /// Number of symbolic hops traversed (`>= 1`).
    pub hops: usize,
    /// Whether `final_target` exists as a direct ref in `reference` (always
    /// `false` when `recurse == false` or when the chain ends at a dangling ref).
    pub target_is_direct: bool,
}

/// Typed failures produced by unified symbolic ref resolution (`SY-07`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SymbolicRefResolveError {
    /// The starting ref is not a symbolic ref (it is missing, a direct ref, or
    /// detached `HEAD` / detached remote `HEAD`).
    NotSymbolic { name: String },
    /// A cycle (including self-reference or cross-store cycle through `HEAD` or
    /// `refs/remotes/<remote>/HEAD`) was detected via the visited set.
    Cycle { start: String, repeated: String },
    /// Chain exceeded [`MAX_SYMBOLIC_REF_DEPTH`] symbolic hops.
    MaxDepthExceeded { start: String, max_depth: usize },
    /// A symbolic chain terminated at a detached local or remote `HEAD` (which
    /// stores an OID, not a refname).
    DetachedHeadTarget { start: String, target: String },
    /// Stored reference metadata is corrupt (e.g. empty branch name or invalid
    /// commit hash in `reference`).
    Corrupt(String),
    /// Underlying storage/database error; never downgraded to `Missing`.
    Database(String),
}

impl fmt::Display for SymbolicRefResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotSymbolic { name } => write!(f, "ref {name} is not a symbolic ref"),
            Self::Cycle { start, repeated } => write!(
                f,
                "symbolic ref '{start}' contains a cycle involving '{repeated}'"
            ),
            Self::MaxDepthExceeded { start, max_depth } => write!(
                f,
                "symbolic ref '{start}' exceeded maximum resolution depth of {max_depth}"
            ),
            Self::DetachedHeadTarget { start, target } => write!(
                f,
                "symbolic ref '{start}' resolves to detached '{target}', which is not a symbolic ref"
            ),
            Self::Corrupt(detail) => {
                write!(f, "corrupt reference while resolving symref: {detail}")
            }
            Self::Database(detail) => {
                write!(f, "database error while resolving symbolic ref: {detail}")
            }
        }
    }
}

impl std::error::Error for SymbolicRefResolveError {}

fn remote_head_remote(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("refs/remotes/")?;
    let remote = rest.strip_suffix("/HEAD")?;
    (!remote.is_empty() && !remote.contains('/')).then_some(remote)
}

fn visited_scope_key(name: &str, scope: &WorktreeScope) -> Option<String> {
    if name.starts_with("refs/") {
        None
    } else {
        scope.worktree_id().map(str::to_string)
    }
}

fn map_branch_store_err_to_resolve(err: BranchStoreError) -> SymbolicRefResolveError {
    match err {
        BranchStoreError::Corrupt { name, detail } => {
            SymbolicRefResolveError::Corrupt(format!("{name}: {detail}"))
        }
        other => SymbolicRefResolveError::Database(other.to_string()),
    }
}

async fn direct_ref_exists_with_conn<C: ConnectionTrait>(
    conn: &C,
    name: &str,
) -> Result<bool, SymbolicRefResolveError> {
    if let Some(branch) = name.strip_prefix("refs/heads/") {
        if branch.is_empty() {
            return Ok(false);
        }
        let found = reference::Entity::find()
            .filter(reference::Column::Kind.eq(reference::ConfigKind::Branch))
            .filter(reference::Column::Remote.is_null())
            .filter(reference::Column::Name.eq(branch))
            .one(conn)
            .await
            .map_err(|err| SymbolicRefResolveError::Database(err.to_string()))?;
        return Ok(found.is_some());
    }

    if let Some(rest) = name.strip_prefix("refs/remotes/") {
        for (slash_idx, byte) in rest.bytes().enumerate() {
            if byte != b'/' || slash_idx == 0 || slash_idx + 1 >= rest.len() {
                continue;
            }
            let remote = &rest[..slash_idx];
            let branch = &rest[slash_idx + 1..];
            let found_short = reference::Entity::find()
                .filter(reference::Column::Kind.eq(reference::ConfigKind::Branch))
                .filter(reference::Column::Remote.eq(remote))
                .filter(reference::Column::Name.eq(branch))
                .one(conn)
                .await
                .map_err(|err| SymbolicRefResolveError::Database(err.to_string()))?;
            if found_short.is_some() {
                return Ok(true);
            }
            let found_full = reference::Entity::find()
                .filter(reference::Column::Kind.eq(reference::ConfigKind::Branch))
                .filter(reference::Column::Remote.eq(remote))
                .filter(reference::Column::Name.eq(name))
                .one(conn)
                .await
                .map_err(|err| SymbolicRefResolveError::Database(err.to_string()))?;
            if found_full.is_some() {
                return Ok(true);
            }
        }
        return Ok(false);
    }

    if name.starts_with("refs/tags/") {
        let found = reference::Entity::find()
            .filter(reference::Column::Kind.eq(reference::ConfigKind::Tag))
            .filter(reference::Column::Remote.is_null())
            .filter(reference::Column::Name.eq(name))
            .one(conn)
            .await
            .map_err(|err| SymbolicRefResolveError::Database(err.to_string()))?;
        return Ok(found.is_some());
    }

    if name.starts_with("refs/") {
        let found = reference::Entity::find()
            .filter(reference::Column::Kind.eq(reference::ConfigKind::Branch))
            .filter(reference::Column::Remote.is_null())
            .filter(reference::Column::Name.eq(name))
            .one(conn)
            .await
            .map_err(|err| SymbolicRefResolveError::Database(err.to_string()))?;
        if found.is_some() {
            return Ok(true);
        }
        let stmt = sea_orm::Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT 1 FROM generic_reference WHERE name = ? LIMIT 1",
            [name.into()],
        );
        match conn.query_one_raw(stmt).await {
            Ok(row) => return Ok(row.is_some()),
            Err(err) if err.to_string().contains("no such table: generic_reference") => {
                return Ok(false);
            }
            Err(err) => return Err(SymbolicRefResolveError::Database(err.to_string())),
        }
    }

    Ok(false)
}

/// Inspect a single hop (`name`) in fixed `scope` on `conn`, unifying:
/// - local `HEAD` (`reference` `Head` row for `scope`),
/// - remote `refs/remotes/<remote>/HEAD` (`reference` remote `Head` row via URM-01),
/// - generic symbolic refs (`symbolic_reference`),
/// - direct refs (`Branch` / `Tag` in `reference` and `generic_reference`), and
/// - missing/dangling targets.
///
/// Database and corruption errors always propagate as `Err(...)` and are never
/// downgraded to `RefHop::Missing`.
pub async fn inspect_hop_with_conn<C: ConnectionTrait>(
    conn: &C,
    name: &str,
    scope: &WorktreeScope,
) -> Result<RefHop, SymbolicRefResolveError> {
    if name == "HEAD" {
        return match Head::current_for_scope_result_with_conn(conn, scope).await {
            Ok(Head::Branch(branch)) => {
                let target = if branch.starts_with("refs/") {
                    branch
                } else {
                    format!("refs/heads/{branch}")
                };
                Ok(RefHop::Symbolic { target })
            }
            Ok(Head::Detached(_)) => Ok(RefHop::DetachedHead),
            Err(err) => Err(map_branch_store_err_to_resolve(err)),
        };
    }

    if let Some(remote) = remote_head_remote(name) {
        return match Head::remote_current_result_with_conn(conn, remote).await {
            Ok(Some(Head::Branch(branch))) => {
                let target = if branch.starts_with("refs/") {
                    branch
                } else {
                    format!("refs/remotes/{remote}/{branch}")
                };
                Ok(RefHop::Symbolic { target })
            }
            Ok(Some(Head::Detached(_))) => Ok(RefHop::DetachedHead),
            Ok(None) => Ok(RefHop::Missing),
            Err(err) => Err(map_branch_store_err_to_resolve(err)),
        };
    }

    if validate_symbolic_ref_name(name).is_ok() {
        match find_with_conn(conn, name, scope).await {
            Ok(Some(row)) => return Ok(RefHop::Symbolic { target: row.target }),
            Ok(None) => {}
            Err(SymbolicRefError::Database(detail)) => {
                return Err(SymbolicRefResolveError::Database(detail));
            }
            Err(SymbolicRefError::InvalidScope { reason, .. }) => {
                return Err(SymbolicRefResolveError::Corrupt(reason));
            }
            Err(_) => {}
        }
    }

    if direct_ref_exists_with_conn(conn, name).await? {
        return Ok(RefHop::Direct {
            canonical_name: name.to_string(),
        });
    }

    Ok(RefHop::Missing)
}

/// Read only the immediate symbolic target of `name` in `scope` on `conn`
/// without recursing (`--no-recurse`).
pub async fn read_immediate_with_conn<C: ConnectionTrait>(
    conn: &C,
    name: &str,
    scope: &WorktreeScope,
) -> Result<String, SymbolicRefResolveError> {
    match inspect_hop_with_conn(conn, name, scope).await? {
        RefHop::Symbolic { target } => Ok(target),
        RefHop::Direct { .. } | RefHop::DetachedHead | RefHop::Missing => {
            Err(SymbolicRefResolveError::NotSymbolic {
                name: name.to_string(),
            })
        }
    }
}

/// Resolve `name` in fixed `scope` on `conn`, following symbolic hops across
/// `symbolic_reference`, local `HEAD`, and `refs/remotes/<remote>/HEAD` up to
/// [`MAX_SYMBOLIC_REF_DEPTH`] (32) hops with visited-set cycle detection.
pub async fn resolve_symbolic_ref_with_conn<C: ConnectionTrait>(
    conn: &C,
    name: &str,
    scope: &WorktreeScope,
    recurse: bool,
) -> Result<ResolvedSymbolicRef, SymbolicRefResolveError> {
    let first_target = read_immediate_with_conn(conn, name, scope).await?;
    if !recurse {
        return Ok(ResolvedSymbolicRef {
            immediate_target: first_target.clone(),
            final_target: first_target,
            hops: 1,
            target_is_direct: false,
        });
    }

    let mut visited: HashSet<(Option<String>, String)> = HashSet::new();
    visited.insert((visited_scope_key(name, scope), name.to_string()));

    let mut current = first_target.clone();
    let mut hops: usize = 1;
    loop {
        let key = (visited_scope_key(&current, scope), current.clone());
        if visited.contains(&key) {
            return Err(SymbolicRefResolveError::Cycle {
                start: name.to_string(),
                repeated: current,
            });
        }
        match inspect_hop_with_conn(conn, &current, scope).await? {
            RefHop::Symbolic { target: next } => {
                if hops >= MAX_SYMBOLIC_REF_DEPTH {
                    return Err(SymbolicRefResolveError::MaxDepthExceeded {
                        start: name.to_string(),
                        max_depth: MAX_SYMBOLIC_REF_DEPTH,
                    });
                }
                visited.insert(key);
                current = next;
                hops += 1;
            }
            RefHop::Direct { canonical_name } => {
                return Ok(ResolvedSymbolicRef {
                    immediate_target: first_target,
                    final_target: canonical_name,
                    hops,
                    target_is_direct: true,
                });
            }
            RefHop::Missing => {
                return Ok(ResolvedSymbolicRef {
                    immediate_target: first_target,
                    final_target: current,
                    hops,
                    target_is_direct: false,
                });
            }
            RefHop::DetachedHead => {
                return Err(SymbolicRefResolveError::DetachedHeadTarget {
                    start: name.to_string(),
                    target: current,
                });
            }
        }
    }
}

/// Resolve `name` inside a single SQLite read transaction snapshot on `db` so
/// concurrent commits cannot produce cross-hop skew (`SY-07` AC #8).
pub async fn resolve_symbolic_ref_snapshot_with_conn(
    db: &DatabaseConnection,
    name: &str,
    scope: &WorktreeScope,
    recurse: bool,
) -> Result<ResolvedSymbolicRef, SymbolicRefResolveError> {
    let txn = db
        .begin()
        .await
        .map_err(|err| SymbolicRefResolveError::Database(err.to_string()))?;
    let outcome = resolve_symbolic_ref_with_conn(&txn, name, scope, recurse).await;
    let _ = txn.rollback().await;
    outcome
}

/// Dual-backend facade: resolve a symbolic reference inside one read snapshot
/// for `scope` (SQLite read transaction or Redb MVCC `ReadTransaction`).
pub async fn resolve_symbolic_ref(
    name: &str,
    scope: &WorktreeScope,
    recurse: bool,
) -> Result<ResolvedSymbolicRef, SymbolicRefResolveError> {
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|err| SymbolicRefResolveError::Database(err.to_string()))?
    {
        crate::storage::StorageBackendKind::Sqlite => {
            let db = crate::internal::db::get_db_conn_instance().await;
            resolve_symbolic_ref_snapshot_with_conn(&db, name, scope, recurse).await
        }
        crate::storage::StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let storage_dir = crate::storage::runtime::current_repo_storage_dir()
                    .map_err(|err| SymbolicRefResolveError::Database(err.to_string()))?;
                let git_path = crate::storage::runtime::resolve_repo_git_redb_path(&storage_dir)
                    .map_err(|err| SymbolicRefResolveError::Database(err.to_string()))?;
                let store = crate::storage::RedbGitStore::open_read_only(&git_path)
                    .map_err(|err| SymbolicRefResolveError::Database(err.to_string()))?;
                match store
                    .resolve_symbolic_ref_snapshot(name, scope.worktree_id(), recurse)
                    .await
                {
                    Ok(resolved) => Ok(ResolvedSymbolicRef {
                        immediate_target: resolved.immediate_target,
                        final_target: resolved.final_target,
                        hops: resolved.hops,
                        target_is_direct: resolved.target_is_direct,
                    }),
                    Err(err) => Err(match err {
                        crate::storage::git_store::redb::RedbSymbolicResolveError::NotSymbolic {
                            name,
                        } => SymbolicRefResolveError::NotSymbolic { name },
                        crate::storage::git_store::redb::RedbSymbolicResolveError::Cycle {
                            start,
                            repeated,
                        } => SymbolicRefResolveError::Cycle { start, repeated },
                        crate::storage::git_store::redb::RedbSymbolicResolveError::MaxDepthExceeded {
                            start,
                            max_depth,
                        } => SymbolicRefResolveError::MaxDepthExceeded { start, max_depth },
                        crate::storage::git_store::redb::RedbSymbolicResolveError::DetachedHeadTarget {
                            start,
                            target,
                        } => SymbolicRefResolveError::DetachedHeadTarget { start, target },
                        crate::storage::git_store::redb::RedbSymbolicResolveError::Corrupt(d) => {
                            SymbolicRefResolveError::Corrupt(d)
                        }
                        crate::storage::git_store::redb::RedbSymbolicResolveError::Storage(e) => {
                            SymbolicRefResolveError::Database(e.to_string())
                        }
                    }),
                }
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                Err(SymbolicRefResolveError::Database(
                    "redb backend requires the `storage-redb` feature".to_string(),
                ))
            }
        }
    }
}

/// Dual-backend facade: point-lookup one generic symbolic ref without recursion.
pub async fn find_symbolic_ref(
    name: &str,
    scope: &WorktreeScope,
) -> Result<Option<String>, SymbolicRefError> {
    let (_, worktree_id) = bind_worktree_scope(name, scope)?;
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|err| SymbolicRefError::Database(err.to_string()))?
    {
        crate::storage::StorageBackendKind::Sqlite => {
            let db = crate::internal::db::get_db_conn_instance().await;
            Ok(find_with_conn(&db, name, scope).await?.map(|m| m.target))
        }
        crate::storage::StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let storage_dir = crate::storage::runtime::current_repo_storage_dir()
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
                let git_path = crate::storage::runtime::resolve_repo_git_redb_path(&storage_dir)
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
                let store = crate::storage::RedbGitStore::open_read_only(&git_path)
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
                store
                    .get_symbolic_ref(name, worktree_id.as_deref())
                    .await
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = worktree_id;
                Err(SymbolicRefError::Database(
                    "redb backend requires the `storage-redb` feature".to_string(),
                ))
            }
        }
    }
}

/// Dual-backend facade: list all generic symbolic references visible to `scope`
/// (shared `refs/*` rows with `worktree_id = NULL` plus root-level rows bound
/// to `scope`), deterministically ordered by `name ASC`.
pub async fn list_symbolic_refs(
    scope: &WorktreeScope,
) -> Result<Vec<(String, String)>, SymbolicRefError> {
    let wt_id = scope.worktree_id();
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|err| SymbolicRefError::Database(err.to_string()))?
    {
        crate::storage::StorageBackendKind::Sqlite => {
            let db = crate::internal::db::get_db_conn_instance().await;
            list_symbolic_refs_with_conn(&db, scope).await
        }
        crate::storage::StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                use crate::storage::GitStore;
                let storage_dir = crate::storage::runtime::current_repo_storage_dir()
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
                let git_path = crate::storage::runtime::resolve_repo_git_redb_path(&storage_dir)
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
                let store = crate::storage::RedbGitStore::open_read_only(&git_path)
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
                store
                    .list_symbolic_refs(wt_id)
                    .await
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = wt_id;
                Err(SymbolicRefError::Database(
                    "redb backend requires the `storage-redb` feature".to_string(),
                ))
            }
        }
    }
}

/// List all generic symbolic references visible to `scope` on `conn`, ordered
/// deterministically by `name ASC`.
pub async fn list_symbolic_refs_with_conn<C: ConnectionTrait>(
    conn: &C,
    scope: &WorktreeScope,
) -> Result<Vec<(String, String)>, SymbolicRefError> {
    let backend = conn.get_database_backend();
    let stmt = match scope.worktree_id() {
        None => sea_orm::Statement::from_string(
            backend,
            "SELECT name, target FROM symbolic_reference WHERE worktree_id IS NULL ORDER BY name ASC"
                .to_string(),
        ),
        Some(wt) => sea_orm::Statement::from_sql_and_values(
            backend,
            "SELECT name, target FROM symbolic_reference \
             WHERE (substr(name, 1, 5) = 'refs/' AND worktree_id IS NULL) \
                OR (substr(name, 1, 5) <> 'refs/' AND worktree_id = ?) \
             ORDER BY name ASC",
            [wt.into()],
        ),
    };
    let rows = match conn.query_all_raw(stmt).await {
        Ok(rows) => rows,
        Err(err)
            if err
                .to_string()
                .contains("no such table: symbolic_reference") =>
        {
            return Ok(Vec::new());
        }
        Err(err) => return Err(SymbolicRefError::Database(err.to_string())),
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let name: String = row
            .try_get("", "name")
            .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
        let target: String = row
            .try_get("", "target")
            .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
        out.push((name, target));
    }
    Ok(out)
}

fn batch_target_for_generic_symref(name: &str) -> crate::storage::UpdateRefBatchTarget {
    use crate::storage::UpdateRefBatchTarget;
    if let Some(local) = name.strip_prefix("refs/heads/") {
        return UpdateRefBatchTarget::LocalBranch {
            name: local.to_string(),
        };
    }
    if let Some(tag) = name.strip_prefix("refs/tags/") {
        return UpdateRefBatchTarget::Tag {
            name: tag.to_string(),
        };
    }
    if let Some(rest) = name.strip_prefix("refs/remotes/")
        && let Some((remote, branch)) = rest.split_once('/')
        && !remote.is_empty()
        && !branch.is_empty()
    {
        return UpdateRefBatchTarget::RemoteBranch {
            remote: remote.to_string(),
            name: branch.to_string(),
        };
    }
    if name.starts_with("refs/") {
        return UpdateRefBatchTarget::Generic {
            name: name.to_string(),
        };
    }
    UpdateRefBatchTarget::RootSymref {
        name: name.to_string(),
    }
}

async fn apply_single_symref_update_batch(
    name: &str,
    batch_target: crate::storage::UpdateRefBatchTarget,
    target: &str,
    worktree_id: Option<String>,
) -> Result<(), SymbolicRefError> {
    use crate::storage::{
        GitStore, UpdateRefBatchCommand, UpdateRefBatchOp, UpdateRefBatchOutcome,
        UpdateRefBatchRejection, UpdateRefBatchRequest, UpdateRefLogMeta,
    };

    let req = UpdateRefBatchRequest {
        worktree_id,
        hash_kind: git_internal::hash::get_hash_kind(),
        reflog_meta: UpdateRefLogMeta {
            committer_name: None,
            committer_email: None,
            timestamp: chrono::Utc::now().timestamp(),
            action: "symbolic-ref".to_string(),
            message: format!("symbolic-ref: {name} -> {target}"),
        },
        commands: vec![UpdateRefBatchCommand {
            target: batch_target,
            op: UpdateRefBatchOp::SymrefUpdate {
                new_target: target.to_string(),
                expected: None,
            },
            no_deref: true,
        }],
        notes_sync: Vec::new(),
    };

    let outcome = match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|err| SymbolicRefError::Database(err.to_string()))?
    {
        crate::storage::StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let db = crate::internal::db::get_db_conn_instance().await;
                let store = crate::storage::SqliteGitStore::from_connection(db, false);
                store
                    .apply_update_ref_batch_atomic(&req)
                    .await
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))?
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                return Err(SymbolicRefError::Database(
                    "sqlite backend requires the `storage-sqlite` feature".to_string(),
                ));
            }
        }
        crate::storage::StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let storage_dir = crate::storage::runtime::current_repo_storage_dir()
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
                let git_path = crate::storage::runtime::resolve_repo_git_redb_path(&storage_dir)
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
                let store = crate::storage::RedbGitStore::open_read_write(&git_path)
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
                store
                    .apply_update_ref_batch_atomic(&req)
                    .await
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))?
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                return Err(SymbolicRefError::Database(
                    "redb backend requires the `storage-redb` feature".to_string(),
                ));
            }
        }
    };

    match outcome {
        UpdateRefBatchOutcome::Applied(_) => Ok(()),
        UpdateRefBatchOutcome::Rejected { rejection, .. } => match rejection {
            UpdateRefBatchRejection::NamespaceConflict {
                ref_name,
                conflicting,
            } => Err(SymbolicRefError::Conflict {
                name: ref_name,
                detail: format!("cannot lock ref: '{conflicting}' exists"),
            }),
            UpdateRefBatchRejection::Storage(detail) if detail.contains("SY-14 guard:") => {
                Err(SymbolicRefError::Conflict {
                    name: name.to_string(),
                    detail,
                })
            }
            UpdateRefBatchRejection::Storage(detail) => Err(SymbolicRefError::Database(detail)),
            other => Err(SymbolicRefError::Conflict {
                name: name.to_string(),
                detail: format!("{other:?}"),
            }),
        },
    }
}

/// Dual-backend facade (`RBT-04` / `DEFER-SY-03`): atomically set a generic
/// symbolic ref, replacing any exact-name direct ref (local branch, remote
/// branch, tag, or generic `refs/*`) inside a single SQLite/Redb transaction
/// while still rejecting parent/child D/F collisions via SY-14 guards.
pub async fn upsert_symbolic_ref_replacing_direct(
    name: &str,
    target: &str,
    scope: &WorktreeScope,
) -> Result<(), SymbolicRefError> {
    let (_, worktree_id) = bind_worktree_scope(name, scope)?;
    validate_symbolic_ref_target(target)?;
    let batch_target = batch_target_for_generic_symref(name);
    apply_single_symref_update_batch(name, batch_target, target, worktree_id).await
}

/// Dual-backend facade (`RBT-04` / `DEFER-SY-03`): atomically set symbolic
/// `refs/remotes/<remote>/HEAD`, replacing an existing direct (detached OID)
/// remote HEAD inside a single SQLite/Redb write transaction.
pub async fn upsert_remote_head_symbolic_replacing_direct(
    remote: &str,
    target: &str,
) -> Result<(), SymbolicRefError> {
    validate_symbolic_ref_target(target)?;
    let full_name = format!("refs/remotes/{remote}/HEAD");
    apply_single_symref_update_batch(
        &full_name,
        crate::storage::UpdateRefBatchTarget::RemoteHead {
            remote: remote.to_string(),
        },
        target,
        None,
    )
    .await
}

/// Dual-backend facade: atomically insert or update a generic symbolic ref in
/// one write transaction.
pub async fn upsert_symbolic_ref(
    name: &str,
    target: &str,
    scope: &WorktreeScope,
) -> Result<(), SymbolicRefError> {
    let (_, worktree_id) = bind_worktree_scope(name, scope)?;
    validate_symbolic_ref_target(target)?;
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|err| SymbolicRefError::Database(err.to_string()))?
    {
        crate::storage::StorageBackendKind::Sqlite => {
            let db = crate::internal::db::get_db_conn_instance().await;
            let txn = crate::internal::db::begin_write_transaction(&db)
                .await
                .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
            match upsert_with_conn(&txn, name, target, scope).await {
                Ok(_) => txn
                    .commit()
                    .await
                    .map_err(|err| SymbolicRefError::Database(err.to_string())),
                Err(err) => {
                    let _ = txn.rollback().await;
                    Err(err)
                }
            }
        }
        crate::storage::StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let storage_dir = crate::storage::runtime::current_repo_storage_dir()
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
                let git_path = crate::storage::runtime::resolve_repo_git_redb_path(&storage_dir)
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
                let store = crate::storage::RedbGitStore::open_read_write(&git_path)
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
                store
                    .upsert_symbolic_ref(name, target, worktree_id.as_deref())
                    .await
                    .map_err(|err| {
                        let detail = err.to_string();
                        if detail.contains("SY-14 guard:") {
                            SymbolicRefError::Conflict {
                                name: name.to_string(),
                                detail,
                            }
                        } else {
                            SymbolicRefError::Database(detail)
                        }
                    })
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = worktree_id;
                Err(SymbolicRefError::Database(
                    "redb backend requires the `storage-redb` feature".to_string(),
                ))
            }
        }
    }
}

/// Dual-backend facade: atomically delete a generic symbolic ref in one write
/// transaction. Returns `Ok(true)` if a row was deleted, `Ok(false)` if missing.
pub async fn delete_symbolic_ref(
    name: &str,
    scope: &WorktreeScope,
) -> Result<bool, SymbolicRefError> {
    let (_, worktree_id) = bind_worktree_scope(name, scope)?;
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|err| SymbolicRefError::Database(err.to_string()))?
    {
        crate::storage::StorageBackendKind::Sqlite => {
            let db = crate::internal::db::get_db_conn_instance().await;
            let txn = crate::internal::db::begin_write_transaction(&db)
                .await
                .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
            match delete_with_conn(&txn, name, scope).await {
                Ok(deleted) => {
                    if deleted {
                        txn.commit()
                            .await
                            .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
                    } else {
                        let _ = txn.rollback().await;
                    }
                    Ok(deleted)
                }
                Err(err) => {
                    let _ = txn.rollback().await;
                    Err(err)
                }
            }
        }
        crate::storage::StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let storage_dir = crate::storage::runtime::current_repo_storage_dir()
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
                let git_path = crate::storage::runtime::resolve_repo_git_redb_path(&storage_dir)
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
                let store = crate::storage::RedbGitStore::open_read_write(&git_path)
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
                store
                    .delete_symbolic_ref(name, worktree_id.as_deref())
                    .await
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = worktree_id;
                Err(SymbolicRefError::Database(
                    "redb backend requires the `storage-redb` feature".to_string(),
                ))
            }
        }
    }
}

/// Dual-backend facade (`SY-04`): atomically delete `refs/heads/<branch_name>`
/// from `symbolic_reference` and remove its reflog rows in one write
/// transaction. Returns `Ok(Some(target))` if a symbolic ref row was deleted,
/// or `Ok(None)` if no symbolic ref existed at `refs/heads/<branch_name>`.
pub async fn delete_branch_symbolic_ref_with_reflog(
    branch_name: &str,
) -> Result<Option<String>, SymbolicRefError> {
    let full_ref = format!("refs/heads/{branch_name}");
    validate_symbolic_ref_name(&full_ref)?;
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|err| SymbolicRefError::Database(err.to_string()))?
    {
        crate::storage::StorageBackendKind::Sqlite => {
            let db = crate::internal::db::get_db_conn_instance().await;
            let txn = crate::internal::db::begin_write_transaction(&db)
                .await
                .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
            let result: Result<Option<String>, SymbolicRefError> = async {
                let Some(existing) = find_with_conn(&txn, &full_ref, &WorktreeScope::Main).await?
                else {
                    return Ok(None);
                };
                let target = existing.target;
                let deleted = delete_with_conn(&txn, &full_ref, &WorktreeScope::Main).await?;
                if !deleted {
                    return Ok(None);
                }
                reflog::Entity::delete_many()
                    .filter(reflog::Column::RefName.eq(&full_ref))
                    .filter(reflog::Column::WorktreeId.is_null())
                    .exec(&txn)
                    .await
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
                Ok(Some(target))
            }
            .await;
            match result {
                Ok(Some(target)) => {
                    txn.commit()
                        .await
                        .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
                    Ok(Some(target))
                }
                Ok(None) => {
                    let _ = txn.rollback().await;
                    Ok(None)
                }
                Err(err) => {
                    let _ = txn.rollback().await;
                    Err(err)
                }
            }
        }
        crate::storage::StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let storage_dir = crate::storage::runtime::current_repo_storage_dir()
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
                let git_path = crate::storage::runtime::resolve_repo_git_redb_path(&storage_dir)
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
                let store = crate::storage::RedbGitStore::open_read_write(&git_path)
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))?;
                store
                    .delete_branch_symbolic_ref_with_reflog(branch_name)
                    .await
                    .map_err(|err| SymbolicRefError::Database(err.to_string()))
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                Err(SymbolicRefError::Database(
                    "redb backend requires the `storage-redb` feature".to_string(),
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use sea_orm::{Database, DatabaseConnection, EntityTrait};

    use super::*;
    use crate::internal::db::{DatabaseRole, schema::upgrade_connection_for_role};

    async fn memory_repo_conn() -> DatabaseConnection {
        let conn = Database::connect("sqlite::memory:")
            .await
            .expect("connect sqlite memory db");
        upgrade_connection_for_role(&conn, DatabaseRole::Repository)
            .await
            .expect("apply repository migrations including SY-01");
        conn
    }

    async fn row_count(conn: &DatabaseConnection) -> usize {
        symbolic_reference::Entity::find()
            .all(conn)
            .await
            .expect("select all symbolic_reference rows")
            .len()
    }

    #[tokio::test]
    async fn sy12_valid_targets_roundtrip() {
        let conn = memory_repo_conn().await;
        let scope = WorktreeScope::Main;

        let cases = [
            ("refs/heads/dangling-symref", "nowhere"),
            ("refs/heads/topic", "refs/heads/main"),
            ("refs/heads/self-reference", "refs/heads/self-reference"),
        ];

        for (name, target) in cases {
            let inserted = create_with_conn(&conn, name, target, &scope)
                .await
                .expect("create valid symbolic_reference");
            assert_eq!(inserted.name, name);
            assert_eq!(inserted.target, target);
            assert_eq!(inserted.worktree_id, None);

            let fetched = find_with_conn(&conn, name, &scope)
                .await
                .expect("find symbolic_reference")
                .expect("row must exist");
            assert_eq!(fetched.id, inserted.id);
            assert_eq!(fetched.name, name);
            assert_eq!(fetched.target, target);
            assert_eq!(fetched.worktree_id, None);
        }
    }

    #[tokio::test]
    async fn sy12_empty_name_rejected() {
        let conn = memory_repo_conn().await;
        let err = create_with_conn(&conn, "", "refs/heads/main", &WorktreeScope::Main)
            .await
            .expect_err("empty name must be rejected");
        assert!(matches!(err, SymbolicRefError::InvalidName { .. }), "{err}");
        assert_eq!(row_count(&conn).await, 0, "empty name must write zero rows");
    }

    #[tokio::test]
    async fn sy12_empty_target_rejected() {
        let conn = memory_repo_conn().await;
        let err = create_with_conn(&conn, "refs/heads/empty-target", "", &WorktreeScope::Main)
            .await
            .expect_err("empty target must be rejected");
        assert!(
            matches!(err, SymbolicRefError::InvalidTarget { .. }),
            "{err}"
        );
        assert_eq!(
            row_count(&conn).await,
            0,
            "empty target must write zero rows"
        );
    }

    #[tokio::test]
    async fn sy12_refs_require_shared_scope() {
        let conn = memory_repo_conn().await;
        let wt_a = WorktreeScope::Linked("wt-a".to_string());
        let wt_b = WorktreeScope::Linked("wt-b".to_string());

        // Explicit non-NULL worktree_id is rejected for `refs/*`.
        let scope_err = validate_explicit_scope("refs/heads/shared", Some("wt-a"))
            .expect_err("refs/* must reject non-NULL explicit worktree_id");
        assert!(
            matches!(scope_err, SymbolicRefError::InvalidScope { .. }),
            "{scope_err}"
        );

        // Creating a `refs/*` symref from a linked worktree forces shared `worktree_id = NULL`.
        let inserted = create_with_conn(&conn, "refs/heads/shared", "refs/heads/main", &wt_a)
            .await
            .expect("create shared refs/* symref from linked worktree");
        assert_eq!(inserted.worktree_id, None);

        // Visible across Main and every linked worktree because it lives in shared scope.
        let from_main = find_with_conn(&conn, "refs/heads/shared", &WorktreeScope::Main)
            .await
            .expect("read from main")
            .expect("shared ref visible in main");
        let from_b = find_with_conn(&conn, "refs/heads/shared", &wt_b)
            .await
            .expect("read from wt-b")
            .expect("shared ref visible in wt-b");
        assert_eq!(from_main.id, inserted.id);
        assert_eq!(from_b.id, inserted.id);
    }

    #[tokio::test]
    async fn sy12_root_names_isolated_across_worktrees() {
        let conn = memory_repo_conn().await;
        let main = WorktreeScope::Main;
        let wt_a = WorktreeScope::Linked("wt-a".to_string());
        let wt_b = WorktreeScope::Linked("wt-b".to_string());

        let m = create_with_conn(&conn, "DANGLING_HEAD", "refs/heads/main-missing", &main)
            .await
            .expect("create root symref in main");
        let a = create_with_conn(&conn, "DANGLING_HEAD", "refs/heads/a-missing", &wt_a)
            .await
            .expect("create root symref in wt-a");
        let b = create_with_conn(&conn, "DANGLING_HEAD", "refs/heads/b-missing", &wt_b)
            .await
            .expect("create root symref in wt-b");

        assert_eq!(m.worktree_id, None);
        assert_eq!(a.worktree_id.as_deref(), Some("wt-a"));
        assert_eq!(b.worktree_id.as_deref(), Some("wt-b"));

        assert_eq!(
            find_with_conn(&conn, "DANGLING_HEAD", &main)
                .await
                .expect("read main")
                .expect("main row")
                .target,
            "refs/heads/main-missing"
        );
        assert_eq!(
            find_with_conn(&conn, "DANGLING_HEAD", &wt_a)
                .await
                .expect("read wt-a")
                .expect("wt-a row")
                .target,
            "refs/heads/a-missing"
        );
        assert_eq!(
            find_with_conn(&conn, "DANGLING_HEAD", &wt_b)
                .await
                .expect("read wt-b")
                .expect("wt-b row")
                .target,
            "refs/heads/b-missing"
        );

        // Deleting in wt-a leaves main and wt-b untouched.
        assert!(
            delete_with_conn(&conn, "DANGLING_HEAD", &wt_a)
                .await
                .expect("delete wt-a")
        );
        assert!(
            find_with_conn(&conn, "DANGLING_HEAD", &wt_a)
                .await
                .expect("read wt-a")
                .is_none()
        );
        assert!(
            find_with_conn(&conn, "DANGLING_HEAD", &main)
                .await
                .expect("read main")
                .is_some()
        );
        assert!(
            find_with_conn(&conn, "DANGLING_HEAD", &wt_b)
                .await
                .expect("read wt-b")
                .is_some()
        );
    }

    #[tokio::test]
    async fn sy12_duplicate_same_scope_rejected() {
        let conn = memory_repo_conn().await;
        let main = WorktreeScope::Main;
        let wt_a = WorktreeScope::Linked("wt-a".to_string());

        create_with_conn(&conn, "refs/heads/dup", "nowhere", &main)
            .await
            .expect("first shared insert");
        let dup_shared = create_with_conn(&conn, "refs/heads/dup", "refs/heads/other", &wt_a)
            .await
            .expect_err("duplicate shared ref must fail closed");
        assert!(
            matches!(dup_shared, SymbolicRefError::AlreadyExists { .. }),
            "{dup_shared}"
        );
        assert_eq!(
            find_with_conn(&conn, "refs/heads/dup", &main)
                .await
                .expect("read shared")
                .expect("shared row")
                .target,
            "nowhere",
            "rejected duplicate write must not overwrite existing shared row"
        );

        create_with_conn(&conn, "DANGLING_HEAD", "refs/heads/orig", &wt_a)
            .await
            .expect("first root insert");
        let dup_root = create_with_conn(&conn, "DANGLING_HEAD", "refs/heads/new", &wt_a)
            .await
            .expect_err("duplicate root ref in same worktree must fail closed");
        assert!(
            matches!(dup_root, SymbolicRefError::AlreadyExists { .. }),
            "{dup_root}"
        );
        assert_eq!(
            find_with_conn(&conn, "DANGLING_HEAD", &wt_a)
                .await
                .expect("read wt-a")
                .expect("wt-a row")
                .target,
            "refs/heads/orig",
            "rejected duplicate write must not overwrite existing root row"
        );
    }

    #[tokio::test]
    async fn sy12_scope_and_target_fixture_map() {
        // Reserved names must never enter `symbolic_reference`.
        for reserved in [
            "HEAD",
            "refs/remotes/origin/HEAD",
            "ORIG_HEAD",
            "MERGE_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "REBASE_HEAD",
            "FETCH_HEAD",
        ] {
            let err =
                validate_symbolic_ref_name(reserved).expect_err("reserved name must be rejected");
            assert!(
                matches!(err, SymbolicRefError::ReservedName { .. }),
                "{reserved}: {err}"
            );
        }

        // Malformed names and targets fail closed.
        for bad_name in [
            "",
            "refs/",
            "refs/heads/bad..name",
            "refs/heads/bad.lock",
            "lowercase_root",
            "not/a/refs/path",
        ] {
            let err =
                validate_symbolic_ref_name(bad_name).expect_err("malformed name must be rejected");
            assert!(
                matches!(err, SymbolicRefError::InvalidName { .. }),
                "{bad_name}: {err}"
            );
        }

        for bad_target in [
            "",
            "bad\0target",
            "bad\ntarget",
            "bad\rtarget",
            "../escape",
            "refs/heads/a..b",
            "refs/heads//dup",
            "/leading/slash",
            "trailing/slash/",
            "refs/heads/bad.lock",
            "refs/heads/@{0}",
            "@",
        ] {
            let err = validate_symbolic_ref_target(bad_target)
                .expect_err("malformed target must be rejected");
            assert!(
                matches!(err, SymbolicRefError::InvalidTarget { .. }),
                "{bad_target}: {err}"
            );
        }

        // Empty linked worktree_id is rejected so it cannot alias main's COALESCE('', '').
        let empty_scope_err =
            bind_worktree_scope("DANGLING_HEAD", &WorktreeScope::Linked(String::new()))
                .expect_err("empty linked worktree_id must be rejected");
        assert!(
            matches!(empty_scope_err, SymbolicRefError::InvalidScope { .. }),
            "{empty_scope_err}"
        );

        // Valid scope/target map round-trip including update_target_with_conn.
        let conn = memory_repo_conn().await;
        let wt = WorktreeScope::Linked("wt-map".to_string());
        let (kind, scope_id) =
            bind_worktree_scope("refs/heads/broken_symref", &wt).expect("bind refs/*");
        assert_eq!(kind, SymbolicRefNameKind::SharedRef);
        assert_eq!(scope_id, None);

        let (root_kind, root_scope_id) =
            bind_worktree_scope("DANGLING_HEAD", &wt).expect("bind root");
        assert_eq!(root_kind, SymbolicRefNameKind::RootRef);
        assert_eq!(root_scope_id.as_deref(), Some("wt-map"));

        create_with_conn(
            &conn,
            "refs/heads/broken_symref",
            "refs/heads/i_am_broken",
            &wt,
        )
        .await
        .expect("insert broken_symref");
        let updated = update_target_with_conn(&conn, "refs/heads/broken_symref", "nowhere", &wt)
            .await
            .expect("update target");
        assert_eq!(updated.target, "nowhere");
        assert_eq!(updated.worktree_id, None);
    }

    async fn seed_reference_row(
        conn: &DatabaseConnection,
        kind: reference::ConfigKind,
        name: Option<&str>,
        commit: Option<&str>,
        remote: Option<&str>,
        worktree_id: Option<&str>,
    ) {
        let active = reference::ActiveModel {
            kind: Set(kind),
            name: Set(name.map(str::to_string)),
            commit: Set(commit.map(str::to_string)),
            remote: Set(remote.map(str::to_string)),
            worktree_id: Set(worktree_id.map(str::to_string)),
            ..Default::default()
        };
        active
            .insert(conn)
            .await
            .expect("seed reference row for SY-07 test");
    }

    const TEST_SHA1: &str = "1111111111111111111111111111111111111111";

    #[tokio::test]
    async fn sy07_resolver_generic_chain_to_direct() {
        let conn = memory_repo_conn().await;
        let scope = WorktreeScope::Main;

        // Direct refs: local branch, remote branch, tag.
        seed_reference_row(
            &conn,
            reference::ConfigKind::Branch,
            Some("main"),
            Some(TEST_SHA1),
            None,
            None,
        )
        .await;
        seed_reference_row(
            &conn,
            reference::ConfigKind::Branch,
            Some("release"),
            Some(TEST_SHA1),
            Some("origin"),
            None,
        )
        .await;
        seed_reference_row(
            &conn,
            reference::ConfigKind::Tag,
            Some("refs/tags/v1.0"),
            Some(TEST_SHA1),
            None,
            None,
        )
        .await;

        // Chains: generic -> generic -> direct local branch / remote branch / tag.
        create_with_conn(&conn, "refs/heads/b1", "refs/heads/b2", &scope)
            .await
            .unwrap();
        create_with_conn(&conn, "refs/heads/b2", "refs/heads/main", &scope)
            .await
            .unwrap();
        let to_local = resolve_symbolic_ref_with_conn(&conn, "refs/heads/b1", &scope, true)
            .await
            .expect("chain to direct local branch");
        assert_eq!(to_local.final_target, "refs/heads/main");
        assert_eq!(to_local.immediate_target, "refs/heads/b2");
        assert_eq!(to_local.hops, 2);
        assert!(to_local.target_is_direct);

        create_with_conn(
            &conn,
            "refs/heads/r1",
            "refs/remotes/origin/release",
            &scope,
        )
        .await
        .unwrap();
        let to_remote = resolve_symbolic_ref_with_conn(&conn, "refs/heads/r1", &scope, true)
            .await
            .expect("chain to direct remote branch");
        assert_eq!(to_remote.final_target, "refs/remotes/origin/release");
        assert!(to_remote.target_is_direct);

        create_with_conn(&conn, "refs/heads/t1", "refs/tags/v1.0", &scope)
            .await
            .unwrap();
        let to_tag = resolve_symbolic_ref_with_conn(&conn, "refs/heads/t1", &scope, true)
            .await
            .expect("chain to direct tag");
        assert_eq!(to_tag.final_target, "refs/tags/v1.0");
        assert!(to_tag.target_is_direct);
    }

    #[tokio::test]
    async fn sy07_resolver_generic_chain_to_missing() {
        let conn = memory_repo_conn().await;
        let scope = WorktreeScope::Main;

        create_with_conn(&conn, "refs/heads/d1", "refs/heads/d2", &scope)
            .await
            .unwrap();
        create_with_conn(&conn, "refs/heads/d2", "nowhere", &scope)
            .await
            .unwrap();

        let resolved = resolve_symbolic_ref_with_conn(&conn, "refs/heads/d1", &scope, true)
            .await
            .expect("dangling chain returns terminal missing target text");
        assert_eq!(resolved.immediate_target, "refs/heads/d2");
        assert_eq!(resolved.final_target, "nowhere");
        assert_eq!(resolved.hops, 2);
        assert!(!resolved.target_is_direct);
    }

    #[tokio::test]
    async fn sy07_resolver_generic_to_local_head() {
        let conn = memory_repo_conn().await;
        let main = WorktreeScope::Main;
        let linked = WorktreeScope::Linked("wt-alpha".to_string());

        seed_reference_row(
            &conn,
            reference::ConfigKind::Branch,
            Some("main"),
            Some(TEST_SHA1),
            None,
            None,
        )
        .await;
        seed_reference_row(
            &conn,
            reference::ConfigKind::Branch,
            Some("feature"),
            Some(TEST_SHA1),
            None,
            None,
        )
        .await;
        seed_reference_row(
            &conn,
            reference::ConfigKind::Head,
            Some("main"),
            None,
            None,
            None,
        )
        .await;
        seed_reference_row(
            &conn,
            reference::ConfigKind::Head,
            Some("feature"),
            None,
            None,
            Some("wt-alpha"),
        )
        .await;

        create_with_conn(&conn, "refs/heads/via-head", "HEAD", &main)
            .await
            .unwrap();

        let in_main = resolve_symbolic_ref_with_conn(&conn, "refs/heads/via-head", &main, true)
            .await
            .expect("resolve via main HEAD");
        assert_eq!(in_main.final_target, "refs/heads/main");
        assert_eq!(in_main.hops, 2);
        assert!(in_main.target_is_direct);

        let in_linked = resolve_symbolic_ref_with_conn(&conn, "refs/heads/via-head", &linked, true)
            .await
            .expect("resolve via linked worktree HEAD");
        assert_eq!(in_linked.final_target, "refs/heads/feature");
        assert_eq!(in_linked.hops, 2);
        assert!(in_linked.target_is_direct);
    }

    #[tokio::test]
    async fn sy07_resolver_generic_to_remote_head() {
        let conn = memory_repo_conn().await;
        let scope = WorktreeScope::Main;

        seed_reference_row(
            &conn,
            reference::ConfigKind::Branch,
            Some("main"),
            Some(TEST_SHA1),
            Some("origin"),
            None,
        )
        .await;
        seed_reference_row(
            &conn,
            reference::ConfigKind::Head,
            Some("main"),
            None,
            Some("origin"),
            None,
        )
        .await;
        create_with_conn(
            &conn,
            "refs/heads/via-remote",
            "refs/remotes/origin/HEAD",
            &scope,
        )
        .await
        .unwrap();

        let resolved = resolve_symbolic_ref_with_conn(&conn, "refs/heads/via-remote", &scope, true)
            .await
            .expect("resolve via remote symbolic HEAD");
        assert_eq!(resolved.immediate_target, "refs/remotes/origin/HEAD");
        assert_eq!(resolved.final_target, "refs/remotes/origin/main");
        assert_eq!(resolved.hops, 2);
        assert!(resolved.target_is_direct);
    }

    #[tokio::test]
    async fn sy07_resolver_cross_store_cycle() {
        let conn = memory_repo_conn().await;
        let scope = WorktreeScope::Main;

        // 1. Self-reference cycle.
        create_with_conn(
            &conn,
            "refs/heads/self-reference",
            "refs/heads/self-reference",
            &scope,
        )
        .await
        .unwrap();
        let self_err =
            resolve_symbolic_ref_with_conn(&conn, "refs/heads/self-reference", &scope, true)
                .await
                .expect_err("self-reference must fail with Cycle");
        assert!(
            matches!(self_err, SymbolicRefResolveError::Cycle { .. }),
            "{self_err}"
        );

        // 2. Generic 2-node cycle.
        create_with_conn(&conn, "refs/heads/cyc-a", "refs/heads/cyc-b", &scope)
            .await
            .unwrap();
        create_with_conn(&conn, "refs/heads/cyc-b", "refs/heads/cyc-a", &scope)
            .await
            .unwrap();
        let gen_err = resolve_symbolic_ref_with_conn(&conn, "refs/heads/cyc-a", &scope, true)
            .await
            .expect_err("generic cycle must fail");
        assert!(
            matches!(gen_err, SymbolicRefResolveError::Cycle { .. }),
            "{gen_err}"
        );

        // 3. Cross-store cycle: generic -> HEAD -> generic.
        seed_reference_row(
            &conn,
            reference::ConfigKind::Head,
            Some("head-loop"),
            None,
            None,
            None,
        )
        .await;
        create_with_conn(&conn, "refs/heads/head-loop", "HEAD", &scope)
            .await
            .unwrap();
        let head_err = resolve_symbolic_ref_with_conn(&conn, "refs/heads/head-loop", &scope, true)
            .await
            .expect_err("generic -> HEAD -> generic cycle must fail");
        assert!(
            matches!(head_err, SymbolicRefResolveError::Cycle { .. }),
            "{head_err}"
        );

        // 4. Cross-store cycle: generic -> remote HEAD -> generic.
        seed_reference_row(
            &conn,
            reference::ConfigKind::Head,
            Some("rloop"),
            None,
            Some("origin"),
            None,
        )
        .await;
        create_with_conn(
            &conn,
            "refs/remotes/origin/rloop",
            "refs/remotes/origin/HEAD",
            &scope,
        )
        .await
        .unwrap();
        let remote_err =
            resolve_symbolic_ref_with_conn(&conn, "refs/remotes/origin/rloop", &scope, true)
                .await
                .expect_err("generic -> remote HEAD -> generic cycle must fail");
        assert!(
            matches!(remote_err, SymbolicRefResolveError::Cycle { .. }),
            "{remote_err}"
        );
    }

    #[tokio::test]
    async fn sy07_resolver_depth_limit() {
        let conn = memory_repo_conn().await;
        let scope = WorktreeScope::Main;

        // Build a 32-hop chain `h0 -> h1 -> ... -> h32` (missing terminal): succeeds.
        for i in 0..MAX_SYMBOLIC_REF_DEPTH {
            create_with_conn(
                &conn,
                &format!("refs/heads/h{i}"),
                &format!("refs/heads/h{}", i + 1),
                &scope,
            )
            .await
            .unwrap();
        }
        let ok_32 = resolve_symbolic_ref_with_conn(&conn, "refs/heads/h0", &scope, true)
            .await
            .expect("32 hops must succeed");
        assert_eq!(
            ok_32.final_target,
            format!("refs/heads/h{MAX_SYMBOLIC_REF_DEPTH}")
        );
        assert_eq!(ok_32.hops, MAX_SYMBOLIC_REF_DEPTH);

        // Add hop 33 (`h32 -> h33`): must fail with MaxDepthExceeded.
        create_with_conn(
            &conn,
            &format!("refs/heads/h{MAX_SYMBOLIC_REF_DEPTH}"),
            &format!("refs/heads/h{}", MAX_SYMBOLIC_REF_DEPTH + 1),
            &scope,
        )
        .await
        .unwrap();
        let err_33 = resolve_symbolic_ref_with_conn(&conn, "refs/heads/h0", &scope, true)
            .await
            .expect_err("33 hops must exceed depth limit");
        assert!(
            matches!(
                err_33,
                SymbolicRefResolveError::MaxDepthExceeded {
                    max_depth: MAX_SYMBOLIC_REF_DEPTH,
                    ..
                }
            ),
            "{err_33}"
        );
    }

    #[tokio::test]
    async fn sy07_resolver_detached_head_terminal_error() {
        let conn = memory_repo_conn().await;
        let scope = WorktreeScope::Main;

        // Detached local HEAD.
        seed_reference_row(
            &conn,
            reference::ConfigKind::Head,
            None,
            Some(TEST_SHA1),
            None,
            None,
        )
        .await;
        create_with_conn(&conn, "refs/heads/to-detached-head", "HEAD", &scope)
            .await
            .unwrap();

        let err_local =
            resolve_symbolic_ref_with_conn(&conn, "refs/heads/to-detached-head", &scope, true)
                .await
                .expect_err("detached local HEAD terminal must fail");
        assert!(
            matches!(
                err_local,
                SymbolicRefResolveError::DetachedHeadTarget { ref target, .. } if target == "HEAD"
            ),
            "{err_local}"
        );
        assert!(
            !err_local.to_string().contains(TEST_SHA1),
            "must never leak commit OID as ref target"
        );

        // Detached remote HEAD.
        seed_reference_row(
            &conn,
            reference::ConfigKind::Head,
            None,
            Some(TEST_SHA1),
            Some("origin"),
            None,
        )
        .await;
        create_with_conn(
            &conn,
            "refs/heads/to-detached-remote",
            "refs/remotes/origin/HEAD",
            &scope,
        )
        .await
        .unwrap();
        let err_remote =
            resolve_symbolic_ref_with_conn(&conn, "refs/heads/to-detached-remote", &scope, true)
                .await
                .expect_err("detached remote HEAD terminal must fail");
        assert!(
            matches!(
                err_remote,
                SymbolicRefResolveError::DetachedHeadTarget { ref target, .. }
                    if target == "refs/remotes/origin/HEAD"
            ),
            "{err_remote}"
        );
        assert!(!err_remote.to_string().contains(TEST_SHA1));
    }

    #[tokio::test]
    async fn sy07_resolver_database_error_is_not_missing() {
        use sea_orm::Statement;

        // 1. Missing table / broken DB schema must return Database, never NotSymbolic or Missing.
        let bare = Database::connect("sqlite::memory:")
            .await
            .expect("connect empty sqlite memory db");
        let db_err = resolve_symbolic_ref_with_conn(
            &bare,
            "refs/heads/anything",
            &WorktreeScope::Main,
            true,
        )
        .await
        .expect_err("missing symbolic_reference table must return Database error");
        assert!(
            matches!(db_err, SymbolicRefResolveError::Database(_)),
            "expected Database error, got {db_err:?}"
        );

        // 2. Corrupt remote HEAD row (malformed commit hash) must return Corrupt, never Missing.
        let conn = memory_repo_conn().await;
        conn.execute_raw(Statement::from_string(
            conn.get_database_backend(),
            "INSERT INTO reference (name, kind, \"commit\", remote, worktree_id) VALUES (NULL, 'Head', 'not-a-valid-oid', 'origin', NULL)"
                .to_string(),
        ))
        .await
        .expect("seed corrupt remote head");
        create_with_conn(
            &conn,
            "refs/heads/corrupt-ptr",
            "refs/remotes/origin/HEAD",
            &WorktreeScope::Main,
        )
        .await
        .unwrap();
        let corrupt_err = resolve_symbolic_ref_with_conn(
            &conn,
            "refs/heads/corrupt-ptr",
            &WorktreeScope::Main,
            true,
        )
        .await
        .expect_err("corrupt remote HEAD must return Corrupt error");
        assert!(
            matches!(corrupt_err, SymbolicRefResolveError::Corrupt(_)),
            "expected Corrupt error, got {corrupt_err:?}"
        );
    }

    #[tokio::test]
    async fn sy07_resolver_uses_one_scoped_snapshot() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let db_path = dir.path().join("snapshot.db");
        let db_str = db_path.to_string_lossy().to_string();

        let conn_a = crate::internal::db::create_database(&db_str)
            .await
            .expect("create repository db");
        conn_a
            .execute_unprepared("PRAGMA journal_mode = WAL")
            .await
            .expect("enable WAL mode for concurrent snapshot isolation");
        let conn_b = crate::internal::db::establish_connection(&db_str)
            .await
            .expect("open second connection");

        let main = WorktreeScope::Main;
        let linked = WorktreeScope::Linked("wt-snap".to_string());

        seed_reference_row(
            &conn_a,
            reference::ConfigKind::Branch,
            Some("branch-a"),
            Some(TEST_SHA1),
            None,
            None,
        )
        .await;
        seed_reference_row(
            &conn_a,
            reference::ConfigKind::Branch,
            Some("branch-b"),
            Some(TEST_SHA1),
            None,
            None,
        )
        .await;
        seed_reference_row(
            &conn_a,
            reference::ConfigKind::Head,
            Some("branch-a"),
            None,
            None,
            None,
        )
        .await;
        seed_reference_row(
            &conn_a,
            reference::ConfigKind::Head,
            Some("branch-b"),
            None,
            None,
            Some("wt-snap"),
        )
        .await;
        create_with_conn(&conn_a, "refs/heads/hop1", "refs/heads/hop2", &main)
            .await
            .unwrap();
        create_with_conn(&conn_a, "refs/heads/hop2", "refs/heads/branch-a", &main)
            .await
            .unwrap();
        create_with_conn(&conn_a, "SCOPED_ROOT", "HEAD", &main)
            .await
            .unwrap();
        create_with_conn(&conn_a, "SCOPED_ROOT", "HEAD", &linked)
            .await
            .unwrap();

        // Pin a read snapshot transaction on conn_a by performing an initial read.
        let read_txn = conn_a.begin().await.expect("begin read txn");
        let first_hop = read_immediate_with_conn(&read_txn, "refs/heads/hop1", &main)
            .await
            .expect("pin snapshot via first read");
        assert_eq!(first_hop, "refs/heads/hop2");

        // Commit a concurrent mutation on conn_b redirecting hop2 -> branch-b.
        update_target_with_conn(&conn_b, "refs/heads/hop2", "refs/heads/branch-b", &main)
            .await
            .expect("concurrent update on conn_b");

        // Resolving inside read_txn still observes the pinned pre-commit snapshot (branch-a).
        let in_snapshot = resolve_symbolic_ref_with_conn(&read_txn, "refs/heads/hop1", &main, true)
            .await
            .expect("resolve within pinned read snapshot");
        assert_eq!(in_snapshot.final_target, "refs/heads/branch-a");
        read_txn.rollback().await.expect("end read snapshot");

        // Fresh snapshot sees the newly committed state (branch-b).
        let after_commit =
            resolve_symbolic_ref_snapshot_with_conn(&conn_a, "refs/heads/hop1", &main, true)
                .await
                .expect("resolve in fresh snapshot");
        assert_eq!(after_commit.final_target, "refs/heads/branch-b");

        // Fixed WorktreeScope isolation across root -> HEAD resolution.
        let main_root =
            resolve_symbolic_ref_snapshot_with_conn(&conn_a, "SCOPED_ROOT", &main, true)
                .await
                .expect("resolve root ref in main scope");
        let linked_root =
            resolve_symbolic_ref_snapshot_with_conn(&conn_a, "SCOPED_ROOT", &linked, true)
                .await
                .expect("resolve root ref in linked scope");
        assert_eq!(main_root.final_target, "refs/heads/branch-a");
        assert_eq!(linked_root.final_target, "refs/heads/branch-b");

        let _ = conn_a.close().await;
        let _ = conn_b.close().await;
    }

    #[tokio::test]
    async fn sy07_resolver_cross_store_fixture_map() {
        let conn = memory_repo_conn().await;
        let scope = WorktreeScope::Main;

        // 1. generic -> HEAD -> generic cycle.
        seed_reference_row(
            &conn,
            reference::ConfigKind::Head,
            Some("loop-via-head"),
            None,
            None,
            None,
        )
        .await;
        create_with_conn(&conn, "refs/heads/loop-via-head", "HEAD", &scope)
            .await
            .unwrap();
        assert!(matches!(
            resolve_symbolic_ref_with_conn(&conn, "refs/heads/loop-via-head", &scope, true).await,
            Err(SymbolicRefResolveError::Cycle { .. })
        ));
        // Contrasting `--no-recurse`: returns immediate hop `HEAD` without error.
        let immediate_head =
            resolve_symbolic_ref_with_conn(&conn, "refs/heads/loop-via-head", &scope, false)
                .await
                .expect("no-recurse must return immediate hop even on cycle");
        assert_eq!(immediate_head.final_target, "HEAD");
        assert_eq!(immediate_head.hops, 1);

        // 2. generic -> remote HEAD -> generic cycle.
        seed_reference_row(
            &conn,
            reference::ConfigKind::Head,
            Some("loop-via-remote"),
            None,
            Some("origin"),
            None,
        )
        .await;
        create_with_conn(
            &conn,
            "refs/remotes/origin/loop-via-remote",
            "refs/remotes/origin/HEAD",
            &scope,
        )
        .await
        .unwrap();
        assert!(matches!(
            resolve_symbolic_ref_with_conn(
                &conn,
                "refs/remotes/origin/loop-via-remote",
                &scope,
                true
            )
            .await,
            Err(SymbolicRefResolveError::Cycle { .. })
        ));
        let immediate_remote = resolve_symbolic_ref_with_conn(
            &conn,
            "refs/remotes/origin/loop-via-remote",
            &scope,
            false,
        )
        .await
        .expect("no-recurse returns immediate remote HEAD");
        assert_eq!(immediate_remote.final_target, "refs/remotes/origin/HEAD");

        // 3. Dangling chain vs immediate hop contrast.
        create_with_conn(
            &conn,
            "refs/heads/chain-top",
            "refs/heads/dangling-sym",
            &scope,
        )
        .await
        .unwrap();
        create_with_conn(&conn, "refs/heads/dangling-sym", "nowhere", &scope)
            .await
            .unwrap();
        let rec = resolve_symbolic_ref_with_conn(&conn, "refs/heads/chain-top", &scope, true)
            .await
            .expect("recursive dangling chain");
        assert_eq!(rec.final_target, "nowhere");
        assert_eq!(rec.hops, 2);
        let no_rec = resolve_symbolic_ref_with_conn(&conn, "refs/heads/chain-top", &scope, false)
            .await
            .expect("no-recurse dangling chain");
        assert_eq!(no_rec.final_target, "refs/heads/dangling-sym");
        assert_eq!(no_rec.hops, 1);

        // 4. Self-reference recursive fail vs `--no-recurse` success.
        create_with_conn(&conn, "refs/heads/self-ref", "refs/heads/self-ref", &scope)
            .await
            .unwrap();
        assert!(matches!(
            resolve_symbolic_ref_with_conn(&conn, "refs/heads/self-ref", &scope, true).await,
            Err(SymbolicRefResolveError::Cycle { .. })
        ));
        let self_no_rec =
            resolve_symbolic_ref_with_conn(&conn, "refs/heads/self-ref", &scope, false)
                .await
                .expect("no-recurse on self-reference returns self target");
        assert_eq!(self_no_rec.final_target, "refs/heads/self-ref");
    }

    #[tokio::test]
    async fn rbt04_list_symbolic_refs_respects_worktree_scope_and_order() {
        let conn = memory_repo_conn().await;
        let main = WorktreeScope::Main;
        let wt_a = WorktreeScope::Linked("wt-a".to_string());
        let wt_b = WorktreeScope::Linked("wt-b".to_string());

        create_with_conn(&conn, "refs/heads/z-alias", "refs/heads/main", &wt_a)
            .await
            .expect("create shared z-alias");
        create_with_conn(&conn, "refs/heads/a-alias", "refs/heads/main", &main)
            .await
            .expect("create shared a-alias");
        create_with_conn(&conn, "DANGLING_HEAD", "refs/heads/main-missing", &main)
            .await
            .expect("create main DANGLING_HEAD");
        create_with_conn(&conn, "DANGLING_HEAD", "refs/heads/wt-a-missing", &wt_a)
            .await
            .expect("create wt-a DANGLING_HEAD");
        create_with_conn(&conn, "OTHER_HEAD", "refs/heads/wt-b-target", &wt_b)
            .await
            .expect("create wt-b OTHER_HEAD");

        let main_list = list_symbolic_refs_with_conn(&conn, &main)
            .await
            .expect("list main symrefs");
        assert_eq!(
            main_list,
            vec![
                (
                    "DANGLING_HEAD".to_string(),
                    "refs/heads/main-missing".to_string()
                ),
                (
                    "refs/heads/a-alias".to_string(),
                    "refs/heads/main".to_string()
                ),
                (
                    "refs/heads/z-alias".to_string(),
                    "refs/heads/main".to_string()
                ),
            ]
        );

        let wt_a_list = list_symbolic_refs_with_conn(&conn, &wt_a)
            .await
            .expect("list wt-a symrefs");
        assert_eq!(
            wt_a_list,
            vec![
                (
                    "DANGLING_HEAD".to_string(),
                    "refs/heads/wt-a-missing".to_string()
                ),
                (
                    "refs/heads/a-alias".to_string(),
                    "refs/heads/main".to_string()
                ),
                (
                    "refs/heads/z-alias".to_string(),
                    "refs/heads/main".to_string()
                ),
            ]
        );

        let wt_b_list = list_symbolic_refs_with_conn(&conn, &wt_b)
            .await
            .expect("list wt-b symrefs");
        assert_eq!(
            wt_b_list,
            vec![
                (
                    "OTHER_HEAD".to_string(),
                    "refs/heads/wt-b-target".to_string()
                ),
                (
                    "refs/heads/a-alias".to_string(),
                    "refs/heads/main".to_string()
                ),
                (
                    "refs/heads/z-alias".to_string(),
                    "refs/heads/main".to_string()
                ),
            ]
        );
    }
}
