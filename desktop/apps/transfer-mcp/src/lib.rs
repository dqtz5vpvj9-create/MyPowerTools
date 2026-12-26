//! Standalone Rust port of `MyPowerTools.TransferMcp` and its underlying
//! `TransferCli` command engine.
//!
//! Exposes authenticated loopback HTTP endpoints (`/health` and stateless MCP
//! Streamable HTTP `/mcp`) backed by Runner HostControl over OS-native IPC
//! via [`mpt_protocol`].

pub mod cli;
pub mod config;
pub mod http;
pub mod invoker;
pub mod mcp;
pub mod tools;
