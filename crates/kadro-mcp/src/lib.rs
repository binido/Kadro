//! Thin MCP stdio adapter crate for Kadro.
//!
//! Translates typed MCP tool calls over `stdio` into local length-prefixed JSON IPC requests
//! to the running Kadro.app process.

pub mod ipc_client;
pub mod server;
