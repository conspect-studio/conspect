//! Browser sign-in for MCP clients (#1072, ADR-W036): OAuth 2.1 authorization
//! code with PKCE, for clients identified by a metadata document and for apps
//! that an administrator registered (#1139).
//!
//! * [`table`]: grants and token rules. Pure, with an injected clock.
//! * `flow`: pending requests and one-time codes, in memory only.
//! * [`registered`]: registered apps, their ids and secrets.
//! * `store`: the two private files.
//! * [`service`]: serialised, durable changes and everything above together.
//! * [`client`]: client metadata documents and the fetcher seam. The guarded
//!   HTTPS fetcher needs the `catalogue` feature (every release preset has it);
//!   without it sign-in stays off.
//! * [`redirect`]: which redirect URIs are allowed, and the answer URL.
//! * `credentials`: who sends a token request.
//! * `http`: the endpoints, mounted on the front door only.
//! * [`page`]: the HTML the operator sees.
//! * `limits`: per-IP limits.
//!
//! Only `/mcp` accepts a token issued here. Everything runs on the control
//! plane; file I/O runs on a thread of its own, one save at a time, behind a
//! queue of fixed length; nothing reaches the output
//! clock (invariants 1 and 10). No error, log line or `Debug` output carries
//! a key, code, token, verifier or `state`.

pub mod client;
mod credentials;
#[cfg(feature = "catalogue")]
pub mod fetch;
mod flow;
pub(crate) mod http;
mod limits;
pub mod page;
pub mod redirect;
pub mod registered;
mod secret;
pub mod service;
mod store;
pub mod table;
#[cfg(test)]
mod testing;

pub use flow::{CODE_TTL, PENDING_TTL};
pub use http::audit_dropped;
pub use secret::{Digest, GrantId, MacKey};
pub use service::OAuth;
pub use store::{detached, load};

/// Why an operation failed. Carries no request data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum OAuthError {
    /// The OS random source or the task runtime failed.
    #[error("sign-in is temporarily unavailable")]
    Unavailable,
    /// The grant file is insecure, unreadable, corrupt or not writable.
    #[error("connected-app storage is unavailable or corrupt")]
    Storage,
    /// Too many connected apps or sign-ins in progress.
    #[error("too many connected apps or sign-ins in progress")]
    Full,
    /// Too many changes already wait for the disk. Nothing was queued.
    #[error("too many connected-app changes are waiting for storage")]
    Busy,
    /// The parent key no longer authorizes this.
    #[error("the approving key is no longer valid")]
    Refused,
}
