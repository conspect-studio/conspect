//! Browser sign-in for MCP clients (#1072), through the real front-door router.
#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    // reason: `json!` literals read best passed directly.
    clippy::needless_pass_by_value,
    clippy::too_many_lines
)]

mod admin;
mod fixture;
mod http;
mod mcp;
mod registered;
#[path = "../support/mod.rs"]
mod support;
mod upgrade;
