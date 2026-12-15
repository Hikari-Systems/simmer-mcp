//! simmer-mcp: an MCP server over one Simmer instance's admin API.
//!
//! Layers, outermost first: `main.rs` (the composition root: HTTP transport,
//! OIDC, the access gate, the login page) → `tools` (the MCP surface) →
//! `clients` (Simmer's admin API over HTTP) → the foundation (`access`,
//! `config`, `error`, `instructions`).

pub mod access;
pub mod clients;
pub mod config;
pub mod error;
pub mod instructions;
pub mod tools;
