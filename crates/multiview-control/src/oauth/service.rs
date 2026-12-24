//! The running service: the durable grant table, sign-ins in progress, limits.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::client::Fetcher;
use super::flow::{Flow, Pending, Redemption, PENDING_TTL};
use super::limits::IpLimits;
use super::secret::{Digest, GrantId};
use super::table::{Accepted, Access, Grant, Issued, Parent, Parents, Refused, Table, MAX_GRANTS};
use super::{store, OAuthError};

/// The time source. Tests replace it.
pub trait Clock: Send + Sync {
    /// Unix seconds, for grants (they outlive the process).
    fn unix(&self) -> u64;
    /// Monotonic time, for codes, pending requests and rate limits.
    fn monotonic(&self) -> Duration;
}

/// The system clocks.
#[derive(Debug)]
pub struct SystemClock(Instant);

impl Default for SystemClock {
    fn default() -> Self {
        Self(Instant::now())
    }
}

impl Clock for SystemClock {
    fn unix(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }

    fn monotonic(&self) -> Duration {
        self.0.elapsed()
    }
}

/// What a change to the table means for durability.
enum Change {
    /// Nothing changed.
    None,
    /// Takes effect only once it is on disk.
    Grant,
    /// Removes authority: takes effect at once, and is reported as failed if
    /// it cannot be written.
    Revoke,
}

/// Why a code was refused.
#[derive(Debug)]
pub enum CodeRefused {
    /// Unknown, expired, or not matching the request.
    Invalid,
    /// The code was used before; the grant it opened is now revoked.
    Reused(Box<Grant>),
}

/// The OAuth service. Shared by the front door and the admin API.
pub struct OAuth {
    dir: PathBuf,
    parents: Arc<dyn Parents>,
    fetcher: Arc<dyn Fetcher>,
    clock: Arc<dyn Clock>,
    table: RwLock<Table>,
    /// Serialises changes. True when the file may differ from `table`.
    writer: tokio::sync::Mutex<bool>,
    flow: Mutex<Flow>,
    pub(crate) limits: IpLimits,
}

impl std::fmt::Debug for OAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuth").finish_non_exhaustive()
    }
}

impl OAuth {
    /// Start from a loaded `table`, after every key was registered and before
    /// the listener opens. Drops grants that expired or whose parent key is
    /// gone or has a new secret, durably, and returns them.
    ///
    /// Blocking.
    ///
    /// # Errors
    /// [`OAuthError::Storage`] when the pruned table cannot be written.
    pub fn start(
        dir: PathBuf,
        mut table: Table,
        parents: Arc<dyn Parents>,
        fetcher: Arc<dyn Fetcher>,
        clock: Arc<dyn Clock>,
    ) -> Result<(Arc<Self>, Vec<Grant>), OAuthError> {
        let dropped = table.reconcile(parents.as_ref(), clock.unix());
        if !dropped.is_empty() {
            store::save(&dir, &table)?;
        }
        let service = Self {
            dir,
            parents,
            fetcher,
            clock,
            table: RwLock::new(table),
            writer: tokio::sync::Mutex::new(false),
            flow: Mutex::new(Flow::default()),
            limits: IpLimits::default(),
        };
        Ok((Arc::new(service), dropped))
    }

    pub(crate) fn fetcher(&self) -> &dyn Fetcher {
        self.fetcher.as_ref()
    }

    fn table(&self) -> RwLockReadGuard<'_, Table> {
        self.table.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn publish(&self, mut next: Table) {
        let mut live = self.table.write().unwrap_or_else(PoisonError::into_inner);
        next.keep_activity(&live);
        *live = next;
    }

    fn flow(&self) -> MutexGuard<'_, Flow> {
        self.flow.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Apply `change` to the table, one at a time, durably before returning.
    ///
    /// It runs as its own task: a client that disconnects cannot leave the
    /// file and the table different.
    async fn change<T: Send + 'static>(
        self: &Arc<Self>,
        change: impl FnOnce(&Self, &mut Table) -> Result<(T, Change), OAuthError> + Send + 'static,
    ) -> Result<T, OAuthError> {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let mut unsaved = this.writer.lock().await;
            let mut next = this.table().clone();
            let (value, kind) = change(&this, &mut next)?;
            let grants = match kind {
                Change::None if !*unsaved => return Ok(value),
                Change::None | Change::Revoke => {
                    this.publish(next.clone());
                    false
                }
                Change::Grant => true,
            };
            *unsaved = true;
            let dir = this.dir.clone();
            let next = tokio::task::spawn_blocking(move || store::save(&dir, &next).map(|()| next))
                .await
                .map_err(|_| OAuthError::Storage)??;
            *unsaved = false;
            if grants {
                this.publish(next);
            }
            Ok(value)
        })
        .await
        .map_err(|_| OAuthError::Unavailable)?
    }

    /// Whether one more sign-in fits beside the live grants and the codes
    /// already issued.
    pub(crate) fn has_room(&self) -> bool {
        let codes = self.flow().outstanding(self.clock.monotonic());
        let table = self.table();
        let live = table.live(self.parents.as_ref(), self.clock.unix()).count();
        live.saturating_add(codes) < MAX_GRANTS
    }

    /// Store a new authorization request; returns its single-use id.
    pub(crate) fn begin(&self, mut pending: Pending) -> Result<String, OAuthError> {
        if !self.has_room() {
            return Err(OAuthError::Full);
        }
        let now = self.clock.monotonic();
        pending.expires_at = now.saturating_add(PENDING_TTL);
        self.flow().begin(pending, now)
    }

    /// Store a request again after a wrong key: new id, same expiry.
    pub(crate) fn again(&self, pending: Pending) -> Result<String, OAuthError> {
        self.flow().begin(pending, self.clock.monotonic())
    }

    pub(crate) fn take(&self, id: &str) -> Option<Pending> {
        self.flow().take(id, self.clock.monotonic())
    }

    /// The current state of a parent key.
    pub(crate) fn parent(&self, key_id: &str) -> Option<Parent> {
        self.parents.parent(key_id)
    }

    /// Issue the one-time code for an approved request.
    pub(crate) fn approve(
        &self,
        pending: Pending,
        parent: Parent,
        access: Access,
    ) -> Result<String, OAuthError> {
        if !self.has_room() {
            return Err(OAuthError::Full);
        }
        self.flow()
            .approve(pending, parent, access, self.clock.monotonic())
    }

    /// Exchange a code. The code is spent inside the serialised change, so a
    /// second use always finds the grant the first one opened.
    pub(crate) async fn redeem(
        self: &Arc<Self>,
        request: Redemption,
    ) -> Result<Result<Issued, CodeRefused>, OAuthError> {
        self.change(move |this, table| {
            let code = Digest::of(&request.code);
            let approval = this.flow().redeem(&request, this.clock.monotonic());
            let Some(approval) = approval else {
                let reused = table.by_code(code).and_then(|id| table.revoke(id));
                return Ok(match reused {
                    Some(grant) => (Err(CodeRefused::Reused(Box::new(grant))), Change::Revoke),
                    None => (Err(CodeRefused::Invalid), Change::None),
                });
            };
            match table.open(approval, code, this.parents.as_ref(), this.clock.unix()) {
                Ok(issued) => Ok((Ok(issued), Change::Grant)),
                Err(OAuthError::Refused) => Ok((Err(CodeRefused::Invalid), Change::None)),
                Err(error) => Err(error),
            }
        })
        .await
    }

    /// Exchange a refresh token.
    pub(crate) async fn refresh(
        self: &Arc<Self>,
        token: String,
        client_id: String,
    ) -> Result<Result<Issued, Refused>, OAuthError> {
        self.change(move |this, table| {
            let now = this.clock.unix();
            let outcome = table.refresh(&token, &client_id, this.parents.as_ref(), now)?;
            let change = match &outcome {
                Ok(_) => Change::Grant,
                Err(Refused::Unknown) => Change::None,
                Err(Refused::Ended { .. }) => Change::Revoke,
            };
            Ok((outcome, change))
        })
        .await
    }

    /// Accept an access token presented to `/mcp`. `None` refuses it.
    ///
    /// # Errors
    /// [`OAuthError::Storage`] when the end of a refresh retry window cannot
    /// be recorded.
    pub async fn accept(self: &Arc<Self>, token: &str) -> Result<Option<Accepted>, OAuthError> {
        let now = self.clock.unix();
        let look_up = || self.table().accept(token, self.parents.as_ref(), now);
        let Some(mut accepted) = look_up() else {
            return Ok(None);
        };
        if accepted.closes_retry {
            let used = token.to_owned();
            self.change(move |_, table| {
                let change = if table.close_retry(&used) {
                    Change::Grant
                } else {
                    Change::None
                };
                Ok(((), change))
            })
            .await?;
            // A concurrent retry may have replaced this token; a concurrent
            // rotation only made it the older one. Ask again.
            match look_up() {
                Some(current) => accepted = current,
                None => return Ok(None),
            }
        }
        self.table
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .touch(accepted.grant, now);
        Ok(Some(accepted))
    }

    /// The key that approved the connected app acting as `key_id`.
    pub(crate) fn parent_key_of(&self, key_id: &str) -> Option<String> {
        let id = GrantId::parse(key_id.strip_prefix(crate::auth::GRANT_KEY_PREFIX)?)?;
        self.table()
            .grants()
            .iter()
            .find(|g| g.id == id)
            .map(|g| g.parent_key_id.clone())
    }

    /// Every connected app that still works.
    #[must_use]
    pub fn grants(&self) -> Vec<Grant> {
        self.table()
            .live(self.parents.as_ref(), self.clock.unix())
            .cloned()
            .collect()
    }

    /// Revoke a grant by id. `None` when it is already gone.
    ///
    /// # Errors
    /// [`OAuthError::Storage`] when the removal is not durable. The app is
    /// already refused; repeating the call retries the write.
    pub async fn revoke(self: &Arc<Self>, id: GrantId) -> Result<Option<Grant>, OAuthError> {
        self.revoke_where(move |_| Some(id)).await
    }

    /// Revoke the grant of a token that belongs to `client_id` (RFC 7009).
    pub(crate) async fn revoke_token(
        self: &Arc<Self>,
        token: String,
        client_id: String,
    ) -> Result<Option<Grant>, OAuthError> {
        self.revoke_where(move |table| {
            table
                .by_token(&token)
                .filter(|g| g.client.id == client_id)
                .map(|g| g.id)
        })
        .await
    }

    async fn revoke_where(
        self: &Arc<Self>,
        find: impl FnOnce(&Table) -> Option<GrantId> + Send + 'static,
    ) -> Result<Option<Grant>, OAuthError> {
        self.change(move |_, table| {
            let gone = find(table).and_then(|id| table.revoke(id));
            let change = if gone.is_some() {
                Change::Revoke
            } else {
                Change::None
            };
            Ok((gone, change))
        })
        .await
    }

    /// Charge one request to `limit` for `peer`; the wait when it is over.
    pub(crate) fn limited(&self, limit: super::limits::Limit, peer: IpAddr) -> Option<Duration> {
        self.limits.check(limit, peer, self.clock.monotonic())
    }
}

#[cfg(test)]
#[path = "service_tests.rs"]
mod tests;
