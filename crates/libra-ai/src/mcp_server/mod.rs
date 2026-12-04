//! MCP server front end for `libra agent mcp`.
//!
//! Protocol constants, legacy and modern (`2026-07-28`) era dispatch, the tool
//! registry, write sessions, private locks, rate limiting, and the stdio and
//! loopback Streamable HTTP transports live here.
//! The DeepSeek Harness bridge is a separate front end and is not modified.

pub mod exec;
pub mod http;
pub mod lock;
pub mod modern;
pub mod output;
pub mod protocol;
pub mod rate;
pub mod session;
pub mod stdio;
pub mod tools;
