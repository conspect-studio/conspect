//! The grant table: who is connected, and the refresh and access rules.
//!
//! Pure state with an injected clock (Unix seconds). [`super::service`] makes
//! each change durable before it takes effect.

use serde::{Deserialize, Serialize};

use super::secret::{self, Digest, GrantId, MacKey};
use super::OAuthError;
use crate::auth::{Principal, Role};

/// Most connected apps. A full table refuses new sign-ins.
pub const MAX_GRANTS: usize = 256;
/// Access token lifetime, seconds.
pub const ACCESS_TTL: u64 = 15 * 60;
/// A refresh token unused for this long ends its grant, seconds.
pub const IDLE_TTL: u64 = 30 * 24 * 60 * 60;
/// A grant ends this long after sign-in, seconds.
pub const ABSOLUTE_TTL: u64 = 90 * 24 * 60 * 60;
/// How long the previous refresh token survives a lost response, seconds.
pub const RETRY_WINDOW: u64 = 60;
/// Access tokens kept per grant: the newest, and the one it overlaps.
const MAX_ACCESS: usize = 2;
const FILE_VERSION: u32 = 1;

/// What the operator allowed the app to do. Admin is never issued.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum Access {
    /// Read state only.
    #[default]
    View,
    /// Read state and run operations.
    Operate,
}

impl Access {
    /// The most this access can ever do.
    #[must_use]
    pub const fn role(self) -> Role {
        match self {
            Self::View => Role::Viewer,
            Self::Operate => Role::Operator,
        }
    }
}

/// The parent key as the key store has it now.
#[derive(Debug, Clone)]
pub struct Parent {
    /// The key's current principal.
    pub principal: Principal,
    /// Verifier of the key's secret under the OAuth pepper.
    pub verifier: Digest,
}

/// Looks up a parent key's current state.
pub trait Parents: Send + Sync {
    /// The key's current principal and verifier; `None` once it is gone.
    fn parent(&self, key_id: &str) -> Option<Parent>;
}

/// The app that signed in, from its validated metadata document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Client {
    /// The client id: the URL of its metadata document.
    pub id: String,
    /// The host of that URL. This is the only verified name.
    pub host: String,
    /// The name the document claims.
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AccessToken {
    digest: Digest,
    expires_at: u64,
}

impl AccessToken {
    /// Not expired, and not issued by a clock that was far ahead: such a
    /// token would outlive [`ACCESS_TTL`] once the clock is right again.
    fn valid(&self, now: u64) -> bool {
        now < self.expires_at && self.expires_at.saturating_sub(now) <= ACCESS_TTL + RETRY_WINDOW
    }
}

/// The refresh token before the current one, while its retry is still allowed.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Previous {
    digest: Digest,
    rotated_at: u64,
}

impl Previous {
    /// Whether a retry is still allowed. A rotation time far in the future,
    /// from a wrong clock, does not hold the window open.
    fn open(&self, now: u64) -> bool {
        now.abs_diff(self.rotated_at) < RETRY_WINDOW
    }
}

/// One connected app.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    /// The grant's id.
    pub id: GrantId,
    /// The app.
    pub client: Client,
    /// The key the operator signed in with.
    pub parent_key_id: String,
    parent_verifier: Digest,
    /// What the operator allowed.
    pub access: Access,
    /// Sign-in time.
    pub created_at: u64,
    /// Last accepted request or refresh.
    pub last_used_at: Option<u64>,
    refresh: Digest,
    refreshed_at: u64,
    previous: Option<Previous>,
    /// Oldest first; the last one was issued with `refresh`.
    tokens: Vec<AccessToken>,
    /// The spent code that created this grant. Memory only, like every code.
    #[serde(skip)]
    code: Option<Digest>,
}

impl Grant {
    fn expired(&self, now: u64) -> bool {
        now >= self.created_at.saturating_add(ABSOLUTE_TTL)
            || now >= self.refreshed_at.saturating_add(IDLE_TTL)
    }

    /// The parent's current state, if it is still the key that signed in.
    fn parent(&self, parents: &dyn Parents) -> Option<Parent> {
        parents
            .parent(&self.parent_key_id)
            .filter(|parent| parent.verifier == self.parent_verifier)
    }

    /// role = min(granted, parent role); scopes = the parent's current scopes.
    fn principal(&self, parent: Principal) -> Principal {
        Principal {
            key_id: self.id.key_id(),
            role: self.access.role().min(parent.role),
            ..parent
        }
    }

    fn push_access(&mut self, digest: Digest, now: u64) -> u64 {
        let expires_at = now
            .saturating_add(ACCESS_TTL)
            .min(self.created_at.saturating_add(ABSOLUTE_TTL));
        self.tokens.push(AccessToken { digest, expires_at });
        let excess = self.tokens.len().saturating_sub(MAX_ACCESS);
        self.tokens.drain(..excess);
        expires_at.saturating_sub(now)
    }
}

/// A freshly issued token pair. The only place the plaintext exists.
pub struct Issued {
    /// The grant the pair belongs to.
    pub grant: GrantId,
    /// The key the operator signed in with.
    pub parent_key_id: String,
    /// Access token.
    pub access: String,
    /// Refresh token.
    pub refresh: String,
    /// Access token lifetime, seconds.
    pub expires_in: u64,
    /// What the pair allows.
    pub scope: Access,
}

impl std::fmt::Debug for Issued {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Issued")
            .field("grant", &self.grant)
            .finish_non_exhaustive()
    }
}

/// Everything needed to open a grant: what the operator approved.
#[derive(Debug, Clone)]
pub struct Approval {
    /// The app.
    pub client: Client,
    /// The key that signed in.
    pub parent: Parent,
    /// What the operator allowed.
    pub access: Access,
}

/// An accepted access token.
#[derive(Debug, Clone)]
pub struct Accepted {
    /// The effective principal of this request.
    pub principal: Principal,
    /// The grant.
    pub grant: GrantId,
    /// The parent key's id, for audit.
    pub parent_key_id: String,
    /// This is the first use of tokens whose predecessor may still be retried:
    /// [`Table::close_retry`] must be made durable before the request runs.
    pub closes_retry: bool,
}

/// Why a refresh was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// Not a live token of this client. Nothing changed.
    Unknown,
    /// The grant ended: it expired, its key is gone, or its token was replayed.
    Ended {
        /// The ended grant.
        grant: GrantId,
        /// Its parent key.
        parent_key_id: String,
        /// Why.
        reason: &'static str,
    },
}

/// The durable state: both HMAC keys and every grant.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Table {
    version: u32,
    pepper: MacKey,
    refresh_key: MacKey,
    grants: Vec<Grant>,
}

impl Table {
    /// An empty table with fresh keys.
    pub(crate) fn create() -> Result<Self, OAuthError> {
        Ok(Self {
            version: FILE_VERSION,
            pepper: MacKey::generate()?,
            refresh_key: MacKey::generate()?,
            grants: Vec::new(),
        })
    }

    /// Parse a stored table. Anything unexpected is [`OAuthError::Storage`].
    pub(crate) fn parse(raw: &[u8]) -> Result<Self, OAuthError> {
        let table: Self = serde_json::from_slice(raw).map_err(|_| OAuthError::Storage)?;
        let unique: std::collections::HashSet<_> = table.grants.iter().map(|g| g.id).collect();
        if table.version != FILE_VERSION
            || table.grants.len() > MAX_GRANTS
            || unique.len() != table.grants.len()
            || table.grants.iter().any(|g| g.tokens.len() > MAX_ACCESS)
        {
            return Err(OAuthError::Storage);
        }
        Ok(table)
    }

    pub(crate) fn to_bytes(&self) -> Result<Vec<u8>, OAuthError> {
        serde_json::to_vec(self).map_err(|_| OAuthError::Storage)
    }

    /// The OAuth pepper, for the key store's verifiers.
    #[must_use]
    pub fn pepper(&self) -> &MacKey {
        &self.pepper
    }

    /// Every grant.
    #[must_use]
    pub fn grants(&self) -> &[Grant] {
        &self.grants
    }

    /// Drop every grant that expired or whose parent key is gone or has a new
    /// secret, returning what was dropped.
    pub(crate) fn reconcile(&mut self, parents: &dyn Parents, now: u64) -> Vec<Grant> {
        let (live, dead) = std::mem::take(&mut self.grants)
            .into_iter()
            .partition(|g| !g.expired(now) && g.parent(parents).is_some());
        self.grants = live;
        dead
    }

    /// Grants that still work.
    pub(crate) fn live<'a>(
        &'a self,
        parents: &'a dyn Parents,
        now: u64,
    ) -> impl Iterator<Item = &'a Grant> {
        self.grants
            .iter()
            .filter(move |g| !g.expired(now) && g.parent(parents).is_some())
    }

    /// Open a grant for a redeemed code.
    pub(crate) fn open(
        &mut self,
        approval: Approval,
        code: Digest,
        parents: &dyn Parents,
        now: u64,
    ) -> Result<Issued, OAuthError> {
        // The key may have been revoked since the operator approved.
        let current = parents.parent(&approval.parent.principal.key_id);
        if current.is_none_or(|p| p.verifier != approval.parent.verifier) {
            return Err(OAuthError::Refused);
        }
        // Only dead grants make room; a live one is never evicted.
        self.reconcile(parents, now);
        if self.grants.len() >= MAX_GRANTS {
            return Err(OAuthError::Full);
        }
        let id = GrantId::generate()?;
        let refresh = secret::refresh_token(&self.refresh_key, id)?;
        let access = secret::generate()?;
        let mut grant = Grant {
            id,
            client: approval.client,
            parent_key_id: approval.parent.principal.key_id,
            parent_verifier: approval.parent.verifier,
            access: approval.access,
            created_at: now,
            last_used_at: None,
            refresh: Digest::of(&refresh),
            refreshed_at: now,
            previous: None,
            tokens: Vec::new(),
            code: Some(code),
        };
        let expires_in = grant.push_access(Digest::of(&access), now);
        let scope = grant.access;
        let parent_key_id = grant.parent_key_id.clone();
        self.grants.push(grant);
        Ok(Issued {
            grant: id,
            parent_key_id,
            access,
            refresh,
            expires_in,
            scope,
        })
    }

    /// Exchange a refresh token (rotation, OAuth 2.1 section 4.3.1).
    ///
    /// The current token rotates. The previous one is accepted for
    /// [`RETRY_WINDOW`] while nothing issued after it was used, and then
    /// replaces the unused successor. Any other token this server issued for
    /// the grant is a replay and ends the grant.
    pub(crate) fn refresh(
        &mut self,
        token: &str,
        client_id: &str,
        parents: &dyn Parents,
        now: u64,
    ) -> Result<Result<Issued, Refused>, OAuthError> {
        let Some(id) = secret::refresh_grant(&self.refresh_key, token) else {
            return Ok(Err(Refused::Unknown));
        };
        let presented = Digest::of(token);
        let refresh = secret::refresh_token(&self.refresh_key, id)?;
        let access = secret::generate()?;
        let Some(grant) = self
            .grants
            .iter_mut()
            .find(|g| g.id == id && g.client.id == client_id)
        else {
            return Ok(Err(Refused::Unknown));
        };
        let ended = if grant.expired(now) {
            Some("expired")
        } else if grant.parent(parents).is_none() {
            Some("parent key gone or changed")
        } else if presented == grant.refresh {
            grant.previous = Some(Previous {
                digest: presented,
                // Never earlier than the last refresh, whatever the clock says.
                rotated_at: now.max(grant.refreshed_at),
            });
            None
        } else if grant
            .previous
            .as_ref()
            .is_some_and(|p| p.digest == presented && p.open(now))
        {
            // The successor was never used: its access token goes with it.
            grant.tokens.pop();
            None
        } else {
            Some("refresh token replayed")
        };
        if let Some(reason) = ended {
            let parent_key_id = grant.parent_key_id.clone();
            self.revoke(id);
            return Ok(Err(Refused::Ended {
                grant: id,
                parent_key_id,
                reason,
            }));
        }
        grant.refresh = Digest::of(&refresh);
        // A clock that was wrong for one refresh must not expire the grant
        // once it is right again.
        grant.refreshed_at = now.max(grant.refreshed_at);
        grant.last_used_at = Some(now);
        let expires_in = grant.push_access(Digest::of(&access), now);
        Ok(Ok(Issued {
            grant: id,
            parent_key_id: grant.parent_key_id.clone(),
            access,
            refresh,
            expires_in,
            scope: grant.access,
        }))
    }

    /// Accept an access token and compute its effective principal from the
    /// parent key as it is now.
    pub(crate) fn accept(&self, token: &str, parents: &dyn Parents, now: u64) -> Option<Accepted> {
        let presented = Digest::of(token);
        let (grant, newest) = self.grants.iter().find_map(|grant| {
            let at = grant
                .tokens
                .iter()
                .position(|t| t.digest == presented && t.valid(now))?;
            Some((grant, at + 1 == grant.tokens.len()))
        })?;
        if grant.expired(now) {
            return None;
        }
        let parent = grant.parent(parents)?;
        Some(Accepted {
            principal: grant.principal(parent.principal),
            grant: grant.id,
            parent_key_id: grant.parent_key_id.clone(),
            closes_retry: newest && grant.previous.as_ref().is_some_and(|p| p.open(now)),
        })
    }

    /// The newest access token `token` was used: its predecessor's refresh
    /// token is no longer a permitted retry. Returns whether `token` is still
    /// that newest token (a concurrent retry may have replaced it).
    pub(crate) fn close_retry(&mut self, token: &str) -> bool {
        let presented = Digest::of(token);
        let grant = self
            .grants
            .iter_mut()
            .find(|g| g.tokens.last().is_some_and(|t| t.digest == presented));
        grant.is_some_and(|grant| {
            grant.previous = None;
            true
        })
    }

    /// Keep activity recorded in `live` while this copy was being written.
    pub(crate) fn keep_activity(&mut self, live: &Self) {
        for grant in &live.grants {
            if let Some(at) = grant.last_used_at {
                self.touch(grant.id, at);
            }
        }
    }

    /// Record activity (memory only until the next durable change).
    pub(crate) fn touch(&mut self, id: GrantId, now: u64) {
        if let Some(grant) = self.grants.iter_mut().find(|g| g.id == id) {
            grant.last_used_at = grant.last_used_at.max(Some(now));
        }
    }

    /// Remove a grant.
    pub(crate) fn revoke(&mut self, id: GrantId) -> Option<Grant> {
        let index = self.grants.iter().position(|g| g.id == id)?;
        Some(self.grants.swap_remove(index))
    }

    /// The grant opened by a spent code.
    pub(crate) fn by_code(&self, code: Digest) -> Option<GrantId> {
        self.grants
            .iter()
            .find(|g| g.code == Some(code))
            .map(|g| g.id)
    }

    /// Whether `token` is a refresh token issued to `client_id` for a grant
    /// that is still here.
    pub(crate) fn knows_refresh(&self, token: &str, client_id: &str) -> bool {
        secret::refresh_grant(&self.refresh_key, token).is_some_and(|id| {
            self.grants
                .iter()
                .any(|g| g.id == id && g.client.id == client_id)
        })
    }

    /// The grant any token (access or refresh, live or retired) belongs to.
    pub(crate) fn by_token(&self, token: &str) -> Option<&Grant> {
        let id = secret::refresh_grant(&self.refresh_key, token);
        let presented = Digest::of(token);
        self.grants
            .iter()
            .find(|g| Some(g.id) == id || g.tokens.iter().any(|t| t.digest == presented))
    }
}

#[cfg(test)]
#[path = "table_tests.rs"]
mod tests;
