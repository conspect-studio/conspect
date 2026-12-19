//! # multiview-core
//!
//! Shared types and traits for the **Multiview** live video multiview engine.
//! This crate is pure-Rust (no FFI) and is depended on by every other crate.
//! See `docs/architecture/conventions.md` for the canonical model and invariants.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod alarm;
pub mod alpha;
pub mod color;
pub mod encoded_packet;
pub mod error;
pub mod event_overlay;
pub mod fabric;
pub mod frame;
pub mod layout;
pub mod pixel;
pub mod presentation;
pub mod redact;
pub mod source_event;
pub mod source_event_index;
pub mod stream;
pub mod switcher;
pub mod tally;
pub mod time;
pub mod traits;
pub mod wallclock;

pub use error::{Error, Result};
