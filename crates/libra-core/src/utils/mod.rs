//! Core utilities module aggregator exposing storage, path, object, LFS, D1 client, and testing helpers.

pub mod error;
pub mod funcname;
pub mod fuse;
pub mod output;

pub mod approxidate;
#[doc(hidden)]
pub mod atomic_stream;
pub mod atomic_write;
pub mod attributes;
pub mod backoff;
#[doc(hidden)]
pub mod beneath;
pub mod client_storage;
#[doc(hidden)]
pub mod command_line;
#[doc(hidden)]
pub mod commit_msg;
pub mod config_color;
pub mod d1_client;
pub mod diff_format;
pub mod grep_pattern;
#[doc(hidden)]
pub mod http_policy;
pub mod i18n;
pub mod ignore;
pub mod index_ext;
pub mod index_path;
pub mod json;
pub mod lfs;
pub mod log_config;
#[cfg(feature = "fastcdc")]
pub mod media;
pub mod object;
pub mod object_ext;
pub mod pager;
pub mod path;
pub mod path_case;
pub mod path_ext;
pub mod path_ntfs;
pub mod pathspec;
#[doc(hidden)]
pub mod preview_object;
#[doc(hidden)]
pub mod preview_scratch;
pub mod read_policy;
pub mod redact;
pub mod resource_limits;
pub mod shared_perm;
pub mod shell_cmd;
pub mod stat_diff;
pub mod storage;
pub mod storage_ext;
#[cfg(feature = "otlp")]
pub mod telemetry;
pub mod test;
pub mod text;
pub mod thin_pack;
pub mod tree;
pub mod tree_attributes;
pub mod util;
#[cfg(windows)]
#[doc(hidden)]
pub mod windows_fs;
#[cfg(target_os = "windows")]
#[doc(hidden)]
pub mod windows_hooks;
#[cfg(windows)]
#[doc(hidden)]
pub mod windows_process;
pub mod worktree;
pub mod worktree_blob;
#[doc(hidden)]
pub mod worktree_conversion;
pub mod worktree_layout;
