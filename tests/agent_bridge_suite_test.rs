#![recursion_limit = "256"]

//! Aggregated integration test entry point for the `agent_bridge` family.
//!
//! Each bridge topic lives in its own submodule under `tests/agent_bridge_suite/`
//! so Cargo compiles and links one shared test binary instead of 14 separate
//! heavy binaries. `tests/agent_bridge_span_test.rs` stays standalone because it
//! installs a process-global tracing subscriber.

mod agent_bridge_suite;
