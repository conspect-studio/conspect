//! The grant table: who is connected, and the refresh and access rules.
//!
//! Pure state with an injected clock (Unix seconds). [`super::service`] makes
//! each change durable before it takes effect.
//!
//! Apps with a metadata document and registered apps have a [`Ledger`] each,
//! stored in a file each. A caller only ever reaches the ledger of its kind.

use serde::{Deserialize, Serialize};

use super::registered::{App, AppId, Registry};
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

/// How an app is identified. Codes, grants and refresh tokens keep it, and it
/// alone decides how the app must authenticate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// By a metadata document: a public client.
    Document,
    /// By an administrator, with a client secret.
    Registered,
}

/// The app that signed in. The two forms share no set of fields, so a stored
/// one is read back as what it was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Client {
    /// From its validated metadata document.
    Document(DocumentClient),
    /// Added by an administrator.
    Registered(RegisteredClient),
}

/// An app identified by its metadata document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DocumentClient {
    /// The client id: the URL of its metadata document.
    pub id: String,
    /// The host of that URL. This is the only verified name.
    pub host: String,
    /// The name the document claims.
    pub name: String,
}

/// An app that an administrator registered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisteredClient {
    /// The client id.
    pub id: AppId,
    /// The name the administrator typed.
    pub name: String,
    /// Host the browser returned to. Nothing verified it.
    pub return_host: String,
}

impl Client {
    pub(crate) const fn kind(&self) -> Kind {
        match self {
            Self::Document(_) => Kind::Document,
            Self::Registered(_) => Kind::Registered,
        }
    }

    /// The registered app's id, if it is one.
    pub(crate) const fn app(&self) -> Option<AppId> {
        match self {
            Self::Document(_) => None,
            Self::Registered(app) => Some(app.id),
        }
    }

    /// Whether this is the app that `caller` is.
    pub(crate) fn is(&self, caller: &Caller) -> bool {
        match (self, caller) {
            (Self::Document(app), Caller::Public(id)) => app.id == *id,
            (Self::Registered(app), Caller::App(id)) => app.id == *id,
            _ => false,
        }
    }

    /// Whether `caller` can use up a code of this app. Any public caller can,
    /// also one with a wrong id: nothing proves who it is. A registered app
    /// has a secret, so only that app can.
    pub(crate) fn spends(&self, caller: &Caller) -> bool {
        matches!((self, caller), (Self::Document(_), Caller::Public(_))) || self.is(caller)
    }

    /// For the log: the verified host, or the id.
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Document(app) => app.host.clone(),
            Self::Registered(app) => app.id.to_string(),
        }
    }
}

/// Who sent a token or revocation request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Caller {
    /// Somebody who states this client id, without proof.
    Public(String),
    /// A registered app that presented its secret.
    App(AppId),
}

impl Caller {
    pub(crate) const fn kind(&self) -> Kind {
        match self {
            Self::Public(_) => Kind::Document,
            Self::App(_) => Kind::Registered,
        }
    }

    pub(crate) const fn app(&self) -> Option<AppId> {
        match self {
            Self::Public(_) => None,
            Self::App(id) => Some(*id),
        }
    }

    /// The client id, for audit.
    pub(crate) fn client_id(&self) -> String {
        match self {
            Self::Public(id) => id.clone(),
            Self::App(id) => id.to_string(),
        }
    }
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
    /// The registered app it belongs to, if it is one.
    pub(crate) app: Option<AppId>,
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

/// Grants of one kind of app, and the key that tags their refresh tokens.
#[derive(Debug, Clone)]
pub(crate) struct Ledger {
    pub(crate) refresh_key: MacKey,
    pub(crate) grants: Vec<Grant>,
}

/// The durable state.
#[derive(Debug, Clone)]
pub struct Table {
    pepper: MacKey,
    /// Apps with a metadata document.
    documents: Ledger,
    /// Registered apps and their grants; `None` when their file is unusable.
    registered: Option<Registry>,
}

/// `grants.json`. The format of v0.1.10, which refuses any other: a rollback
/// must be able to read it.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantFile {
    version: u32,
    pepper: MacKey,
    refresh_key: MacKey,
    grants: Vec<Grant>,
}

impl Table {
    /// An empty table with fresh keys.
    pub(crate) fn create() -> Result<Self, OAuthError> {
        Ok(Self {
            pepper: MacKey::generate()?,
            documents: Ledger::create()?,
            registered: Some(Registry::create()?),
        })
    }

    /// Parse the stored grants of apps with a metadata document. Anything
    /// unexpected is [`OAuthError::Storage`]. There are no registered apps yet.
    pub(crate) fn parse(raw: &[u8]) -> Result<Self, OAuthError> {
        let file: GrantFile = serde_json::from_slice(raw).map_err(|_| OAuthError::Storage)?;
        let documents = Ledger {
            refresh_key: file.refresh_key,
            grants: file.grants,
        };
        if file.version != FILE_VERSION || !documents.well_formed(Kind::Document) {
            return Err(OAuthError::Storage);
        }
        Ok(Self {
            pepper: file.pepper,
            documents,
            registered: Some(Registry::create()?),
        })
    }

    /// The stored form of the grants of apps with a metadata document.
    pub(crate) fn to_bytes(&self) -> Result<Vec<u8>, OAuthError> {
        serde_json::to_vec(&GrantFile {
            version: FILE_VERSION,
            pepper: self.pepper.clone(),
            refresh_key: self.documents.refresh_key.clone(),
            grants: self.documents.grants.clone(),
        })
        .map_err(|_| OAuthError::Storage)
    }

    /// The OAuth pepper, for the key store's verifiers.
    #[must_use]
    pub fn pepper(&self) -> &MacKey {
        &self.pepper
    }

    /// Every grant of an app with a metadata document.
    #[must_use]
    pub fn grants(&self) -> &[Grant] {
        &self.documents.grants
    }

    /// The registered apps; `None` when their file is unusable.
    pub(crate) const fn registered(&self) -> Option<&Registry> {
        self.registered.as_ref()
    }

    pub(crate) fn registered_mut(&mut self) -> Option<&mut Registry> {
        self.registered.as_mut()
    }

    /// Use these registered apps, or with `None` turn registered apps off.
    pub(crate) fn set_registered(&mut self, registered: Option<Registry>) {
        self.registered = registered;
    }

    /// The registered app with this id.
    pub(crate) fn app(&self, id: AppId) -> Option<&App> {
        self.registered()?.apps().iter().find(|app| app.id == id)
    }

    fn ledger(&self, kind: Kind) -> Option<&Ledger> {
        match kind {
            Kind::Document => Some(&self.documents),
            Kind::Registered => self.registered().map(|r| &r.ledger),
        }
    }

    fn ledger_mut(&mut self, kind: Kind) -> Option<&mut Ledger> {
        match kind {
            Kind::Document => Some(&mut self.documents),
            Kind::Registered => self.registered.as_mut().map(|r| &mut r.ledger),
        }
    }

    fn ledgers(&self) -> impl Iterator<Item = &Ledger> {
        std::iter::once(&self.documents).chain(self.registered().map(|r| &r.ledger))
    }

    fn ledgers_mut(&mut self) -> impl Iterator<Item = &mut Ledger> {
        std::iter::once(&mut self.documents).chain(self.registered.as_mut().map(|r| &mut r.ledger))
    }

    /// Every grant of both kinds.
    pub(crate) fn all_grants(&self) -> impl Iterator<Item = &Grant> {
        self.ledgers().flat_map(|ledger| &ledger.grants)
    }

    /// The grant with this id.
    pub(crate) fn grant(&self, id: GrantId) -> Option<&Grant> {
        self.all_grants().find(|g| g.id == id)
    }

    /// Drop the dead grants of one kind, returning what was dropped.
    pub(crate) fn reconcile(&mut self, kind: Kind, parents: &dyn Parents, now: u64) -> Vec<Grant> {
        self.ledger_mut(kind)
            .map(|ledger| ledger.reconcile(parents, now))
            .unwrap_or_default()
    }

    /// Grants that still work.
    pub(crate) fn live<'a>(
        &'a self,
        parents: &'a dyn Parents,
        now: u64,
    ) -> impl Iterator<Item = &'a Grant> {
        self.ledgers().flat_map(move |l| l.live(parents, now))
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
        // The same for a registered app.
        if approval
            .client
            .app()
            .is_some_and(|id| self.app(id).is_none())
        {
            return Err(OAuthError::Refused);
        }
        // Only dead grants make room; a live one is never evicted.
        let kind = approval.client.kind();
        self.reconcile(kind, parents, now);
        if self.live(parents, now).count() >= MAX_GRANTS {
            return Err(OAuthError::Full);
        }
        self.ledger_mut(kind)
            .ok_or(OAuthError::Refused)?
            .open(approval, code, now)
    }

    /// Exchange a refresh token of the caller; see [`Ledger::refresh`].
    pub(crate) fn refresh(
        &mut self,
        token: &str,
        caller: &Caller,
        parents: &dyn Parents,
        now: u64,
    ) -> Result<Result<Issued, Refused>, OAuthError> {
        match self.ledger_mut(caller.kind()) {
            Some(ledger) => ledger.refresh(token, caller, parents, now),
            None => Ok(Err(Refused::Unknown)),
        }
    }

    /// Accept an access token and compute its effective principal from the
    /// parent key as it is now.
    pub(crate) fn accept(&self, token: &str, parents: &dyn Parents, now: u64) -> Option<Accepted> {
        self.ledgers().find_map(|l| l.accept(token, parents, now))
    }

    /// The newest access token `token` was used: its predecessor's refresh
    /// token is no longer a permitted retry. Returns whether `token` is still
    /// that newest token (a concurrent retry may have replaced it).
    pub(crate) fn close_retry(&mut self, token: &str) -> bool {
        self.ledgers_mut().any(|ledger| ledger.close_retry(token))
    }

    /// Keep activity recorded in `live` while this copy was being written.
    pub(crate) fn keep_activity(&mut self, live: &Self) {
        for grant in live.all_grants() {
            if let Some(at) = grant.last_used_at {
                self.touch(grant.id, at);
            }
        }
    }

    /// Record activity (memory only until the next durable change).
    pub(crate) fn touch(&mut self, id: GrantId, now: u64) {
        let mut grants = self.ledgers_mut().flat_map(|ledger| &mut ledger.grants);
        if let Some(grant) = grants.find(|g| g.id == id) {
            grant.last_used_at = grant.last_used_at.max(Some(now));
        }
    }

    /// Remove a grant.
    pub(crate) fn revoke(&mut self, id: GrantId) -> Option<Grant> {
        self.ledgers_mut().find_map(|ledger| ledger.revoke(id))
    }

    /// The grant opened by a spent code that `caller` may end by using the
    /// code again.
    pub(crate) fn by_code(&self, code: Digest, caller: &Caller) -> Option<GrantId> {
        self.ledger(caller.kind())?
            .grants
            .iter()
            .find(|g| g.code == Some(code) && g.client.spends(caller))
            .map(|g| g.id)
    }

    /// Whether `token` is a refresh token issued to `caller` for a grant that
    /// is still here.
    pub(crate) fn knows_refresh(&self, token: &str, caller: &Caller) -> bool {
        self.ledger(caller.kind()).is_some_and(|ledger| {
            secret::refresh_grant(&ledger.refresh_key, token).is_some_and(|id| {
                ledger
                    .grants
                    .iter()
                    .any(|g| g.id == id && g.client.is(caller))
            })
        })
    }

    /// The grant of `caller` that any of its tokens (access or refresh, live
    /// or retired) belongs to.
    pub(crate) fn by_token(&self, token: &str, caller: &Caller) -> Option<&Grant> {
        self.ledger(caller.kind())?
            .by_token(token)
            .filter(|g| g.client.is(caller))
    }
}

impl Ledger {
    pub(crate) fn create() -> Result<Self, OAuthError> {
        Ok(Self {
            refresh_key: MacKey::generate()?,
            grants: Vec::new(),
        })
    }

    /// Whether stored grants are what this server writes for `kind`.
    pub(crate) fn well_formed(&self, kind: Kind) -> bool {
        let unique: std::collections::HashSet<_> = self.grants.iter().map(|g| g.id).collect();
        self.grants.len() <= MAX_GRANTS
            && unique.len() == self.grants.len()
            && self
                .grants
                .iter()
                .all(|g| g.tokens.len() <= MAX_ACCESS && g.client.kind() == kind)
    }

    /// Drop every grant that expired or whose parent key is gone or has a new
    /// secret, returning what was dropped.
    fn reconcile(&mut self, parents: &dyn Parents, now: u64) -> Vec<Grant> {
        let (live, dead) = std::mem::take(&mut self.grants)
            .into_iter()
            .partition(|g| !g.expired(now) && g.parent(parents).is_some());
        self.grants = live;
        dead
    }

    /// Grants that still work.
    fn live<'a>(&'a self, parents: &'a dyn Parents, now: u64) -> impl Iterator<Item = &'a Grant> {
        self.grants
            .iter()
            .filter(move |g| !g.expired(now) && g.parent(parents).is_some())
    }

    fn open(&mut self, approval: Approval, code: Digest, now: u64) -> Result<Issued, OAuthError> {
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
    fn refresh(
        &mut self,
        token: &str,
        caller: &Caller,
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
            .find(|g| g.id == id && g.client.is(caller))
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

    fn accept(&self, token: &str, parents: &dyn Parents, now: u64) -> Option<Accepted> {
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
            app: grant.client.app(),
            closes_retry: newest && grant.previous.as_ref().is_some_and(|p| p.open(now)),
        })
    }

    fn close_retry(&mut self, token: &str) -> bool {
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

    fn revoke(&mut self, id: GrantId) -> Option<Grant> {
        let index = self.grants.iter().position(|g| g.id == id)?;
        Some(self.grants.swap_remove(index))
    }

    fn by_token(&self, token: &str) -> Option<&Grant> {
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
