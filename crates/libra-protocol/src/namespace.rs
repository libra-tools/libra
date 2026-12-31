//! Git namespace parsing, normalization, and Repository-only `namespace_reference`
//! storage / single-ref CAS helpers (Issue #1048: `I1048-14` & `I1048-11`).
//!
//! Matches Git's `expand_namespace` (`environment.c:182-204`) and refname rules:
//! - Unset or empty string means no namespace (the default namespace continues to
//!   live in the `reference` table).
//! - `--namespace` overrides `GIT_NAMESPACE` (including an explicit empty string
//!   `--namespace=""` clearing `GIT_NAMESPACE`).
//! - Non-empty values split on `/`, skipping empty components (`a//b` normalizes
//!   to `a/b` -> `refs/namespaces/a/refs/namespaces/b/`).
//! - Slash-only inputs (`///`) and invalid refname components (`.`, `..`,
//!   `foo.lock`, `a/../b`, control chars, spaces, `~`, `^`, `:`, `?`, `*`, `[`,
//!   `\`, `@{`, leading/trailing `.`) are rejected fail-closed.

use std::fmt;

use git_internal::hash::HashKind;
use libra_core::internal::{config::ConfigKv, model::namespace_reference};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbBackend, EntityTrait,
    QueryFilter, QueryOrder, QuerySelect, Statement, TransactionTrait,
};

/// Prefix applied to each normalized namespace component in Git refnames.
pub const REFS_NAMESPACES_PREFIX: &str = "refs/namespaces/";

/// Errors returned by namespace parsing, validation, or persistence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NamespaceError {
    /// Invalid namespace path (corresponds to Git's `bad git namespace path`).
    InvalidNamespace { raw: String, reason: String },
    /// Invalid refname inside a namespace.
    InvalidRefname { refname: String, reason: String },
    /// Invalid target object ID.
    InvalidTargetOid { oid: String, reason: String },
    /// Underlying database error.
    Database(String),
}

impl fmt::Display for NamespaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidNamespace { raw, reason } => {
                write!(f, "bad git namespace path \"{raw}\": {reason}")
            }
            Self::InvalidRefname { refname, reason } => {
                write!(f, "invalid namespaced refname '{refname}': {reason}")
            }
            Self::InvalidTargetOid { oid, reason } => {
                write!(f, "invalid target oid '{oid}': {reason}")
            }
            Self::Database(detail) => write!(f, "namespace_reference database error: {detail}"),
        }
    }
}

impl std::error::Error for NamespaceError {}

/// Validated, normalized non-empty Git namespace.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitNamespace {
    /// Normalized `/`-joined components (e.g. `"foo"` or `"foo/bar"`).
    canonical: String,
    /// Full Git ref prefix ending in `/` (e.g. `"refs/namespaces/foo/refs/namespaces/bar/"`).
    ref_prefix: String,
}

impl GitNamespace {
    /// Normalized key stored in `namespace_reference.namespace` (e.g. `"foo/bar"`).
    pub fn canonical_key(&self) -> &str {
        &self.canonical
    }

    /// Git refname prefix ending with `/` (e.g. `"refs/namespaces/foo/refs/namespaces/bar/"`).
    pub fn ref_prefix(&self) -> &str {
        &self.ref_prefix
    }

    /// Qualify a refname within this namespace into its full Git refname
    /// (e.g. `refs/heads/main` -> `refs/namespaces/foo/refs/heads/main`).
    pub fn qualify_ref(&self, refname: &str) -> String {
        format!("{}{}", self.ref_prefix, refname)
    }

    /// Strip this namespace's ref prefix from a full refname if it belongs to
    /// this namespace.
    pub fn strip_prefix<'a>(&self, full_refname: &'a str) -> Option<&'a str> {
        full_refname.strip_prefix(&self.ref_prefix)
    }
}

/// One row projected from `namespace_reference` with validated namespace key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceRefEntry {
    pub id: i64,
    pub namespace: GitNamespace,
    pub refname: String,
    pub target_oid: String,
}

impl NamespaceRefEntry {
    /// Full Git refname including all `refs/namespaces/<component>/` prefixes.
    pub fn full_refname(&self) -> String {
        self.namespace.qualify_ref(&self.refname)
    }
}

/// Outcome of an atomic single-ref compare-and-swap update on `namespace_reference`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NamespaceRefCasOutcome {
    /// CAS matched and the update/create/delete was committed.
    Applied,
    /// CAS did not match; the existing row (if any) was left untouched.
    Conflict { current_oid: Option<String> },
}

fn validate_ref_component(component: &str) -> Result<(), &'static str> {
    if component.is_empty() {
        return Err("empty component");
    }
    if component == "." || component == ".." {
        return Err("component must not be '.' or '..'");
    }
    if component.starts_with('.') {
        return Err("component must not start with '.'");
    }
    if component.ends_with('.') {
        return Err("component must not end with '.'");
    }
    if component.contains("..") {
        return Err("component must not contain '..'");
    }
    if component.ends_with(".lock") {
        return Err("component must not end with '.lock'");
    }
    if component == "@" {
        return Err("component must not be '@'");
    }
    if component.contains("@{") {
        return Err("component must not contain '@{'");
    }
    for byte in component.bytes() {
        if byte == 0 {
            return Err("contains NUL byte");
        }
        if byte < 0x20 || byte == 0x7f {
            return Err("contains control character");
        }
        if matches!(
            byte,
            b' ' | b'\t' | b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\'
        ) {
            return Err("contains forbidden refname character");
        }
    }
    Ok(())
}

/// Parse and normalize a raw Git namespace string per Git's `expand_namespace`
/// (`environment.c:182-204`).
///
/// - Empty string returns `Ok(None)` (default / no namespace).
/// - Consecutive `/` separators are collapsed by skipping empty components.
/// - Slash-only inputs (e.g. `///`) and invalid refname components return `Err`.
pub fn parse_namespace(raw: &str) -> Result<Option<GitNamespace>, NamespaceError> {
    if raw.is_empty() {
        return Ok(None);
    }

    let components: Vec<&str> = raw.split('/').filter(|c| !c.is_empty()).collect();
    if components.is_empty() {
        return Err(NamespaceError::InvalidNamespace {
            raw: raw.to_string(),
            reason: "namespace must contain at least one non-empty component".to_string(),
        });
    }

    let mut ref_prefix = String::new();
    for component in &components {
        if let Err(reason) = validate_ref_component(component) {
            return Err(NamespaceError::InvalidNamespace {
                raw: raw.to_string(),
                reason: reason.to_string(),
            });
        }
        ref_prefix.push_str(REFS_NAMESPACES_PREFIX);
        ref_prefix.push_str(component);
        ref_prefix.push('/');
    }

    Ok(Some(GitNamespace {
        canonical: components.join("/"),
        ref_prefix,
    }))
}

/// Resolve the effective Git namespace from an optional `--namespace` CLI flag
/// and an optional `GIT_NAMESPACE` environment variable value.
///
/// `--namespace` always takes precedence over `GIT_NAMESPACE` (even when set
/// to the empty string `""`, which explicitly clears `GIT_NAMESPACE`).
pub fn resolve_namespace(
    cli_flag: Option<&str>,
    env_value: Option<&str>,
) -> Result<Option<GitNamespace>, NamespaceError> {
    match cli_flag {
        Some(raw) => parse_namespace(raw),
        None => match env_value {
            Some(raw) => parse_namespace(raw),
            None => Ok(None),
        },
    }
}

/// Convenience wrapper reading `GIT_NAMESPACE` from the process environment
/// when `cli_flag` is `None`.
pub fn resolve_namespace_from_env(
    cli_flag: Option<&str>,
) -> Result<Option<GitNamespace>, NamespaceError> {
    if cli_flag.is_some() {
        return resolve_namespace(cli_flag, None);
    }
    let env_val = std::env::var("GIT_NAMESPACE").ok();
    resolve_namespace(None, env_val.as_deref())
}

/// Validate an inner refname stored in `namespace_reference.refname`
/// (e.g. `refs/heads/main`, `refs/tags/v1`, or `HEAD`).
pub fn validate_namespaced_refname(refname: &str) -> Result<(), NamespaceError> {
    if refname == "HEAD" {
        return Ok(());
    }
    let Some(rest) = refname.strip_prefix("refs/") else {
        return Err(NamespaceError::InvalidRefname {
            refname: refname.to_string(),
            reason: "refname must start with 'refs/' or be 'HEAD'".to_string(),
        });
    };
    if rest.is_empty() || refname.ends_with('/') || refname.contains("//") {
        return Err(NamespaceError::InvalidRefname {
            refname: refname.to_string(),
            reason: "malformed refname path".to_string(),
        });
    }
    for component in refname.split('/') {
        if let Err(reason) = validate_ref_component(component) {
            return Err(NamespaceError::InvalidRefname {
                refname: refname.to_string(),
                reason: reason.to_string(),
            });
        }
    }
    Ok(())
}

/// Greedily split a display name. Never use this to recover storage ownership:
/// a shorter scope with a nested inner name may have the same display name.
/// For example, `refs/namespaces/foo/refs/namespaces/bar/refs/heads/main`
/// yields scope `foo/bar` and inner name `refs/heads/main`.
///
/// Returns `Ok(None)` when `full_refname` does not start with
/// `refs/namespaces/`. Returns `Err` if the prefix is present but malformed.
pub fn parse_full_namespaced_refname(
    full_refname: &str,
) -> Result<Option<(GitNamespace, String)>, NamespaceError> {
    if !full_refname.starts_with(REFS_NAMESPACES_PREFIX) {
        return Ok(None);
    }

    let mut remaining = full_refname;
    let mut components = Vec::new();
    let mut ref_prefix = String::new();

    while let Some(after_prefix) = remaining.strip_prefix(REFS_NAMESPACES_PREFIX) {
        let Some((comp, rest)) = after_prefix.split_once('/') else {
            return Err(NamespaceError::InvalidNamespace {
                raw: full_refname.to_string(),
                reason: "missing refname after refs/namespaces/<component>".to_string(),
            });
        };
        if let Err(reason) = validate_ref_component(comp) {
            return Err(NamespaceError::InvalidNamespace {
                raw: full_refname.to_string(),
                reason: reason.to_string(),
            });
        }
        components.push(comp);
        ref_prefix.push_str(REFS_NAMESPACES_PREFIX);
        ref_prefix.push_str(comp);
        ref_prefix.push('/');
        remaining = rest;
    }

    if components.is_empty() {
        return Err(NamespaceError::InvalidNamespace {
            raw: full_refname.to_string(),
            reason: "empty namespace component list".to_string(),
        });
    }

    validate_namespaced_refname(remaining)?;
    Ok(Some((
        GitNamespace {
            canonical: components.join("/"),
            ref_prefix,
        },
        remaining.to_string(),
    )))
}

async fn repository_hash_kind_with_conn<C: ConnectionTrait>(
    conn: &C,
) -> Result<HashKind, NamespaceError> {
    let entry = ConfigKv::get_with_conn(conn, "core.objectformat")
        .await
        .map_err(|e| {
            NamespaceError::Database(format!("failed to read core.objectformat: {e:#}"))
        })?;
    let value = entry
        .as_ref()
        .map(|entry| entry.value.as_str())
        .unwrap_or("sha1");
    libra_core::internal::object_format::parse_config_value(value).map_err(|_| {
        NamespaceError::Database(format!(
            "unsupported repository core.objectformat '{value}'; expected 'sha1', 'sha256', or 'blake3'"
        ))
    })
}

fn validate_target_oid_for_kind(oid: &str, hash_kind: HashKind) -> Result<(), NamespaceError> {
    let expected_len = hash_kind.hex_len();
    if oid.len() != expected_len
        || !oid.bytes().all(|b| b.is_ascii_hexdigit())
        || libra_core::internal::object_format::parse_hex_for_kind(hash_kind, oid).is_err()
    {
        return Err(NamespaceError::InvalidTargetOid {
            oid: oid.to_string(),
            reason: format!(
                "target oid must be a {expected_len}-character hex string for repository object format '{}'",
                hash_kind.as_str()
            ),
        });
    }
    Ok(())
}

fn normalize_optional_oid(oid: Option<&str>) -> Option<&str> {
    oid.filter(|value| !value.is_empty() && !value.bytes().all(|b| b == b'0'))
}

/// Check whether the `namespace_reference` table exists on `conn`.
///
/// Propagates real database errors fail-closed rather than swallowing them.
pub async fn has_namespace_reference_table<C: ConnectionTrait>(
    conn: &C,
) -> Result<bool, NamespaceError> {
    let row = conn
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'namespace_reference'",
        ))
        .await
        .map_err(|e| NamespaceError::Database(e.to_string()))?;
    Ok(row.is_some())
}

fn model_to_entry(model: namespace_reference::Model) -> Result<NamespaceRefEntry, NamespaceError> {
    let ns =
        parse_namespace(&model.namespace)?.ok_or_else(|| NamespaceError::InvalidNamespace {
            raw: model.namespace.clone(),
            reason: "stored namespace must not be empty".to_string(),
        })?;
    validate_namespaced_refname(&model.refname)?;
    Ok(NamespaceRefEntry {
        id: model.id,
        namespace: ns,
        refname: model.refname,
        target_oid: model.target_oid,
    })
}

/// List all rows in `namespace_reference`, ordered deterministically by
/// `(namespace, refname)`. Validates every stored namespace and refname before
/// returning.
///
/// Returns an empty vector if the repository predates the `namespace_reference`
/// migration; propagates real DB errors fail-closed.
pub async fn list_all_namespace_refs_with_conn<C: ConnectionTrait>(
    conn: &C,
) -> Result<Vec<NamespaceRefEntry>, NamespaceError> {
    if !has_namespace_reference_table(conn).await? {
        return Ok(Vec::new());
    }
    let rows = namespace_reference::Entity::find()
        .order_by_asc(namespace_reference::Column::Namespace)
        .order_by_asc(namespace_reference::Column::Refname)
        .all(conn)
        .await
        .map_err(|e| NamespaceError::Database(e.to_string()))?;
    rows.into_iter().map(model_to_entry).collect()
}

/// List one keyset-bounded page of rows in `namespace_reference`, ordered by
/// `id` ascending starting strictly after `after_id` (or from the first row
/// when `after_id` is `None`). Validates every stored namespace and refname
/// before returning.
///
/// Returns an empty vector if `limit == 0` or if the repository predates the
/// `namespace_reference` migration; propagates real DB errors fail-closed.
pub async fn list_namespace_refs_page_with_conn<C: ConnectionTrait>(
    conn: &C,
    after_id: Option<i64>,
    limit: u64,
) -> Result<Vec<NamespaceRefEntry>, NamespaceError> {
    if limit == 0 || !has_namespace_reference_table(conn).await? {
        return Ok(Vec::new());
    }
    let mut query = namespace_reference::Entity::find();
    if let Some(after) = after_id {
        query = query.filter(namespace_reference::Column::Id.gt(after));
    }
    let rows = query
        .order_by_asc(namespace_reference::Column::Id)
        .limit(limit)
        .all(conn)
        .await
        .map_err(|e| NamespaceError::Database(e.to_string()))?;
    rows.into_iter().map(model_to_entry).collect()
}

/// List all rows in `namespace_reference` belonging to `namespace`, ordered by
/// `refname`.
pub async fn list_namespace_refs_for_with_conn<C: ConnectionTrait>(
    conn: &C,
    namespace: &GitNamespace,
) -> Result<Vec<NamespaceRefEntry>, NamespaceError> {
    if !has_namespace_reference_table(conn).await? {
        return Ok(Vec::new());
    }
    let rows = namespace_reference::Entity::find()
        .filter(namespace_reference::Column::Namespace.eq(namespace.canonical_key()))
        .order_by_asc(namespace_reference::Column::Refname)
        .all(conn)
        .await
        .map_err(|e| NamespaceError::Database(e.to_string()))?;
    rows.into_iter().map(model_to_entry).collect()
}

/// Point-lookup a single namespaced reference target OID.
pub async fn get_namespace_ref_with_conn<C: ConnectionTrait>(
    conn: &C,
    namespace: &GitNamespace,
    refname: &str,
) -> Result<Option<String>, NamespaceError> {
    validate_namespaced_refname(refname)?;
    if !has_namespace_reference_table(conn).await? {
        return Ok(None);
    }
    let row = namespace_reference::Entity::find()
        .filter(namespace_reference::Column::Namespace.eq(namespace.canonical_key()))
        .filter(namespace_reference::Column::Refname.eq(refname))
        .one(conn)
        .await
        .map_err(|e| NamespaceError::Database(e.to_string()))?;
    Ok(row.map(|m| m.target_oid))
}

fn is_unique_constraint_error(err: &sea_orm::DbErr) -> bool {
    let text = err.to_string();
    text.contains("UNIQUE constraint failed") || text.contains("idx_namespace_reference_ns_ref")
}

/// Perform an atomic single-reference compare-and-swap inside an existing
/// transaction `txn`.
///
/// - `expected_old_oid`: `None` (or all-zero OID) expects the reference to be
///   absent (create). `Some(oid)` expects the current `target_oid` to equal `oid`.
/// - `new_oid`: `Some(oid)` creates or updates the reference to `oid`. `None`
///   (or all-zero OID) deletes the reference.
pub async fn cas_update_namespace_ref_in_txn(
    txn: &DatabaseTransaction,
    namespace: &GitNamespace,
    refname: &str,
    expected_old_oid: Option<&str>,
    new_oid: Option<&str>,
) -> Result<NamespaceRefCasOutcome, NamespaceError> {
    validate_namespaced_refname(refname)?;
    let expected = normalize_optional_oid(expected_old_oid);
    let target = normalize_optional_oid(new_oid);
    if let Some(oid) = target {
        let hash_kind = repository_hash_kind_with_conn(txn).await?;
        validate_target_oid_for_kind(oid, hash_kind)?;
    }

    let ns_key = namespace.canonical_key();
    let existing = namespace_reference::Entity::find()
        .filter(namespace_reference::Column::Namespace.eq(ns_key))
        .filter(namespace_reference::Column::Refname.eq(refname))
        .one(txn)
        .await
        .map_err(|e| NamespaceError::Database(e.to_string()))?;

    match (existing, expected, target) {
        (Some(row), Some(exp), Some(new_val)) => {
            if row.target_oid != exp {
                return Ok(NamespaceRefCasOutcome::Conflict {
                    current_oid: Some(row.target_oid),
                });
            }
            let res = txn
                .execute_raw(Statement::from_sql_and_values(
                    DbBackend::Sqlite,
                    "UPDATE namespace_reference SET target_oid = ? WHERE namespace = ? AND refname = ? AND target_oid = ?",
                    [new_val.into(), ns_key.into(), refname.into(), exp.into()],
                ))
                .await
                .map_err(|e| NamespaceError::Database(e.to_string()))?;
            if res.rows_affected() == 1 {
                Ok(NamespaceRefCasOutcome::Applied)
            } else {
                let current = get_namespace_ref_with_conn(txn, namespace, refname).await?;
                Ok(NamespaceRefCasOutcome::Conflict {
                    current_oid: current,
                })
            }
        }
        (Some(row), Some(exp), None) => {
            if row.target_oid != exp {
                return Ok(NamespaceRefCasOutcome::Conflict {
                    current_oid: Some(row.target_oid),
                });
            }
            let res = txn
                .execute_raw(Statement::from_sql_and_values(
                    DbBackend::Sqlite,
                    "DELETE FROM namespace_reference WHERE namespace = ? AND refname = ? AND target_oid = ?",
                    [ns_key.into(), refname.into(), exp.into()],
                ))
                .await
                .map_err(|e| NamespaceError::Database(e.to_string()))?;
            if res.rows_affected() == 1 {
                Ok(NamespaceRefCasOutcome::Applied)
            } else {
                let current = get_namespace_ref_with_conn(txn, namespace, refname).await?;
                Ok(NamespaceRefCasOutcome::Conflict {
                    current_oid: current,
                })
            }
        }
        (Some(row), None, _) => Ok(NamespaceRefCasOutcome::Conflict {
            current_oid: Some(row.target_oid),
        }),
        (None, Some(_), _) => Ok(NamespaceRefCasOutcome::Conflict { current_oid: None }),
        (None, None, Some(new_val)) => {
            #[cfg(all(test, feature = "storage-sqlite"))]
            if candidate_enabled() {
                candidate_insert(txn, namespace, refname, new_val, false).await?;
                return Ok(NamespaceRefCasOutcome::Applied);
            }
            match txn
                .execute_raw(Statement::from_sql_and_values(
                    DbBackend::Sqlite,
                    "INSERT INTO namespace_reference (namespace, refname, target_oid) VALUES (?, ?, ?)",
                    [ns_key.into(), refname.into(), new_val.into()],
                ))
                .await
            {
                Ok(_) => Ok(NamespaceRefCasOutcome::Applied),
                Err(err) if is_unique_constraint_error(&err) => {
                    let current = get_namespace_ref_with_conn(txn, namespace, refname).await?;
                    Ok(NamespaceRefCasOutcome::Conflict {
                        current_oid: current,
                    })
                }
                Err(err) => Err(NamespaceError::Database(err.to_string())),
            }
        }
        (None, None, None) => Ok(NamespaceRefCasOutcome::Applied),
    }
}

/// Perform an atomic single-reference compare-and-swap on `conn` inside its own
/// SQLite transaction.
pub async fn cas_update_namespace_ref_with_conn(
    conn: &DatabaseConnection,
    namespace: &GitNamespace,
    refname: &str,
    expected_old_oid: Option<&str>,
    new_oid: Option<&str>,
) -> Result<NamespaceRefCasOutcome, NamespaceError> {
    #[cfg(all(test, feature = "storage-sqlite"))]
    if candidate_enabled() {
        for attempt in 0..3 {
            let result = cas_once(conn, namespace, refname, expected_old_oid, new_oid, true).await;
            if attempt < 2
                && matches!(&result,Err(NamespaceError::Database(msg)) if retryable_cas_error(msg))
            {
                tokio::task::yield_now().await;
                continue;
            }
            return result;
        }
    }
    cas_once(conn, namespace, refname, expected_old_oid, new_oid, false).await
}

const ROLLBACK_FAILED: &str = "Failed to roll back namespace CAS conflict";

#[cfg(all(test, feature = "storage-sqlite"))]
fn retryable_cas_error(message: &str) -> bool {
    !message.starts_with(ROLLBACK_FAILED)
        && (message.contains("database is locked") || message.contains("SQLITE_BUSY"))
}

fn check_conflict_rollback(
    refname: &str,
    result: Result<(), sea_orm::DbErr>,
) -> Result<(), NamespaceError> {
    result.map_err(|e| NamespaceError::Database(format!(
        "{ROLLBACK_FAILED} for '{refname}'. Reopen the database and verify the reference before retrying: {e}"
    )))
}

async fn cas_once(
    conn: &DatabaseConnection,
    namespace: &GitNamespace,
    refname: &str,
    expected_old_oid: Option<&str>,
    new_oid: Option<&str>,
    locked: bool,
) -> Result<NamespaceRefCasOutcome, NamespaceError> {
    let txn = if locked {
        libra_core::internal::db::begin_write_transaction(conn).await
    } else {
        conn.begin().await
    }
    .map_err(|e| NamespaceError::Database(e.to_string()))?;
    let outcome =
        cas_update_namespace_ref_in_txn(&txn, namespace, refname, expected_old_oid, new_oid)
            .await?;
    match outcome {
        NamespaceRefCasOutcome::Applied => {
            txn.commit()
                .await
                .map_err(|e| NamespaceError::Database(e.to_string()))?;
            Ok(NamespaceRefCasOutcome::Applied)
        }
        conflict @ NamespaceRefCasOutcome::Conflict { .. } => {
            // A conflict is safe to retry only after the write transaction has ended.
            check_conflict_rollback(refname, txn.rollback().await)?;
            Ok(conflict)
        }
    }
}

/// Upsert a namespaced reference unconditionally (used by `cloud restore`).
pub async fn upsert_namespace_ref_with_conn<C: ConnectionTrait>(
    conn: &C,
    namespace: &GitNamespace,
    refname: &str,
    target_oid: &str,
) -> Result<(), NamespaceError> {
    validate_namespaced_refname(refname)?;
    let hash_kind = repository_hash_kind_with_conn(conn).await?;
    validate_target_oid_for_kind(target_oid, hash_kind)?;
    #[cfg(all(test, feature = "storage-sqlite"))]
    if candidate_enabled() {
        return candidate_insert(conn, namespace, refname, target_oid, true).await;
    }
    conn.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO namespace_reference (namespace, refname, target_oid) \
         VALUES (?, ?, ?) \
         ON CONFLICT(namespace, refname) DO UPDATE SET target_oid = excluded.target_oid",
        [
            namespace.canonical_key().into(),
            refname.into(),
            target_oid.into(),
        ],
    ))
    .await
    .map_err(|e| NamespaceError::Database(e.to_string()))?;
    Ok(())
}

#[cfg(all(test, feature = "storage-sqlite"))]
tokio::task_local! {static ISOLATED: ();}

#[cfg(all(test, feature = "storage-sqlite"))]
fn candidate_enabled() -> bool {
    libra_core::storage::git_store::sqlite::NAMESPACE_TEST_HOOKS
        && ISOLATED.try_with(|_| ()).is_ok()
        && std::env::var("LIBRA_TEST").as_deref() == Ok("1")
}

#[cfg(all(test, feature = "storage-sqlite"))]
async fn candidate_insert<C: ConnectionTrait>(
    conn: &C,
    namespace: &GitNamespace,
    refname: &str,
    oid: &str,
    upsert: bool,
) -> Result<(), NamespaceError> {
    use libra_core::storage::git_store::{
        NAME_OCCUPIED, NamespaceKey, sqlite::namespace_insert_statement,
    };
    let key = NamespaceKey::new(namespace.canonical_key(), refname)
        .map_err(|e| NamespaceError::Database(e.to_string()))?;
    match conn
        .execute_raw(namespace_insert_statement(&key, oid, upsert))
        .await
    {
        Ok(result) if result.rows_affected() == 1 => Ok(()),
        Ok(_) => Err(NamespaceError::Database(
            "Namespace write did not affect exactly one row. Roll back and retry.".into(),
        )),
        Err(e)
            if e.to_string()
                .ends_with("NOT NULL constraint failed: namespace_reference.target_oid") =>
        {
            Err(NamespaceError::Database(NAME_OCCUPIED.into()))
        }
        Err(e) => Err(NamespaceError::Database(format!(
            "Namespace write failed. Roll back and retry the transaction: {e}"
        ))),
    }
}

#[cfg(test)]
#[cfg(feature = "storage-sqlite")]
mod storage_tests {
    use libra_core::{
        internal::db::{create_database, establish_connection},
        storage::git_store::{NAME_OCCUPIED, QualifiedSource, sqlite::qualified_inventory},
    };

    use super::*;
    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const MAIN: &str = "refs/heads/main";
    fn ns(s: &str) -> GitNamespace {
        parse_namespace(s).unwrap().unwrap()
    }
    async fn open(dir: &tempfile::TempDir) -> DatabaseConnection {
        let path = dir.path().join("libra.db");
        if path.exists() {
            establish_connection(path.to_str().unwrap()).await.unwrap()
        } else {
            create_database(path.to_str().unwrap()).await.unwrap()
        }
    }
    async fn seq(conn: &DatabaseConnection) -> Option<i64> {
        conn.query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT seq FROM main.sqlite_sequence WHERE name='namespace_reference'",
        ))
        .await
        .unwrap()
        .map(|r| r.try_get_by_index(0).unwrap())
    }
    async fn sql(conn: &DatabaseConnection, s: &str) {
        conn.execute_raw(Statement::from_string(DbBackend::Sqlite, s))
            .await
            .unwrap();
    }
    async fn cas(
        conn: &DatabaseConnection,
        k: &GitNamespace,
        name: &str,
        old: Option<&str>,
        new: Option<&str>,
    ) {
        assert_eq!(
            cas_update_namespace_ref_with_conn(conn, k, name, old, new)
                .await
                .unwrap(),
            NamespaceRefCasOutcome::Applied
        );
    }

    #[tokio::test]
    async fn sqr07_original_keys_and_default() {
        assert_eq!(parse_namespace("").unwrap(), None);
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir).await;
        let nested = "refs/namespaces/b/refs/heads/main";
        for (scope, name) in [("a", nested), ("a/b", MAIN)] {
            cas(&c, &ns(scope), name, None, Some(A)).await;
        }
        drop(c);
        let c = open(&dir).await;
        let all = list_all_namespace_refs_with_conn(&c).await.unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].full_refname(), all[1].full_refname());
        assert_eq!(all[0].refname, nested);
        assert_eq!(all[1].namespace, ns("a/b"));
        assert_eq!(
            list_namespace_refs_for_with_conn(&c, &ns("a"))
                .await
                .unwrap(),
            all[..1]
        );
        assert_eq!(
            list_namespace_refs_page_with_conn(&c, Some(1), 1)
                .await
                .unwrap(),
            all[1..]
        );
    }

    #[tokio::test]
    async fn sqr07_real_cas_all_deleted_then_next() {
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir).await;
        let scope = ns("a");
        for n in 1..=22 {
            let name = format!("refs/heads/r{n}");
            cas(&c, &scope, &name, None, Some(A)).await;
            cas(&c, &scope, &name, Some(A), None).await;
        }
        drop(c);
        let c = open(&dir).await;
        assert_eq!(seq(&c).await, Some(22));
        assert!(
            list_all_namespace_refs_with_conn(&c)
                .await
                .unwrap()
                .is_empty()
        );
        cas(&c, &scope, MAIN, None, Some(A)).await;
        assert_eq!(
            list_namespace_refs_page_with_conn(&c, Some(22), 1)
                .await
                .unwrap()[0]
                .id,
            23
        );
    }

    #[tokio::test]
    async fn sqr325_protocol_ownership_and_legacy_inventory() {
        ISOLATED.scope((), ownership_and_legacy_inventory()).await;
    }

    async fn ownership_and_legacy_inventory() {
        let scope = ns("a");
        for kind in ["generic", "symbolic", "nested"] {
            let d = tempfile::tempdir().unwrap();
            let c = open(&d).await;
            let name = "refs/namespaces/b/refs/heads/main";
            let full = scope.qualify_ref(name);
            match kind {
                "generic" => {
                    let insert = format!(
                        "INSERT INTO generic_reference(name,target_oid) VALUES('{full}','{A}')"
                    );
                    sql(&c, &insert).await;
                }
                "symbolic" => {
                    let insert = format!(
                        "INSERT INTO symbolic_reference(name,target) VALUES('{full}','refs/heads/topic')"
                    );
                    sql(&c, &insert).await;
                }
                _ => cas(&c, &ns("a/b"), MAIN, None, Some(A)).await,
            }
            let before = qualified_inventory(&c).await.unwrap();
            let high = seq(&c).await;
            let r = upsert_namespace_ref_with_conn(&c, &scope, name, A).await;
            if candidate_enabled() {
                assert_eq!(r, Err(NamespaceError::Database(NAME_OCCUPIED.into())));
                assert_eq!(
                    cas_update_namespace_ref_with_conn(&c, &scope, name, None, Some(B)).await,
                    Err(NamespaceError::Database(NAME_OCCUPIED.into()))
                );
                let t = c.begin().await.unwrap();
                assert!(
                    cas_update_namespace_ref_in_txn(&t, &scope, name, None, Some(A))
                        .await
                        .is_err()
                );
                t.rollback().await.unwrap();
                drop(c);
                let c = open(&d).await;
                assert_eq!(qualified_inventory(&c).await.unwrap(), before);
                assert_eq!(seq(&c).await, high);
            } else {
                r.unwrap();
                let after = qualified_inventory(&c).await.unwrap();
                assert_eq!(after.len(), 2);
                assert!(after.contains(&before[0]));
                assert!(after.iter().any(
                    |v| matches!(v,QualifiedSource::Namespace(k,_,_) if k.components()==("a",name))
                ));
            }
        }
    }

    #[test]
    fn sqr325_protocol_rollback_error_is_terminal() {
        check_conflict_rollback(MAIN, Ok(())).unwrap();
        let cause = sea_orm::DbErr::Custom("SQLITE_BUSY".into());
        let error = check_conflict_rollback(MAIN, Err(cause)).unwrap_err();
        assert!(
            matches!(error, NamespaceError::Database(message) if message.contains(MAIN) && message.contains("SQLITE_BUSY") && !retryable_cas_error(&message))
        );
        assert!(retryable_cas_error("SQLITE_BUSY"));
    }

    #[tokio::test]
    async fn sqr325_protocol_sequence_and_rollback() {
        ISOLATED.scope((), sequence_and_rollback()).await;
    }

    async fn sequence_and_rollback() {
        let d = tempfile::tempdir().unwrap();
        let c = open(&d).await;
        let scope = ns("a");
        sql(&c,&format!("INSERT INTO namespace_reference(id,namespace,refname,target_oid) VALUES(7,'a','{MAIN}','{A}')")).await;
        sql(
            &c,
            "UPDATE sqlite_sequence SET seq=20 WHERE name='namespace_reference'",
        )
        .await;
        let mut prefixes = vec![];
        for n in 0..5 {
            match n {
                1 | 2 => {
                    upsert_namespace_ref_with_conn(&c, &scope, MAIN, if n == 1 { A } else { B })
                        .await
                        .unwrap()
                }
                3 => cas(&c, &scope, MAIN, Some(B), Some(A)).await,
                4 => assert!(matches!(
                    cas_update_namespace_ref_with_conn(&c, &scope, MAIN, Some(B), Some(B))
                        .await
                        .unwrap(),
                    NamespaceRefCasOutcome::Conflict { .. }
                )),
                _ => {}
            }
            prefixes.push([
                list_all_namespace_refs_with_conn(&c).await.unwrap()[0].id,
                seq(&c).await.unwrap(),
            ]);
        }
        let t = c.begin().await.unwrap();
        upsert_namespace_ref_with_conn(&t, &scope, MAIN, B)
            .await
            .unwrap();
        t.rollback().await.unwrap();
        cas(&c, &scope, MAIN, Some(A), None).await;
        drop(c);
        let c = open(&d).await;
        assert_eq!(seq(&c).await, Some(22));
        assert!(
            list_all_namespace_refs_with_conn(&c)
                .await
                .unwrap()
                .is_empty()
        );
        cas(&c, &scope, MAIN, None, Some(A)).await;
        prefixes.push([
            list_namespace_refs_page_with_conn(&c, Some(22), 1)
                .await
                .unwrap()[0]
                .id,
            seq(&c).await.unwrap(),
        ]);
        let f: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/sqr325_namespace.json"
        ))
        .unwrap();
        assert_eq!(serde_json::json!(prefixes), f["prefixes"]);
        sql(
            &c,
            "UPDATE sqlite_sequence SET seq=9223372036854775807 WHERE name='namespace_reference'",
        )
        .await;
        assert!(
            upsert_namespace_ref_with_conn(&c, &scope, MAIN, B)
                .await
                .is_err()
        );
        cas(&c, &scope, MAIN, Some(A), Some(B)).await;
        assert_eq!(seq(&c).await, Some(i64::MAX));
    }

    #[tokio::test]
    async fn sqr325_protocol_raw_three_way_and_exact_update() {
        let d = tempfile::tempdir().unwrap();
        let c = open(&d).await;
        let inner = "refs/namespaces/b/refs/heads/main";
        let scope = ns("a");
        let full = scope.qualify_ref(inner);
        cas(&c, &scope, inner, None, Some(A)).await;
        cas(&c, &ns("a/b"), MAIN, None, Some(A)).await;
        let insert =
            format!("INSERT INTO generic_reference(name,target_oid) VALUES('{full}','{A}')");
        sql(&c, &insert).await;
        let before = qualified_inventory(&c).await.unwrap();
        use libra_core::storage::git_store::NamespaceKey;
        let keys = NamespaceKey::owners(&full);
        assert_eq!(before.len(), 3);
        for (i, k) in keys.into_iter().enumerate() {
            assert!(before.contains(&QualifiedSource::Namespace(k, i as i64 + 1, A.into())));
        }
        assert!(before.contains(&QualifiedSource::Generic(full, A.into())));
        ISOLATED
            .scope((), async {
                upsert_namespace_ref_with_conn(&c, &scope, inner, B)
                    .await
                    .unwrap();
                cas(&c, &scope, inner, Some(B), None).await;
            })
            .await;
        assert_eq!(seq(&c).await, Some(3));
        assert_eq!(
            get_namespace_ref_with_conn(&c, &ns("a/b"), MAIN)
                .await
                .unwrap()
                .as_deref(),
            Some(A)
        );
        c.close().await.unwrap();
    }

    #[tokio::test]
    async fn sqr325_protocol_concurrent_splits() {
        ISOLATED
            .scope((), async {
                for use_cas in [true, false] {
                    if use_cas && !candidate_enabled() {
                        continue;
                    }
                    let d = tempfile::tempdir().unwrap();
                    let c = open(&d).await;
                    let c2 = open(&d).await;
                    let gate = tokio::sync::Barrier::new(2);
                    let write = |db: DatabaseConnection, k: GitNamespace, name: &'static str| {
                        let barrier = &gate;
                        async move {
                            barrier.wait().await;
                            if use_cas {
                                cas_update_namespace_ref_with_conn(&db, &k, name, None, Some(A))
                                    .await
                                    .map(|_| ())
                            } else {
                                upsert_namespace_ref_with_conn(&db, &k, name, A).await
                            }
                        }
                    };
                    let (a, b) = tokio::join!(
                        write(c, ns("a"), "refs/namespaces/b/refs/heads/main"),
                        write(c2, ns("a/b"), MAIN)
                    );
                    if !candidate_enabled() {
                        a.unwrap();
                        b.unwrap();
                        let c = open(&d).await;
                        assert_eq!(seq(&c).await, Some(2));
                        assert_eq!(qualified_inventory(&c).await.unwrap().len(), 2);
                        continue;
                    }
                    assert_ne!(a.is_ok(), b.is_ok());
                    let winner = if a.is_ok() { "a" } else { "a/b" };
                    assert_eq!(
                        a.and(b),
                        Err(NamespaceError::Database(NAME_OCCUPIED.into()))
                    );
                    let c = open(&d).await;
                    let rows = list_all_namespace_refs_with_conn(&c).await.unwrap();
                    assert_eq!(rows.len(), 1);
                    assert_eq!(rows[0].namespace, ns(winner));
                    assert_eq!(seq(&c).await, Some(1));
                }
            })
            .await;
    }

    #[tokio::test]
    async fn sqr325_protocol_stop_at_commit() {
        ISOLATED
            .scope((), async {
                const MODE: &str = "LIBRA_SQR325_STOP";
                if let Ok(side) = std::env::var(MODE) {
                    let path = std::env::current_dir().unwrap().join("libra.db");
                    assert!(!path.exists());
                    let c = create_database(path.to_str().unwrap()).await.unwrap();
                    let t = c.begin().await.unwrap();
                    upsert_namespace_ref_with_conn(&t, &ns("a"), MAIN, A)
                        .await
                        .unwrap();
                    if side == "after" {
                        t.commit().await.unwrap();
                    }
                    std::process::exit(73);
                }
                for side in ["before", "after"] {
                    let d = tempfile::tempdir().unwrap();
                    let status = std::process::Command::new(std::env::current_exe().unwrap())
                        .current_dir(d.path())
                        .args(["--exact", std::thread::current().name().unwrap()])
                        .env(MODE, side)
                        .status()
                        .unwrap();
                    assert_eq!(status.code(), Some(73));
                    assert!(d.path().join("libra.db").exists());
                    let c = open(&d).await;
                    assert_eq!(seq(&c).await, (side == "after").then_some(1));
                    assert_eq!(
                        get_namespace_ref_with_conn(&c, &ns("a"), MAIN)
                            .await
                            .unwrap(),
                        (side == "after").then(|| A.to_string())
                    );
                }
            })
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_namespace_is_unset() {
        assert_eq!(parse_namespace("").expect("empty string is valid"), None);
        assert_eq!(resolve_namespace(None, None).expect("unset is valid"), None);
        assert_eq!(
            resolve_namespace(None, Some("")).expect("empty env is valid"),
            None
        );
        assert_eq!(
            resolve_namespace(Some(""), None).expect("empty flag is valid"),
            None
        );
    }

    #[test]
    fn repeated_slashes_skip_empty() {
        let collapsed = parse_namespace("a//b")
            .expect("a//b should parse")
            .expect("a//b should be Some");
        let canonical = parse_namespace("a/b")
            .expect("a/b should parse")
            .expect("a/b should be Some");
        assert_eq!(collapsed, canonical);
        assert_eq!(collapsed.canonical_key(), "a/b");
        assert_eq!(
            collapsed.ref_prefix(),
            "refs/namespaces/a/refs/namespaces/b/"
        );

        let wrapped = parse_namespace("/a///b/")
            .expect("/a///b/ should parse")
            .expect("/a///b/ should be Some");
        assert_eq!(wrapped, canonical);
    }

    #[test]
    fn only_slashes_rejected() {
        assert!(parse_namespace("///").is_err());
        assert!(parse_namespace("/").is_err());
    }

    #[test]
    fn dot_rejected() {
        assert!(parse_namespace(".").is_err());
        assert!(parse_namespace("a/./b").is_err());
        assert!(parse_namespace(".hidden").is_err());
    }

    #[test]
    fn lock_rejected() {
        assert!(parse_namespace("foo.lock").is_err());
        assert!(parse_namespace("a/foo.lock/b").is_err());
    }

    #[test]
    fn traversal_rejected() {
        assert!(parse_namespace("a/../b").is_err());
        assert!(parse_namespace("..").is_err());
        assert!(parse_namespace("a..b").is_err());
    }

    #[test]
    fn flag_overrides_environment() {
        let overridden = resolve_namespace(Some("from-flag"), Some("from-env"))
            .expect("flag override should parse")
            .expect("flag override should be Some");
        assert_eq!(overridden.canonical_key(), "from-flag");
        assert_eq!(overridden.ref_prefix(), "refs/namespaces/from-flag/");

        // Explicit empty `--namespace=""` clears a non-empty `GIT_NAMESPACE`.
        assert_eq!(
            resolve_namespace(Some(""), Some("from-env")).expect("empty flag should clear env"),
            None
        );

        // When `--namespace` is absent, `GIT_NAMESPACE` is used.
        let from_env = resolve_namespace(None, Some("from-env"))
            .expect("env fallback should parse")
            .expect("env fallback should be Some");
        assert_eq!(from_env.canonical_key(), "from-env");
    }

    #[test]
    fn full_namespaced_refname_roundtrip() {
        let ns = parse_namespace("foo/bar")
            .expect("foo/bar")
            .expect("non-empty");
        let full = ns.qualify_ref("refs/heads/main");
        assert_eq!(
            full,
            "refs/namespaces/foo/refs/namespaces/bar/refs/heads/main"
        );
        let (parsed_ns, parsed_ref) = parse_full_namespaced_refname(&full)
            .expect("parse full")
            .expect("is namespaced");
        assert_eq!(parsed_ns, ns);
        assert_eq!(parsed_ref, "refs/heads/main");
        assert_eq!(
            parse_full_namespaced_refname("refs/heads/main").expect("non-namespaced"),
            None
        );
    }

    #[tokio::test]
    async fn rejects_mismatched_hash_kind_oids_in_sha1_and_sha256_repos() {
        let ns = parse_namespace("team/ci")
            .expect("parse namespace")
            .expect("non-empty");
        let sha1_oid = "a".repeat(40);
        let sha256_oid = "b".repeat(64);

        // SHA-1 repository (default when core.objectformat is unset): rejects 64-char OID.
        let sha1_dir = tempfile::tempdir().expect("sha1 tempdir");
        let sha1_conn = libra_core::internal::db::create_database(
            sha1_dir
                .path()
                .join("libra.db")
                .to_str()
                .expect("utf8 path"),
        )
        .await
        .expect("create sha1 repo db");

        let err_cas = cas_update_namespace_ref_with_conn(
            &sha1_conn,
            &ns,
            "refs/heads/main",
            None,
            Some(&sha256_oid),
        )
        .await
        .expect_err("64-char OID must be rejected in SHA-1 repo via CAS");
        assert!(
            matches!(err_cas, NamespaceError::InvalidTargetOid { ref oid, .. } if oid == &sha256_oid),
            "expected InvalidTargetOid, got {err_cas:?}"
        );

        let err_upsert =
            upsert_namespace_ref_with_conn(&sha1_conn, &ns, "refs/heads/main", &sha256_oid)
                .await
                .expect_err("64-char OID must be rejected in SHA-1 repo via upsert");
        assert!(
            matches!(err_upsert, NamespaceError::InvalidTargetOid { ref oid, .. } if oid == &sha256_oid),
            "expected InvalidTargetOid, got {err_upsert:?}"
        );
        assert_eq!(
            get_namespace_ref_with_conn(&sha1_conn, &ns, "refs/heads/main")
                .await
                .expect("read after rejected writes"),
            None,
            "rejected writes must leave namespace_reference untouched"
        );

        assert_eq!(
            cas_update_namespace_ref_with_conn(
                &sha1_conn,
                &ns,
                "refs/heads/main",
                None,
                Some(&sha1_oid),
            )
            .await
            .expect("40-char OID must succeed in SHA-1 repo"),
            NamespaceRefCasOutcome::Applied
        );

        // SHA-256 and BLAKE3 repositories: reject 40-char OID, accept 64-char OID.
        for format in ["sha256", "blake3"] {
            let dir = tempfile::tempdir().expect("tempdir");
            let conn = libra_core::internal::db::create_database(
                dir.path().join("libra.db").to_str().expect("utf8 path"),
            )
            .await
            .expect("create repo db");
            ConfigKv::set_with_conn(&conn, "core.objectformat", format, false)
                .await
                .expect("set core.objectformat");

            let err_cas = cas_update_namespace_ref_with_conn(
                &conn,
                &ns,
                "refs/heads/main",
                None,
                Some(&sha1_oid),
            )
            .await
            .expect_err("40-char OID must be rejected in 64-hex repo via CAS");
            assert!(
                matches!(err_cas, NamespaceError::InvalidTargetOid { ref oid, .. } if oid == &sha1_oid),
                "expected InvalidTargetOid for {format}, got {err_cas:?}"
            );

            let err_upsert =
                upsert_namespace_ref_with_conn(&conn, &ns, "refs/heads/main", &sha1_oid)
                    .await
                    .expect_err("40-char OID must be rejected in 64-hex repo via upsert");
            assert!(
                matches!(err_upsert, NamespaceError::InvalidTargetOid { ref oid, .. } if oid == &sha1_oid),
                "expected InvalidTargetOid for {format}, got {err_upsert:?}"
            );
            assert_eq!(
                get_namespace_ref_with_conn(&conn, &ns, "refs/heads/main")
                    .await
                    .expect("read after rejected writes"),
                None,
                "rejected writes must leave namespace_reference untouched for {format}"
            );

            assert_eq!(
                cas_update_namespace_ref_with_conn(
                    &conn,
                    &ns,
                    "refs/heads/main",
                    None,
                    Some(&sha256_oid),
                )
                .await
                .expect("64-char OID must succeed"),
                NamespaceRefCasOutcome::Applied
            );
            upsert_namespace_ref_with_conn(&conn, &ns, "refs/tags/v1", &sha256_oid)
                .await
                .expect("64-char OID upsert must succeed");
        }
    }

    #[tokio::test]
    async fn list_namespace_refs_page_paginates_cleanly_without_duplicates_or_skips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let conn = libra_core::internal::db::create_database(
            dir.path().join("libra.db").to_str().expect("utf8 path"),
        )
        .await
        .expect("create repo db");

        // Insert 7 refs across multiple namespaces so we can exercise exact-multiple,
        // non-multiple, single-row, and zero-limit page sizes.
        let mut expected_full_names = Vec::new();
        for idx in 0..7usize {
            let ns = parse_namespace(&format!("ns-{}/sub", idx % 3))
                .expect("parse ns")
                .expect("non-empty");
            let refname = format!("refs/heads/branch-{idx}");
            let oid = format!("{idx:040x}");
            upsert_namespace_ref_with_conn(&conn, &ns, &refname, &oid)
                .await
                .expect("insert namespace ref");
            expected_full_names.push((ns.qualify_ref(&refname), oid));
        }

        // `limit == 0` returns empty immediately.
        assert!(
            list_namespace_refs_page_with_conn(&conn, None, 0)
                .await
                .expect("zero limit page")
                .is_empty()
        );

        for page_size in [1u64, 2, 3, 7, 16] {
            let mut after_id: Option<i64> = None;
            let mut collected = Vec::new();
            let mut prev_id: Option<i64> = None;
            let mut pages = 0usize;
            loop {
                let page = list_namespace_refs_page_with_conn(&conn, after_id, page_size)
                    .await
                    .expect("fetch page");
                assert!(
                    page.len() as u64 <= page_size,
                    "page size {page_size} exceeded: {}",
                    page.len()
                );
                let Some(last) = page.last() else {
                    break;
                };
                pages += 1;
                let last_id = last.id;
                let page_len = page.len() as u64;
                for entry in page {
                    if let Some(prev) = prev_id {
                        assert!(
                            entry.id > prev,
                            "ids must strictly increase across pages: {} <= {}",
                            entry.id,
                            prev
                        );
                    }
                    prev_id = Some(entry.id);
                    collected.push((entry.full_refname(), entry.target_oid));
                }
                after_id = Some(last_id);
                if page_len < page_size {
                    break;
                }
            }
            assert_eq!(
                collected, expected_full_names,
                "page_size={page_size} must yield exact rows with zero duplicates/skips"
            );
            let expected_pages = 7usize.div_ceil(page_size as usize);
            assert_eq!(
                pages, expected_pages,
                "page count mismatch for page_size={page_size}"
            );
        }

        // Pre-migration database without `namespace_reference` table returns empty cleanly.
        conn.execute_raw(Statement::from_string(
            DbBackend::Sqlite,
            "DROP TABLE namespace_reference",
        ))
        .await
        .expect("drop namespace_reference");
        assert!(
            list_namespace_refs_page_with_conn(&conn, None, 10)
                .await
                .expect("missing table should return empty")
                .is_empty()
        );
    }
}
