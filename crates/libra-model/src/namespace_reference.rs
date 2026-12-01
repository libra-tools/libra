//! SeaORM model for the Repository-only `namespace_reference` table storing
//! namespaced Git references keyed uniquely by `(namespace, refname)`.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "namespace_reference")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = true)]
    pub id: i64,
    /// Normalized non-empty Git namespace (e.g., `foo` or `foo/bar`).
    pub namespace: String,
    /// Full refname within the namespace (e.g., `refs/heads/main`, `refs/tags/v1`).
    pub refname: String,
    /// Target object ID stored in hex.
    pub target_oid: String,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
