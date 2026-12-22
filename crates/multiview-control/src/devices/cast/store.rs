//! The runtime store of **ephemeral** cast sessions (DEV-D2, ADR-M011).
//!
//! An ad-hoc cast session is runtime-only state: it lives here (and as a
//! running session actor in the
//! [`DevicePollerRegistry`](crate::devices::DevicePollerRegistry)) and **never**
//! enters the devices resource store, so a config export can never emit it.
//! "Save as device" promotes a session into a normal `Device{driver: cast}`
//! registry entry — at which point the *device* is durable desired state and
//! this record is dropped.
//!
//! Control-plane only, `Mutex`-guarded, bounded by the number of live
//! sessions (invariant #10 — the engine never touches this).

use std::collections::BTreeMap;
use std::sync::Mutex;

use super::media::CastMediaTarget;
use super::protocol::CastAppId;

/// What a session that plays a cast stream LOADs, instead of the delivery
/// map's rendition. The URL carries the stream token: its `Debug` is
/// redacted and it is never served, audited, published or logged.
#[derive(Clone, PartialEq, Eq)]
pub struct SessionLaunch {
    /// The absolute token URL (`{cast_media_base}/cast/<token>/master.m3u8`).
    pub media: CastMediaTarget,
    /// The receiver app to LAUNCH.
    pub app_id: CastAppId,
    /// The LOAD's `customData.title`.
    pub title: String,
    /// Join this sender session without a LAUNCH or LOAD.
    pub handoff: Option<String>,
}

impl std::fmt::Debug for SessionLaunch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionLaunch")
            .field("media", &redact_cast_url(&self.media.url))
            .field("app_id", &self.app_id)
            .field("title", &self.title)
            .field("handoff", &self.handoff.is_some())
            .finish()
    }
}

/// `…/cast/<token>/file` → `…/cast/<redacted>/file` (any other URL as it is).
#[must_use]
pub fn redact_cast_url(url: &str) -> String {
    let Some(at) = url.find("/cast/") else {
        return url.to_owned();
    };
    let (head, rest) = url.split_at(at + "/cast/".len());
    match rest.find('/') {
        Some(end) => format!("{head}<redacted>{}", &rest[end..]),
        None => format!("{head}<redacted>"),
    }
}

/// One ephemeral cast session's descriptive record (the live lifecycle state
/// rides the latest-wins status registry under the same id).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CastSessionRecord {
    /// The runtime session id (`cast-session-…`, UUID-fresh per start).
    pub id: String,
    /// The operator-facing name, if given.
    pub name: Option<String>,
    /// The device authority dialled (`host[:port]`, IPv6 bracketed).
    pub address: String,
    /// The stable receiver id the session is bound to. `None`: bound to
    /// `address` alone.
    pub receiver_id: Option<String>,
    /// How a bound session finds its receiver again.
    pub receiver: Option<super::session::ReceiverBinding>,
    /// The output id whose rendition the session casts.
    pub output: String,
    /// The device-reachable media URL the session LOADs; for a cast stream
    /// session the redacted form `…/cast/<redacted>/master.m3u8`.
    pub media_url: String,
    /// The cast stream this session owns (stopping the session revokes it).
    pub stream_id: Option<String>,
    /// The token URL + receiver app of a cast stream session (secret).
    pub launch: Option<SessionLaunch>,
    /// The last published player state (`loading`, `playing`, `buffering`,
    /// `idle`, `load-failed`, `preempted`, …).
    pub player_state: Option<String>,
    /// The receiver's last idle / LOAD-error reason while not playing.
    pub idle_reason: Option<String>,
    /// When the receiver **accepted** the session's `LOAD` (the first
    /// `MEDIA_STATUS` attributing an active media session to our actor — the
    /// moment the cast verifiably began showing), as Unix nanoseconds from
    /// the control plane's injectable clock (the same `AckClock` the audit
    /// log stamps with). `None` until then: a session whose LOAD was refused,
    /// or is still establishing, has not started (DEV-D3.1).
    pub started_unix_ns: Option<i64>,
    /// The display's last report, kept after its stream is gone.
    pub last_report: Option<crate::cast_streams::ReceiverReport>,
    /// What the session was started with, kept for "cast again" after its
    /// stream is gone.
    pub feed: Option<multiview_config::VideoFeed>,
    /// When the engine gave the session up. It holds no connection any more;
    /// the record stays to show why.
    pub ended: Option<std::time::Instant>,
}

impl CastSessionRecord {
    /// Whether the session means the display `(receiver id, address)`.
    pub(crate) fn is_on(&self, receiver_id: Option<&str>, address: &str) -> bool {
        super::same_display(
            (self.receiver_id.as_deref(), &self.address),
            (receiver_id, address),
        )
    }
}

fn visible(record: &CastSessionRecord) -> bool {
    record.started_unix_ns.is_some() || record.launch.as_ref().is_none_or(|l| l.handoff.is_none())
}

/// The `Mutex`-guarded map of live ephemeral sessions, id-sorted.
#[derive(Debug, Default)]
pub struct CastSessionStore {
    /// Desired receiver assignments survive transient stream grants.
    pub maintenance: super::maintenance::Maintenance,
    retiring: Mutex<std::collections::BTreeSet<String>>,
    pub(crate) transitions: tokio::sync::Mutex<()>,
    inner: Mutex<BTreeMap<String, CastSessionRecord>>,
}

impl CastSessionStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Lock the map, recovering from a poisoned lock (a panic in one request
    /// must not wedge the control plane).
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, CastSessionRecord>> {
        match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// At most one manager for a stream or receiver, even for racing requests.
    pub(crate) fn reserve(&self, record: CastSessionRecord) -> bool {
        let mut rows = self.lock();
        if rows.values().any(|r| {
            (record.stream_id.is_some() && r.stream_id == record.stream_id)
                || (r.ended.is_none() && r.is_on(record.receiver_id.as_deref(), &record.address))
        }) {
            return false;
        }
        rows.insert(record.id.clone(), record);
        true
    }

    /// Serialize a timeout with the actor's acceptance of the sender.
    pub(crate) fn cancel_pending(&self, id: &str) -> bool {
        let mut rows = self.lock();
        if rows.get(id).is_some_and(visible) {
            return false;
        }
        rows.remove(id);
        true
    }

    /// Insert (or replace) a session record.
    pub fn insert(&self, record: CastSessionRecord) {
        self.lock().insert(record.id.clone(), record);
    }

    /// The record for `id`, if the session is live.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<CastSessionRecord> {
        self.lock().get(id).filter(|r| visible(r)).cloned()
    }

    /// Whether `id` is an ad-hoc session (also one still being verified).
    pub(crate) fn contains(&self, id: &str) -> bool {
        self.lock().contains_key(id)
    }

    /// The engine gave session `id` up.
    pub(crate) fn mark_ended(&self, id: &str) {
        if let Some(record) = self.lock().get_mut(id) {
            record.ended.get_or_insert_with(std::time::Instant::now);
        }
    }

    /// Keep the display's last report before its stream goes.
    pub(crate) fn keep_report(
        &self,
        id: &str,
        report: Option<crate::cast_streams::ReceiverReport>,
    ) {
        if let Some(record) = self.lock().get_mut(id) {
            record.last_report = report.or(record.last_report.take());
        }
    }

    /// End session `id` because its stream expired (`why`). A failure that is
    /// already recorded stays.
    pub(crate) fn mark_lapsed(&self, id: &str, reachable: bool, why: &str) {
        if let Some(record) = self.lock().get_mut(id) {
            if record.ended.is_some() {
                return;
            }
            let known = matches!(
                record.player_state.as_deref(),
                Some("load-failed" | "preempted")
            );
            if !known {
                let mode = if reachable { "no-media" } else { "unreachable" };
                record.player_state = Some(mode.to_owned());
                record.idle_reason = Some(why.to_owned());
            }
            record.ended = Some(std::time::Instant::now());
        }
    }

    // A stable assignment id must not be re-used until its old actor has
    // joined and the registry tombstone has been cleared. Compare the grant
    // under the record lock: lazy and periodic sweep snapshots can overlap.
    pub(crate) fn retire(&self, id: &str, stream: Option<&str>) -> bool {
        let mut rows = self.lock();
        if rows
            .get(id)
            .is_none_or(|r| r.stream_id.as_deref() != stream)
        {
            return false;
        }
        self.retiring
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.to_owned());
        rows.remove(id);
        true
    }
    /// Hold `id` while its actor is torn down and its record stays. `false`:
    /// a teardown already runs.
    pub(crate) fn begin_teardown(&self, id: &str) -> bool {
        self.retiring
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.to_owned())
    }
    pub(crate) fn retiring(&self, id: &str) -> bool {
        self.retiring
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(id)
    }
    pub(crate) fn retired(&self, id: &str) {
        self.retiring
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id);
    }

    /// Remove (and return) the record for `id`.
    pub fn remove(&self, id: &str) -> Option<CastSessionRecord> {
        self.lock().remove(id)
    }

    /// Stamp `id`'s started-at (Unix nanoseconds). **First-write-wins**: the
    /// session started when its LOAD was first accepted; a supervised re-LOAD
    /// after an IDLE never moves the start. A no-op for an id this store does
    /// not track — a *saved* cast device's actor runs the same driver but has
    /// no ephemeral record to stamp.
    pub fn mark_started(&self, id: &str, started_unix_ns: i64) {
        let mut guard = self.lock();
        if let Some(record) = guard.get_mut(id) {
            if record.started_unix_ns.is_none() {
                record.started_unix_ns = Some(started_unix_ns);
            }
        }
    }

    /// Record the player state the actor published (a no-op for an id this
    /// store does not track).
    pub fn set_player_state(&self, id: &str, mode: &str, idle_reason: Option<&str>) {
        let mut guard = self.lock();
        // The final state of an ended session is not overwritten.
        if let Some(record) = guard.get_mut(id).filter(|r| r.ended.is_none()) {
            if record.player_state.as_deref() != Some(mode) {
                record.player_state = Some(mode.to_owned());
            }
            record.idle_reason = idle_reason.map(str::to_owned);
        }
    }

    /// Record where a bound session's receiver is now.
    pub(crate) fn set_address(&self, id: &str, address: &str) {
        if let Some(record) = self.lock().get_mut(id) {
            address.clone_into(&mut record.address);
        }
    }

    /// The receiver identity binding of session `id`.
    pub(crate) fn receiver_of(&self, id: &str) -> Option<super::session::ReceiverBinding> {
        self.lock().get(id).and_then(|r| r.receiver.clone())
    }

    /// The launch override of session `id` (a cast stream session).
    #[must_use]
    pub fn launch_of(&self, id: &str) -> Option<SessionLaunch> {
        self.lock().get(id).and_then(|r| r.launch.clone())
    }

    /// All live session records, id-sorted.
    #[must_use]
    pub fn list(&self) -> Vec<CastSessionRecord> {
        self.lock()
            .values()
            .filter(|r| visible(r))
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod maintenance_tests {
    use super::{CastSessionRecord, CastSessionStore};

    #[test]
    fn stale_sweep_cannot_retire_a_replacement_grant() {
        let store = CastSessionStore::new();
        let row = |grant: &str| CastSessionRecord {
            id: "cast-session-stable".into(),
            stream_id: Some(grant.into()),
            ..CastSessionRecord::default()
        };
        store.insert(row("old"));
        assert!(store.retire("cast-session-stable", Some("old")));
        assert!(store.retiring("cast-session-stable"));
        store.retired("cast-session-stable");
        store.insert(row("new"));
        assert!(!store.retire("cast-session-stable", Some("old")));
        assert!(!store.retiring("cast-session-stable"));
        assert!(store.get("cast-session-stable").is_some());
    }
}
