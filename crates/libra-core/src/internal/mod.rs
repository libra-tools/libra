//! Core internal layer for the Libra runtime.

pub mod account;
pub mod alternates;
pub mod auth;
pub mod branch;
#[doc(hidden)]
pub mod bridge_test_seams;
pub mod change;
pub mod config;
pub mod config_file;
pub mod config_ownership;
pub mod db;
pub mod deps;
pub mod dirty;
pub mod filter_process;
pub mod gitmodules;
pub mod head;
#[doc(hidden)]
pub mod index_pack;
#[doc(hidden)]
pub mod io_deadline;
pub mod layer;
pub mod log;
pub mod maintenance_lock;
pub mod merge_base;
pub mod metadata;
#[doc(hidden)]
pub mod metadata_types;
pub use libra_model as model;
pub mod mutable_state_ownership;
pub mod notes;
pub mod object_format;
#[doc(hidden)]
pub mod object_io;
pub mod obliteration;
pub mod operation;
pub mod pack_bitmap;
pub mod pack_writer;
pub mod patch_mode;
pub mod process_terminate;
pub mod pseudo_ref;
pub mod reflog;
#[doc(hidden)]
pub mod replace;
pub mod revision_ordinal;
#[doc(hidden)]
pub mod scoped_config;
pub mod sequencer;
pub mod shallow;
#[cfg(test)]
pub mod source_scan;
#[cfg(test)]
mod source_scan_tests;
pub mod sparse;
pub mod sparse_checkout;
#[doc(hidden)]
pub mod status_io_worker;
#[doc(hidden)]
pub mod status_types;
pub mod tag;
pub mod tree_plumbing;
pub mod upgrade;
pub mod vault;
pub mod workspace;
pub mod worktree_io;
#[doc(hidden)]
pub mod worktree_registry;
pub mod worktree_scope;
