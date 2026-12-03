//! MCP server front end for `libra agent mcp`.
//!
//! Protocol constants, the tool registry, write sessions, private locks,
//! and the stdio transport live here.
//! The DeepSeek Harness bridge is a separate front end and is not modified.

pub mod exec;
pub mod lock;
pub mod output;
pub mod protocol;
pub mod rate;
pub mod session;
pub mod stdio;
pub mod tools;
