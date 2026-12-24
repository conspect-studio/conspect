//! `MoQ` ingest admission: the credential to lease exchange and the account seam.
//!
//! A publisher never puts a credential in the QUIC URL. It `POST`s
//! `/api/v1/sources/{id}/moq-publish` with `Authorization: Bearer <credential>`
//! ([`routes::moq_publish`](crate::routes::moq_publish)). The route resolves the
//! credential into a [`LeaseRequest`] here, and the engine's
//! [`IngestHub`](multiview_moq::ingest::IngestHub) mints a lease with a
//! single-use ticket. The CONNECT to `/moq/ingest/{id}?ticket=…` is claimed
//! by [`MoqWt`](crate::moq_startup::MoqWt).
//!
//! Credential order, where the first match is final:
//! 1. an account engine session ([`PublishGrants::is_grant`], `ces1.` prefix),
//! 2. a control-plane API key with Write role and object scope for the source,
//! 3. the source's configured `token` (constant-time compare).
//!
//! When authentication is disabled (explicit local mode), the request is a
//! local admin.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use multiview_moq::ingest::{Grants, IngestHub, LeaseRequest};
use subtle::ConstantTimeEq;

use crate::auth::Action;
use crate::state::AppState;

/// How long a key/token lease's session may run before the publisher must
/// lease again. Account sessions carry their own cut-off.
pub const KEY_SESSION_TTL: Duration = Duration::from_secs(12 * 60 * 60);

/// What an account engine session admits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantAdmission {
    /// The engine session id (stable across redials; the `bind_session` key).
    pub grant_id: String,
    /// The app installation: the publisher identity for takeover.
    pub installation: String,
    /// May publish video.
    pub camera: bool,
    /// May publish audio.
    pub mic: bool,
    /// The session cut-off.
    pub expires_at: SystemTime,
}

/// Why an account credential was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantReject {
    /// Malformed, unknown, or unverifiable (401).
    Unauthorized,
    /// Valid but not for this object or operation, revoked, or expired (403).
    Forbidden,
    /// The account engine cannot decide right now (503).
    Unavailable,
    /// The account member behind the session was removed (403
    /// `member-removed`: waits for a person).
    MemberRemoved,
    /// The engine was unlinked from the account (403 `engine-unlinked`:
    /// waits for a person).
    EngineUnlinked,
}

/// The account engine seam (implemented in `account_grant.rs` by its owner).
pub trait PublishGrants: Send + Sync {
    /// Whether `bearer` is an account credential (cheap prefix check, no crypto).
    fn is_grant(&self, bearer: &str) -> bool;
    /// Verify `bearer` for publishing to `object_id` at `now`. Not single use:
    /// it may be called for every redial while the engine session lives.
    ///
    /// # Errors
    /// [`GrantReject`].
    fn authorize_publish(
        &self,
        bearer: &str,
        object_id: &str,
        now: SystemTime,
    ) -> Result<GrantAdmission, GrantReject>;
    /// Bind the live transport's `closer` to `grant_id`. Fire it with the
    /// reason when the account decides the publish must end:
    /// [`EndReason::MemberRemoved`](multiview_moq::ingest::EndReason::MemberRemoved),
    /// [`EndReason::EngineUnlinked`](multiview_moq::ingest::EndReason::EngineUnlinked),
    /// or [`EndReason::Revoked`](multiview_moq::ingest::EndReason::Revoked)
    /// for anything else. **Expiry must not fire it** (owner decision: only
    /// a person's stop ends a broadcast). Binding a new closer for the same
    /// id replaces the previous one **without firing it** (the same
    /// installation's redial supersedes its old session itself). `false`
    /// means the session is gone: refuse.
    fn bind_session(&self, grant_id: &str, closer: SessionCloser) -> bool;
}

/// Ends one live publish with a reason (see [`PublishGrants::bind_session`]).
pub type SessionCloser = Box<dyn FnOnce(multiview_moq::ingest::EndReason) + Send>;

/// Shared account seam.
pub type SharedPublishGrants = Arc<dyn PublishGrants>;

/// Each `moq` source's static publish token, by source id.
pub type SourceTokens = HashMap<String, String>;

/// The ingest wiring the control plane holds: the hub, the public base URL
/// leases point at (`https://host/moq`), and the per-source static tokens.
#[derive(Clone)]
pub struct MoqIngest {
    /// The engine's ingest registry.
    pub hub: Arc<IngestHub>,
    /// `https://<host>/moq`, without a trailing slash.
    pub base_url: String,
    /// The negotiated `MoQ` protocol name.
    pub protocol: String,
    tokens: Arc<HashMap<String, String>>,
}

impl std::fmt::Debug for MoqIngest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MoqIngest")
            .field("base_url", &self.base_url)
            .field("tokens", &self.tokens.len())
            .finish_non_exhaustive()
    }
}

impl MoqIngest {
    /// Wire `hub` behind `base_url` with each source's static `tokens`.
    #[must_use]
    pub fn new(hub: Arc<IngestHub>, base_url: &str, protocol: &str, tokens: SourceTokens) -> Self {
        Self {
            hub,
            base_url: base_url.trim_end_matches('/').to_owned(),
            protocol: protocol.to_owned(),
            tokens: Arc::new(tokens),
        }
    }

    /// The dial URL for `source_id` with `ticket`.
    #[must_use]
    pub fn dial_url(&self, source_id: &str, ticket: &str) -> String {
        format!("{}/ingest/{source_id}?ticket={ticket}", self.base_url)
    }
}

/// Why a lease credential was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialReject {
    /// None presented, or unrecognised.
    Unauthorized,
    /// Recognised but not for this source or operation.
    Forbidden,
    /// The account engine is unavailable.
    Unavailable,
    /// The account member was removed (a person's decision).
    MemberRemoved,
    /// The engine was unlinked from the account (a person's decision).
    EngineUnlinked,
}

/// The bearer from `Authorization`.
#[must_use]
pub fn bearer(headers: &axum::http::HeaderMap) -> Option<String> {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
        })
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
}

/// Resolve the presented `bearer` into a lease request for `source_id`.
///
/// Read-only: nothing is minted here, so a refusal has no side effect.
///
/// # Errors
/// [`CredentialReject`].
pub fn resolve(
    state: &AppState,
    ingest: &MoqIngest,
    bearer: Option<&str>,
    source_id: &str,
) -> Result<LeaseRequest, CredentialReject> {
    let all = Grants {
        camera: true,
        mic: true,
    };
    let key_expiry = SystemTime::now() + KEY_SESSION_TTL;
    if state.auth_disabled {
        return Ok(LeaseRequest {
            identity: "local".to_owned(),
            grants: all,
            expires_at: key_expiry,
            grant_id: None,
        });
    }
    let bearer = bearer.ok_or(CredentialReject::Unauthorized)?;
    if let Some(grants) = state.publish_grants.as_ref() {
        if grants.is_grant(bearer) {
            let admission = grants
                .authorize_publish(bearer, source_id, SystemTime::now())
                .map_err(|e| match e {
                    GrantReject::Unauthorized => CredentialReject::Unauthorized,
                    GrantReject::Forbidden => CredentialReject::Forbidden,
                    GrantReject::Unavailable => CredentialReject::Unavailable,
                    GrantReject::MemberRemoved => CredentialReject::MemberRemoved,
                    GrantReject::EngineUnlinked => CredentialReject::EngineUnlinked,
                })?;
            return Ok(LeaseRequest {
                identity: format!("installation:{}", admission.installation),
                grants: Grants {
                    camera: admission.camera,
                    mic: admission.mic,
                },
                expires_at: admission.expires_at,
                grant_id: Some(admission.grant_id),
            });
        }
    }
    if let Ok(principal) = state.api_keys.verify(bearer) {
        principal
            .role
            .require(Action::Write)
            .map_err(|_| CredentialReject::Forbidden)?;
        crate::auth::authorize_object(&principal, source_id)
            .map_err(|_| CredentialReject::Forbidden)?;
        return Ok(LeaseRequest {
            identity: format!("key:{}", principal.key_id),
            grants: all,
            expires_at: key_expiry,
            grant_id: None,
        });
    }
    match ingest.tokens.get(source_id) {
        Some(token) if bool::from(token.as_bytes().ct_eq(bearer.as_bytes())) => Ok(LeaseRequest {
            identity: "token".to_owned(),
            grants: all,
            expires_at: key_expiry,
            grant_id: None,
        }),
        _ => Err(CredentialReject::Forbidden),
    }
}
