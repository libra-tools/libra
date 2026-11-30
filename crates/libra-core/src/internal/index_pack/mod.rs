//! Core pack-index (`.idx` v1/v2) builder primitives shared by `pack_writer`,
//! `local` storage, and `command::index_pack`.

pub mod support;
pub mod v1;
pub mod v2;

pub use v1::{build_index_v1, build_index_v1_inner};
pub use v2::{build_index_v2, build_index_v2_inner};
