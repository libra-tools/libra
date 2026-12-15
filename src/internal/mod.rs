//! Internal layer for the Libra runtime.
//!
//! Core repository, database, and metadata modules live in `crates/libra-core`
//! (with SeaORM entities in `crates/libra-model`), and AI capture/bridge/review
//! modules live in `crates/libra-ai`. All are transparently re-exported here
//! alongside the root-owned `completion`, `protocol`, and `repo_hooks` modules.

pub use libra_ai as ai;
pub use libra_core::internal::{
    account, alternates, auth, branch, change, config, config_file, config_ownership, db, deps,
    dirty, filter_process, head, layer, log, maintenance_lock, merge_base, metadata, model,
    mutable_state_ownership, notes, object_format, obliteration, operation, pack_writer,
    patch_mode, process_terminate, pseudo_ref, reflog, revision_ordinal, sequencer, shallow,
    sparse, sparse_checkout, tag, tree_plumbing, upgrade, vault, workspace, worktree_io,
    worktree_scope,
};

pub mod completion;
pub mod gitmodules;
pub mod protocol;
pub mod ref_storage_format;
pub mod repo_hooks;
pub mod symbolic_ref;

#[cfg(test)]
#[path = "../../crates/libra-core/src/internal/source_scan.rs"]
pub mod source_scan;

#[cfg(test)]
mod ai_root_tests;
#[cfg(test)]
mod metadata_ai_tests;
