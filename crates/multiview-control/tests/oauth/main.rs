//! Browser sign-in for MCP clients (#1072), through the real front-door router.
#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::too_many_lines
)]

mod fixture;
mod http;
#[path = "../support/mod.rs"]
mod support;
