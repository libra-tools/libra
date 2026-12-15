//! SeaORM model for the Repository-only `symbolic_reference` table (SY-01 / SY-12).
//!
//! Stores generic non-HEAD / non-remote-HEAD symbolic references scoped by
//! `worktree_id` (`None` for shared `refs/*` and main-worktree root refs,
//! `Some(id)` for linked-worktree root refs).

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "symbolic_reference")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = true)]
    pub id: i64,
    /// Full refname (`refs/...`) or root-level pseudoref name (e.g., `DANGLING_HEAD`).
    pub name: String,
    /// Verbatim symbolic target (may be a full refname, self-reference, or dangling name like `nowhere`).
    pub target: String,
    /// `None` (`NULL`) for shared `refs/*` and main-worktree root symrefs; `Some(id)` for linked worktrees.
    pub worktree_id: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
