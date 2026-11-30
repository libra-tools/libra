//! Aggregated integration test entry point for the operation-log
//! (`operation_*` / `op_*`) family.
//!
//! Each operation-log topic lives in its own submodule under
//! `tests/operation_suite/` so Cargo compiles and links one shared test binary
//! instead of 6 separate heavy binaries.

mod operation_suite;
