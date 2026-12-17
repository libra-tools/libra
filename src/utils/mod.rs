//! Utilities module aggregator exposing storage, path, object, LFS, D1 client, and testing helpers.

#[cfg(feature = "fastcdc")]
pub use libra_core::utils::media;
#[cfg(feature = "otlp")]
pub use libra_core::utils::telemetry;
pub use libra_core::utils::{
    approxidate, attributes, backoff, client_storage, command_line, config_color, d1_client,
    diff_format, error, funcname, fuse, grep_pattern, i18n, ignore, index_ext, index_path, json,
    lfs, log_config, object, object_ext, output, pager, path, path_case, path_ext, pathspec,
    read_policy, redact, resource_limits, shared_perm, stat_diff, storage, storage_ext, text,
    thin_pack, tree, tree_attributes, util, worktree, worktree_blob, worktree_layout,
};
pub(crate) use libra_core::utils::{
    atomic_stream, beneath, preview_object, preview_scratch, worktree_conversion,
};
#[cfg(windows)]
pub(crate) use libra_core::utils::{windows_fs, windows_process};

pub mod atomic_write;
pub mod convert;
pub mod git_color;
pub mod index_tx;
pub(crate) mod lfs_smudge;
pub(crate) mod pack_install_lock;
pub mod test;
pub mod trace;
pub mod trace2;
pub(crate) mod versioncmp;

#[cfg(test)]
mod ignore_cli_tests;
#[cfg(test)]
mod util_cli_tests;
