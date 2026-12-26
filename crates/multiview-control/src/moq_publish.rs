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
    /// Valid but not for this object or operation (403).
    Forbidden,
    /// The account engine cannot decide right now (503).
    Unavailable,
    /// The session has ended; `410` with this exact problem slug
    /// (`member-removed`, `engine-unlinked`, `user-stopped`, …), as WHIP
    /// answers it, so the app knows whether to wait for a person.
    Ended(&'static str),
}

/// The account engine seam: the engine's account sessions
/// ([`AccountGrants`](crate::account_grant::AccountGrants) implements it).
pub trait PublishGrants: Send + Sync {
    /// Whether `bearer` is an account session credential (cheap prefix
    /// check, no crypto).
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
    /// Bind one live `MoQ` leg (`lease_id`) to the session `grant_id`.
    /// `alive` reports whether the leg is still up (probed by the account
    /// sweep, never under its lock); a leg found gone is dropped once
    /// without firing. `closer` is fired with the reason when the account
    /// ends the session (a person's decision; **expiry never fires it**) or
    /// another transport's leg replaces this one. `false` means the session
    /// is gone: refuse the leg.
    fn bind_leg(
        &self,
        grant_id: &str,
        lease_id: &str,
        alive: LegProbe,
        closer: SessionCloser,
    ) -> bool;
    /// The publisher's own stop of exactly this leg: drop it without firing
    /// (the session lives on in its redial grace).
    fn leg_gone(&self, grant_id: &str, lease_id: &str);
}

/// Ends one live publish with a reason (see [`PublishGrants::bind_leg`]).
pub type SessionCloser = Box<dyn FnOnce(multiview_moq::ingest::EndReason) + Send>;

/// Whether a bound leg is still live (cheap, non-blocking).
pub type LegProbe = Arc<dyn Fn() -> bool + Send + Sync>;

/// Shared account seam.
pub type SharedPublishGrants = Arc<dyn PublishGrants>;

/// An account seam installed later: the `MoQ` front door starts before the
/// control plane opens the account store. Until [`Self::set`], no bearer is
/// an account credential and no leg binds (refused, never admitted
/// unbound).
#[derive(Default)]
pub struct DeferredPublishGrants(std::sync::RwLock<Option<SharedPublishGrants>>);

impl std::fmt::Debug for DeferredPublishGrants {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeferredPublishGrants")
            .field("installed", &self.get().is_some())
            .finish()
    }
}

impl DeferredPublishGrants {
    /// Install the account seam.
    pub fn set(&self, grants: SharedPublishGrants) {
        *self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(grants);
    }

    fn get(&self) -> Option<SharedPublishGrants> {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl PublishGrants for DeferredPublishGrants {
    fn is_grant(&self, bearer: &str) -> bool {
        self.get().is_some_and(|g| g.is_grant(bearer))
    }

    fn authorize_publish(
        &self,
        bearer: &str,
        object_id: &str,
        now: SystemTime,
    ) -> Result<GrantAdmission, GrantReject> {
        self.get()
            .ok_or(GrantReject::Unavailable)?
            .authorize_publish(bearer, object_id, now)
    }

    fn bind_leg(
        &self,
        grant_id: &str,
        lease_id: &str,
        alive: LegProbe,
        closer: SessionCloser,
    ) -> bool {
        self.get()
            .is_some_and(|g| g.bind_leg(grant_id, lease_id, alive, closer))
    }

    fn leg_gone(&self, grant_id: &str, lease_id: &str) {
        if let Some(g) = self.get() {
            g.leg_gone(grant_id, lease_id);
        }
    }
}

/// Each `moq` source's static publish token, by source id (boot seed; the
/// hub holds the live definition, see [`IngestHub::set_source`]).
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
}

impl std::fmt::Debug for MoqIngest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MoqIngest")
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

impl MoqIngest {
    /// Wire `hub` behind `base_url`, seeding each listed source's static
    /// token into the hub (a token for an unknown source is ignored; an
    /// empty one is refused and logged without its text). Later changes go
    /// to the hub directly ([`IngestHub::set_source`]); the route always
    /// reads the hub's live definition.
    #[must_use]
    pub fn new(hub: Arc<IngestHub>, base_url: &str, protocol: &str, tokens: SourceTokens) -> Self {
        for (source_id, token) in tokens {
            let Some(policy) = hub.policy(&source_id) else {
                continue;
            };
            if hub.set_source(&source_id, policy, Some(&token)).is_err() {
                tracing::warn!(source = %source_id, "moq source token refused (empty)");
            }
        }
        Self {
            hub,
            base_url: base_url.trim_end_matches('/').to_owned(),
            protocol: protocol.to_owned(),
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
    /// The account session ended (`410` with this exact slug).
    Ended(&'static str),
    /// The source's static token was changed or removed by the operator:
    /// the publisher needs the new one from a person (not a retry).
    TokenChanged,
}

/// A resolved publish credential: a ready lease request, or the source's
/// static token, checked by the hub against the same definition the lease
/// is minted under.
#[derive(Debug)]
pub enum Credential {
    /// An account grant, an API key, or auth disabled.
    Request(LeaseRequest),
    /// A static source token (not yet checked).
    SourceToken(String),
}

impl Credential {
    /// The audit identity kind.
    #[must_use]
    pub fn kind(&self) -> &str {
        match self {
            Self::Request(request) => request.identity.split(':').next().unwrap_or(""),
            Self::SourceToken(_) => "token",
        }
    }
}

/// The lease request a static source token stands for.
#[must_use]
pub fn token_request() -> LeaseRequest {
    LeaseRequest {
        identity: "token".to_owned(),
        grants: Grants {
            camera: true,
            mic: true,
        },
        expires_at: SystemTime::now() + KEY_SESSION_TTL,
        grant_id: None,
    }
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
    bearer: Option<&str>,
    source_id: &str,
) -> Result<Credential, CredentialReject> {
    let all = Grants {
        camera: true,
        mic: true,
    };
    let key_expiry = SystemTime::now() + KEY_SESSION_TTL;
    if state.auth_disabled {
        return Ok(Credential::Request(LeaseRequest {
            identity: "local".to_owned(),
            grants: all,
            expires_at: key_expiry,
            grant_id: None,
        }));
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
                    GrantReject::Ended(slug) => CredentialReject::Ended(slug),
                })?;
            return Ok(Credential::Request(LeaseRequest {
                identity: format!("installation:{}", admission.installation),
                grants: Grants {
                    camera: admission.camera,
                    mic: admission.mic,
                },
                expires_at: admission.expires_at,
                grant_id: Some(admission.grant_id),
            }));
        }
    }
    if let Ok(principal) = state.api_keys.verify(bearer) {
        principal
            .role
            .require(Action::Write)
            .map_err(|_| CredentialReject::Forbidden)?;
        crate::auth::authorize_object(&principal, source_id)
            .map_err(|_| CredentialReject::Forbidden)?;
        return Ok(Credential::Request(LeaseRequest {
            identity: format!("key:{}", principal.key_id),
            grants: all,
            expires_at: key_expiry,
            grant_id: None,
        }));
    }
    // Anything else may be the source's static token: the hub checks it
    // against its live definition when it mints (`issue_with_token`).
    Ok(Credential::SourceToken(bearer.to_owned()))
}
