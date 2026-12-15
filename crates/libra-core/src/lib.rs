#![cfg_attr(windows, feature(windows_by_handle))]
#![allow(unknown_lints, clippy::large_unopt_stack_frames)]

//! Core storage, repository metadata, object I/O, and shared utilities for Libra.
//!
//! This crate is an internal workspace package (`publish = false`). Public
//! items marked `#[doc(hidden)]` are internal cross-crate ports and shared
//! primitives for sibling workspace crates, not a stable external API.

pub mod internal;
pub mod storage;
pub mod utils;
