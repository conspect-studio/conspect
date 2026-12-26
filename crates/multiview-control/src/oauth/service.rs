//! The running service: the durable grant table, sign-ins in progress, limits.

use std::collections::HashSet;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::Semaphore;

use super::client::Fetcher;
use super::flow::{Flow, Pending, Redemption, PENDING_TTL};
use super::limits::IpLimits;
use super::registered::{Added, App, AppId, NewApp, Removed};
use super::secret::{Digest, GrantId};
use super::table::{
    Accepted, Access, Caller, Grant, Issued, Kind, Parent, Parents, Refused, Table, MAX_GRANTS,
};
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

/// Most changes that callers of the door may have waiting. One is written at a
/// time, so a disk that hangs holds this many requests and no more.
pub const MAX_QUEUED: usize = 32;
/// Further places that only an administrator's change can use.
pub const ADMIN_QUEUED: usize = 4;

/// Runs on the blocking thread before each save (test seam).
#[cfg(any(test, feature = "_test-seams"))]
pub type SaveHook = Arc<dyn Fn() + Send + Sync>;

/// What a change to the table means for durability. Each change is to the
/// apps of one kind, so to one file.
#[derive(Clone, Copy)]
enum Change {
    /// Nothing changed.
    None,
    /// Takes effect only once it is on disk.
    Grant(Kind),
    /// Removes authority: takes effect at once, and is reported as failed if
    /// it cannot be written.
    Revoke(Kind),
}

const KINDS: [Kind; 2] = [Kind::Document, Kind::Registered];

/// Which files may differ from the table in memory.
#[derive(Default)]
struct Unsaved {
    documents: AtomicBool,
    registered: AtomicBool,
}

impl Unsaved {
    const fn of(&self, kind: Kind) -> &AtomicBool {
        match kind {
            Kind::Document => &self.documents,
            Kind::Registered => &self.registered,
        }
    }
}

/// What an administrator cut off and whose removal is not saved yet. It is
/// refused everywhere, until a restart if it never can be saved.
#[derive(Default)]
struct Cut {
    grants: HashSet<GrantId>,
    apps: HashSet<AppId>,
}

impl Cut {
    fn has(&self, grant: GrantId, app: Option<AppId>) -> bool {
        self.grants.contains(&grant) || app.is_some_and(|app| self.apps.contains(&app))
    }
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
    /// Serialises changes.
    writer: tokio::sync::Mutex<()>,
    /// Set before a difference is visible.
    unsaved: Unsaved,
    /// Places in the queue for `writer`.
    queue: Arc<Semaphore>,
    admin_queue: Arc<Semaphore>,
    cut: Mutex<Cut>,
    #[cfg(any(test, feature = "_test-seams"))]
    before_save: std::sync::OnceLock<SaveHook>,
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
    /// gone or has a new secret, durably, and returns them. If that cannot be
    /// saved for registered apps, only those are off.
    ///
    /// Blocking.
    ///
    /// # Errors
    /// [`OAuthError::Storage`] when the pruned `grants.json` cannot be written.
    pub fn start(
        dir: PathBuf,
        mut table: Table,
        parents: Arc<dyn Parents>,
        fetcher: Arc<dyn Fetcher>,
        clock: Arc<dyn Clock>,
    ) -> Result<(Arc<Self>, Vec<Grant>), OAuthError> {
        let mut dropped = table.reconcile(Kind::Document, parents.as_ref(), clock.unix());
        if !dropped.is_empty() {
            store::save(&dir, &table, Kind::Document)?;
        }
        let ended = table.reconcile(Kind::Registered, parents.as_ref(), clock.unix());
        if !ended.is_empty() {
            if store::save(&dir, &table, Kind::Registered).is_ok() {
                dropped.extend(ended);
            } else {
                tracing::warn!("registered apps are off: their file could not be written");
                table.set_registered(None);
            }
        }
        let service = Self {
            dir,
            parents,
            fetcher,
            clock,
            table: RwLock::new(table),
            writer: tokio::sync::Mutex::new(()),
            unsaved: Unsaved::default(),
            queue: Arc::new(Semaphore::new(MAX_QUEUED)),
            admin_queue: Arc::new(Semaphore::new(ADMIN_QUEUED)),
            cut: Mutex::new(Cut::default()),
            #[cfg(any(test, feature = "_test-seams"))]
            before_save: std::sync::OnceLock::new(),
            flow: Mutex::new(Flow::default()),
            limits: IpLimits::default(),
        };
        Ok((Arc::new(service), dropped))
    }

    /// Call `hook` before each save from now on (test seam; set once).
    #[cfg(any(test, feature = "_test-seams"))]
    pub fn set_save_hook(&self, hook: SaveHook) {
        let _ = self.before_save.set(hook);
    }

    /// Changes waiting or being written (test seam).
    #[cfg(any(test, feature = "_test-seams"))]
    #[must_use]
    pub fn queued(&self) -> usize {
        (MAX_QUEUED + ADMIN_QUEUED)
            .saturating_sub(self.queue.available_permits())
            .saturating_sub(self.admin_queue.available_permits())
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
    /// file and the table different. The task holds a place in `queue`, so
    /// abandoned requests cannot pile up behind a disk that hangs.
    ///
    /// `kinds` are the apps the change can concern. When it changes nothing,
    /// their files are still written if an earlier save of them failed.
    async fn change<T: Send + 'static>(
        self: &Arc<Self>,
        queue: &Arc<Semaphore>,
        kinds: &'static [Kind],
        change: impl FnOnce(&Self, &mut Table) -> Result<(T, Change), OAuthError> + Send + 'static,
    ) -> Result<T, OAuthError> {
        let place = Arc::clone(queue)
            .try_acquire_owned()
            .map_err(|_| OAuthError::Busy)?;
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let _place = place;
            let _writer = this.writer.lock().await;
            let mut next = this.table().clone();
            let (value, kind) = change(&this, &mut next)?;
            let files: Vec<Kind> = match kind {
                Change::None => kinds.iter().copied().filter(|k| !this.saved(*k)).collect(),
                Change::Grant(kind) | Change::Revoke(kind) => vec![kind],
            };
            if files.is_empty() {
                return Ok(value);
            }
            for kind in &files {
                this.unsaved.of(*kind).store(true, Ordering::SeqCst);
            }
            if matches!(kind, Change::Revoke(_)) {
                this.publish(next.clone());
            }
            let saver = Arc::clone(&this);
            let next = store::detached(move || {
                for kind in files {
                    saver.save(&next, kind)?;
                }
                // Earlier changes to the other file that could not be saved.
                // Their callers know; this one does not depend on them.
                for kind in KINDS.into_iter().filter(|kind| !saver.saved(*kind)) {
                    let _ = saver.save(&next, kind);
                }
                Ok::<_, OAuthError>(next)
            })
            .await
            .ok_or(OAuthError::Storage)??;
            if matches!(kind, Change::Grant(_)) {
                this.publish(next);
            }
            Ok(value)
        })
        .await
        .map_err(|_| OAuthError::Unavailable)?
    }

    /// Blocking.
    fn save(&self, table: &Table, kind: Kind) -> Result<(), OAuthError> {
        #[cfg(any(test, feature = "_test-seams"))]
        if let Some(hook) = self.before_save.get() {
            hook();
        }
        store::save(&self.dir, table, kind)?;
        self.unsaved.of(kind).store(false, Ordering::SeqCst);
        Ok(())
    }

    /// Whether the file of `kind` holds everything in `table`. While it does
    /// not, also an unknown code or token goes through the queue: it can be
    /// the retry of a removal that was not saved. Read `table` before calling
    /// this.
    fn saved(&self, kind: Kind) -> bool {
        !self.unsaved.of(kind).load(Ordering::SeqCst)
    }

    fn cut(&self) -> MutexGuard<'_, Cut> {
        self.cut.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The registered app with this client id, unless it is being removed.
    pub(crate) fn app(&self, id: AppId) -> Option<App> {
        let app = self.table().app(id).cloned();
        app.filter(|app| !self.cut().apps.contains(&app.id))
    }

    fn gone(&self, app: Option<AppId>) -> bool {
        app.is_some_and(|id| self.app(id).is_none())
    }

    /// Every registered app, oldest first; `None` when registered apps are off.
    #[must_use]
    pub fn apps(&self) -> Option<Vec<App>> {
        self.table().registered().map(|r| r.apps().to_vec())
    }

    /// Register an app. Its secret is returned here and never again.
    ///
    /// # Errors
    /// [`OAuthError::Full`] with too many apps, [`OAuthError::Storage`] when
    /// it could not be saved or registered apps are off, and
    /// [`OAuthError::Busy`] when it could not be queued. Nothing was added.
    pub async fn add_app(self: &Arc<Self>, new: NewApp) -> Result<Added, OAuthError> {
        self.change(
            &self.admin_queue,
            &[Kind::Registered],
            move |this, table| {
                let registered = table.registered_mut().ok_or(OAuthError::Storage)?;
                let added = registered.add(new, this.clock.unix())?;
                Ok((added, Change::Grant(Kind::Registered)))
            },
        )
        .await
    }

    /// Remove a registered app and all its connections, in one save. `None`
    /// when there is no such app. The app is refused from the first poll.
    ///
    /// # Errors
    /// [`OAuthError::Storage`] when the removal is not durable, and
    /// [`OAuthError::Busy`] when it could not be queued. The app is refused
    /// until a restart and stays listed; repeating the call removes it.
    pub async fn remove_app(self: &Arc<Self>, id: AppId) -> Result<Option<Removed>, OAuthError> {
        self.cut_off(None, Some(id));
        self.change(&self.admin_queue, &[Kind::Registered], move |_, table| {
            let removed = table.registered_mut().and_then(|r| r.remove(id));
            // Not `Revoke`: until it is saved, the app stays in the list, so
            // that the administrator can repeat this.
            let change = if removed.is_some() {
                Change::Grant(Kind::Registered)
            } else {
                Change::None
            };
            Ok((removed, change))
        })
        .await
    }

    /// Refuse a grant or an app from now on, if it is here.
    fn cut_off(&self, grant: Option<GrantId>, app: Option<AppId>) {
        // Read before locking `cut`: nothing waits for one while holding the
        // other the opposite way round.
        let (grants, apps): (HashSet<_>, HashSet<_>) = {
            let table = self.table();
            let apps = table.registered().map(|r| r.apps()).unwrap_or_default();
            (
                table.all_grants().map(|g| g.id).collect(),
                apps.iter().map(|app| app.id).collect(),
            )
        };
        let mut cut = self.cut();
        cut.grants.retain(|id| grants.contains(id));
        cut.apps.retain(|id| apps.contains(id));
        cut.grants.extend(grant.filter(|id| grants.contains(id)));
        cut.apps.extend(app.filter(|id| apps.contains(id)));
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

    /// Take a pending request, unless its app was removed meanwhile.
    pub(crate) fn take(&self, id: &str) -> Option<Pending> {
        let pending = self.flow().take(id, self.clock.monotonic());
        pending.filter(|p| !self.gone(p.client.app()))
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
        let code = Digest::of(&request.code);
        // A made-up code takes no place in the queue. In this order: a code
        // leaves the flow only after the grant it opened is in the table.
        let kind = request.caller.kind();
        let waiting = self.flow().knows(code, &request.caller);
        let known = waiting || self.table().by_code(code, &request.caller).is_some();
        if !known && self.saved(kind) {
            return Ok(Err(CodeRefused::Invalid));
        }
        self.change(&self.queue, only(kind), move |this, table| {
            if this.gone(request.caller.app()) {
                return Ok((Err(CodeRefused::Invalid), Change::None));
            }
            let approval = this.flow().redeem(&request, this.clock.monotonic());
            let Some(approval) = approval else {
                let reused = table
                    .by_code(code, &request.caller)
                    .and_then(|id| table.revoke(id));
                return Ok(match reused {
                    Some(grant) => (
                        Err(CodeRefused::Reused(Box::new(grant))),
                        Change::Revoke(kind),
                    ),
                    None => (Err(CodeRefused::Invalid), Change::None),
                });
            };
            match table.open(approval, code, this.parents.as_ref(), this.clock.unix()) {
                Ok(issued) => Ok((Ok(issued), Change::Grant(kind))),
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
        caller: Caller,
    ) -> Result<Result<Issued, Refused>, OAuthError> {
        let kind = caller.kind();
        // A made-up token takes no place in the queue. No token is handed out
        // before its grant is in the table, so nothing real is missed.
        let known = self.table().knows_refresh(&token, &caller);
        if !known && self.saved(kind) {
            return Ok(Err(Refused::Unknown));
        }
        self.change(&self.queue, only(kind), move |this, table| {
            if table
                .by_token(&token, &caller)
                .is_some_and(|g| this.cut().has(g.id, g.client.app()))
            {
                return Ok((Err(Refused::Unknown), Change::None));
            }
            let now = this.clock.unix();
            let outcome = table.refresh(&token, &caller, this.parents.as_ref(), now)?;
            let change = match &outcome {
                Ok(_) => Change::Grant(kind),
                Err(Refused::Unknown) => Change::None,
                Err(Refused::Ended { .. }) => Change::Revoke(kind),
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
        let look_up = || {
            let accepted = self.table().accept(token, self.parents.as_ref(), now);
            accepted.filter(|a| !self.cut().has(a.grant, a.app))
        };
        let Some(mut accepted) = look_up() else {
            return Ok(None);
        };
        if accepted.closes_retry {
            let used = token.to_owned();
            let kind = match accepted.app {
                None => Kind::Document,
                Some(_) => Kind::Registered,
            };
            self.change(&self.queue, only(kind), move |_, table| {
                let change = if table.close_retry(&used) {
                    Change::Grant(kind)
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
        self.table().grant(id).map(|g| g.parent_key_id.clone())
    }

    /// Every connected app that still works.
    #[must_use]
    pub fn grants(&self) -> Vec<Grant> {
        self.table()
            .live(self.parents.as_ref(), self.clock.unix())
            .cloned()
            .collect()
    }

    /// Revoke a grant by id, for an administrator. `None` when it is already
    /// gone. The app is refused from the first poll, also while another
    /// change is being written; the call returns after the removal is saved.
    ///
    /// # Errors
    /// [`OAuthError::Storage`] when the removal is not durable, and
    /// [`OAuthError::Busy`] when it could not be queued. The app is refused
    /// until a restart; repeating the call retries the write.
    pub async fn revoke(self: &Arc<Self>, id: GrantId) -> Result<Option<Grant>, OAuthError> {
        self.cut_off(Some(id), None);
        self.revoke_where(&self.admin_queue, &KINDS, move |_| Some(id))
            .await
    }

    /// Revoke the grant of a token that belongs to `caller` (RFC 7009).
    pub(crate) async fn revoke_token(
        self: &Arc<Self>,
        token: String,
        caller: Caller,
    ) -> Result<Option<Grant>, OAuthError> {
        let kind = caller.kind();
        let find = move |table: &Table| table.by_token(&token, &caller).map(|g| g.id);
        let known = find(&self.table()).is_some();
        if !known && self.saved(kind) {
            return Ok(None);
        }
        self.revoke_where(&self.queue, only(kind), find).await
    }

    async fn revoke_where(
        self: &Arc<Self>,
        queue: &Arc<Semaphore>,
        kinds: &'static [Kind],
        find: impl FnOnce(&Table) -> Option<GrantId> + Send + 'static,
    ) -> Result<Option<Grant>, OAuthError> {
        self.change(queue, kinds, move |_, table| {
            let gone = find(table).and_then(|id| table.revoke(id));
            let change = gone
                .as_ref()
                .map_or(Change::None, |grant| Change::Revoke(grant.client.kind()));
            Ok((gone, change))
        })
        .await
    }

    /// Charge one request to `limit` for `peer`; the wait when it is over.
    pub(crate) fn limited(&self, limit: super::limits::Limit, peer: IpAddr) -> Option<Duration> {
        self.limits.check(limit, peer, self.clock.monotonic())
    }

    /// Charge one wrong secret to the registered app it was tried for.
    pub(crate) fn wrong_secret(&self, app: AppId) -> Option<Duration> {
        self.limits.wrong_secret(app, self.clock.monotonic())
    }
}

/// The files that a request of one kind of app can concern.
const fn only(kind: Kind) -> &'static [Kind] {
    match kind {
        Kind::Document => &[Kind::Document],
        Kind::Registered => &[Kind::Registered],
    }
}

#[cfg(test)]
#[path = "service_tests.rs"]
mod tests;
