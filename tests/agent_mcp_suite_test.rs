//! Aggregated integration test entry point for the `agent_mcp` family.
//!
//! Each MCP topic lives in its own submodule under `tests/agent_mcp_suite/` so
//! Cargo compiles and links one shared test binary instead of 5 separate
//! binaries. `tests/agent_mcp_span_test.rs` stays standalone because it installs
//! a process-global tracing subscriber.

mod agent_mcp_suite;
