//! Reflog persistence layer that writes formatted entries, queries by ref name, and enforces transaction-safe patterns for updates.

use std::{
    collections::HashSet,
    fmt::{Debug, Display, Formatter},
    future::Future,
    pin::Pin,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseTransaction, DbBackend, DbErr,
    EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set, Statement, TransactionError,
    TransactionTrait,
};
use serde::Serialize;
use tokio::time::sleep;

use crate::internal::{
    config,
    head::Head,
    model::{
        reflog,
        reflog::{ActiveModel, Model},
    },
    worktree_scope::WorktreeScope,
};

pub const HEAD: &str = "HEAD";
const SQLITE_BUSY_MAX_RETRIES: usize = 15;
const SQLITE_BUSY_RETRY_BASE_MS: u64 = 100;

fn is_sqlite_busy(err: &DbErr) -> bool {
    let message = err.to_string();
    message.contains("database is locked") || message.contains("database schema is locked")
}

#[derive(Debug)]
pub struct ReflogContext {
    pub old_oid: String,
    pub new_oid: String,
    pub action: ReflogAction,
}

#[derive(Debug)]
pub enum ReflogError {
    DatabaseError(DbErr),
    TransactionError(TransactionError<DbErr>),
    /// A `gc.reflog*` config value could not be read or parsed.
    Config(String),
    /// The repository database this invocation is scoped to could not be
    /// opened — distinct from a query that failed against an open one.
    Storage(String),
}

impl Display for ReflogError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            // The CAUSE is part of the message, not just the category. It
            // was dropped, and with it went every classification that lives
            // in the underlying error's text — a branch refused because
            // another worktree has it checked out reached the command as a
            // bare "failed to update reflog" and was reported as an I/O
            // fault (plan-20260714 §C.13).
            Self::DatabaseError(error) => write!(f, "failed to access reflog storage: {error}"),
            Self::TransactionError(error) => write!(f, "failed to update reflog: {error}"),
            Self::Config(detail) => write!(f, "invalid reflog expire config: {detail}"),
            Self::Storage(detail) => write!(f, "failed to open reflog storage: {detail}"),
        }
    }
}

impl From<DbErr> for ReflogError {
    fn from(err: DbErr) -> Self {
        ReflogError::DatabaseError(err)
    }
}

impl From<TransactionError<DbErr>> for ReflogError {
    fn from(err: TransactionError<DbErr>) -> Self {
        ReflogError::TransactionError(err)
    }
}

impl std::error::Error for ReflogError {}
impl Display for ReflogContext {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match &self.action {
            ReflogAction::Commit { message } => write!(
                f,
                "{}",
                message.lines().next().unwrap_or("(no commit message)")
            ),
            ReflogAction::Switch { from, to } => write!(f, "moving from {from} to {to}"),
            ReflogAction::Checkout { from, to } => write!(f, "moving from {from} to {to}"),
            ReflogAction::Reset { target } => write!(f, "moving to {target}"),
            ReflogAction::Merge { branch, policy } => write!(f, "merge {branch}:{policy}"),
            ReflogAction::CherryPick { source_message } => write!(
                f,
                "{}",
                source_message
                    .trim()
                    .lines()
                    .next()
                    .unwrap_or("(no commit message)")
            ),
            ReflogAction::Fetch => write!(f, "fast-forward"),
            ReflogAction::Pull => write!(f, "fast-forward"),
            ReflogAction::InitialPull => write!(f, "initial pull"),
            ReflogAction::Push => write!(f, "push"),
            ReflogAction::Rebase { details, .. } => write!(f, "{details}"),
            ReflogAction::Clone { from } => write!(f, "from {from}"),
            ReflogAction::Branch { message } => write!(f, "{message}"),
            ReflogAction::UpdateRef { message } => write!(f, "{message}"),
            ReflogAction::Tag { message } => write!(f, "{message}"),
        }
    }
}

#[derive(Debug)]
pub enum ReflogAction {
    Commit {
        message: String,
    },
    Reset {
        target: String,
    },
    Checkout {
        from: String,
        to: String,
    },
    Switch {
        from: String,
        to: String,
    },
    Merge {
        branch: String,
        policy: String,
    },
    CherryPick {
        source_message: String,
    },
    Rebase {
        state: String,
        details: String,
    },
    Fetch,
    Pull,
    /// First pull into an unborn branch (`initial pull`).
    InitialPull,
    Push,
    Clone {
        from: String,
    },
    /// A branch creation or forced branch-tip reset.
    Branch {
        message: String,
    },
    /// A direct ref update via `update-ref` (carries the optional `-m` reason).
    UpdateRef {
        message: String,
    },
    /// A tag creation or forced tag update (`tag: tagging <abbrev> (...)`).
    Tag {
        message: String,
    },
}

#[derive(Copy, Clone)]
pub enum ReflogActionKind {
    Commit,
    Reset,
    // we don't need `checkout` because we have `switch`,
    Checkout,
    Switch,
    Merge,
    CherryPick,
    Rebase,
    Fetch,
    // pull is a combination of `fetch` and `merge`, maybe we don't need to do anything...
    Pull,
    Push,
    Clone,
    Branch,
    UpdateRef,
    Tag,
}

impl Display for ReflogActionKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Commit => write!(f, "commit"),
            Self::Reset => write!(f, "reset"),
            Self::Checkout => write!(f, "checkout"),
            Self::Switch => write!(f, "switch"),
            Self::Merge => write!(f, "merge"),
            Self::CherryPick => write!(f, "cherry-pick"),
            Self::Rebase => write!(f, "rebase"),
            Self::Fetch => write!(f, "fetch"),
            Self::Pull => write!(f, "pull"),
            Self::Push => write!(f, "push"),
            Self::Clone => write!(f, "clone"),
            Self::Branch => write!(f, "branch"),
            Self::UpdateRef => write!(f, "update-ref"),
            Self::Tag => write!(f, "tag"),
        }
    }
}

impl ReflogAction {
    /// Return the effective reflog `action` string for this operation, honoring
    /// a non-empty `GIT_REFLOG_ACTION` environment variable when set.
    ///
    /// For [`ReflogAction::Rebase`], formats `<base> (<state>)` (where `<base>`
    /// defaults to `"rebase"` unless overridden by a non-empty
    /// `GIT_REFLOG_ACTION`), so `%gs` (`<action>: <message>`) matches Git's
    /// `rebase (start): checkout <onto>`, `rebase (pick): <subject>`,
    /// `my-reflog-action (finish): returning to refs/heads/<branch>`, etc.
    pub fn effective_action(&self) -> String {
        let env_action = std::env::var("GIT_REFLOG_ACTION")
            .ok()
            .filter(|v| !v.is_empty());
        match self {
            Self::Rebase { state, .. } => {
                let base = env_action.as_deref().unwrap_or("rebase");
                if state.is_empty() {
                    base.to_string()
                } else {
                    format!("{base} ({state})")
                }
            }
            _ => env_action.unwrap_or_else(|| self.kind().to_string()),
        }
    }

    fn kind(&self) -> ReflogActionKind {
        match self {
            Self::Commit { .. } => ReflogActionKind::Commit,
            Self::Reset { .. } => ReflogActionKind::Reset,
            Self::Switch { .. } => ReflogActionKind::Switch,
            Self::Merge { .. } => ReflogActionKind::Merge,
            Self::Pull | Self::InitialPull => ReflogActionKind::Pull,
            Self::Clone { .. } => ReflogActionKind::Clone,
            Self::Branch { .. } => ReflogActionKind::Branch,
            Self::CherryPick { .. } => ReflogActionKind::CherryPick,
            Self::Rebase { .. } => ReflogActionKind::Rebase,
            Self::Checkout { .. } => ReflogActionKind::Checkout,
            Self::Fetch => ReflogActionKind::Fetch,
            Self::Push => ReflogActionKind::Push,
            Self::UpdateRef { .. } => ReflogActionKind::UpdateRef,
            Self::Tag { .. } => ReflogActionKind::Tag,
        }
    }
}

pub struct Reflog;

impl Reflog {
    pub async fn insert_single_entry<C: ConnectionTrait>(
        db: &C,
        context: &ReflogContext,
        ref_to_log: &str,
    ) -> Result<(), ReflogError> {
        let scope = WorktreeScope::current();
        Self::insert_single_entry_for_scope(db, context, ref_to_log, &scope).await
    }

    /// Insert a single reflog entry using an explicitly pinned [`WorktreeScope`]
    /// for `HEAD` entries rather than re-reading the ambient process cwd
    /// (issues/541 GC-UR-03 / URH-01).
    pub async fn insert_single_entry_for_scope<C: ConnectionTrait>(
        db: &C,
        context: &ReflogContext,
        ref_to_log: &str,
        scope: &WorktreeScope,
    ) -> Result<(), ReflogError> {
        // considering that there are many commands that have not yet used user configs,
        // we just set default user info.
        let name = config::ConfigKv::get_with_conn(db, "user.name")
            .await
            .ok()
            .flatten()
            .map(|e| e.value)
            .unwrap_or("mega".to_string());
        let email = config::ConfigKv::get_with_conn(db, "user.email")
            .await
            .ok()
            .flatten()
            .map(|e| e.value)
            .unwrap_or("admin@mega.org".to_string());
        let message = context.to_string();

        // lore.md 2.1: the HEAD reflog is PER-WORKTREE; branch/tag/remote
        // reflogs stay shared (worktree_id NULL).
        let worktree_id = if ref_to_log == HEAD {
            scope.worktree_id().map(str::to_string)
        } else {
            None
        };
        let model = ActiveModel {
            ref_name: Set(ref_to_log.to_string()),
            old_oid: Set(context.old_oid.clone()),
            new_oid: Set(context.new_oid.clone()),
            action: Set(context.action.effective_action()),
            committer_name: Set(name),
            committer_email: Set(email),
            timestamp: Set(timestamp_seconds()),
            message: Set(message),
            worktree_id: Set(worktree_id),
            ..Default::default()
        };

        for attempt in 0..=SQLITE_BUSY_MAX_RETRIES {
            match model.clone().save(db).await {
                Ok(_) => return Ok(()),
                Err(err) if is_sqlite_busy(&err) && attempt < SQLITE_BUSY_MAX_RETRIES => {
                    sleep(Duration::from_millis(
                        SQLITE_BUSY_RETRY_BASE_MS * (attempt as u64 + 1),
                    ))
                    .await;
                }
                Err(err) => return Err(err.into()),
            }
        }
        Err(ReflogError::DatabaseError(DbErr::Custom(
            "failed to insert reflog entry after SQLite busy retries".to_string(),
        )))
    }

    /// insert a reflog record.
    /// see `ReflogContext`
    pub async fn insert(
        db: &DatabaseTransaction,
        context: ReflogContext,
        insert_ref: bool,
    ) -> Result<(), ReflogError> {
        ensure_reflog_table_exists(db).await?;
        let head = Head::current_with_conn(db).await;

        Self::insert_single_entry(db, &context, HEAD).await?;

        if let Head::Branch(branch_name) = head
            && insert_ref
        {
            let full_branch_ref = format!("refs/heads/{branch_name}");
            Self::insert_single_entry(db, &context, &full_branch_ref).await?;
        }
        Ok(())
    }

    pub async fn find_all<C: ConnectionTrait>(
        db: &C,
        ref_name: &str,
    ) -> Result<Vec<Model>, ReflogError> {
        Ok(Self::scope_head(
            reflog::Entity::find().filter(reflog::Column::RefName.eq(ref_name)),
            ref_name,
        )
        .order_by_desc(reflog::Column::Timestamp)
        .order_by_desc(reflog::Column::Id)
        .all(db)
        .await?)
    }

    /// Read at most the newest `limit` reflog entries for `ref_name` in
    /// newest-append-first (`id DESC`) order matching [`Self::find_recent_with_store`].
    pub async fn find_recent<C: ConnectionTrait>(
        db: &C,
        ref_name: &str,
        limit: usize,
    ) -> Result<Vec<Model>, ReflogError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        Ok(Self::scope_head(
            reflog::Entity::find().filter(reflog::Column::RefName.eq(ref_name)),
            ref_name,
        )
        .order_by_desc(reflog::Column::Id)
        .limit(u64::try_from(limit).unwrap_or(u64::MAX))
        .all(db)
        .await?)
    }

    /// Read all reflog entries for `ref_name` using an explicitly pinned
    /// [`WorktreeScope`] when `ref_name == "HEAD"`.
    pub async fn find_all_for_scope<C: ConnectionTrait>(
        db: &C,
        ref_name: &str,
        scope: &WorktreeScope,
    ) -> Result<Vec<Model>, ReflogError> {
        let mut query = reflog::Entity::find().filter(reflog::Column::RefName.eq(ref_name));
        if ref_name == HEAD {
            query = match scope.worktree_id() {
                Some(id) => query.filter(reflog::Column::WorktreeId.eq(id.to_string())),
                None => query.filter(reflog::Column::WorktreeId.is_null()),
            };
        }
        Ok(query
            .order_by_desc(reflog::Column::Timestamp)
            .order_by_desc(reflog::Column::Id)
            .all(db)
            .await?)
    }

    pub async fn find_one<C: ConnectionTrait>(
        db: &C,
        ref_name: &str,
    ) -> Result<Option<Model>, ReflogError> {
        Ok(Self::scope_head(
            reflog::Entity::find().filter(reflog::Column::RefName.eq(ref_name)),
            ref_name,
        )
        .order_by_desc(reflog::Column::Timestamp)
        .order_by_desc(reflog::Column::Id)
        .one(db)
        .await?)
    }

    /// Return the newest checkout/switch movement from the current worktree's
    /// HEAD reflog without loading the complete reflog into memory.
    pub async fn find_latest_navigation<C: ConnectionTrait>(
        db: &C,
    ) -> Result<Option<Model>, ReflogError> {
        Ok(Self::scope_head(
            reflog::Entity::find()
                .filter(reflog::Column::RefName.eq(HEAD))
                .filter(reflog::Column::Action.is_in(["switch", "checkout"])),
            HEAD,
        )
        .order_by_desc(reflog::Column::Timestamp)
        .order_by_desc(reflog::Column::Id)
        .one(db)
        .await?)
    }

    /// Read all reflog entries for `ref_name` directly from a [`crate::storage::GitStore`].
    pub async fn find_all_with_store(
        store: &dyn crate::storage::GitStore,
        ref_name: &str,
    ) -> Result<Vec<Model>, ReflogError> {
        let scope = WorktreeScope::current();
        Self::find_all_for_scope_with_store(store, ref_name, &scope).await
    }

    /// Read all reflog entries for `ref_name` from a [`crate::storage::GitStore`]
    /// using an explicitly pinned [`WorktreeScope`] for `HEAD`.
    pub async fn find_all_for_scope_with_store(
        store: &dyn crate::storage::GitStore,
        ref_name: &str,
        scope: &WorktreeScope,
    ) -> Result<Vec<Model>, ReflogError> {
        Self::find_for_scope_with_store_limited(store, ref_name, scope, None).await
    }

    /// Read at most the newest `limit` reflog entries for `ref_name` from a
    /// [`crate::storage::GitStore`] using the current [`WorktreeScope`].
    pub async fn find_recent_with_store(
        store: &dyn crate::storage::GitStore,
        ref_name: &str,
        limit: usize,
    ) -> Result<Vec<Model>, ReflogError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let scope = WorktreeScope::current();
        Self::find_for_scope_with_store_limited(store, ref_name, &scope, Some(limit)).await
    }

    async fn find_for_scope_with_store_limited(
        store: &dyn crate::storage::GitStore,
        ref_name: &str,
        scope: &WorktreeScope,
        limit: Option<usize>,
    ) -> Result<Vec<Model>, ReflogError> {
        let worktree_id = if ref_name == HEAD {
            scope.worktree_id()
        } else {
            None
        };
        let entries = store
            .list_reflog(ref_name, worktree_id, limit)
            .await
            .map_err(|err| ReflogError::Storage(err.to_string()))?;
        Ok(entries
            .into_iter()
            .map(|e| Model {
                id: e.id,
                ref_name: e.ref_name,
                old_oid: e.old_oid,
                new_oid: e.new_oid,
                committer_name: e.committer_name,
                committer_email: e.committer_email,
                timestamp: e.timestamp,
                action: e.action,
                message: e.message,
                worktree_id: e.worktree_id,
            })
            .collect())
    }

    /// Read the newest reflog entry for `ref_name` from a [`crate::storage::GitStore`].
    pub async fn find_one_with_store(
        store: &dyn crate::storage::GitStore,
        ref_name: &str,
    ) -> Result<Option<Model>, ReflogError> {
        let worktree_id = if ref_name == HEAD {
            crate::utils::util::current_worktree_id()
        } else {
            None
        };
        let entries = store
            .list_reflog(ref_name, worktree_id.as_deref(), Some(1))
            .await
            .map_err(|err| ReflogError::Storage(err.to_string()))?;
        Ok(entries.into_iter().next().map(|e| Model {
            id: e.id,
            ref_name: e.ref_name,
            old_oid: e.old_oid,
            new_oid: e.new_oid,
            committer_name: e.committer_name,
            committer_email: e.committer_email,
            timestamp: e.timestamp,
            action: e.action,
            message: e.message,
            worktree_id: e.worktree_id,
        }))
    }

    /// Read the newest switch/checkout HEAD reflog entry from a [`crate::storage::GitStore`].
    pub async fn find_latest_navigation_with_store(
        store: &dyn crate::storage::GitStore,
    ) -> Result<Option<Model>, ReflogError> {
        let entries = Self::find_all_with_store(store, HEAD).await?;
        Ok(entries
            .into_iter()
            .find(|e| e.action == "switch" || e.action == "checkout"))
    }

    /// Build a [`crate::storage::ReflogWrite`] from `context` for atomic commit
    /// alongside [`crate::storage::GitStore::update_ref_cas`].
    pub async fn build_reflog_write_with_store(
        cfg_store: &dyn crate::storage::ConfigStore,
        context: &ReflogContext,
        ref_to_log: &str,
    ) -> Result<crate::storage::ReflogWrite, ReflogError> {
        let scope = WorktreeScope::current();
        Self::build_reflog_write_for_scope_with_store(cfg_store, context, ref_to_log, &scope).await
    }

    /// Scoped counterpart of [`Self::build_reflog_write_with_store`] that pins
    /// the `worktree_id` of `HEAD` entries from `scope` instead of ambient cwd.
    pub async fn build_reflog_write_for_scope_with_store(
        cfg_store: &dyn crate::storage::ConfigStore,
        context: &ReflogContext,
        ref_to_log: &str,
        scope: &WorktreeScope,
    ) -> Result<crate::storage::ReflogWrite, ReflogError> {
        let name = cfg_store
            .get("user.name")
            .await
            .map_err(|err| ReflogError::Storage(format!("failed to read user.name: {err}")))?
            .map(|e| e.value)
            .unwrap_or_else(|| "mega".to_string());
        let email = cfg_store
            .get("user.email")
            .await
            .map_err(|err| ReflogError::Storage(format!("failed to read user.email: {err}")))?
            .map(|e| e.value)
            .unwrap_or_else(|| "admin@mega.org".to_string());
        let worktree_id = if ref_to_log == HEAD {
            scope.worktree_id().map(str::to_string)
        } else {
            None
        };
        Ok(crate::storage::ReflogWrite {
            ref_name: ref_to_log.to_string(),
            old_oid: context.old_oid.clone(),
            new_oid: context.new_oid.clone(),
            timestamp: timestamp_seconds(),
            committer_name: name,
            committer_email: email,
            action: context.action.effective_action(),
            message: context.to_string(),
            worktree_id,
        })
    }

    /// Migrate all reflog entries from `old_ref_name` to `new_ref_name` inside
    /// an existing connection/transaction, preserving every non-ID field in
    /// ascending `id` order, optionally appending a final `append_context`
    /// entry on `new_ref_name`, and removing the old reflog rows.
    ///
    /// Designed to be called inside the caller's write transaction so that any
    /// failure (including a SQLite trigger or busy/IO error on insert) rolls
    /// back atomically alongside the ref, HEAD, metadata, and config updates.
    pub async fn rename_reflog_with_conn<C: ConnectionTrait>(
        db: &C,
        old_ref_name: &str,
        new_ref_name: &str,
        append_context: Option<&ReflogContext>,
    ) -> Result<(), ReflogError> {
        ensure_reflog_table_exists(db).await?;

        let existing_old = Self::scope_head(
            reflog::Entity::find().filter(reflog::Column::RefName.eq(old_ref_name)),
            old_ref_name,
        )
        .order_by_asc(reflog::Column::Id)
        .all(db)
        .await?;

        // Clear any pre-existing destination reflog rows (for example when
        // force-overwriting a destination branch).
        let existing_new = Self::scope_head(
            reflog::Entity::find().filter(reflog::Column::RefName.eq(new_ref_name)),
            new_ref_name,
        )
        .all(db)
        .await?;
        for row in existing_new {
            let active: ActiveModel = row.into();
            for attempt in 0..=SQLITE_BUSY_MAX_RETRIES {
                match active.clone().delete(db).await {
                    Ok(_) => break,
                    Err(err) if is_sqlite_busy(&err) && attempt < SQLITE_BUSY_MAX_RETRIES => {
                        sleep(Duration::from_millis(
                            SQLITE_BUSY_RETRY_BASE_MS * (attempt as u64 + 1),
                        ))
                        .await;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        }

        let mut max_old_ts: i64 = 0;
        for row in &existing_old {
            if row.timestamp > max_old_ts {
                max_old_ts = row.timestamp;
            }
            let copied = ActiveModel {
                ref_name: Set(new_ref_name.to_string()),
                old_oid: Set(row.old_oid.clone()),
                new_oid: Set(row.new_oid.clone()),
                committer_name: Set(row.committer_name.clone()),
                committer_email: Set(row.committer_email.clone()),
                timestamp: Set(row.timestamp),
                action: Set(row.action.clone()),
                message: Set(row.message.clone()),
                worktree_id: Set(row.worktree_id.clone()),
                ..Default::default()
            };
            for attempt in 0..=SQLITE_BUSY_MAX_RETRIES {
                match copied.clone().insert(db).await {
                    Ok(_) => break,
                    Err(err) if is_sqlite_busy(&err) && attempt < SQLITE_BUSY_MAX_RETRIES => {
                        sleep(Duration::from_millis(
                            SQLITE_BUSY_RETRY_BASE_MS * (attempt as u64 + 1),
                        ))
                        .await;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        }

        if let Some(context) = append_context {
            let name = config::ConfigKv::get_with_conn(db, "user.name")
                .await
                .map_err(|err| ReflogError::Storage(format!("failed to read user.name: {err}")))?
                .map(|e| e.value)
                .unwrap_or_else(|| "mega".to_string());
            let email = config::ConfigKv::get_with_conn(db, "user.email")
                .await
                .map_err(|err| ReflogError::Storage(format!("failed to read user.email: {err}")))?
                .map(|e| e.value)
                .unwrap_or_else(|| "admin@mega.org".to_string());
            let worktree_id = if new_ref_name == HEAD {
                crate::utils::util::current_worktree_id()
            } else {
                None
            };
            let append_model = ActiveModel {
                ref_name: Set(new_ref_name.to_string()),
                old_oid: Set(context.old_oid.clone()),
                new_oid: Set(context.new_oid.clone()),
                action: Set(context.action.effective_action()),
                committer_name: Set(name),
                committer_email: Set(email),
                timestamp: Set(now_seconds().max(max_old_ts)),
                message: Set(context.to_string()),
                worktree_id: Set(worktree_id),
                ..Default::default()
            };
            for attempt in 0..=SQLITE_BUSY_MAX_RETRIES {
                match append_model.clone().insert(db).await {
                    Ok(_) => break,
                    Err(err) if is_sqlite_busy(&err) && attempt < SQLITE_BUSY_MAX_RETRIES => {
                        sleep(Duration::from_millis(
                            SQLITE_BUSY_RETRY_BASE_MS * (attempt as u64 + 1),
                        ))
                        .await;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        }

        for row in existing_old {
            let active: ActiveModel = row.into();
            for attempt in 0..=SQLITE_BUSY_MAX_RETRIES {
                match active.clone().delete(db).await {
                    Ok(_) => break,
                    Err(err) if is_sqlite_busy(&err) && attempt < SQLITE_BUSY_MAX_RETRIES => {
                        sleep(Duration::from_millis(
                            SQLITE_BUSY_RETRY_BASE_MS * (attempt as u64 + 1),
                        ))
                        .await;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        }

        Ok(())
    }

    /// Rename all reflog entries from `old_ref_name` to `new_ref_name` inside
    /// an existing connection/transaction without appending an extra record.
    pub async fn rename_ref_with_conn<C: ConnectionTrait>(
        db: &C,
        old_ref_name: &str,
        new_ref_name: &str,
    ) -> Result<(), ReflogError> {
        Self::rename_reflog_with_conn(db, old_ref_name, new_ref_name, None).await
    }

    /// Rename a local branch's reflog (`refs/heads/<old_branch>` ->
    /// `refs/heads/<new_branch>`) inside the caller's existing write
    /// transaction, optionally appending `append_context` (SY-05).
    pub async fn rename_branch_with_conn<C: ConnectionTrait>(
        db: &C,
        old_branch: &str,
        new_branch: &str,
        append_context: Option<&ReflogContext>,
    ) -> Result<(), ReflogError> {
        let old_ref = format!("refs/heads/{old_branch}");
        let new_ref = format!("refs/heads/{new_branch}");
        Self::rename_reflog_with_conn(db, &old_ref, &new_ref, append_context).await
    }

    /// Copy all reflog entries from `src_ref_name` to `dst_ref_name` inside an
    /// existing connection/transaction, preserving every non-ID field in
    /// ascending `id` order and optionally appending a final `append_context`
    /// entry on `dst_ref_name` while leaving `src_ref_name` untouched.
    ///
    /// When `src_ref_name == dst_ref_name` (same-name branch copy, BR-12), all
    /// existing rows are left intact in place and only `append_context` (if
    /// provided) is appended.
    pub async fn copy_reflog_with_conn<C: ConnectionTrait>(
        db: &C,
        src_ref_name: &str,
        dst_ref_name: &str,
        append_context: Option<&ReflogContext>,
    ) -> Result<(), ReflogError> {
        ensure_reflog_table_exists(db).await?;

        let existing_src = Self::scope_head(
            reflog::Entity::find().filter(reflog::Column::RefName.eq(src_ref_name)),
            src_ref_name,
        )
        .order_by_asc(reflog::Column::Id)
        .all(db)
        .await?;

        let mut max_src_ts: i64 = existing_src
            .iter()
            .map(|row| row.timestamp)
            .max()
            .unwrap_or(0);

        if src_ref_name != dst_ref_name {
            // Clear any pre-existing destination reflog rows (for example when
            // force-overwriting a destination branch with `-C`).
            let existing_dst = Self::scope_head(
                reflog::Entity::find().filter(reflog::Column::RefName.eq(dst_ref_name)),
                dst_ref_name,
            )
            .all(db)
            .await?;
            for row in existing_dst {
                let active: ActiveModel = row.into();
                for attempt in 0..=SQLITE_BUSY_MAX_RETRIES {
                    match active.clone().delete(db).await {
                        Ok(_) => break,
                        Err(err) if is_sqlite_busy(&err) && attempt < SQLITE_BUSY_MAX_RETRIES => {
                            sleep(Duration::from_millis(
                                SQLITE_BUSY_RETRY_BASE_MS * (attempt as u64 + 1),
                            ))
                            .await;
                        }
                        Err(err) => return Err(err.into()),
                    }
                }
            }

            for row in &existing_src {
                if row.timestamp > max_src_ts {
                    max_src_ts = row.timestamp;
                }
                let copied = ActiveModel {
                    ref_name: Set(dst_ref_name.to_string()),
                    old_oid: Set(row.old_oid.clone()),
                    new_oid: Set(row.new_oid.clone()),
                    committer_name: Set(row.committer_name.clone()),
                    committer_email: Set(row.committer_email.clone()),
                    timestamp: Set(row.timestamp),
                    action: Set(row.action.clone()),
                    message: Set(row.message.clone()),
                    worktree_id: Set(row.worktree_id.clone()),
                    ..Default::default()
                };
                for attempt in 0..=SQLITE_BUSY_MAX_RETRIES {
                    match copied.clone().insert(db).await {
                        Ok(_) => break,
                        Err(err) if is_sqlite_busy(&err) && attempt < SQLITE_BUSY_MAX_RETRIES => {
                            sleep(Duration::from_millis(
                                SQLITE_BUSY_RETRY_BASE_MS * (attempt as u64 + 1),
                            ))
                            .await;
                        }
                        Err(err) => return Err(err.into()),
                    }
                }
            }
        }

        if let Some(context) = append_context {
            let name = config::ConfigKv::get_with_conn(db, "user.name")
                .await
                .map_err(|err| ReflogError::Storage(format!("failed to read user.name: {err}")))?
                .map(|e| e.value)
                .unwrap_or_else(|| "mega".to_string());
            let email = config::ConfigKv::get_with_conn(db, "user.email")
                .await
                .map_err(|err| ReflogError::Storage(format!("failed to read user.email: {err}")))?
                .map(|e| e.value)
                .unwrap_or_else(|| "admin@mega.org".to_string());
            let worktree_id = if dst_ref_name == HEAD {
                crate::utils::util::current_worktree_id()
            } else {
                None
            };
            let append_model = ActiveModel {
                ref_name: Set(dst_ref_name.to_string()),
                old_oid: Set(context.old_oid.clone()),
                new_oid: Set(context.new_oid.clone()),
                action: Set(context.action.effective_action()),
                committer_name: Set(name),
                committer_email: Set(email),
                timestamp: Set(now_seconds().max(max_src_ts)),
                message: Set(context.to_string()),
                worktree_id: Set(worktree_id),
                ..Default::default()
            };
            for attempt in 0..=SQLITE_BUSY_MAX_RETRIES {
                match append_model.clone().insert(db).await {
                    Ok(_) => break,
                    Err(err) if is_sqlite_busy(&err) && attempt < SQLITE_BUSY_MAX_RETRIES => {
                        sleep(Duration::from_millis(
                            SQLITE_BUSY_RETRY_BASE_MS * (attempt as u64 + 1),
                        ))
                        .await;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        }

        Ok(())
    }

    /// lore.md 2.1: scope a HEAD-reflog query to the current worktree (branch
    /// reflogs are shared, unscoped).
    fn scope_head(
        query: sea_orm::Select<reflog::Entity>,
        ref_name: &str,
    ) -> sea_orm::Select<reflog::Entity> {
        if ref_name != HEAD {
            return query;
        }
        match crate::utils::util::current_worktree_id() {
            Some(id) => query.filter(reflog::Column::WorktreeId.eq(id)),
            None => query.filter(reflog::Column::WorktreeId.is_null()),
        }
    }
}

fn timestamp_seconds() -> i64 {
    let now = SystemTime::now();
    let since_the_epoch = now.duration_since(UNIX_EPOCH).expect("Time went backwards");
    since_the_epoch.as_secs() as i64
}

/// Executes a database operation within a transaction and records a reflog entry upon success.
///
/// This function acts as a safe, atomic wrapper for any operation that needs to be
/// recorded in the reflog. It ensures that the core operation and the creation of its
/// corresponding reflog entry either both succeed and are committed, or both fail and
/// are rolled back. This prevents inconsistent states where an action is performed
/// but not logged.
///
/// # Example
///
/// Here is how you would use `with_reflog` to wrap a `commit` operation.
///
/// ```rust,ignore
/// // 1. First, prepare the context for the reflog entry.
/// let reflog_context = ReflogContext {
///     old_oid: "previous_commit_hash".to_string(),
///     new_oid: "new_commit_hash".to_string(),
///     action: ReflogAction::Commit {
///         message: message.to_string(),
///     }
/// };
///
/// // 2. Define the core database operation as an async closure.
/// //    Note that all DB calls inside MUST use the provided `txn` handle.
/// let core_operation = |txn: &DatabaseTransaction| Box::pin(async move {
///     // This is where you move the branch pointer, update HEAD, etc.
///     // IMPORTANT: Use `_with_conn` variants of your helper functions.
///     Branch::update_branch_with_conn(txn, "main", "new_commit_hash", None).await;
///     Head::update_with_conn(txn, Head::Branch("main".to_string()), None).await;
///
///     // The closure must return a Result compatible with DbErr.
///     // You can use `ReflogError`.
///     Ok(())
/// });
///
/// // 3. Execute the wrapper.
/// match with_reflog(reflog_context, core_operation, true).await {
///     Ok(_) => println!("Commit and reflog recorded successfully."),
///     Err(e) => eprintln!("Operation failed: {:?}", e),
/// }
/// ```
/// # Parameters
///
/// * `context`: A `ReflogContext` struct...
/// * `operation`: An asynchronous closure that performs the core database work...
/// * `insert_ref`: A boolean flag. If `true`, a reflog entry will be created for the
///   current branch in addition to HEAD. If `false`, only HEAD will be logged. This should
///   be `false` for operations like `checkout` that only move HEAD.
pub async fn with_reflog<F>(
    context: ReflogContext,
    operation: F,
    insert_ref: bool,
) -> Result<(), ReflogError>
where
    for<'b> F: FnOnce(
        &'b DatabaseTransaction,
    ) -> Pin<Box<dyn Future<Output = Result<(), DbErr>> + Send + 'b>>,
    F: Send + 'static,
{
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|error| ReflogError::Storage(error.to_string()))?
    {
        crate::storage::StorageBackendKind::Redb => Err(ReflogError::Storage(
            "with_reflog requires a SQLite backend; use GitStore::update_ref_cas with ReflogWrite on redb repositories".to_string(),
        )),
        crate::storage::StorageBackendKind::Sqlite => {
            // §C.4.2: the reflog entry and the ref move it describes must land in the
            // database of the worktree this INVOCATION is acting on — the ambient
            // connection follows the cwd, so a moved cwd would record the move in
            // another repository's log (or fail to find the row it just wrote).
            let db = crate::internal::worktree_scope::request_db()
                .await
                .map_err(|error| {
                    ReflogError::Storage(format!(
                        "cannot open the repository database for this reflog write: {error}"
                    ))
                })?;
            // The caller's `operation` almost always READS before it writes (resolve
            // the branch, read HEAD, then move them), and a deferred transaction that
            // upgrades read→write gets `SQLITE_BUSY` immediately, without the busy
            // timeout — so a second worktree writing its own refs at the same moment
            // failed this one outright instead of queueing. Take the write lock up
            // front; see `db::begin_write_transaction`.
            let txn = crate::internal::db::begin_write_transaction(&db)
                .await
                .map_err(ReflogError::from)?;
            let result = async {
                operation(&txn).await.map_err(ReflogError::from)?;
                Reflog::insert(&txn, context, insert_ref).await?;
                Ok::<_, ReflogError>(())
            }
            .await;
            match result {
                Ok(()) => txn.commit().await.map_err(ReflogError::from),
                Err(err) => {
                    let _ = txn.rollback().await;
                    Err(err)
                }
            }
        }
    }
}

/// Check whether the current libra repo have a `reflog` table
async fn reflog_table_exists<C: ConnectionTrait>(db_conn: &C) -> Result<bool, ReflogError> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Sqlite,
        r#"
            SELECT COUNT(*)
            FROM sqlite_master
            WHERE type='table' AND name=?;
        "#,
        ["reflog".into()],
    );

    if let Some(result) = db_conn.query_one_raw(stmt).await? {
        let count = result.try_get_by_index(0).unwrap_or(0);
        if count == 0 {
            return Ok(false);
        }
    }

    Ok(true)
}

/// Ensures that the 'reflog' table and its associated indexes exist in the database.
/// If they do not exist, they will be created.
async fn ensure_reflog_table_exists<C: ConnectionTrait>(db: &C) -> Result<(), ReflogError> {
    if reflog_table_exists(db).await? {
        return Ok(());
    }

    println!("Warning: The current libra repo does not have a `reflog` table, creating one...");
    let create_table_stmt = Statement::from_string(
        DbBackend::Sqlite,
        r#"
            CREATE TABLE IF NOT EXISTS `reflog` (
                `id`              INTEGER PRIMARY KEY AUTOINCREMENT,
                `ref_name`        TEXT NOT NULL,
                `old_oid`         TEXT NOT NULL,
                `new_oid`         TEXT NOT NULL,
                `committer_name`  TEXT NOT NULL,
                `committer_email` TEXT NOT NULL,
                `timestamp`       INTEGER NOT NULL,
                `action`          TEXT NOT NULL,
                `message`         TEXT NOT NULL
            );
        "#
        .to_string(),
    );

    for attempt in 0..=SQLITE_BUSY_MAX_RETRIES {
        match db.execute_raw(create_table_stmt.clone()).await {
            Ok(_) => break,
            Err(err) if is_sqlite_busy(&err) && attempt < SQLITE_BUSY_MAX_RETRIES => {
                sleep(Duration::from_millis(
                    SQLITE_BUSY_RETRY_BASE_MS * (attempt as u64 + 1),
                ))
                .await;
            }
            Err(err) => return Err(err.into()),
        }
    }

    let create_index_stmt = Statement::from_string(
        DbBackend::Sqlite,
        r#"
            CREATE INDEX IF NOT EXISTS idx_ref_name_timestamp ON `reflog`(`ref_name`, `timestamp`);
        "#
        .to_string(),
    );

    for attempt in 0..=SQLITE_BUSY_MAX_RETRIES {
        match db.execute_raw(create_index_stmt.clone()).await {
            Ok(_) => break,
            Err(err) if is_sqlite_busy(&err) && attempt < SQLITE_BUSY_MAX_RETRIES => {
                sleep(Duration::from_millis(
                    SQLITE_BUSY_RETRY_BASE_MS * (attempt as u64 + 1),
                ))
                .await;
            }
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// `reflog expire`
// ---------------------------------------------------------------------------

/// Absolute cutoff used to decide whether a reflog entry is expired.
///
/// All CLI / config values are normalised to this type at the parse layer (a
/// single `now` subtraction), so the cleanup layer never re-derives durations:
/// `Never` disables the dimension, `All` matches every entry (Git's `all`
/// token, time-independent), and `Before(secs)` matches entries strictly older
/// than the absolute Unix second `secs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpireCutoff {
    Never,
    All,
    Before(i64),
}

/// Whether `timestamp` (absolute Unix seconds) is expired under `cutoff`.
pub fn is_expired(cutoff: ExpireCutoff, timestamp: i64) -> bool {
    match cutoff {
        ExpireCutoff::Never => false,
        ExpireCutoff::All => true,
        ExpireCutoff::Before(c) => timestamp < c,
    }
}

/// Options for [`expire_reflog`]. Cutoffs are already absolute (see
/// [`ExpireCutoff`]); booleans mirror the `git reflog expire` flags.
#[derive(Debug, Clone)]
pub struct ExpireOptions {
    pub expire: ExpireCutoff,
    pub expire_unreachable: ExpireCutoff,
    pub rewrite: bool,
    pub updateref: bool,
    pub stale_fix: bool,
    pub dry_run: bool,
}

impl Default for ExpireOptions {
    fn default() -> Self {
        // Default to `Never` so a bare construction (no config, no flags) never
        // prunes anything; the CLI injects the 90/30-day defaults explicitly.
        Self {
            expire: ExpireCutoff::Never,
            expire_unreachable: ExpireCutoff::Never,
            rewrite: false,
            updateref: false,
            stale_fix: false,
            dry_run: false,
        }
    }
}

/// Why a single reflog entry was pruned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PruneReason {
    Expired,
    Unreachable,
    Stale,
}

/// A pruned reflog entry, surfaced in `--verbose` / JSON output.
#[derive(Debug, Clone, Serialize)]
pub struct PrunedEntry {
    pub index: usize,
    pub old_oid: String,
    pub new_oid: String,
    pub reason: PruneReason,
}

/// Per-ref summary of an expire run.
#[derive(Debug, Clone, Serialize)]
pub struct ExpireResult {
    pub ref_name: String,
    pub scanned: usize,
    pub pruned: usize,
    pub rewritten: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pruned_entries: Vec<PrunedEntry>,
}

impl ExpireResult {
    pub fn empty(ref_name: String) -> Self {
        Self {
            ref_name,
            scanned: 0,
            pruned: 0,
            rewritten: 0,
            pruned_entries: Vec::new(),
        }
    }
}

/// Read `gc.reflogExpire` / `gc.reflogExpireUnreachable`, falling back to Git's
/// 90-day / 30-day defaults. Returns absolute [`ExpireCutoff`]s (the only `now`
/// subtraction happens here). Invalid values yield [`ReflogError::Config`].
pub async fn expire_defaults_with_conn<C: ConnectionTrait>(
    conn: &C,
) -> Result<(ExpireCutoff, ExpireCutoff), ReflogError> {
    let expire = read_expire_config(conn, "gc.reflogExpire", 90).await?;
    let unreachable = read_expire_config(conn, "gc.reflogExpireUnreachable", 30).await?;
    Ok((expire, unreachable))
}

async fn read_expire_config<C: ConnectionTrait>(
    conn: &C,
    key: &str,
    default_days: i64,
) -> Result<ExpireCutoff, ReflogError> {
    let value = config::ConfigKv::get_with_conn(conn, key)
        .await
        .map_err(|e| ReflogError::Config(e.to_string()))?
        .map(|entry| entry.value);
    match value {
        None => Ok(ExpireCutoff::Before(now_seconds() - default_days * 86_400)),
        Some(raw) => parse_expire_cutoff(&raw).ok_or_else(|| {
            ReflogError::Config(format!("{key}='{raw}' is not a valid expire value"))
        }),
    }
}

/// Parse a `gc.reflog*` config string into an absolute cutoff. Handles the
/// special tokens, a bare number of days, and the relative/absolute forms that
/// [`crate::internal::log::date_parser::parse_date`] understands. Returns `None`
/// when the value cannot be parsed (CLI parsing is handled separately).
pub fn parse_expire_cutoff(raw: &str) -> Option<ExpireCutoff> {
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "never" => return Some(ExpireCutoff::Never),
        "all" => return Some(ExpireCutoff::All),
        "now" => return Some(ExpireCutoff::Before(now_seconds())),
        _ => {}
    }
    // A bare integer is a number of days (Git's `gc.reflogExpire` default form).
    if let Ok(days) = trimmed.parse::<i64>() {
        return Some(ExpireCutoff::Before(now_seconds() - days * 86_400));
    }
    // Git's approxidate dotted form — the default `gc.pruneExpire` spelling
    // (`2.weeks.ago`, `3.days.ago`, …).
    if let Some(ts) = parse_dotted_ago(trimmed) {
        return Some(ExpireCutoff::Before(ts));
    }
    crate::internal::log::date_parser::parse_date(trimmed)
        .ok()
        .map(ExpireCutoff::Before)
}

/// Parse Git's `<n>.<unit>.ago` relative date into an absolute Unix timestamp
/// (units per Git's approxidate table: second/minute/hour/day/week/month/year,
/// month = 30 days and year = 365 days, matching [`crate::internal::log::date_parser`]).
fn parse_dotted_ago(raw: &str) -> Option<i64> {
    let lower = raw.to_ascii_lowercase();
    let mut parts = lower.split('.');
    let value: i64 = parts.next()?.parse().ok()?;
    let unit = parts.next()?;
    if parts.next()? != "ago" || parts.next().is_some() {
        return None;
    }
    let unit_secs = match unit {
        u if u.starts_with("second") => 1,
        u if u.starts_with("minute") || u == "min" => 60,
        u if u.starts_with("hour") => 3_600,
        u if u.starts_with("day") => 86_400,
        u if u.starts_with("week") => 7 * 86_400,
        u if u.starts_with("month") => 30 * 86_400,
        u if u.starts_with("year") => 365 * 86_400,
        _ => return None,
    };
    Some(now_seconds() - value * unit_secs)
}

fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        // INVARIANT: the system clock is after the Unix epoch on any supported host.
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Collect the set of commit OIDs reachable from `tips`, using the injected
/// `load_parents` (OID → its parent OIDs). Iterative (explicit stack + visited
/// set) so arbitrarily long chains never overflow the stack and synthetic
/// cycles terminate.
pub fn collect_reachable<F>(tips: &[String], mut load_parents: F) -> HashSet<String>
where
    F: FnMut(&str) -> Option<Vec<String>>,
{
    let mut visited = HashSet::new();
    let mut stack: Vec<String> = tips.iter().filter(|t| !t.is_empty()).cloned().collect();
    while let Some(oid) = stack.pop() {
        if !visited.insert(oid.clone()) {
            continue;
        }
        if let Some(parents) = load_parents(&oid) {
            for parent in parents {
                if !visited.contains(&parent) {
                    stack.push(parent);
                }
            }
        }
    }
    visited
}

/// Expire a single ref's reflog inside the caller's connection/transaction.
///
/// `load_parents` resolves a commit OID to its parent OIDs (for reachability),
/// `is_commit` reports whether an OID resolves to a commit (for `--stale-fix`),
/// and `resolve_commit_oid` peels tag OIDs to their underlying commit OID (for
/// reachability start points and membership checks, leaving stored OIDs
/// unchanged); all three are injected so this layer stays free of the object
/// store and is unit-testable with synthetic graphs. Honors `dry_run` (computes
/// the plan but performs no writes).
pub async fn expire_reflog_with_conn<C, LP, LC, RC>(
    conn: &C,
    ref_name: &str,
    options: &ExpireOptions,
    mut load_parents: LP,
    is_commit: LC,
    resolve_commit_oid: RC,
) -> Result<ExpireResult, ReflogError>
where
    C: ConnectionTrait,
    LP: FnMut(&str) -> Option<Vec<String>>,
    LC: Fn(&str) -> bool,
    RC: Fn(&str) -> Option<String>,
{
    // Entries are returned newest-first (timestamp DESC).
    let entries = Reflog::find_all(conn, ref_name).await?;
    let mut result = ExpireResult::empty(ref_name.to_string());
    result.scanned = entries.len();
    if entries.is_empty() {
        return Ok(result);
    }

    // Reachability is computed from the ref's current tip (newest new_oid),
    // peeling annotated/nested tag OIDs to their commit target first (ADR-TG-10).
    let reachable = if matches!(options.expire_unreachable, ExpireCutoff::Never) {
        HashSet::new()
    } else {
        let tip =
            resolve_commit_oid(&entries[0].new_oid).unwrap_or_else(|| entries[0].new_oid.clone());
        collect_reachable(&[tip], &mut load_parents)
    };

    // Decide which entries to prune. Precedence: stale > expired > unreachable.
    let mut doomed: Vec<(usize, &Model, PruneReason)> = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let reason = if options.stale_fix && !is_commit(&entry.new_oid) {
            Some(PruneReason::Stale)
        } else if is_expired(options.expire, entry.timestamp) {
            Some(PruneReason::Expired)
        } else if is_expired(options.expire_unreachable, entry.timestamp)
            && !resolve_commit_oid(&entry.new_oid)
                .is_some_and(|commit_oid| reachable.contains(&commit_oid))
        {
            Some(PruneReason::Unreachable)
        } else {
            None
        };
        if let Some(reason) = reason {
            doomed.push((index, entry, reason));
        }
    }

    result.pruned = doomed.len();
    result.pruned_entries = doomed
        .iter()
        .map(|(index, entry, reason)| PrunedEntry {
            index: *index,
            old_oid: entry.old_oid.clone(),
            new_oid: entry.new_oid.clone(),
            reason: *reason,
        })
        .collect();

    if options.dry_run || doomed.is_empty() {
        return Ok(result);
    }

    let doomed_ids: HashSet<i64> = doomed.iter().map(|(_, entry, _)| entry.id).collect();

    // `--rewrite`: keep the surviving chain continuous. Each surviving entry's
    // `old_oid` becomes the `new_oid` of the next-older surviving entry (entries
    // are newest-first, so "next older" is the following surviving index).
    if options.rewrite {
        let survivors: Vec<&Model> = entries
            .iter()
            .filter(|entry| !doomed_ids.contains(&entry.id))
            .collect();
        for window in survivors.windows(2) {
            let (newer, older) = (window[0], window[1]);
            if newer.old_oid != older.new_oid {
                conn.execute_raw(Statement::from_sql_and_values(
                    DbBackend::Sqlite,
                    "UPDATE reflog SET old_oid = ? WHERE id = ?;",
                    [older.new_oid.clone().into(), newer.id.into()],
                ))
                .await?;
                result.rewritten += 1;
            }
        }
    }

    for entry in &entries {
        if doomed_ids.contains(&entry.id) {
            conn.execute_raw(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "DELETE FROM reflog WHERE id = ?;",
                [entry.id.into()],
            ))
            .await?;
        }
    }

    // `--updateref`: move a local branch tip to the newest surviving entry.
    // Symbolic HEAD and remote-tracking refs are intentionally skipped (Git
    // ignores `--updateref` for symbolic references).
    if options.updateref
        && let Some(branch) = ref_name.strip_prefix("refs/heads/")
        && let Some(newest_survivor) = entries.iter().find(|entry| !doomed_ids.contains(&entry.id))
    {
        crate::internal::branch::Branch::update_branch_with_conn(
            conn,
            branch,
            &newest_survivor.new_oid,
            None,
        )
        .await
        .map_err(|e| ReflogError::Config(format!("failed to update branch '{branch}': {e}")))?;
    }

    Ok(result)
}

/// Transaction-opening wrapper around [`expire_reflog_with_conn`]: the whole
/// per-ref prune/rewrite/updateref runs in one transaction and rolls back on
/// any failure.
pub async fn expire_reflog<C, LP, LC, RC>(
    db: &C,
    ref_name: &str,
    options: &ExpireOptions,
    load_parents: LP,
    is_commit: LC,
    resolve_commit_oid: RC,
) -> Result<ExpireResult, ReflogError>
where
    C: ConnectionTrait + TransactionTrait<Transaction = sea_orm::DatabaseTransaction>,
    LP: FnMut(&str) -> Option<Vec<String>> + Send + 'static,
    LC: Fn(&str) -> bool + Send + 'static,
    RC: Fn(&str) -> Option<String> + Send + 'static,
{
    let ref_name = ref_name.to_string();
    let options = options.clone();
    // Expiry READS the ref's entries before it deletes any, so it takes the
    // write lock up front (`db::begin_write_transaction`).
    let result = crate::internal::db::write_transaction(db, move |txn| {
        Box::pin(async move {
            expire_reflog_with_conn(
                txn,
                &ref_name,
                &options,
                load_parents,
                is_commit,
                resolve_commit_oid,
            )
            .await
            .map_err(|e| DbErr::Custom(e.to_string()))
        })
    })
    .await?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use sea_orm::{DbErr, TransactionError};

    use super::ReflogError;

    /// The cause is part of the message.
    ///
    /// This used to pin the causeless text, which is what let a branch
    /// refused because another worktree had it checked out arrive at the
    /// command as a bare "failed to update reflog" — classified as an I/O
    /// fault, because the only thing that identified it had been thrown away
    /// (plan-20260714 §C.13).
    #[test]
    fn reflog_error_display_carries_its_cause() {
        assert_eq!(
            ReflogError::DatabaseError(DbErr::Custom("underlying detail".to_string())).to_string(),
            "failed to access reflog storage: Custom Error: underlying detail",
        );
        assert_eq!(
            ReflogError::TransactionError(TransactionError::Transaction(DbErr::Custom(
                "underlying detail".to_string()
            )))
            .to_string(),
            "failed to update reflog: Custom Error: underlying detail",
        );
    }

    #[test]
    fn reflog_error_display_config_variant() {
        assert_eq!(
            ReflogError::Config("gc.reflogExpire='x' is not a valid expire value".to_string())
                .to_string(),
            "invalid reflog expire config: gc.reflogExpire='x' is not a valid expire value",
        );
    }

    #[test]
    fn is_expired_matches_cutoff_semantics() {
        use super::{ExpireCutoff, is_expired};
        assert!(!is_expired(ExpireCutoff::Never, 0));
        assert!(!is_expired(ExpireCutoff::Never, i64::MAX));
        assert!(is_expired(ExpireCutoff::All, 0));
        assert!(is_expired(ExpireCutoff::All, i64::MAX));
        assert!(is_expired(ExpireCutoff::Before(100), 99));
        assert!(!is_expired(ExpireCutoff::Before(100), 100)); // boundary: == cutoff is kept
        assert!(!is_expired(ExpireCutoff::Before(100), 101));
    }

    #[test]
    fn parse_expire_cutoff_special_tokens_and_days() {
        use super::{ExpireCutoff, parse_expire_cutoff};
        assert_eq!(parse_expire_cutoff("never"), Some(ExpireCutoff::Never));
        assert_eq!(parse_expire_cutoff("NEVER"), Some(ExpireCutoff::Never));
        assert_eq!(parse_expire_cutoff("all"), Some(ExpireCutoff::All));
        assert!(matches!(
            parse_expire_cutoff("now"),
            Some(ExpireCutoff::Before(_))
        ));
        // A bare number is a count of days back from now.
        assert!(matches!(
            parse_expire_cutoff("90"),
            Some(ExpireCutoff::Before(_))
        ));
        assert!(matches!(
            parse_expire_cutoff("10 days ago"),
            Some(ExpireCutoff::Before(_))
        ));
        assert_eq!(parse_expire_cutoff("not-a-date"), None);
    }

    #[test]
    fn collect_reachable_includes_all_parents_and_terminates_on_cycle() {
        use std::collections::HashMap;

        use super::collect_reachable;

        // Merge graph: m -> {a, b}, a -> base, b -> base, base -> {}.
        let mut graph: HashMap<&str, Vec<String>> = HashMap::new();
        graph.insert("m", vec!["a".to_string(), "b".to_string()]);
        graph.insert("a", vec!["base".to_string()]);
        graph.insert("b", vec!["base".to_string()]);
        graph.insert("base", vec![]);
        let reachable = collect_reachable(&["m".to_string()], |oid| graph.get(oid).cloned());
        for expected in ["m", "a", "b", "base"] {
            assert!(reachable.contains(expected), "missing {expected}");
        }

        // A synthetic cycle x -> y -> x must terminate (only true via injected loader).
        let mut cyclic: HashMap<&str, Vec<String>> = HashMap::new();
        cyclic.insert("x", vec!["y".to_string()]);
        cyclic.insert("y", vec!["x".to_string()]);
        let visited = collect_reachable(&["x".to_string()], |oid| cyclic.get(oid).cloned());
        assert_eq!(visited.len(), 2);
    }

    #[test]
    fn rebase_reflog_action_and_details_format_matches_git() {
        use super::{ReflogAction, ReflogContext};

        let ctx = ReflogContext {
            old_oid: "0".repeat(40),
            new_oid: "1".repeat(40),
            action: ReflogAction::Rebase {
                state: "start".to_string(),
                details: "checkout main".to_string(),
            },
        };
        assert_eq!(ctx.to_string(), "checkout main");
        // Without GIT_REFLOG_ACTION override in the test environment, action
        // formats as `rebase (start)` so `%gs` renders `rebase (start): checkout main`.
        if std::env::var("GIT_REFLOG_ACTION")
            .ok()
            .filter(|v| !v.is_empty())
            .is_none()
        {
            assert_eq!(ctx.action.effective_action(), "rebase (start)");
            assert_eq!(
                format!("{}: {}", ctx.action.effective_action(), ctx),
                "rebase (start): checkout main"
            );
        }
    }

    #[cfg(feature = "storage-sqlite")]
    #[tokio::test]
    async fn find_recent_sqlite_orders_by_id_desc_with_skewed_timestamps() {
        use sea_orm::{ActiveModelTrait, ActiveValue::Set};

        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("libra.db");
        let db = crate::internal::db::create_database(db_path.to_str().unwrap())
            .await
            .expect("create sqlite db");
        let o0 = "0".repeat(40);
        let o1 = "1".repeat(40);
        let o2 = "2".repeat(40);

        for (old, new, ts, msg) in [
            (&o0, &o1, 2_000i64, "first"),
            (&o1, &o2, 1_000i64, "second"),
        ] {
            super::ActiveModel {
                ref_name: Set("refs/heads/main".to_string()),
                old_oid: Set(old.clone()),
                new_oid: Set(new.clone()),
                committer_name: Set("Test".to_string()),
                committer_email: Set("t@example.com".to_string()),
                timestamp: Set(ts),
                action: Set("commit".to_string()),
                message: Set(msg.to_string()),
                worktree_id: Set(None),
                ..Default::default()
            }
            .save(&db)
            .await
            .expect("insert reflog row");
        }

        let recent = super::Reflog::find_recent(&db, "refs/heads/main", 2)
            .await
            .expect("find_recent");
        assert_eq!(
            recent
                .iter()
                .map(|r| (r.new_oid.as_str(), r.timestamp))
                .collect::<Vec<_>>(),
            vec![(o2.as_str(), 1_000), (o1.as_str(), 2_000)]
        );
    }

    #[cfg(feature = "storage-redb")]
    #[tokio::test]
    async fn find_recent_redb_orders_by_id_desc_with_skewed_timestamps() {
        use crate::storage::{GitStore, RedbGitStore, RefKey, RefTarget, ReflogWrite};

        let tmp = tempfile::tempdir().expect("tempdir");
        let store = RedbGitStore::create(tmp.path().join("git.redb")).expect("create redb store");
        let key = RefKey::LocalBranch {
            name: "main".to_string(),
        };
        let o0 = "0".repeat(40);
        let o1 = "1".repeat(40);
        let o2 = "2".repeat(40);

        store
            .update_ref_cas(
                &key,
                None,
                Some(&RefTarget::Direct(o1.clone())),
                &[ReflogWrite {
                    ref_name: "refs/heads/main".to_string(),
                    old_oid: o0,
                    new_oid: o1.clone(),
                    timestamp: 2_000,
                    committer_name: "Test".to_string(),
                    committer_email: "t@example.com".to_string(),
                    action: "commit".to_string(),
                    message: "first".to_string(),
                    worktree_id: None,
                }],
            )
            .await
            .expect("first redb update");
        store
            .update_ref_cas(
                &key,
                Some(&RefTarget::Direct(o1.clone())),
                Some(&RefTarget::Direct(o2.clone())),
                &[ReflogWrite {
                    ref_name: "refs/heads/main".to_string(),
                    old_oid: o1.clone(),
                    new_oid: o2.clone(),
                    timestamp: 1_000,
                    committer_name: "Test".to_string(),
                    committer_email: "t@example.com".to_string(),
                    action: "commit".to_string(),
                    message: "second".to_string(),
                    worktree_id: None,
                }],
            )
            .await
            .expect("second redb update");

        let recent = super::Reflog::find_recent_with_store(&store, "refs/heads/main", 2)
            .await
            .expect("find_recent_with_store");
        assert_eq!(
            recent
                .iter()
                .map(|r| (r.new_oid.as_str(), r.timestamp))
                .collect::<Vec<_>>(),
            vec![(o2.as_str(), 1_000), (o1.as_str(), 2_000)]
        );
    }
}
