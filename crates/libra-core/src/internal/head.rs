//! HEAD management backed by the database, supporting local and remote heads, detached states, and transaction-safe query/update helpers.

use std::time::Duration;

use git_internal::hash::{HashKind, ObjectHash};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DbErr, EntityTrait,
    QueryFilter,
};
use tokio::time::sleep;

use crate::internal::{
    branch::{Branch, BranchStoreError},
    config::ConfigKv,
    db::get_db_conn_instance,
    model::reference,
    worktree_scope::WorktreeScope,
};

#[derive(Debug, Clone)]
pub enum Head {
    Detached(ObjectHash),
    Branch(String),
}

/// Outcome of an atomic symbolic mutation on `refs/remotes/<remote>/HEAD` (`SY-03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteHeadSymbolicMutation {
    /// Symbolic remote HEAD row was created, updated, or deleted.
    Applied,
    /// Existing row is a direct (detached OID) remote HEAD and was left untouched.
    BlockedByDirect,
    /// No remote HEAD row existed (returned by delete).
    NotFound,
}

/*
 * =================================================================================
 * NOTE: Transaction Safety Pattern (`_with_conn`)
 * =================================================================================
 *
 * This module follows the `_with_conn` pattern for transaction safety.
 *
 * - Public functions (e.g., `get`, `update`) acquire a new database
 *   connection from the pool and are suitable for single, non-transactional operations.
 *
 * - `*_with_conn` variants (e.g., `get_with_conn`, `update_with_conn`)
 *   accept an existing connection or transaction handle (`&C where C: ConnectionTrait`).
 *
 * **WARNING**: To use these functions within a database transaction (e.g., inside
 * a `db.transaction(|txn| { ... })` block), you MUST call the `*_with_conn`
 * variant, passing the transaction handle `txn`. Calling a public version from
 * inside a transaction will try to acquire a second connection from the pool,
 * leading to a deadlock.
 *
 * Correct Usage (in a transaction): `Head::update_with_conn(txn, ...).await;`
 * Incorrect Usage (in a transaction): `Head::update(...).await;` // DEADLOCK!
 */

/// Parse a stored commit id AND verify it belongs to this repository's hash
/// algorithm.
///
/// A well-formed id of the wrong algorithm parses cleanly — the length is
/// valid for ITS kind — and only fails much later, as a panic inside object
/// loading. Every ref-read boundary funnels through here so none can be
/// updated without the check.
/// Parse a stored ref commit and validate it against the repository's hash
/// algorithm. `what` names the hash for the user — "detached HEAD commit
/// hash", not just "commit hash" — because the same helper serves the
/// local, linked-worktree, and remote HEAD boundaries and the message is
/// the only thing that tells them apart.
fn parse_ref_commit(raw: &str, ref_name: &str, what: &str) -> Result<ObjectHash, BranchStoreError> {
    parse_ref_commit_for_kind(raw, ref_name, what, git_internal::hash::get_hash_kind())
}

fn parse_ref_commit_for_kind(
    raw: &str,
    ref_name: &str,
    what: &str,
    repo_kind: HashKind,
) -> Result<ObjectHash, BranchStoreError> {
    // Parse under the repository's explicit kind. Wrong-length hex is then
    // re-parsed under the legacy length→kind map (40→sha1, 64→sha256) solely
    // so the diagnostic can say "is X but this repository uses Y" — matching
    // the pre-B3-08 FromStr contract without calling the banned production
    // FromStr path (blake3 is never inferred from length).
    match crate::internal::object_format::parse_hex_for_kind(repo_kind, raw) {
        Ok(commit) => Ok(commit),
        Err(primary) => {
            let inferred = match raw.len() {
                40 => crate::internal::object_format::parse_hex_for_kind(HashKind::Sha1, raw).ok(),
                64 => {
                    crate::internal::object_format::parse_hex_for_kind(HashKind::Sha256, raw).ok()
                }
                _ => None,
            };
            if let Some(commit) = inferred
                && commit.kind() != repo_kind
            {
                return Err(BranchStoreError::Corrupt {
                    name: ref_name.to_string(),
                    detail: format!(
                        "{what} is {:?} but this repository uses {:?}",
                        commit.kind(),
                        repo_kind
                    ),
                });
            }
            Err(BranchStoreError::Corrupt {
                name: ref_name.to_string(),
                detail: format!("invalid {what}: {primary}"),
            })
        }
    }
}

fn decode_local_head(
    head: reference::Model,
    repo_kind: HashKind,
) -> Result<Head, BranchStoreError> {
    match head.name {
        Some(name) if name.trim().is_empty() => Err(BranchStoreError::Corrupt {
            name: "HEAD".to_string(),
            detail: "symbolic HEAD branch name is empty".to_string(),
        }),
        Some(name) => Ok(Head::Branch(name)),
        None => {
            let commit = head.commit.ok_or_else(|| BranchStoreError::Corrupt {
                name: "HEAD".to_string(),
                detail: "detached HEAD is missing commit hash".to_string(),
            })?;
            parse_ref_commit_for_kind(&commit, "HEAD", "detached HEAD commit hash", repo_kind)
                .map(Head::Detached)
        }
    }
}

async fn repository_hash_kind_with_conn<C: ConnectionTrait>(
    db: &C,
) -> Result<HashKind, BranchStoreError> {
    let entry = ConfigKv::get_with_conn(db, "core.objectformat")
        .await
        .map_err(|error| {
            BranchStoreError::Query(format!(
                "failed to read core.objectformat for HEAD: {error:#}"
            ))
        })?;
    let value = entry
        .as_ref()
        .map(|entry| entry.value.as_str())
        .unwrap_or("sha1");
    crate::internal::object_format::parse_config_value(value).map_err(|_| {
        BranchStoreError::Corrupt {
            name: "core.objectformat".to_string(),
            detail: format!(
                "unsupported repository object format '{value}'; expected 'sha1', 'sha256', or 'blake3'"
            ),
        }
    })
}

impl Head {
    const SQLITE_BUSY_MAX_RETRIES: usize = 15;
    const SQLITE_BUSY_RETRY_BASE_MS: u64 = 100;

    fn is_sqlite_busy(err: &DbErr) -> bool {
        let message = err.to_string();
        message.contains("database is locked") || message.contains("database schema is locked")
    }

    /// This scope's HEAD row, or an actionable error when it has none.
    ///
    /// W0 §C.4.1/C.13: for a linked worktree whose identity the registry does
    /// not know, "HEAD reference is missing from storage" describes a corrupt
    /// repository — which this is not. Name the actual fault and the repair
    /// route, so the first thing the user sees after a damaged `worktree_id`
    /// is not an error implying their objects are gone.
    async fn query_local_head_result_with_conn<C>(
        db: &C,
    ) -> Result<reference::Model, BranchStoreError>
    where
        C: ConnectionTrait,
    {
        if let Some(model) = Self::query_local_head_rows_with_conn(db).await? {
            return Ok(model);
        }
        // `current()`, NOT `for_request()`, and deliberately: `worktree add`
        // seeds the NEW worktree's HEAD by entering its directory, so this must
        // follow the cwd. Answering with the invoking worktree's pinned scope
        // leaves the new worktree with no HEAD row at all — every command in it
        // then fails `LBR-REPO-002`. Worktree-local ADVISORY state (sequencer,
        // dirty, layer, sparse) uses `for_request()`; HEAD is the exception
        // because a command legitimately writes another scope's row.
        let scope = crate::internal::worktree_scope::WorktreeScope::current();
        let detail = match scope.worktree_id() {
            Some(id)
                if crate::internal::worktree_registry::registry_knows_linked_worktree(id)
                    == Some(false) =>
            {
                format!(
                    "this linked worktree's identity '{id}' is not in the worktree registry, so \
                     it has no HEAD of its own — run `libra worktree repair --confirm` from \
                     the main worktree to restore it"
                )
            }
            _ => "HEAD reference is missing from storage".to_string(),
        };
        Err(BranchStoreError::Corrupt {
            name: "HEAD".to_string(),
            detail,
        })
    }

    /// This scope's HEAD row, or `Ok(None)` when it genuinely has none.
    ///
    /// An ABSENT row and an AMBIGUOUS one are different answers: the write
    /// seam inserts for the first and must abort on the second. They used to
    /// share `Err(Corrupt)`, which is how "two HEAD rows for this scope"
    /// became "you have none" and then a third row.
    async fn query_local_head_rows_with_conn<C>(
        db: &C,
    ) -> Result<Option<reference::Model>, BranchStoreError>
    where
        C: ConnectionTrait,
    {
        // lore.md 2.1: scope HEAD to the CURRENT worktree (ambient, cwd-derived
        // like `path::index()`). None = main (worktree_id IS NULL); a linked
        // worktree resolves ONLY its own HEAD row, so every caller — public AND
        // `_with_conn` (commit/switch/reset/reflog inside a txn) — reads the
        // same worktree's HEAD and can never leak the main worktree's.
        // Part C §C.4.1: resolve the scope through the single `WorktreeScope`
        // value object rather than re-interpreting a bare `Option<String>` —
        // `worktree_id()` encodes the `reference` table's convention that main
        // is spelled NULL, so a linked worktree can never alias onto main.
        // `current()`, NOT `for_request()`, and deliberately: `worktree add`
        // seeds the NEW worktree's HEAD by entering its directory, so this must
        // follow the cwd. Answering with the invoking worktree's pinned scope
        // leaves the new worktree with no HEAD row at all — every command in it
        // then fails `LBR-REPO-002`. Worktree-local ADVISORY state (sequencer,
        // dirty, layer, sparse) uses `for_request()`; HEAD is the exception
        // because a command legitimately writes another scope's row.
        let scope = crate::internal::worktree_scope::WorktreeScope::current();
        Self::query_local_head_rows_for_scope_with_conn(db, &scope).await
    }

    async fn query_local_head_rows_for_scope_with_conn<C: ConnectionTrait>(
        db: &C,
        scope: &WorktreeScope,
    ) -> Result<Option<reference::Model>, BranchStoreError> {
        let worktree_id = scope.worktree_id().map(str::to_string);
        for attempt in 0..=Self::SQLITE_BUSY_MAX_RETRIES {
            let mut query = reference::Entity::find()
                .filter(reference::Column::Kind.eq(reference::ConfigKind::Head))
                .filter(reference::Column::Remote.is_null());
            query = match &worktree_id {
                Some(id) => query.filter(reference::Column::WorktreeId.eq(id.clone())),
                None => query.filter(reference::Column::WorktreeId.is_null()),
            };
            // ADR-0714-08: read up to TWO rows, not one. `.one()` resolves a
            // duplicate scope by returning whichever row SQLite hands back
            // first, so a repository that predates migration 2026072901's
            // unique index would silently operate on an arbitrary HEAD — and
            // the next ref write would move that one. An ambiguous scope is
            // never resolved by guessing.
            match query.all(db).await {
                Ok(rows) if rows.len() > 1 => {
                    return Err(BranchStoreError::Corrupt {
                        name: "HEAD".to_string(),
                        detail: match &worktree_id {
                            Some(id) => format!(
                                "more than one HEAD row exists for worktree '{id}', so which \
                                 one this worktree is on cannot be determined; inspect the \
                                 duplicates and remove the row that does not belong to it"
                            ),
                            None => "more than one HEAD row exists for the main worktree, so \
                                     which one it is on cannot be determined; inspect the \
                                     duplicates and remove the row that does not belong to it"
                                .to_string(),
                        },
                    });
                }
                Ok(mut rows) if !rows.is_empty() => return Ok(Some(rows.remove(0))),
                Ok(_) => return Ok(None),
                Err(err)
                    if Self::is_sqlite_busy(&err) && attempt < Self::SQLITE_BUSY_MAX_RETRIES =>
                {
                    sleep(Duration::from_millis(
                        Self::SQLITE_BUSY_RETRY_BASE_MS * (attempt as u64 + 1),
                    ))
                    .await;
                }
                Err(err) => return Err(BranchStoreError::Query(err.to_string())),
            }
        }

        Err(BranchStoreError::Query(
            "failed to query HEAD after SQLite busy retries; retry when the repository is idle"
                .to_string(),
        ))
    }

    async fn query_remote_head_with_conn<C>(
        db: &C,
        remote: &str,
    ) -> Result<Option<reference::Model>, BranchStoreError>
    where
        C: ConnectionTrait,
    {
        Self::query_remote_head_with_conn_retries(
            db,
            remote,
            Self::SQLITE_BUSY_MAX_RETRIES,
            Self::SQLITE_BUSY_RETRY_BASE_MS,
        )
        .await
    }

    async fn query_remote_head_with_conn_retries<C>(
        db: &C,
        remote: &str,
        max_retries: usize,
        retry_base_ms: u64,
    ) -> Result<Option<reference::Model>, BranchStoreError>
    where
        C: ConnectionTrait,
    {
        let ref_name = format!("refs/remotes/{remote}/HEAD");
        for attempt in 0..=max_retries {
            match reference::Entity::find()
                .filter(reference::Column::Kind.eq(reference::ConfigKind::Head))
                .filter(reference::Column::Remote.eq(remote))
                .all(db)
                .await
            {
                Ok(rows) if rows.len() > 1 => {
                    return Err(BranchStoreError::Corrupt {
                        name: ref_name,
                        detail: format!(
                            "more than one remote HEAD row exists for remote '{remote}'; inspect \
                             the duplicates and remove the extra rows"
                        ),
                    });
                }
                Ok(mut rows) if !rows.is_empty() => return Ok(Some(rows.remove(0))),
                Ok(_) => return Ok(None),
                Err(err) if Self::is_sqlite_busy(&err) && attempt < max_retries => {
                    sleep(Duration::from_millis(retry_base_ms * (attempt as u64 + 1))).await;
                }
                Err(err) if Self::is_sqlite_busy(&err) => {
                    return Err(BranchStoreError::Query(format!(
                        "failed to query remote HEAD for '{remote}' after SQLite busy retries: \
                         {err}"
                    )));
                }
                Err(err) => {
                    return Err(BranchStoreError::Query(format!(
                        "failed to query remote HEAD for '{remote}': {err}"
                    )));
                }
            }
        }

        Err(BranchStoreError::Query(format!(
            "failed to query remote HEAD for '{remote}' after SQLite busy retries; retry when \
             the repository is idle"
        )))
    }

    pub async fn current_with_conn<C>(db: &C) -> Head
    where
        C: ConnectionTrait,
    {
        // INVARIANT: HEAD is always either a branch reference or a detached
        // commit whose hash is a valid 40-char hex string stored by Libra's
        // own write path. A failure here means the SQLite `reference` table
        // is corrupt (HEAD row exists but lacks both a name and a parseable
        // commit hash). The Result-returning `current_result_with_conn`
        // siblings surface this case as `BranchStoreError::Corrupt` for
        // callers that want graceful handling; lossy callers panic.
        Self::current_result_with_conn(db)
            .await
            .expect("HEAD row in reference table is corrupt")
    }

    pub async fn current() -> Head {
        match crate::storage::runtime::detect_current_repo_backend() {
            Ok(crate::storage::StorageBackendKind::Redb) => {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .expect("failed to open redb GitStore for HEAD");
                Self::current_result_with_store(store.as_ref())
                    .await
                    .expect("HEAD row in redb store is corrupt")
            }
            Ok(crate::storage::StorageBackendKind::Sqlite) => {
                let db_conn = get_db_conn_instance().await;
                Self::current_with_conn(&db_conn).await
            }
            Err(err) => {
                panic!("failed to detect repository storage backend for HEAD: {err}");
            }
        }
    }

    pub async fn current_result_with_store(
        store: &dyn crate::storage::GitStore,
    ) -> Result<Head, BranchStoreError> {
        let scope = WorktreeScope::current();
        Self::current_for_scope_result_with_store(store, &scope).await
    }

    pub async fn current_for_scope_result_with_store(
        store: &dyn crate::storage::GitStore,
        scope: &WorktreeScope,
    ) -> Result<Head, BranchStoreError> {
        let key = crate::storage::RefKey::LocalHead {
            worktree_id: scope.worktree_id().map(ToOwned::to_owned),
        };
        let target = store
            .get_ref(&key)
            .await
            .map_err(|err| BranchStoreError::Query(err.to_string()))?
            .ok_or_else(|| {
                let detail = match scope.worktree_id() {
                    Some(id)
                        if crate::internal::worktree_registry::registry_knows_linked_worktree(
                            id,
                        ) == Some(false) =>
                    {
                        format!(
                            "this linked worktree's identity '{id}' is not in the worktree registry, so \
                             it has no HEAD of its own — run `libra worktree repair --confirm` from \
                             the main worktree to restore it"
                        )
                    }
                    _ => format!(
                        "HEAD reference is missing from storage for worktree '{}'; restore this worktree's HEAD reference before retrying",
                        scope.worktree_id().unwrap_or("main")
                    ),
                };
                BranchStoreError::Corrupt {
                    name: "HEAD".to_string(),
                    detail,
                }
            })?;
        match target {
            crate::storage::RefTarget::Symbolic(name) => {
                if name.trim().is_empty() {
                    return Err(BranchStoreError::Corrupt {
                        name: "HEAD".to_string(),
                        detail: "symbolic HEAD branch name is empty".to_string(),
                    });
                }
                Ok(Head::Branch(name))
            }
            crate::storage::RefTarget::Direct(commit) => {
                parse_ref_commit(&commit, "HEAD", "detached HEAD commit hash").map(Head::Detached)
            }
        }
    }

    pub async fn remote_current_result_with_store(
        store: &dyn crate::storage::GitStore,
        remote: &str,
    ) -> Result<Option<Head>, BranchStoreError> {
        let key = crate::storage::RefKey::RemoteHead {
            remote: remote.to_string(),
        };
        let Some(target) = store
            .get_ref(&key)
            .await
            .map_err(|err| BranchStoreError::Query(err.to_string()))?
        else {
            return Ok(None);
        };
        match target {
            crate::storage::RefTarget::Symbolic(name) if name.trim().is_empty() => {
                Err(BranchStoreError::Corrupt {
                    name: format!("refs/remotes/{remote}/HEAD"),
                    detail: "symbolic remote HEAD branch name is empty".to_string(),
                })
            }
            crate::storage::RefTarget::Symbolic(name) => Ok(Some(Head::Branch(name))),
            crate::storage::RefTarget::Direct(commit) => {
                let parsed = parse_ref_commit(
                    &commit,
                    &format!("refs/remotes/{remote}/HEAD"),
                    "detached remote HEAD commit hash",
                )?;
                Ok(Some(Head::Detached(parsed)))
            }
        }
    }

    pub async fn remote_current_with_store(
        store: &dyn crate::storage::GitStore,
        remote: &str,
    ) -> Option<Head> {
        Self::remote_current_result_with_store(store, remote)
            .await
            .ok()
            .flatten()
    }

    pub async fn current_commit_for_scope_result_with_store(
        store: &dyn crate::storage::GitStore,
        scope: &WorktreeScope,
    ) -> Result<Option<ObjectHash>, BranchStoreError> {
        match Self::current_for_scope_result_with_store(store, scope).await? {
            Head::Branch(name) => {
                // A local branch may itself be named `refs/...`.
                let local_name = name.strip_prefix("refs/heads/").unwrap_or(&name);
                let local_ref = format!("refs/heads/{local_name}");
                let mut candidates = vec![local_ref.clone()];
                if name.starts_with("refs/") && name != local_ref {
                    candidates.push(name);
                }
                let symbolic_targets: std::collections::HashMap<String, String> = store
                    .list_symbolic_refs(scope.worktree_id())
                    .await
                    .map_err(|err| BranchStoreError::Query(err.to_string()))?
                    .into_iter()
                    .collect();
                for mut current in candidates {
                    let mut visited = std::collections::HashSet::new();
                    for _ in 0..32 {
                        if !visited.insert(current.clone()) {
                            break;
                        }
                        if let Some(target) = symbolic_targets.get(&current) {
                            current = target.clone();
                            continue;
                        }
                        let Some(branch_name) = current.strip_prefix("refs/heads/") else {
                            break;
                        };
                        if let Some(branch) =
                            Branch::find_branch_result_with_store(store, branch_name, None).await?
                        {
                            return Ok(Some(branch.commit));
                        }
                        break;
                    }
                }
                Ok(None)
            }
            Head::Detached(commit_hash) => Ok(Some(commit_hash)),
        }
    }

    pub async fn current_commit_result_with_store(
        store: &dyn crate::storage::GitStore,
    ) -> Result<Option<ObjectHash>, BranchStoreError> {
        let scope = WorktreeScope::current();
        Self::current_commit_for_scope_result_with_store(store, &scope).await
    }

    pub async fn branch_checked_out_elsewhere_result_with_store(
        store: &dyn crate::storage::GitStore,
        branch: &str,
    ) -> Result<Option<String>, BranchStoreError> {
        let scope = WorktreeScope::current();
        Self::branch_checked_out_elsewhere_for_scope_result_with_store(store, branch, &scope).await
    }

    pub async fn branch_checked_out_anywhere_result_with_store(
        store: &dyn crate::storage::GitStore,
        branch: &str,
    ) -> Result<Option<String>, BranchStoreError> {
        let heads = store
            .list_all_local_heads()
            .await
            .map_err(|err| BranchStoreError::Query(err.to_string()))?;
        for rec in heads {
            if rec.target == crate::storage::RefTarget::Symbolic(branch.to_string()) {
                return Ok(Some(rec.key.worktree_id().unwrap_or("(main)").to_string()));
            }
        }
        Ok(None)
    }

    pub async fn branch_checked_out_elsewhere_for_scope_result_with_store(
        store: &dyn crate::storage::GitStore,
        branch: &str,
        scope: &WorktreeScope,
    ) -> Result<Option<String>, BranchStoreError> {
        let own = scope.worktree_id();
        let heads = store
            .list_all_local_heads()
            .await
            .map_err(|err| BranchStoreError::Query(err.to_string()))?;
        for rec in heads {
            if rec.key.worktree_id() != own
                && rec.target == crate::storage::RefTarget::Symbolic(branch.to_string())
            {
                return Ok(Some(rec.key.worktree_id().unwrap_or("(main)").to_string()));
            }
        }
        Ok(None)
    }

    /// Fail-closed probe over EVERY worktree (including the current one) for an
    /// active `bisect_state` row whose `orig_head_name` matches `branch`
    /// (`GIC-07` / `TC-0233` / `t3200#95`).
    pub async fn branch_used_by_bisect_anywhere_result_with_store(
        store: &dyn crate::storage::GitStateStore,
        branch: &str,
    ) -> Result<Option<String>, BranchStoreError> {
        let states = store
            .list_bisect_states()
            .await
            .map_err(|err| BranchStoreError::Query(err.to_string()))?;
        for rec in states {
            if rec.orig_head_name.as_deref() == Some(branch) {
                return Ok(Some(if rec.worktree_id.is_empty() {
                    "(main)".to_string()
                } else {
                    rec.worktree_id
                }));
            }
        }
        Ok(None)
    }

    /// Fail-closed probe over worktrees OTHER than `scope` for an active
    /// `bisect_state` row whose `orig_head_name` matches `branch`.
    pub async fn branch_used_by_bisect_elsewhere_for_scope_result_with_store(
        store: &dyn crate::storage::GitStateStore,
        branch: &str,
        scope: &WorktreeScope,
    ) -> Result<Option<String>, BranchStoreError> {
        let own = scope.storage_key();
        let states = store
            .list_bisect_states()
            .await
            .map_err(|err| BranchStoreError::Query(err.to_string()))?;
        for rec in states {
            if rec.worktree_id != own && rec.orig_head_name.as_deref() == Some(branch) {
                return Ok(Some(if rec.worktree_id.is_empty() {
                    "(main)".to_string()
                } else {
                    rec.worktree_id
                }));
            }
        }
        Ok(None)
    }

    /// Fail-closed probe for whether `scope` itself holds an active bisect
    /// session whose `orig_head_name` matches `branch`.
    pub async fn branch_used_by_bisect_in_scope_result_with_store(
        store: &dyn crate::storage::GitStateStore,
        branch: &str,
        scope: &WorktreeScope,
    ) -> Result<bool, BranchStoreError> {
        let rec = store
            .get_bisect_state(scope.storage_key())
            .await
            .map_err(|err| BranchStoreError::Query(err.to_string()))?;
        Ok(rec
            .as_ref()
            .is_some_and(|state| state.orig_head_name.as_deref() == Some(branch)))
    }

    pub async fn update_for_scope_result_with_store(
        store: &dyn crate::storage::GitStore,
        new_head: Self,
        remote: Option<&str>,
        scope: &WorktreeScope,
    ) -> Result<(), BranchStoreError> {
        if remote.is_none()
            && let Head::Branch(ref branch_name) = new_head
            && let Some(other) = Self::branch_checked_out_elsewhere_for_scope_result_with_store(
                store,
                branch_name,
                scope,
            )
            .await?
        {
            return Err(BranchStoreError::CheckedOutElsewhere {
                name: branch_name.clone(),
                worktree: other,
            });
        }
        let key = match remote {
            Some(r) => crate::storage::RefKey::RemoteHead {
                remote: r.to_string(),
            },
            None => crate::storage::RefKey::LocalHead {
                worktree_id: scope.worktree_id().map(ToOwned::to_owned),
            },
        };
        let target = match new_head {
            Head::Branch(name) => crate::storage::RefTarget::Symbolic(name),
            Head::Detached(oid) => crate::storage::RefTarget::Direct(oid.to_string()),
        };
        for _ in 0..8 {
            let current = store
                .get_ref(&key)
                .await
                .map_err(|err| BranchStoreError::Query(err.to_string()))?;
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
            "failed to update HEAD in store after CAS retries".to_string(),
        ))
    }

    pub async fn update_result_with_store(
        store: &dyn crate::storage::GitStore,
        new_head: Self,
        remote: Option<&str>,
    ) -> Result<(), BranchStoreError> {
        let scope = WorktreeScope::current();
        Self::update_for_scope_result_with_store(store, new_head, remote, &scope).await
    }

    pub async fn delete_remote_head_with_store(
        store: &dyn crate::storage::GitStore,
        remote: &str,
    ) -> Result<(), BranchStoreError> {
        let key = crate::storage::RefKey::RemoteHead {
            remote: remote.to_string(),
        };
        for _ in 0..8 {
            let current = store
                .get_ref(&key)
                .await
                .map_err(|err| BranchStoreError::Query(err.to_string()))?;
            if current.is_none() {
                return Ok(());
            }
            match store
                .update_ref_cas(&key, current.as_ref(), None, &[])
                .await
                .map_err(|err| BranchStoreError::Query(err.to_string()))?
            {
                crate::storage::RefCasOutcome::Applied { .. } => return Ok(()),
                crate::storage::RefCasOutcome::CasConflict { .. } => continue,
            }
        }
        Err(BranchStoreError::Query(
            "failed to delete remote HEAD after CAS retries".to_string(),
        ))
    }

    pub async fn current_result_with_conn<C>(db: &C) -> Result<Head, BranchStoreError>
    where
        C: ConnectionTrait,
    {
        let head = Self::query_local_head_result_with_conn(db).await?;
        decode_local_head(head, git_internal::hash::get_hash_kind())
    }

    /// Read one explicitly scoped HEAD from this connection, independent of cwd and hash TLS.
    pub async fn current_for_scope_result_with_conn<C: ConnectionTrait>(
        db: &C,
        scope: &WorktreeScope,
    ) -> Result<Head, BranchStoreError> {
        let head = Self::query_local_head_rows_for_scope_with_conn(db, scope)
            .await?
            .ok_or_else(|| BranchStoreError::Corrupt {
                name: "HEAD".to_string(),
                detail: format!(
                    "HEAD reference is missing from storage for worktree '{}'; restore this worktree's HEAD reference before retrying",
                    scope.worktree_id().unwrap_or("main")
                )})?;
        let repo_kind = repository_hash_kind_with_conn(db).await?;
        decode_local_head(head, repo_kind)
    }

    pub async fn current_result() -> Result<Head, BranchStoreError> {
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| BranchStoreError::Query(err.to_string()))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db_conn = get_db_conn_instance().await;
                Self::current_result_with_conn(&db_conn).await
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                Self::current_result_with_store(store.as_ref()).await
            }
        }
    }

    /// Resolve the HEAD of a SPECIFIC worktree scope (not the ambient cwd
    /// scope): `None` = the main worktree (`worktree_id IS NULL`), `Some(id)` =
    /// a linked worktree. Returns the resolved [`Head`] and its commit hash
    /// (the branch tip, or the detached commit). `Ok(None)` when that scope has
    /// no HEAD row (e.g. a legacy-symlink worktree) so callers can render
    /// deterministically without mislabeling another worktree's HEAD (Part C
    /// §C.3.3 `worktree list --porcelain` per-worktree HEAD).
    pub async fn head_for_worktree_scope(
        worktree_id: Option<&str>,
    ) -> Result<Option<(Head, Option<ObjectHash>)>, BranchStoreError> {
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| BranchStoreError::Query(err.to_string()))?
        {
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                let key = crate::storage::RefKey::LocalHead {
                    worktree_id: worktree_id.map(ToOwned::to_owned),
                };
                let Some(target) = store
                    .get_ref(&key)
                    .await
                    .map_err(|err| BranchStoreError::Query(err.to_string()))?
                else {
                    return Ok(None);
                };
                match target {
                    crate::storage::RefTarget::Symbolic(name) => {
                        let commit =
                            Branch::find_branch_result_with_store(store.as_ref(), &name, None)
                                .await
                                .ok()
                                .flatten()
                                .map(|b| b.commit);
                        Ok(Some((Head::Branch(name), commit)))
                    }
                    crate::storage::RefTarget::Direct(commit_hash) => {
                        let commit = parse_ref_commit(
                            commit_hash.as_str(),
                            "HEAD",
                            "detached HEAD commit hash",
                        )?;
                        Ok(Some((Head::Detached(commit), Some(commit))))
                    }
                }
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                let mut query = reference::Entity::find()
                    .filter(reference::Column::Kind.eq(reference::ConfigKind::Head))
                    .filter(reference::Column::Remote.is_null());
                query = match worktree_id {
                    Some(id) => query.filter(reference::Column::WorktreeId.eq(id.to_string())),
                    None => query.filter(reference::Column::WorktreeId.is_null()),
                };
                let Some(model) = query
                    .one(&db)
                    .await
                    .map_err(|err| BranchStoreError::Query(err.to_string()))?
                else {
                    return Ok(None);
                };
                match model.name {
                    Some(name) => {
                        // Branch HEAD: resolve the branch tip commit (shared refs).
                        let commit = Branch::find_branch_result(&name, None)
                            .await
                            .ok()
                            .flatten()
                            .map(|b| b.commit);
                        Ok(Some((Head::Branch(name), commit)))
                    }
                    None => {
                        let commit_hash =
                            model.commit.ok_or_else(|| BranchStoreError::Corrupt {
                                name: "HEAD".to_string(),
                                detail: "detached HEAD is missing commit hash".to_string(),
                            })?;
                        let commit = parse_ref_commit(
                            commit_hash.as_str(),
                            "HEAD",
                            "detached HEAD commit hash",
                        )?;
                        Ok(Some((Head::Detached(commit), Some(commit))))
                    }
                }
            }
        }
    }

    pub async fn remote_current_with_conn<C>(db: &C, remote: &str) -> Option<Head>
    where
        C: ConnectionTrait,
    {
        // INVARIANT: like `current_with_conn`, this fails the process when
        // the persisted remote HEAD row is corrupt (no name and no parseable
        // commit hash). Callers that want graceful handling should use
        // `remote_current_result_with_conn`.
        Self::remote_current_result_with_conn(db, remote)
            .await
            .expect("remote HEAD row in reference table is corrupt")
    }

    /// Pool-acquiring counterpart of [`Head::remote_current_result_with_conn`].
    pub async fn remote_current_result(remote: &str) -> Result<Option<Head>, BranchStoreError> {
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| BranchStoreError::Query(err.to_string()))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db_conn = get_db_conn_instance().await;
                Self::remote_current_result_with_conn(&db_conn, remote).await
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                Self::remote_current_result_with_store(store.as_ref(), remote).await
            }
        }
    }

    /// List ALL remote HEAD rows (`kind = Head AND remote IS NOT NULL`) across
    /// every remote present in the ref store (configured or unconfigured),
    /// returning `(remote_name, Head)` sorted by remote name (`RBT-02`, `RBT-03`, `RBT-06`).
    pub async fn list_all_remote_heads_result_with_conn<C>(
        db: &C,
    ) -> Result<Vec<(String, Head)>, BranchStoreError>
    where
        C: ConnectionTrait,
    {
        let rows = reference::Entity::find()
            .filter(reference::Column::Kind.eq(reference::ConfigKind::Head))
            .filter(reference::Column::Remote.is_not_null())
            .all(db)
            .await
            .map_err(|err| BranchStoreError::Query(err.to_string()))?;
        let mut out = Vec::with_capacity(rows.len());
        for head in rows {
            let Some(remote) = head.remote else {
                continue;
            };
            let decoded = match head.name {
                Some(name) if name.trim().is_empty() => {
                    return Err(BranchStoreError::Corrupt {
                        name: format!("refs/remotes/{remote}/HEAD"),
                        detail: "symbolic remote HEAD branch name is empty".to_string(),
                    });
                }
                Some(name) => Head::Branch(name),
                None => {
                    let commit_hash = head.commit.ok_or_else(|| BranchStoreError::Corrupt {
                        name: format!("refs/remotes/{remote}/HEAD"),
                        detail: "detached remote HEAD is missing commit hash".to_string(),
                    })?;
                    let commit_hash = parse_ref_commit(
                        commit_hash.as_str(),
                        &format!("refs/remotes/{remote}/HEAD"),
                        "detached remote HEAD commit hash",
                    )?;
                    Head::Detached(commit_hash)
                }
            };
            out.push((remote, decoded));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    /// List ALL remote HEAD rows across every remote from a [`crate::storage::GitStore`].
    pub async fn list_all_remote_heads_result_with_store(
        store: &dyn crate::storage::GitStore,
    ) -> Result<Vec<(String, Head)>, BranchStoreError> {
        let records = store
            .list_refs(None)
            .await
            .map_err(|err| BranchStoreError::Query(err.to_string()))?;
        let mut out = Vec::new();
        for rec in records {
            let crate::storage::RefKey::RemoteHead { remote } = rec.key else {
                continue;
            };
            let decoded = match rec.target {
                crate::storage::RefTarget::Symbolic(name) if name.trim().is_empty() => {
                    return Err(BranchStoreError::Corrupt {
                        name: format!("refs/remotes/{remote}/HEAD"),
                        detail: "symbolic remote HEAD branch name is empty".to_string(),
                    });
                }
                crate::storage::RefTarget::Symbolic(name) => Head::Branch(name),
                crate::storage::RefTarget::Direct(commit_hash) => {
                    let commit_hash = parse_ref_commit(
                        commit_hash.as_str(),
                        &format!("refs/remotes/{remote}/HEAD"),
                        "detached remote HEAD commit hash",
                    )?;
                    Head::Detached(commit_hash)
                }
            };
            out.push((remote, decoded));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    /// List ALL remote HEAD rows across every remote (configured or
    /// unconfigured) across both SQLite and Redb.
    pub async fn list_all_remote_heads_result() -> Result<Vec<(String, Head)>, BranchStoreError> {
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| BranchStoreError::Query(err.to_string()))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db_conn = get_db_conn_instance().await;
                Self::list_all_remote_heads_result_with_conn(&db_conn).await
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                Self::list_all_remote_heads_result_with_store(store.as_ref()).await
            }
        }
    }

    pub async fn remote_current_result_with_conn<C>(
        db: &C,
        remote: &str,
    ) -> Result<Option<Head>, BranchStoreError>
    where
        C: ConnectionTrait,
    {
        let Some(head) = Self::query_remote_head_with_conn(db, remote).await? else {
            return Ok(None);
        };
        match head.name {
            Some(name) if name.trim().is_empty() => Err(BranchStoreError::Corrupt {
                name: format!("refs/remotes/{remote}/HEAD"),
                detail: "symbolic remote HEAD branch name is empty".to_string(),
            }),
            Some(name) => Ok(Some(Head::Branch(name))),
            None => {
                let commit_hash = head.commit.ok_or_else(|| BranchStoreError::Corrupt {
                    name: format!("refs/remotes/{remote}/HEAD"),
                    detail: "detached remote HEAD is missing commit hash".to_string(),
                })?;
                let commit_hash = parse_ref_commit(
                    commit_hash.as_str(),
                    &format!("refs/remotes/{remote}/HEAD"),
                    "detached remote HEAD commit hash",
                )?;
                Ok(Some(Head::Detached(commit_hash)))
            }
        }
    }

    pub async fn remote_current(remote: &str) -> Option<Head> {
        match crate::storage::runtime::detect_current_repo_backend() {
            Ok(crate::storage::StorageBackendKind::Redb) => {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .expect("failed to open redb GitStore for remote HEAD");
                Self::remote_current_result_with_store(store.as_ref(), remote)
                    .await
                    .expect("remote HEAD row in redb store is corrupt")
            }
            Ok(crate::storage::StorageBackendKind::Sqlite) => {
                let db_conn = get_db_conn_instance().await;
                Self::remote_current_with_conn(&db_conn, remote).await
            }
            Err(err) => {
                tracing::error!(
                    remote,
                    error = %err,
                    "failed to detect repository storage backend for remote HEAD"
                );
                None
            }
        }
    }

    /// Resolve HEAD to its current commit hash.
    ///
    /// Returns `Ok(None)` when HEAD is an **unborn branch** — i.e. HEAD points
    /// to a branch name that has no row in the reference table yet.  This is the
    /// normal state after `libra init` before the first commit, and mirrors
    /// Git's semantics (HEAD → refs/heads/main, but the ref file does not
    /// exist).  It is **not** corruption; callers should treat `None` as
    /// "no commits yet" (e.g. use a zero OID for reflog entries).
    ///
    /// Actual storage failures (DB query errors, corrupt data) are surfaced as
    /// `Err(BranchStoreError)`.
    pub async fn current_commit_result_with_conn<C>(
        db: &C,
    ) -> Result<Option<ObjectHash>, BranchStoreError>
    where
        C: ConnectionTrait,
    {
        match Self::current_result_with_conn(db).await? {
            Head::Branch(name) => {
                // A local branch may itself be named `refs/...`.
                let local_name = name.strip_prefix("refs/heads/").unwrap_or(&name);
                let local_ref = format!("refs/heads/{local_name}");
                if let Some(commit) =
                    Branch::resolve_full_ref_oid_result_with_conn(db, &local_ref).await?
                {
                    return Ok(Some(commit));
                }
                if name.starts_with("refs/") && name != local_ref {
                    Branch::resolve_full_ref_oid_result_with_conn(db, &name).await
                } else {
                    Ok(None)
                }
            }
            Head::Detached(commit_hash) => Ok(Some(commit_hash)),
        }
    }

    pub async fn current_commit_result() -> Result<Option<ObjectHash>, BranchStoreError> {
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| BranchStoreError::Query(err.to_string()))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db_conn = get_db_conn_instance().await;
                Self::current_commit_result_with_conn(&db_conn).await
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                Self::current_commit_result_with_store(store.as_ref()).await
            }
        }
    }

    /// Lossy compatibility wrapper. Prefer `current_commit_result_with_conn`
    /// in production paths so storage failures are not downgraded to `None`.
    pub async fn current_commit_with_conn<C>(db: &C) -> Option<ObjectHash>
    where
        C: ConnectionTrait,
    {
        match Self::current_commit_result_with_conn(db).await {
            Ok(commit) => commit,
            Err(error) => {
                tracing::error!("failed to resolve HEAD commit: {error}");
                None
            }
        }
    }

    /// Lossy compatibility wrapper. Prefer `current_commit_result` in
    /// production paths so storage failures are not downgraded to `None`.
    pub async fn current_commit() -> Option<ObjectHash> {
        match Self::current_commit_result().await {
            Ok(commit) => commit,
            Err(error) => {
                tracing::error!("failed to resolve HEAD commit: {error}");
                None
            }
        }
    }

    pub async fn update_result_with_conn<C>(
        db: &C,
        new_head: Self,
        remote: Option<&str>,
    ) -> Result<(), BranchStoreError>
    where
        C: ConnectionTrait,
    {
        let scope = WorktreeScope::current();
        Self::update_for_scope_result_with_conn(db, new_head, remote, &scope).await
    }

    /// Write a local HEAD for an explicitly pinned worktree. Restore has a
    /// pinned request even when its caller's cwd belongs to another worktree.
    /// The existing `update_result_with_conn` keeps its ambient-cwd contract.
    pub async fn update_for_scope_result_with_conn<C>(
        db: &C,
        new_head: Self,
        remote: Option<&str>,
        scope: &WorktreeScope,
    ) -> Result<(), BranchStoreError>
    where
        C: ConnectionTrait,
    {
        // §C.4.4: attaching THIS worktree's HEAD to a branch another worktree
        // already has checked out creates the duplicate checkout Libra
        // categorically refuses. The check lives at the seam, on the caller's
        // connection, because the call sites that pre-flighted it — `switch`,
        // `checkout`, `symbolic-ref`, `stash branch`, `worktree add` — each
        // did so in a SEPARATE transaction from the write, leaving a window
        // for the other worktree to attach in between.
        if remote.is_none()
            && let Head::Branch(branch_name) = &new_head
            && let Some(other) = Self::branch_checked_out_elsewhere_for_scope_result_with_conn(
                db,
                branch_name,
                scope,
            )
            .await
            .map_err(|error| BranchStoreError::Query(error.to_string()))?
        {
            return Err(BranchStoreError::CheckedOutElsewhere {
                name: branch_name.clone(),
                worktree: other,
            });
        }
        for attempt in 0..=Self::SQLITE_BUSY_MAX_RETRIES {
            let head = match remote {
                Some(remote) => Self::query_remote_head_with_conn(db, remote).await?,
                // lore.md 2.1: a linked worktree has no HEAD row until first
                // seeded — a missing per-worktree HEAD falls to the INSERT
                // branch (which tags the row with the current worktree id)
                // rather than erroring.
                // A genuinely ABSENT row falls to the INSERT branch. A
                // CORRUPT or AMBIGUOUS one must not: swallowing
                // `Corrupt` here turned "this scope has two HEAD rows and I
                // cannot tell which is yours" into "you have none", and
                // inserted a third.
                None => Self::query_local_head_rows_for_scope_with_conn(db, scope).await?,
            };

            let write_result = match head {
                Some(head) => {
                    // update
                    let mut head: reference::ActiveModel = head.into();
                    if remote.is_some() {
                        head.remote = Set(remote.map(|s| s.to_owned()));
                    }
                    match &new_head {
                        Head::Detached(commit_hash) => {
                            head.commit = Set(Some(commit_hash.to_string()));
                            head.name = Set(None);
                        }
                        Head::Branch(branch_name) => {
                            head.name = Set(Some(branch_name.clone()));
                            head.commit = Set(None);
                        }
                    }
                    head.update(db).await.map(|_| ())
                }
                None => {
                    let mut head = reference::ActiveModel {
                        kind: Set(reference::ConfigKind::Head),
                        ..Default::default()
                    };
                    if remote.is_some() {
                        head.remote = Set(remote.map(|s| s.to_owned()));
                    } else {
                        // lore.md 2.1: a NEW local HEAD row is tagged with the
                        // current worktree id (NULL for main) so it is private
                        // to this worktree.
                        head.worktree_id = Set(scope.worktree_id().map(str::to_string));
                    }
                    match &new_head {
                        Head::Detached(commit_hash) => {
                            head.commit = Set(Some(commit_hash.to_string()));
                        }
                        Head::Branch(branch_name) => {
                            head.name = Set(Some(branch_name.clone()));
                        }
                    }
                    head.save(db).await.map(|_| ())
                }
            };

            match write_result {
                Ok(()) => return Ok(()),
                Err(err)
                    if Self::is_sqlite_busy(&err) && attempt < Self::SQLITE_BUSY_MAX_RETRIES =>
                {
                    sleep(Duration::from_millis(
                        Self::SQLITE_BUSY_RETRY_BASE_MS * (attempt as u64 + 1),
                    ))
                    .await;
                }
                Err(err) => return Err(BranchStoreError::Query(err.to_string())),
            }
        }

        Err(BranchStoreError::Query(
            "failed to update HEAD reference after sqlite busy retries".to_string(),
        ))
    }

    /// lore.md 2.1: the worktree id (if any) OTHER than the current one that
    /// currently has `branch` checked out as HEAD. Branches are SHARED across
    /// worktrees, so two worktrees on one branch would both move the same
    /// pointer — `switch`/`checkout` use this to refuse (git parity).
    /// Result-returning probe over EVERY scope (including the caller's):
    /// which worktree, if any, has `branch` checked out. Recovery paths use
    /// this so a query failure FAILS CLOSED instead of reading as
    /// "not attached anywhere" (the infallible probe below folds errors
    /// into an empty result, which is fine for its advisory callers but
    /// not before a destructive ref delete).
    pub async fn branch_checked_out_anywhere_result(
        branch: &str,
    ) -> Result<Option<String>, sea_orm::DbErr> {
        if crate::utils::util::fault_injected("branch-attach-probe") {
            return Err(sea_orm::DbErr::Custom(
                "injected branch-attach probe fault".to_string(),
            ));
        }
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| sea_orm::DbErr::Custom(err.to_string()))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                let rows = reference::Entity::find()
                    .filter(reference::Column::Kind.eq(reference::ConfigKind::Head))
                    .filter(reference::Column::Remote.is_null())
                    .filter(reference::Column::Name.eq(branch))
                    .all(&db)
                    .await?;
                Ok(rows
                    .into_iter()
                    .next()
                    .map(|row| row.worktree_id.unwrap_or_else(|| "(main)".to_string())))
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .map_err(|err| sea_orm::DbErr::Custom(err.to_string()))?;
                Self::branch_checked_out_anywhere_result_with_store(store.as_ref(), branch)
                    .await
                    .map_err(|err| sea_orm::DbErr::Custom(err.to_string()))
            }
        }
    }

    // §C.4.4: the fail-OPEN convenience wrapper that used to live here is
    // GONE. Documenting that destructive writers "MUST" use the fallible
    // variant did not stop nine of them from using this one, because the
    // infallible signature is the more convenient of the two at every call
    // site. Deleting it makes the safe choice the only choice.

    /// Fail-CLOSED cross-worktree checkout probe: a query failure is an
    /// error the caller must surface, never "nobody has it checked out".
    pub async fn branch_checked_out_elsewhere_result(
        branch: &str,
    ) -> Result<Option<String>, sea_orm::DbErr> {
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| sea_orm::DbErr::Custom(err.to_string()))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                Self::branch_checked_out_elsewhere_result_with_conn(&db, branch).await
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .map_err(|err| sea_orm::DbErr::Custom(err.to_string()))?;
                let scope = WorktreeScope::current();
                Self::branch_checked_out_elsewhere_for_scope_result_with_store(
                    store.as_ref(),
                    branch,
                    &scope,
                )
                .await
                .map_err(|err| sea_orm::DbErr::Custom(err.to_string()))
            }
        }
    }

    /// Transaction-safe form of [`Self::branch_checked_out_elsewhere_result`].
    ///
    /// A ref writer that already holds a write transaction MUST use this. The
    /// public form opens the pooled connection, which on SQLite blocks behind
    /// the caller's own open write — the probe and the write deadlock each
    /// other. Running on the caller's connection also makes the check and the
    /// ref update atomic, which is the point: a probe committed separately
    /// could be stale by the time the write lands.
    pub async fn branch_checked_out_elsewhere_result_with_conn<C>(
        db: &C,
        branch: &str,
    ) -> Result<Option<String>, sea_orm::DbErr>
    where
        C: ConnectionTrait,
    {
        let scope = WorktreeScope::current();
        Self::branch_checked_out_elsewhere_for_scope_result_with_conn(db, branch, &scope).await
    }

    /// Fail-closed branch occupancy check relative to one explicitly pinned
    /// worktree. Recovery must not infer its scope from the caller's cwd.
    pub async fn branch_checked_out_elsewhere_for_scope_result_with_conn<C>(
        db: &C,
        branch: &str,
        scope: &WorktreeScope,
    ) -> Result<Option<String>, sea_orm::DbErr>
    where
        C: ConnectionTrait,
    {
        let current = scope.worktree_id().map(str::to_string);
        let rows = reference::Entity::find()
            .filter(reference::Column::Kind.eq(reference::ConfigKind::Head))
            .filter(reference::Column::Remote.is_null())
            .filter(reference::Column::Name.eq(branch))
            .all(db)
            .await?;
        Ok(rows
            .into_iter()
            .find(|row| row.worktree_id != current)
            .map(|row| row.worktree_id.unwrap_or_else(|| "(main)".to_string())))
    }

    /// Fail-closed probe over EVERY worktree (including the caller's) for an
    /// active `bisect_state` row whose `orig_head_name` matches `branch`
    /// (`GIC-07` / `TC-0233` / `t3200#95`).
    pub async fn branch_used_by_bisect_anywhere_result(
        branch: &str,
    ) -> Result<Option<String>, sea_orm::DbErr> {
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| sea_orm::DbErr::Custom(err.to_string()))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                Self::branch_used_by_bisect_anywhere_result_with_conn(&db, branch).await
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_state_store_read_only()
                    .await
                    .map_err(|err| sea_orm::DbErr::Custom(err.to_string()))?;
                Self::branch_used_by_bisect_anywhere_result_with_store(store.as_ref(), branch)
                    .await
                    .map_err(|err| sea_orm::DbErr::Custom(err.to_string()))
            }
        }
    }

    /// Transaction-safe SQLite probe over EVERY worktree for an active
    /// `bisect_state` row whose `orig_head_name` matches `branch`.
    ///
    /// Fails closed on any database error (including a missing `bisect_state`
    /// table from incomplete migration or DB corruption), matching Redb.
    pub async fn branch_used_by_bisect_anywhere_result_with_conn<C>(
        db: &C,
        branch: &str,
    ) -> Result<Option<String>, sea_orm::DbErr>
    where
        C: ConnectionTrait,
    {
        let stmt = sea_orm::Statement::from_sql_and_values(
            sea_orm::DbBackend::Sqlite,
            "SELECT worktree_id FROM bisect_state WHERE orig_head_name = ? ORDER BY worktree_id ASC LIMIT 1",
            [branch.into()],
        );
        match db.query_one_raw(stmt).await? {
            Some(row) => {
                let worktree_id: String = row.try_get_by_index(0)?;
                Ok(Some(if worktree_id.is_empty() {
                    "(main)".to_string()
                } else {
                    worktree_id
                }))
            }
            None => Ok(None),
        }
    }

    /// Transaction-safe SQLite probe over worktrees OTHER than `scope` for an
    /// active `bisect_state` row whose `orig_head_name` matches `branch`.
    ///
    /// Fails closed on any database error (including a missing `bisect_state`
    /// table from incomplete migration or DB corruption), matching Redb.
    pub async fn branch_used_by_bisect_elsewhere_for_scope_result_with_conn<C>(
        db: &C,
        branch: &str,
        scope: &WorktreeScope,
    ) -> Result<Option<String>, sea_orm::DbErr>
    where
        C: ConnectionTrait,
    {
        let stmt = sea_orm::Statement::from_sql_and_values(
            sea_orm::DbBackend::Sqlite,
            "SELECT worktree_id FROM bisect_state WHERE orig_head_name = ? AND worktree_id <> ? ORDER BY worktree_id ASC LIMIT 1",
            [branch.into(), scope.storage_key().into()],
        );
        match db.query_one_raw(stmt).await? {
            Some(row) => {
                let worktree_id: String = row.try_get_by_index(0)?;
                Ok(Some(if worktree_id.is_empty() {
                    "(main)".to_string()
                } else {
                    worktree_id
                }))
            }
            None => Ok(None),
        }
    }

    /// Transaction-safe SQLite probe for whether `scope` itself holds an active
    /// bisect session whose `orig_head_name` matches `branch`.
    ///
    /// Fails closed on any database error (including a missing `bisect_state`
    /// table from incomplete migration or DB corruption), matching Redb.
    pub async fn branch_used_by_bisect_in_scope_result_with_conn<C>(
        db: &C,
        branch: &str,
        scope: &WorktreeScope,
    ) -> Result<bool, sea_orm::DbErr>
    where
        C: ConnectionTrait,
    {
        let stmt = sea_orm::Statement::from_sql_and_values(
            sea_orm::DbBackend::Sqlite,
            "SELECT 1 FROM bisect_state WHERE orig_head_name = ? AND worktree_id = ? LIMIT 1",
            [branch.into(), scope.storage_key().into()],
        );
        Ok(db.query_one_raw(stmt).await?.is_some())
    }

    /// Deprecated shim retained ONLY for call sites that have already
    /// decided a HEAD write failure is not their problem.
    ///
    /// There are none left in production code, and there should not be: this
    /// swallowed the error, so a command whose HEAD update failed still
    /// committed the work around it and reported success — a repository left
    /// pointing at the wrong commit, silently. Use
    /// [`Head::update_result_with_conn`].
    #[cfg(any(test, feature = "test-support"))]
    pub async fn update_with_conn<C>(db: &C, new_head: Self, remote: Option<&str>)
    where
        C: ConnectionTrait,
    {
        if let Err(error) = Self::update_result_with_conn(db, new_head, remote).await {
            tracing::error!(
                remote = ?remote,
                error = %error,
                "Failed to update HEAD reference"
            );
        }
    }

    /// Must NOT be called from within an active transaction (it acquires its
    /// own pooled connection — see the `_with_conn` contract in `branch.rs`).
    pub async fn update_result(
        new_head: Self,
        remote: Option<&str>,
    ) -> Result<(), BranchStoreError> {
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| BranchStoreError::Query(err.to_string()))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db_conn = get_db_conn_instance().await;
                let txn = crate::internal::db::begin_write_transaction(&db_conn)
                    .await
                    .map_err(|e| BranchStoreError::Query(e.to_string()))?;
                Self::update_result_with_conn(&txn, new_head, remote).await?;
                txn.commit()
                    .await
                    .map_err(|e| BranchStoreError::Query(e.to_string()))
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_write()
                    .await
                    .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                Self::update_result_with_store(store.as_ref(), new_head, remote).await
            }
        }
    }

    /// Delete the persisted remote HEAD row (`refs/remotes/<remote>/HEAD`) on
    /// the caller's connection/transaction using the fallible remote HEAD
    /// query. Returns `Ok(true)` if a row was deleted, `Ok(false)` when no row
    /// existed, and `Err(...)` on duplicate rows, SQLite busy exhaustion, or
    /// any database error.
    pub async fn delete_remote_head_with_conn<C>(
        db: &C,
        remote: &str,
    ) -> Result<bool, BranchStoreError>
    where
        C: ConnectionTrait,
    {
        for attempt in 0..=Self::SQLITE_BUSY_MAX_RETRIES {
            let Some(head) = Self::query_remote_head_with_conn(db, remote).await? else {
                return Ok(false);
            };
            let active: reference::ActiveModel = head.into();
            match active.delete(db).await {
                Ok(_) => return Ok(true),
                Err(err)
                    if Self::is_sqlite_busy(&err) && attempt < Self::SQLITE_BUSY_MAX_RETRIES =>
                {
                    sleep(Duration::from_millis(
                        Self::SQLITE_BUSY_RETRY_BASE_MS * (attempt as u64 + 1),
                    ))
                    .await;
                }
                Err(err) => {
                    return Err(BranchStoreError::Query(format!(
                        "failed to delete remote HEAD for '{remote}': {err}"
                    )));
                }
            }
        }

        Err(BranchStoreError::Query(format!(
            "failed to delete remote HEAD for '{remote}' after SQLite busy retries"
        )))
    }

    /// Delete the persisted remote HEAD row (`refs/remotes/<remote>/HEAD`).
    pub async fn delete_remote_head(remote: &str) -> Result<(), BranchStoreError> {
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| BranchStoreError::Query(err.to_string()))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db_conn = get_db_conn_instance().await;
                let txn = crate::internal::db::begin_write_transaction(&db_conn)
                    .await
                    .map_err(|e| BranchStoreError::Query(e.to_string()))?;
                Self::delete_remote_head_with_conn(&txn, remote).await?;
                txn.commit()
                    .await
                    .map_err(|e| BranchStoreError::Query(e.to_string()))
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_write()
                    .await
                    .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                Self::delete_remote_head_with_store(store.as_ref(), remote).await
            }
        }
    }

    /// Atomically create or update a symbolic `refs/remotes/<remote>/HEAD` row
    /// on the caller's connection/transaction (`SY-03`).
    ///
    /// If `refs/remotes/<remote>/HEAD` already exists as a direct (detached OID)
    /// row, returns `Ok(RemoteHeadSymbolicMutation::BlockedByDirect)` without
    /// modifying the row.
    pub async fn set_symbolic_remote_head_with_conn<C>(
        db: &C,
        remote: &str,
        branch: &str,
    ) -> Result<RemoteHeadSymbolicMutation, BranchStoreError>
    where
        C: ConnectionTrait,
    {
        if let Some(Head::Detached(_)) = Self::remote_current_result_with_conn(db, remote).await? {
            return Ok(RemoteHeadSymbolicMutation::BlockedByDirect);
        }
        Self::update_result_with_conn(db, Head::Branch(branch.to_string()), Some(remote)).await?;
        Ok(RemoteHeadSymbolicMutation::Applied)
    }

    /// Atomically delete a symbolic `refs/remotes/<remote>/HEAD` row on the
    /// caller's connection/transaction (`SY-03`).
    ///
    /// Returns `NotFound` when no row exists, `BlockedByDirect` when a direct
    /// (detached OID) row exists (leaving it untouched), and `Applied` when a
    /// symbolic row was deleted.
    pub async fn delete_symbolic_remote_head_with_conn<C>(
        db: &C,
        remote: &str,
    ) -> Result<RemoteHeadSymbolicMutation, BranchStoreError>
    where
        C: ConnectionTrait,
    {
        match Self::remote_current_result_with_conn(db, remote).await? {
            None => Ok(RemoteHeadSymbolicMutation::NotFound),
            Some(Head::Detached(_)) => Ok(RemoteHeadSymbolicMutation::BlockedByDirect),
            Some(Head::Branch(_)) => {
                let deleted = Self::delete_remote_head_with_conn(db, remote).await?;
                if deleted {
                    Ok(RemoteHeadSymbolicMutation::Applied)
                } else {
                    Ok(RemoteHeadSymbolicMutation::NotFound)
                }
            }
        }
    }

    /// Dual-backend atomic symbolic set for `refs/remotes/<remote>/HEAD` (`SY-03`).
    pub async fn set_symbolic_remote_head(
        remote: &str,
        branch: &str,
    ) -> Result<RemoteHeadSymbolicMutation, BranchStoreError> {
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| BranchStoreError::Query(err.to_string()))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db_conn = get_db_conn_instance().await;
                let txn = crate::internal::db::begin_write_transaction(&db_conn)
                    .await
                    .map_err(|e| BranchStoreError::Query(e.to_string()))?;
                let outcome = Self::set_symbolic_remote_head_with_conn(&txn, remote, branch).await;
                match outcome {
                    Ok(RemoteHeadSymbolicMutation::Applied) => {
                        txn.commit()
                            .await
                            .map_err(|e| BranchStoreError::Query(e.to_string()))?;
                        Ok(RemoteHeadSymbolicMutation::Applied)
                    }
                    Ok(other) => {
                        let _ = txn.rollback().await;
                        Ok(other)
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
                        .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                    let git_path =
                        crate::storage::runtime::resolve_repo_git_redb_path(&storage_dir)
                            .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                    let store = crate::storage::RedbGitStore::open_read_write(&git_path)
                        .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                    let outcome = store
                        .set_symbolic_remote_head_atomic(remote, branch)
                        .await
                        .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                    Ok(match outcome {
                        crate::storage::git_store::redb::RedbRemoteHeadSymbolicOutcome::Applied => {
                            RemoteHeadSymbolicMutation::Applied
                        }
                        crate::storage::git_store::redb::RedbRemoteHeadSymbolicOutcome::BlockedByDirect => {
                            RemoteHeadSymbolicMutation::BlockedByDirect
                        }
                        crate::storage::git_store::redb::RedbRemoteHeadSymbolicOutcome::NotFound => {
                            RemoteHeadSymbolicMutation::NotFound
                        }
                    })
                }
                #[cfg(not(feature = "storage-redb"))]
                {
                    Err(BranchStoreError::Query(
                        "redb backend requires the `storage-redb` feature".to_string(),
                    ))
                }
            }
        }
    }

    /// Dual-backend atomic symbolic delete for `refs/remotes/<remote>/HEAD` (`SY-03`).
    pub async fn delete_symbolic_remote_head(
        remote: &str,
    ) -> Result<RemoteHeadSymbolicMutation, BranchStoreError> {
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| BranchStoreError::Query(err.to_string()))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db_conn = get_db_conn_instance().await;
                let txn = crate::internal::db::begin_write_transaction(&db_conn)
                    .await
                    .map_err(|e| BranchStoreError::Query(e.to_string()))?;
                let outcome = Self::delete_symbolic_remote_head_with_conn(&txn, remote).await;
                match outcome {
                    Ok(RemoteHeadSymbolicMutation::Applied) => {
                        txn.commit()
                            .await
                            .map_err(|e| BranchStoreError::Query(e.to_string()))?;
                        Ok(RemoteHeadSymbolicMutation::Applied)
                    }
                    Ok(other) => {
                        let _ = txn.rollback().await;
                        Ok(other)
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
                        .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                    let git_path =
                        crate::storage::runtime::resolve_repo_git_redb_path(&storage_dir)
                            .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                    let store = crate::storage::RedbGitStore::open_read_write(&git_path)
                        .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                    let outcome = store
                        .delete_symbolic_remote_head_atomic(remote)
                        .await
                        .map_err(|err| BranchStoreError::Query(err.to_string()))?;
                    Ok(match outcome {
                        crate::storage::git_store::redb::RedbRemoteHeadSymbolicOutcome::Applied => {
                            RemoteHeadSymbolicMutation::Applied
                        }
                        crate::storage::git_store::redb::RedbRemoteHeadSymbolicOutcome::BlockedByDirect => {
                            RemoteHeadSymbolicMutation::BlockedByDirect
                        }
                        crate::storage::git_store::redb::RedbRemoteHeadSymbolicOutcome::NotFound => {
                            RemoteHeadSymbolicMutation::NotFound
                        }
                    })
                }
                #[cfg(not(feature = "storage-redb"))]
                {
                    Err(BranchStoreError::Query(
                        "redb backend requires the `storage-redb` feature".to_string(),
                    ))
                }
            }
        }
    }

    // HEAD is unique, update if exists, insert if not
    pub async fn update(new_head: Self, remote: Option<&str>) {
        // Routed through the transactional form so the infallible entry point
        // is not the one that skips the §C.4.4 atomicity the fallible one has.
        if let Err(error) = Self::update_result(new_head, remote).await {
            tracing::error!(
                remote = ?remote,
                error = %error,
                "Failed to update HEAD reference"
            );
        }
    }
}

#[cfg(test)]
mod scoped_tests;

#[cfg(test)]
mod tests {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use serial_test::serial;
    use tempfile::tempdir;

    use super::*;
    #[cfg(feature = "storage-sqlite")]
    use crate::utils::test;
    use crate::utils::test::ChangeDirGuard;

    #[cfg(feature = "storage-sqlite")]
    #[tokio::test]
    #[serial(cwd, env)]
    async fn current_commit_result_with_conn_returns_corrupt_when_head_row_missing() {
        let repo = tempdir().unwrap();
        test::setup_with_new_libra_in(repo.path()).await;
        let _guard = ChangeDirGuard::new(repo.path());

        let db = get_db_conn_instance().await;
        reference::Entity::delete_many()
            .filter(reference::Column::Kind.eq(reference::ConfigKind::Head))
            .filter(reference::Column::Remote.is_null())
            .exec(&db)
            .await
            .unwrap();

        let error = Head::current_commit_result_with_conn(&db)
            .await
            .expect_err("missing HEAD row should surface as corruption");
        assert!(matches!(error, BranchStoreError::Corrupt { .. }));
        assert!(
            error.to_string().contains("HEAD reference is missing"),
            "unexpected error: {error}"
        );
    }

    #[cfg(feature = "storage-sqlite")]
    #[tokio::test]
    #[serial(cwd, env)]
    async fn current_commit_result_with_conn_returns_corrupt_for_invalid_detached_hash() {
        let repo = tempdir().unwrap();
        test::setup_with_new_libra_in(repo.path()).await;
        let _guard = ChangeDirGuard::new(repo.path());

        let db = get_db_conn_instance().await;
        let head = reference::Entity::find()
            .filter(reference::Column::Kind.eq(reference::ConfigKind::Head))
            .filter(reference::Column::Remote.is_null())
            .one(&db)
            .await
            .unwrap()
            .expect("expected HEAD row");
        let mut head: reference::ActiveModel = head.into();
        head.name = Set(None);
        head.commit = Set(Some("not-a-valid-hash".to_string()));
        head.update(&db).await.unwrap();

        let error = Head::current_commit_result_with_conn(&db)
            .await
            .expect_err("invalid detached HEAD hash should surface as corruption");
        assert!(matches!(error, BranchStoreError::Corrupt { .. }));
        assert!(
            error
                .to_string()
                .contains("invalid detached HEAD commit hash"),
            "unexpected error: {error}"
        );
    }

    /// Regression for v0.17.238: when no row exists for the requested remote
    /// HEAD, `remote_current_result_with_conn` returns `Ok(None)` rather
    /// than producing a `BranchStoreError`. This mirrors the historical
    /// behavior of the lossy `remote_current_with_conn` (which returned
    /// `Option::None`) and lets callers cleanly distinguish "no remote HEAD
    /// recorded" from "remote HEAD is corrupt".
    #[cfg(feature = "storage-sqlite")]
    #[tokio::test]
    #[serial(cwd, env)]
    async fn remote_current_result_with_conn_returns_none_for_unknown_remote() {
        let repo = tempdir().unwrap();
        test::setup_with_new_libra_in(repo.path()).await;
        let _guard = ChangeDirGuard::new(repo.path());

        let db = get_db_conn_instance().await;
        let result = Head::remote_current_result_with_conn(&db, "no-such-remote")
            .await
            .expect("unknown remote should not surface as error");
        assert!(
            result.is_none(),
            "expected Ok(None) for unrecorded remote HEAD, got {result:?}"
        );
    }

    /// Regression for v0.17.238: a remote HEAD row that is detached
    /// (`name = NULL`) but whose stored commit hash is unparseable must
    /// surface as `BranchStoreError::Corrupt`. Before v0.17.238 the lossy
    /// `remote_current_with_conn` would panic via `crate::internal::object_format::parse_repo_oid(...).unwrap()`.
    /// The error message names the canonical refspec
    /// (`refs/remotes/<remote>/HEAD`) so operators can locate the bad row.
    #[cfg(feature = "storage-sqlite")]
    #[tokio::test]
    #[serial(cwd, env)]
    async fn remote_current_result_with_conn_returns_corrupt_for_invalid_detached_hash() {
        let repo = tempdir().unwrap();
        test::setup_with_new_libra_in(repo.path()).await;
        let _guard = ChangeDirGuard::new(repo.path());

        let db = get_db_conn_instance().await;
        let remote = "origin";
        let row = reference::ActiveModel {
            kind: Set(reference::ConfigKind::Head),
            remote: Set(Some(remote.to_string())),
            name: Set(None),
            commit: Set(Some("not-a-valid-hash".to_string())),
            ..Default::default()
        };
        reference::Entity::insert(row).exec(&db).await.unwrap();

        let error = Head::remote_current_result_with_conn(&db, remote)
            .await
            .expect_err("invalid remote HEAD hash should surface as corruption");
        assert!(matches!(error, BranchStoreError::Corrupt { .. }));
        let msg = error.to_string();
        assert!(
            msg.contains("invalid detached remote HEAD commit hash"),
            "unexpected error: {msg}"
        );
        assert!(
            msg.contains(&format!("refs/remotes/{remote}/HEAD")),
            "error should name the canonical refspec: {msg}"
        );
    }

    /// Regression for v0.17.238: the lossy `Head::current_with_conn` must
    /// panic with the INVARIANT message `"HEAD row in reference table is
    /// corrupt"` when the underlying `current_result_with_conn` returns
    /// `Err(BranchStoreError::Corrupt { .. })`. This pins the panic
    /// message contract so a future refactor of the Result-returning
    /// helper cannot silently drift the lossy variant's diagnostic output.
    #[cfg(feature = "storage-sqlite")]
    #[tokio::test]
    #[serial(cwd, env)]
    #[should_panic(expected = "HEAD row in reference table is corrupt")]
    async fn current_with_conn_panics_with_invariant_message_when_head_corrupt() {
        let repo = tempdir().unwrap();
        test::setup_with_new_libra_in(repo.path()).await;
        let _guard = ChangeDirGuard::new(repo.path());

        let db = get_db_conn_instance().await;
        reference::Entity::delete_many()
            .filter(reference::Column::Kind.eq(reference::ConfigKind::Head))
            .filter(reference::Column::Remote.is_null())
            .exec(&db)
            .await
            .unwrap();

        let _ = Head::current_with_conn(&db).await;
    }

    /// Regression for v0.17.238 (parallel to `current_with_conn_panics_*`):
    /// the lossy `Head::remote_current_with_conn` must panic with the
    /// INVARIANT message `"remote HEAD row in reference table is corrupt"`
    /// when its Result-returning sibling surfaces a
    /// `BranchStoreError::Corrupt { .. }`. Insert a detached remote HEAD
    /// row whose stored commit hash is unparseable, then call the lossy
    /// variant.
    #[cfg(feature = "storage-sqlite")]
    #[tokio::test]
    #[serial(cwd, env)]
    #[should_panic(expected = "remote HEAD row in reference table is corrupt")]
    async fn remote_current_with_conn_panics_with_invariant_message_when_remote_head_corrupt() {
        let repo = tempdir().unwrap();
        test::setup_with_new_libra_in(repo.path()).await;
        let _guard = ChangeDirGuard::new(repo.path());

        let db = get_db_conn_instance().await;
        let remote = "origin";
        let row = reference::ActiveModel {
            kind: Set(reference::ConfigKind::Head),
            remote: Set(Some(remote.to_string())),
            name: Set(None),
            commit: Set(Some("not-a-valid-hash".to_string())),
            ..Default::default()
        };
        reference::Entity::insert(row).exec(&db).await.unwrap();

        let _ = Head::remote_current_with_conn(&db, remote).await;
    }

    #[tokio::test]
    async fn head_scoped_and_ambient_api_routes_are_distinct() {
        const CHILD_DB: &str = "LIBRA_FIX_CM01_ROUTES_DB";
        const CHILD_LINKED: &str = "LIBRA_FIX_CM01_ROUTES_LINKED";
        const SENTINEL: &str = "HEAD-SCOPED-AMBIENT-SENTINEL";

        let fixture = tempdir().expect("isolated main+linked fixture");
        let main_gitdir = fixture.path().join("main").join(".libra");
        let linked = fixture.path().join("linked");
        let linked_gitdir = linked.join(".libra");
        std::fs::create_dir_all(&main_gitdir).expect("main gitdir");
        std::fs::create_dir_all(&linked_gitdir).expect("linked gitdir");
        let database_path = main_gitdir.join("libra.db");
        crate::internal::db::create_database(
            database_path.to_str().expect("database path is UTF-8"),
        )
        .await
        .expect("Head database schema");
        std::fs::write(
            linked_gitdir.join("commondir"),
            format!("{}\n", main_gitdir.display()),
        )
        .expect("linked commondir");
        std::fs::write(linked_gitdir.join("worktree_id"), b"ambient-linked\n")
            .expect("linked worktree id");

        let child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .arg("internal::head::tests::head_scoped_and_ambient_api_routes_are_distinct_child")
            .arg("--exact")
            .arg("--nocapture")
            .env(CHILD_DB, &database_path)
            .env(CHILD_LINKED, &linked)
            .current_dir(&linked)
            .output()
            .expect("linked-cwd Head scope child");
        let stdout = String::from_utf8_lossy(&child.stdout);
        let stderr = String::from_utf8_lossy(&child.stderr);
        assert!(
            child.status.success(),
            "scoped Head child failed; stdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stdout.contains("running 1 test")
                && stdout.contains("1 passed")
                && stdout.contains(
                    "test internal::head::tests::head_scoped_and_ambient_api_routes_are_distinct_child"
                )
                && stdout.contains(SENTINEL),
            "scoped Head child must execute once, pass, and emit sentinel; stdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }

    #[tokio::test]
    async fn head_scoped_and_ambient_api_routes_are_distinct_child() {
        const CHILD_DB: &str = "LIBRA_FIX_CM01_ROUTES_DB";
        const CHILD_LINKED: &str = "LIBRA_FIX_CM01_ROUTES_LINKED";
        const SENTINEL: &str = "HEAD-SCOPED-AMBIENT-SENTINEL";

        let (Some(database_path), Some(expected_linked)) =
            (std::env::var_os(CHILD_DB), std::env::var_os(CHILD_LINKED))
        else {
            return;
        };
        let cwd = std::fs::canonicalize(std::env::current_dir().expect("child cwd"))
            .expect("canonical child cwd");
        let expected_linked =
            std::fs::canonicalize(std::path::PathBuf::from(expected_linked)).expect("canon linked");
        assert_eq!(
            cwd, expected_linked,
            "child cwd must be the linked worktree"
        );
        let ambient = WorktreeScope::current();
        let pinned = WorktreeScope::Main;
        assert_eq!(ambient, WorktreeScope::Linked("ambient-linked".to_string()));
        assert_ne!(ambient, pinned, "ambient and pinned scopes must differ");

        let database_path = std::path::PathBuf::from(database_path);
        let db = crate::internal::db::get_db_conn_instance_for_path(&database_path)
            .await
            .expect("Head database");
        for (branch, worktree_id) in [("main", None), ("topic", Some("ambient-linked"))] {
            reference::ActiveModel {
                kind: Set(reference::ConfigKind::Head),
                name: Set(Some(branch.to_string())),
                remote: Set(None),
                worktree_id: Set(worktree_id.map(str::to_string)),
                ..Default::default()
            }
            .insert(&db)
            .await
            .expect("fixture HEAD row");
        }

        // S03: scoped branch occupancy check uses pinned Main (not ambient Linked).
        assert_eq!(
            Head::branch_checked_out_elsewhere_for_scope_result_with_conn(&db, "topic", &pinned)
                .await
                .expect("scoped linked occupancy"),
            Some("ambient-linked".to_string())
        );
        assert_eq!(
            Head::branch_checked_out_elsewhere_for_scope_result_with_conn(&db, "main", &pinned)
                .await
                .expect("scoped own occupancy"),
            None
        );

        // S05: legacy ambient branch occupancy check keeps ambient Linked semantics.
        assert_eq!(
            Head::branch_checked_out_elsewhere_result_with_conn(&db, "main")
                .await
                .expect("ambient main occupancy"),
            Some("(main)".to_string())
        );
        assert_eq!(
            Head::branch_checked_out_elsewhere_result_with_conn(&db, "topic")
                .await
                .expect("ambient own occupancy"),
            None
        );

        // S01: scoped update branch-exclusivity check uses pinned Main.
        let scoped_error = Head::update_for_scope_result_with_conn(
            &db,
            Head::Branch("topic".to_string()),
            None,
            &pinned,
        )
        .await
        .expect_err("pinned Main must not attach branch owned by ambient-linked");
        assert!(matches!(
            scoped_error,
            BranchStoreError::CheckedOutElsewhere { name, worktree }
                if name == "topic" && worktree == "ambient-linked"
        ));
        Head::update_for_scope_result_with_conn(
            &db,
            Head::Branch("main".to_string()),
            None,
            &pinned,
        )
        .await
        .expect("pinned Main may retain its own branch");

        // S04: legacy ambient update branch-exclusivity check uses ambient Linked.
        let ambient_error =
            Head::update_result_with_conn(&db, Head::Branch("main".to_string()), None)
                .await
                .expect_err("ambient Linked must not attach branch owned by Main");
        assert!(matches!(
            ambient_error,
            BranchStoreError::CheckedOutElsewhere { name, worktree }
                if name == "main" && worktree == "(main)"
        ));

        // S02: scoped update queries & modifies ONLY pinned Main's HEAD row.
        let main_oid =
            crate::internal::object_format::parse_repo_oid(&"1".repeat(40)).expect("main oid");
        let linked_oid =
            crate::internal::object_format::parse_repo_oid(&"2".repeat(40)).expect("linked oid");
        Head::update_for_scope_result_with_conn(&db, Head::Detached(main_oid), None, &pinned)
            .await
            .expect("scoped update touches only Main HEAD");
        let main_head = Head::current_for_scope_result_with_conn(&db, &pinned)
            .await
            .expect("main HEAD after scoped update");
        assert!(matches!(main_head, Head::Detached(oid) if oid == main_oid));
        let linked_head = Head::current_for_scope_result_with_conn(&db, &ambient)
            .await
            .expect("linked HEAD after scoped update");
        assert!(matches!(linked_head, Head::Branch(name) if name == "topic"));

        // S04: ambient update queries & modifies ONLY ambient Linked's HEAD row.
        Head::update_result_with_conn(&db, Head::Detached(linked_oid), None)
            .await
            .expect("ambient update touches only Linked HEAD");
        let main_head = Head::current_for_scope_result_with_conn(&db, &pinned)
            .await
            .expect("main HEAD after ambient update");
        assert!(matches!(main_head, Head::Detached(oid) if oid == main_oid));
        let linked_head = Head::current_for_scope_result_with_conn(&db, &ambient)
            .await
            .expect("linked HEAD after ambient update");
        assert!(matches!(linked_head, Head::Detached(oid) if oid == linked_oid));

        println!("{SENTINEL}");
    }

    #[tokio::test]
    async fn head_scoped_insert_main_row_from_linked_ambient() {
        const CHILD_DATABASE: &str = "LIBRA_FIX_CM01_INSERT_MAIN_DB";
        const CHILD_LINKED: &str = "LIBRA_FIX_CM01_INSERT_MAIN_LINKED";
        const SENTINEL: &str = "HEAD-INSERT-MAIN-SENTINEL";

        let fixture = tempdir().expect("isolated linked worktree fixture");
        let main_gitdir = fixture.path().join("main").join(".libra");
        let linked = fixture.path().join("linked");
        let linked_gitdir = linked.join(".libra");
        std::fs::create_dir_all(&main_gitdir).expect("main gitdir");
        std::fs::create_dir_all(&linked_gitdir).expect("linked gitdir");
        let database_path = main_gitdir.join("libra.db");
        crate::internal::db::create_database(
            database_path.to_str().expect("database path is UTF-8"),
        )
        .await
        .expect("main database schema");
        std::fs::write(
            linked_gitdir.join("commondir"),
            format!("{}\n", main_gitdir.display()),
        )
        .expect("linked commondir");
        std::fs::write(linked_gitdir.join("worktree_id"), b"ambient-linked\n")
            .expect("linked worktree id");
        let child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .arg("internal::head::tests::head_scoped_insert_main_row_from_linked_ambient_child")
            .arg("--exact")
            .arg("--nocapture")
            .env(CHILD_DATABASE, &database_path)
            .env(CHILD_LINKED, &linked)
            .current_dir(&linked)
            .output()
            .expect("linked-cwd scoped insert child");
        let stdout = String::from_utf8_lossy(&child.stdout);
        let stderr = String::from_utf8_lossy(&child.stderr);
        assert!(
            child.status.success(),
            "scoped insert child failed; stdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stdout.contains("running 1 test")
                && stdout.contains("1 passed")
                && stdout.contains(
                    "test internal::head::tests::head_scoped_insert_main_row_from_linked_ambient_child"
                )
                && stdout.contains(SENTINEL),
            "scoped insert child must execute once, pass, and emit sentinel; stdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }

    #[tokio::test]
    async fn head_scoped_insert_main_row_from_linked_ambient_child() {
        const CHILD_DATABASE: &str = "LIBRA_FIX_CM01_INSERT_MAIN_DB";
        const CHILD_LINKED: &str = "LIBRA_FIX_CM01_INSERT_MAIN_LINKED";
        const SENTINEL: &str = "HEAD-INSERT-MAIN-SENTINEL";

        let (Some(database_path), Some(expected_linked)) = (
            std::env::var_os(CHILD_DATABASE),
            std::env::var_os(CHILD_LINKED),
        ) else {
            return;
        };
        let cwd = std::fs::canonicalize(std::env::current_dir().expect("child cwd"))
            .expect("canonical child cwd");
        let expected_linked =
            std::fs::canonicalize(std::path::PathBuf::from(expected_linked)).expect("canon linked");
        assert_eq!(cwd, expected_linked, "child cwd must match linked worktree");
        let ambient = WorktreeScope::current();
        assert_eq!(ambient, WorktreeScope::Linked("ambient-linked".to_string()));
        let database_path = std::path::PathBuf::from(database_path);
        let db = crate::internal::db::get_db_conn_instance_for_path(&database_path)
            .await
            .expect("main database from linked cwd");
        assert!(
            Head::query_local_head_rows_for_scope_with_conn(&db, &WorktreeScope::Main)
                .await
                .expect("missing main HEAD query")
                .is_none(),
            "the main HEAD must be absent before the scoped insert"
        );
        Head::update_for_scope_result_with_conn(
            &db,
            Head::Branch("new-main".to_string()),
            None,
            &WorktreeScope::Main,
        )
        .await
        .expect("insert pinned main HEAD");
        let rows = reference::Entity::find()
            .filter(reference::Column::Kind.eq(reference::ConfigKind::Head))
            .filter(reference::Column::Remote.is_null())
            .all(&db)
            .await
            .expect("persisted HEAD rows");
        assert_eq!(rows.len(), 1, "the insert must create exactly one HEAD row");
        assert_eq!(rows[0].name.as_deref(), Some("new-main"));
        assert_eq!(
            rows[0].worktree_id, None,
            "pinned main must persist worktree_id=NULL, not the linked cwd id"
        );
        assert!(
            Head::query_local_head_rows_for_scope_with_conn(&db, &ambient)
                .await
                .expect("ambient linked HEAD query")
                .is_none(),
            "the ambient linked worktree must not receive a HEAD row"
        );
        println!("{SENTINEL}");
    }

    #[test]
    fn restore_pinned_head_callsite_map_guard() {
        let source = include_str!("operation/restore.rs");
        let compact = source
            .split_whitespace()
            .collect::<String>()
            .replace(",)", ")");
        let expected = [
            "Head::branch_checked_out_elsewhere_for_scope_result_with_conn(&txn,branch,&self.scope.scope)",
            "Head::branch_checked_out_elsewhere_for_scope_result_with_conn(db,&name,&self.scope.scope)",
            "Head::update_for_scope_result_with_conn(self.store.db(),head,None,&self.scope.scope)",
        ];
        for call in expected {
            assert!(compact.contains(call), "missing pinned Head call: {call}");
        }
        assert_eq!(
            compact
                .matches("Head::branch_checked_out_elsewhere_for_scope_result_with_conn(")
                .count(),
            2,
            "restore must contain exactly two scoped branch occupancy probes"
        );
        assert_eq!(
            compact
                .matches("Head::update_for_scope_result_with_conn(")
                .count(),
            1,
            "restore must contain exactly one scoped HEAD write"
        );
        assert!(
            !compact.contains("Head::branch_checked_out_elsewhere_result_with_conn(")
                && !compact.contains("Head::update_result_with_conn("),
            "restore must not reintroduce an ambient Head call"
        );
    }

    /// `RB-13` AC1 & AC5: verify `head`, `branch`, `tag`, `reflog`, `notes`,
    /// `revision_ordinal`, `dirty`, `metadata`, `workspace`, and `worktree_scope`
    /// operate cleanly on a pure `Redb` repository with ZERO `.libra/libra.db`.
    #[cfg(feature = "storage-redb")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial(cwd, env)]
    async fn redb_head_branch_tag_reflog_notes_and_worktree_scope() {
        let repo = tempdir().expect("create redb repo tempdir");
        let dot_libra = repo.path().join(".libra");
        std::fs::create_dir_all(dot_libra.join("objects")).expect("mkdir objects");
        let paths = crate::storage::runtime::init_redb_repository_storage(&dot_libra)
            .await
            .expect("init pure redb repository");
        assert!(
            !dot_libra.join("libra.db").exists(),
            "pure redb repository must not have libra.db"
        );

        let _guard = ChangeDirGuard::new(repo.path());

        // AC5: worktree_scope resolves `.libra/redb/git.gen-00000001.redb` from the same observation.
        let resolved_git = crate::internal::worktree_scope::request_redb_git_path()
            .expect("worktree_scope must resolve git.gen-00000001.redb without libra.db");
        assert_eq!(
            std::fs::canonicalize(&resolved_git).expect("canon resolved"),
            std::fs::canonicalize(&paths.git_db_path).expect("canon expected")
        );

        // Head + Branch roundtrip via top-level storage-dispatched facades (zero libra.db).
        let commit_hex = "1111111111111111111111111111111111111111";
        Branch::update_branch("main", commit_hex, None)
            .await
            .expect("update main branch on redb");
        Head::update_result(Head::Branch("main".to_string()), None)
            .await
            .expect("set HEAD -> main on redb");
        assert!(matches!(
            Head::current_result().await.expect("read HEAD"),
            Head::Branch(ref name) if name == "main"
        ));
        assert_eq!(
            Head::current_commit_result()
                .await
                .expect("read HEAD commit")
                .map(|h| h.to_string()),
            Some(commit_hex.to_string())
        );
        let listed = Branch::list_branches_result(None)
            .await
            .expect("list branches on redb");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "main");

        // Tag roundtrip via store + top-level facade.
        let git_rw = crate::storage::runtime::open_current_git_store_read_write()
            .await
            .expect("open redb git store rw");
        let oid = crate::internal::object_format::parse_repo_oid(commit_hex).expect("parse oid");
        crate::internal::tag::create_lightweight_with_store(git_rw.as_ref(), "v1.0", oid, false)
            .await
            .expect("create tag on redb");
        let found_tag = crate::internal::tag::find_tag_ref("v1.0")
            .await
            .expect("find tag ref on redb")
            .expect("tag ref present");
        assert_eq!(found_tag.target.as_deref(), Some(commit_hex));

        // Reflog + Notes + RevisionOrdinal roundtrip via store.
        let cfg_ro = crate::storage::runtime::open_current_repo_config_store_read_only()
            .await
            .expect("open redb config store");
        let reflog_ctx = crate::internal::reflog::ReflogContext {
            old_oid: "0000000000000000000000000000000000000000".to_string(),
            new_oid: commit_hex.to_string(),
            action: crate::internal::reflog::ReflogAction::Commit {
                message: "initial redb commit".to_string(),
            },
        };
        let rf_write = crate::internal::reflog::Reflog::build_reflog_write_with_store(
            cfg_ro.as_ref(),
            &reflog_ctx,
            "HEAD",
        )
        .await
        .expect("build reflog write on redb");
        let head_key = crate::storage::RefKey::LocalHead { worktree_id: None };
        let head_cur = git_rw.get_ref(&head_key).await.expect("get head");
        git_rw
            .update_ref_cas(&head_key, head_cur.as_ref(), head_cur.as_ref(), &[rf_write])
            .await
            .expect("append reflog on redb");
        let reflogs = crate::internal::reflog::Reflog::find_all_with_store(git_rw.as_ref(), "HEAD")
            .await
            .expect("read reflog on redb");
        assert_eq!(reflogs.len(), 1);

        let note_blob = "2222222222222222222222222222222222222222";
        crate::internal::notes::add_with_store(
            git_rw.as_ref(),
            "refs/notes/commits",
            commit_hex,
            note_blob,
            false,
        )
        .await
        .expect("add note on redb");
        let notes = crate::internal::notes::list_with_store(
            git_rw.as_ref(),
            "refs/notes/commits",
            Some(commit_hex),
        )
        .await
        .expect("list notes on redb");
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].note_hash.as_deref(), Some(note_blob));

        // Metadata + Dirty + RevisionOrdinal + Workspace checks on pure redb.
        crate::internal::metadata::MetadataKv::set(
            crate::internal::metadata::MetadataScope::Branch,
            "main",
            "description",
            "redb trunk",
            crate::internal::metadata::MetadataValueType::Text,
        )
        .await
        .expect("set metadata on redb");
        let got_meta = crate::internal::metadata::MetadataKv::get(
            crate::internal::metadata::MetadataScope::Branch,
            "main",
            "description",
        )
        .await
        .expect("get metadata on redb")
        .expect("metadata present");
        assert_eq!(got_meta.value, "redb trunk");

        assert!(
            crate::internal::dirty::DirtyCache::meta()
                .await
                .expect("dirty meta on redb")
                .is_none()
        );
        assert_eq!(
            crate::internal::revision_ordinal::RevisionOrdinalIndex::count_with_store(
                git_rw.as_ref(),
                "refs/heads/main"
            )
            .await
            .expect("count ordinals on redb"),
            0
        );
        let state_ro = crate::storage::runtime::open_current_git_state_store_read_only()
            .await
            .expect("open git state store ro");
        assert!(
            crate::internal::workspace::WorkspaceStore::list_with_store(
                state_ro.as_ref(),
                "rb13-test-repo",
                None
            )
            .await
            .expect("list workspaces on redb")
            .is_empty()
        );

        assert!(
            !dot_libra.join("libra.db").exists(),
            "RB-13 facades must never create or touch libra.db on a redb repository"
        );
    }

    #[cfg(feature = "storage-sqlite")]
    async fn urm01_open_isolated_sqlite() -> (
        tempfile::TempDir,
        std::path::PathBuf,
        sea_orm::DatabaseConnection,
    ) {
        let dir = tempdir().expect("create isolated sqlite tempdir");
        let db_path = dir.path().join("libra.db");
        crate::internal::db::create_database(db_path.to_str().expect("utf-8 db path"))
            .await
            .expect("create sqlite schema");
        let db = crate::internal::db::get_db_conn_instance_for_path(&db_path)
            .await
            .expect("connect isolated sqlite");
        (dir, db_path, db)
    }

    #[cfg(feature = "storage-sqlite")]
    #[tokio::test]
    async fn urm01_remote_head_query_is_fallible() {
        use sea_orm::{ConnectionTrait, Statement};

        let _kind = git_internal::hash::set_hash_kind_for_test(HashKind::Sha1);
        let (_dir, _path, db) = urm01_open_isolated_sqlite().await;

        assert!(
            Head::query_remote_head_with_conn(&db, "origin")
                .await
                .expect("absent remote HEAD returns Ok(None)")
                .is_none()
        );
        assert!(
            Head::remote_current_result_with_conn(&db, "origin")
                .await
                .expect("absent remote HEAD returns Ok(None)")
                .is_none()
        );

        // Non-busy DB error: drop reference table so SELECT fails with SQLITE_ERROR.
        db.execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "DROP TABLE reference".to_string(),
        ))
        .await
        .expect("drop reference table");

        let query_err = Head::query_remote_head_with_conn(&db, "origin")
            .await
            .expect_err("non-busy SELECT error must not fold into Ok(None)");
        assert!(
            matches!(query_err, BranchStoreError::Query(_)),
            "expected Query error, got {query_err:?}"
        );
        let current_err = Head::remote_current_result_with_conn(&db, "origin")
            .await
            .expect_err("remote_current_result_with_conn must propagate SELECT error");
        assert!(
            matches!(current_err, BranchStoreError::Query(_)),
            "expected Query error, got {current_err:?}"
        );
    }

    #[cfg(feature = "storage-sqlite")]
    #[tokio::test]
    async fn urm01_remote_head_update_uses_fallible_query() {
        use sea_orm::{ConnectionTrait, Statement};

        let _kind = git_internal::hash::set_hash_kind_for_test(HashKind::Sha1);
        let (_dir, _path, db) = urm01_open_isolated_sqlite().await;
        let oid =
            crate::internal::object_format::parse_hex_for_kind(HashKind::Sha1, &"1".repeat(40))
                .expect("parse sha1 oid");

        // Replace `reference` with a view that faults ONLY on remote HEAD SELECTs.
        db.execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "INSERT INTO reference (`name`, `kind`, `commit`, `remote`) VALUES ('main', 'Head', NULL, 'origin')"
                .to_string(),
        ))
        .await
        .expect("seed remote HEAD row");
        db.execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "ALTER TABLE reference RENAME TO reference_backing".to_string(),
        ))
        .await
        .expect("rename reference");
        db.execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "CREATE VIEW reference AS \
             SELECT id, \
               CASE WHEN kind = 'Head' AND remote IS NOT NULL \
                 THEN CAST(abs(-9223372036854775808) AS TEXT) \
                 ELSE name END AS name, \
               kind, \"commit\", remote, worktree_id \
             FROM reference_backing"
                .to_string(),
        ))
        .await
        .expect("create faulting view");

        let err = Head::update_for_scope_result_with_conn(
            &db,
            Head::Detached(oid),
            Some("origin"),
            &WorktreeScope::Main,
        )
        .await
        .expect_err("writer must propagate SELECT failure instead of falling into INSERT");
        assert!(
            matches!(err, BranchStoreError::Query(_)),
            "expected Query error, got {err:?}"
        );

        let rows = db
            .query_all_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT name, \"commit\" FROM reference_backing WHERE kind = 'Head' AND remote = 'origin'"
                    .to_string(),
            ))
            .await
            .expect("inspect backing table");
        assert_eq!(rows.len(), 1, "writer must not insert a second row");
        assert_eq!(
            rows[0]
                .try_get_by_index::<Option<String>>(0)
                .unwrap()
                .as_deref(),
            Some("main")
        );
        assert_eq!(rows[0].try_get_by_index::<Option<String>>(1).unwrap(), None);
    }

    #[cfg(feature = "storage-sqlite")]
    #[tokio::test]
    async fn urm01_remote_head_delete_is_transactional() {
        use sea_orm::{ConnectionTrait, Statement, TransactionTrait};

        let _kind = git_internal::hash::set_hash_kind_for_test(HashKind::Sha1);
        let (_dir, _path, db) = urm01_open_isolated_sqlite().await;
        let oid =
            crate::internal::object_format::parse_hex_for_kind(HashKind::Sha1, &"2".repeat(40))
                .expect("parse sha1 oid");

        Head::update_for_scope_result_with_conn(
            &db,
            Head::Detached(oid),
            Some("origin"),
            &WorktreeScope::Main,
        )
        .await
        .expect("seed detached remote HEAD");

        // Rollback test: delete inside a transaction and roll back -> row survives.
        let txn = db.begin().await.expect("begin txn");
        let deleted = Head::delete_remote_head_with_conn(&txn, "origin")
            .await
            .expect("delete on txn");
        assert!(deleted, "expected row deletion to report true");
        assert!(
            Head::remote_current_result_with_conn(&txn, "origin")
                .await
                .expect("read inside txn")
                .is_none(),
            "remote HEAD must be absent inside the same txn"
        );
        txn.rollback().await.expect("rollback txn");
        assert!(
            matches!(
                Head::remote_current_result_with_conn(&db, "origin")
                    .await
                    .expect("read after rollback"),
                Some(Head::Detached(got)) if got == oid
            ),
            "rolled-back delete must preserve the remote HEAD row"
        );

        // Commit test: delete inside a transaction and commit -> row removed; repeat is Ok(false).
        let txn = db.begin().await.expect("begin commit txn");
        assert!(
            Head::delete_remote_head_with_conn(&txn, "origin")
                .await
                .expect("delete on commit txn")
        );
        txn.commit().await.expect("commit delete txn");
        assert!(
            Head::remote_current_result_with_conn(&db, "origin")
                .await
                .expect("read after commit")
                .is_none()
        );
        assert!(
            !Head::delete_remote_head_with_conn(&db, "origin")
                .await
                .expect("deleting missing remote HEAD is Ok(false)")
        );

        // Non-busy DB error during delete fails closed instead of returning Ok(false).
        db.execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "DROP TABLE reference".to_string(),
        ))
        .await
        .expect("drop reference table");
        let err = Head::delete_remote_head_with_conn(&db, "origin")
            .await
            .expect_err("delete on broken schema must fail closed");
        assert!(
            matches!(err, BranchStoreError::Query(_)),
            "expected Query error, got {err:?}"
        );
    }

    #[cfg(feature = "storage-sqlite")]
    #[tokio::test]
    async fn urm01_remote_head_duplicate_rows_fail_closed() {
        use sea_orm::{ConnectionTrait, Statement};

        let _kind = git_internal::hash::set_hash_kind_for_test(HashKind::Sha1);
        let (_dir, _path, db) = urm01_open_isolated_sqlite().await;
        let oid_a = "3".repeat(40);
        let oid_b = "4".repeat(40);
        let oid_c =
            crate::internal::object_format::parse_hex_for_kind(HashKind::Sha1, &"5".repeat(40))
                .expect("parse sha1 oid");

        // SY-09 (`2026120301`) enforces one remote HEAD row per remote via
        // `idx_reference_remote_head_unique`. Drop the index in this test to
        // simulate a pre-SY-09 corrupt database and verify defense-in-depth
        // duplicate detection in `Head::*` queries/mutations.
        db.execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "DROP INDEX IF EXISTS `idx_reference_remote_head_unique`".to_string(),
        ))
        .await
        .expect("drop SY-09 unique remote HEAD index to simulate legacy duplicate corruption");

        // Seed two detached remote HEAD rows for the same remote (SQLite allows
        // multiple NULL `name` values under idx_name_kind_remote).
        for commit in [&oid_a, &oid_b] {
            db.execute_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                format!(
                    "INSERT INTO reference (`name`, `kind`, `commit`, `remote`) VALUES (NULL, 'Head', '{commit}', 'origin')"
                ),
            ))
            .await
            .expect("insert duplicate remote HEAD");
        }

        let read_err = Head::remote_current_result_with_conn(&db, "origin")
            .await
            .expect_err("duplicate remote HEAD rows must fail closed on read");
        assert!(
            matches!(read_err, BranchStoreError::Corrupt { .. }),
            "expected Corrupt error on read, got {read_err:?}"
        );

        let write_err = Head::update_for_scope_result_with_conn(
            &db,
            Head::Detached(oid_c),
            Some("origin"),
            &WorktreeScope::Main,
        )
        .await
        .expect_err("duplicate remote HEAD rows must fail closed on write");
        assert!(
            matches!(write_err, BranchStoreError::Corrupt { .. }),
            "expected Corrupt error on write, got {write_err:?}"
        );

        let delete_err = Head::delete_remote_head_with_conn(&db, "origin")
            .await
            .expect_err("duplicate remote HEAD rows must fail closed on delete");
        assert!(
            matches!(delete_err, BranchStoreError::Corrupt { .. }),
            "expected Corrupt error on delete, got {delete_err:?}"
        );

        // Verify exact 2 original rows remain (no arbitrary pick, no 3rd row, no deletion).
        let remaining = reference::Entity::find()
            .filter(reference::Column::Kind.eq(reference::ConfigKind::Head))
            .filter(reference::Column::Remote.eq("origin"))
            .all(&db)
            .await
            .expect("query duplicate rows");
        assert_eq!(remaining.len(), 2, "duplicate rows must remain untouched");
    }

    #[cfg(feature = "storage-sqlite")]
    #[tokio::test]
    async fn urm01_remote_head_busy_exhaustion_fails_closed() {
        use sea_orm::{ConnectOptions, ConnectionTrait, Database, Statement};

        let _kind = git_internal::hash::set_hash_kind_for_test(HashKind::Sha1);
        let (_dir, db_path, setup_db) = urm01_open_isolated_sqlite().await;
        let oid =
            crate::internal::object_format::parse_hex_for_kind(HashKind::Sha1, &"6".repeat(40))
                .expect("parse sha1 oid");
        Head::update_for_scope_result_with_conn(
            &setup_db,
            Head::Detached(oid),
            Some("origin"),
            &WorktreeScope::Main,
        )
        .await
        .expect("seed remote HEAD");

        // Switch out of WAL so an EXCLUSIVE lock blocks readers with SQLITE_BUSY.
        setup_db
            .execute_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "PRAGMA journal_mode = DELETE".to_string(),
            ))
            .await
            .expect("switch journal_mode");
        drop(setup_db);

        let url = format!("sqlite://{}?mode=rw", db_path.display());

        // Connection A holds an EXCLUSIVE lock for the duration of the busy check.
        let mut locker_opts = ConnectOptions::new(url.clone());
        locker_opts.max_connections(1).sqlx_logging(false);
        let locker = Database::connect(locker_opts)
            .await
            .expect("connect locker");

        // Connect reader before acquiring BEGIN EXCLUSIVE because sea-orm 2.x
        // runs `SELECT sqlite_version()` during `Database::connect()` under
        // its default `sqlite-use-returning-for-3_35` feature.
        // Connection B has busy_timeout=0 so every SQLite attempt hits SQLITE_BUSY immediately.
        let mut reader_opts = ConnectOptions::new(url);
        reader_opts.max_connections(1).sqlx_logging(false);
        let reader = Database::connect(reader_opts)
            .await
            .expect("connect reader");
        reader
            .execute_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "PRAGMA busy_timeout = 0".to_string(),
            ))
            .await
            .expect("disable sqlite busy_timeout");

        locker
            .execute_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "BEGIN EXCLUSIVE".to_string(),
            ))
            .await
            .expect("acquire exclusive lock");

        // Fast-retry verification of the exact retry exhaustion loop.
        let fast_err = Head::query_remote_head_with_conn_retries(&reader, "origin", 2, 10)
            .await
            .expect_err("busy exhaustion must return Err instead of Ok(None)");
        assert!(
            matches!(fast_err, BranchStoreError::Query(_)),
            "expected Query error on busy exhaustion, got {fast_err:?}"
        );
        assert!(
            fast_err.to_string().contains("busy retries")
                || fast_err.to_string().contains("locked"),
            "unexpected busy error message: {fast_err}"
        );

        // Full production-limit check via `remote_current_result_with_conn`.
        let prod_err = Head::remote_current_result_with_conn(&reader, "origin")
            .await
            .expect_err("production remote HEAD query must fail closed on busy exhaustion");
        assert!(
            matches!(prod_err, BranchStoreError::Query(_)),
            "expected Query error, got {prod_err:?}"
        );

        // Release lock and verify refs and reflog are completely untouched.
        locker
            .execute_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "ROLLBACK".to_string(),
            ))
            .await
            .expect("release exclusive lock");

        let after = Head::remote_current_result_with_conn(&reader, "origin")
            .await
            .expect("read after lock release");
        assert!(
            matches!(after, Some(Head::Detached(got)) if got == oid),
            "remote HEAD row must remain intact after busy exhaustion: {after:?}"
        );
        let reflog_count: i64 = reader
            .query_one_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT COUNT(*) FROM reflog".to_string(),
            ))
            .await
            .expect("count reflog rows")
            .expect("count row")
            .try_get_by_index(0)
            .expect("count int");
        assert_eq!(
            reflog_count, 0,
            "busy exhaustion must write zero reflog rows"
        );
    }

    #[cfg(feature = "storage-sqlite")]
    #[tokio::test]
    async fn bisect_occupancy_probes_sqlite() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("bisect_probe.db");
        let db = crate::internal::db::create_database(db_path.to_str().expect("utf8"))
            .await
            .expect("create db");

        let zero = "1".repeat(40);
        db.execute_raw(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Sqlite,
            "INSERT INTO bisect_state (worktree_id, orig_head, orig_head_name, good, steps, completed, first_parent) VALUES (?, ?, ?, ?, 0, 0, 0)",
            ["my7".into(), zero.clone().into(), Some("my7".to_string()).into(), "[]".into()],
        ))
        .await
        .expect("insert linked bisect_state");

        assert_eq!(
            Head::branch_used_by_bisect_anywhere_result_with_conn(&db, "my7")
                .await
                .expect("anywhere"),
            Some("my7".to_string())
        );
        assert_eq!(
            Head::branch_used_by_bisect_anywhere_result_with_conn(&db, "other")
                .await
                .expect("other"),
            None
        );
        let main_scope = WorktreeScope::Main;
        let wt_scope = WorktreeScope::Linked("my7".to_string());
        assert_eq!(
            Head::branch_used_by_bisect_elsewhere_for_scope_result_with_conn(
                &db,
                "my7",
                &main_scope
            )
            .await
            .expect("elsewhere from main"),
            Some("my7".to_string())
        );
        assert_eq!(
            Head::branch_used_by_bisect_elsewhere_for_scope_result_with_conn(&db, "my7", &wt_scope)
                .await
                .expect("elsewhere from wt"),
            None
        );
        assert!(
            Head::branch_used_by_bisect_in_scope_result_with_conn(&db, "my7", &wt_scope)
                .await
                .expect("in scope wt")
        );
        assert!(
            !Head::branch_used_by_bisect_in_scope_result_with_conn(&db, "my7", &main_scope)
                .await
                .expect("in scope main")
        );
        db.close().await.expect("close");
    }

    #[cfg(feature = "storage-sqlite")]
    #[tokio::test]
    async fn bisect_occupancy_probes_sqlite_fail_closed_when_table_missing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("bisect_missing.db");
        let db = crate::internal::db::create_database(db_path.to_str().expect("utf8"))
            .await
            .expect("create db");

        db.execute_raw(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "DROP TABLE bisect_state".to_string(),
        ))
        .await
        .expect("drop bisect_state");

        let main_scope = WorktreeScope::Main;
        assert!(
            Head::branch_used_by_bisect_anywhere_result_with_conn(&db, "topic")
                .await
                .is_err(),
            "anywhere probe must fail closed when bisect_state table is missing"
        );
        assert!(
            Head::branch_used_by_bisect_elsewhere_for_scope_result_with_conn(
                &db,
                "topic",
                &main_scope
            )
            .await
            .is_err(),
            "elsewhere probe must fail closed when bisect_state table is missing"
        );
        assert!(
            Head::branch_used_by_bisect_in_scope_result_with_conn(&db, "topic", &main_scope)
                .await
                .is_err(),
            "in-scope probe must fail closed when bisect_state table is missing"
        );
        db.close().await.expect("close");
    }

    #[cfg(feature = "storage-redb")]
    #[tokio::test]
    async fn bisect_occupancy_probes_redb() {
        use crate::storage::{BisectStateRecord, GitStateStore, RedbGitStateStore};

        let tmp = tempfile::tempdir().expect("tempdir");
        let redb_path = tmp.path().join("git.redb");
        let state_store = RedbGitStateStore::create(&redb_path).expect("create state store");

        state_store
            .put_bisect_state(&BisectStateRecord {
                worktree_id: "my7".to_string(),
                orig_head: "1".repeat(40),
                orig_head_name: Some("my7".to_string()),
                bad: None,
                good: "[]".to_string(),
                current: None,
                skipped: None,
                steps: Some(0),
                completed: false,
                first_parent: false,
            })
            .await
            .expect("put bisect state");

        assert_eq!(
            Head::branch_used_by_bisect_anywhere_result_with_store(&state_store, "my7")
                .await
                .expect("anywhere"),
            Some("my7".to_string())
        );
        assert_eq!(
            Head::branch_used_by_bisect_anywhere_result_with_store(&state_store, "other")
                .await
                .expect("other"),
            None
        );
        let main_scope = WorktreeScope::Main;
        let wt_scope = WorktreeScope::Linked("my7".to_string());
        assert_eq!(
            Head::branch_used_by_bisect_elsewhere_for_scope_result_with_store(
                &state_store,
                "my7",
                &main_scope
            )
            .await
            .expect("elsewhere from main"),
            Some("my7".to_string())
        );
        assert_eq!(
            Head::branch_used_by_bisect_elsewhere_for_scope_result_with_store(
                &state_store,
                "my7",
                &wt_scope
            )
            .await
            .expect("elsewhere from wt"),
            None
        );
        assert!(
            Head::branch_used_by_bisect_in_scope_result_with_store(&state_store, "my7", &wt_scope)
                .await
                .expect("in scope wt")
        );
    }
}
