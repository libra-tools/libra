//! Internal storage helpers, input validation, and `WorktreeScope` binding for
//! the Repository-only `symbolic_reference` table (Issue #556, SY-12, ADR-SY-02).
//!
//! Public CLI wiring is deliberately out of scope here (`SY-02` / `SY-08`).
//! Local `HEAD` and `refs/remotes/<remote>/HEAD` remain stored in `reference`
//! (`Head` rows), and the six historical pseudo-refs stay projected by
//! [`crate::internal::pseudo_ref::WorktreePseudoRefs`].

use std::fmt;

use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, Set,
};

use crate::internal::{
    model::symbolic_reference, pseudo_ref::PseudoRef, worktree_scope::WorktreeScope,
};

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
        Err(err) if is_unique_constraint_error(&err) => Err(SymbolicRefError::AlreadyExists {
            name: name.to_string(),
            worktree_id,
        }),
        Err(err) => Err(SymbolicRefError::Database(err.to_string())),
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
    active
        .update(conn)
        .await
        .map_err(|err| SymbolicRefError::Database(err.to_string()))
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
}
