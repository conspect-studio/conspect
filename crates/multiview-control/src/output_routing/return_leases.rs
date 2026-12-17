//! Temporary control-plane leases. No media thread enters this registry.
use super::ReturnControl;
use crate::auth::KeyEpoch;
use crate::command::OperationId;
use crate::error::{ControlError, ControlResult};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Status reflects boundary acceptance, never downstream delivery.
#[derive(Debug, Clone, serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ReturnStatus {
    /// Random, process-local handle.
    pub operation_id: OperationId,
    /// First observed routing boundary, absent on rejection or while pending.
    pub applied_tick: Option<u64>,
    /// Control released (not a guarantee that queued pictures are flushed).
    pub finished: bool,
}

struct Entry {
    owner: String,
    key: [u8; 32],
    request: [u8; 32],
    epoch: KeyEpoch,
    status: ReturnStatus,
    lease: Option<Box<dyn ReturnControl>>,
    created: Instant,
    released: Option<Instant>,
}

/// Shared by all requests for a single routing controller.
#[derive(Default)]
pub struct Registry(Mutex<Vec<Entry>>);

/// Reserve before allocating history. An abandoned reservation rolls back.
pub struct Permit {
    registry: Arc<Registry>,
    op: OperationId,
}

/// Exact retries never allocate or replace the existing lease.
pub enum Reservation {
    /// A first submission.
    New(Permit),
    /// An earlier committed submission, possibly finished.
    Replay(ReturnStatus),
}

const MAX_ACTIVE: usize = 8;
const MAX_RECORDS: usize = 512;
const RETAIN: Duration = Duration::from_secs(300);
// Independent backstop for stalled runs. Normal expiry is in engine ticks.
const WATCHDOG: Duration = Duration::from_secs(600);

impl Registry {
    fn entries(&self) -> std::sync::MutexGuard<'_, Vec<Entry>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Caller supplies digests of the scoped idempotency key and the entire
    /// reviewed request. Replays live for five minutes after release.
    ///
    /// # Errors
    /// Stale key, conflicting request, concurrent admission or full registry.
    pub fn reserve(
        self: &Arc<Self>,
        owner: &str,
        key: [u8; 32],
        request: [u8; 32],
        epoch: KeyEpoch,
    ) -> ControlResult<Reservation> {
        if !epoch.current() {
            return Err(ControlError::Unauthenticated);
        }
        let mut entries = self.entries();
        entries.retain(|e| e.released.is_none_or(|t| t.elapsed() < RETAIN));
        if let Some(e) = entries
            .iter_mut()
            .find(|e| e.owner == owner && e.key == key)
        {
            if e.request != request {
                return Err(ControlError::Conflict(
                    "return idempotency key reused".into(),
                ));
            }
            if !e.epoch.current() {
                return Err(ControlError::Forbidden(
                    "return authorization changed".into(),
                ));
            }
            if let Some(lease) = &e.lease {
                e.status.applied_tick = lease.applied_tick();
            } else if !e.status.finished {
                return Err(ControlError::EngineBusy);
            }
            return Ok(Reservation::Replay(e.status.clone()));
        }
        if entries.len() >= MAX_RECORDS {
            return Err(ControlError::IdempotencyCapacity);
        }
        if entries.iter().filter(|e| !e.status.finished).count() >= MAX_ACTIVE {
            return Err(ControlError::EngineBusy);
        }
        let op = OperationId::new();
        entries.push(Entry {
            owner: owner.into(),
            key,
            request,
            epoch,
            status: ReturnStatus {
                operation_id: op.clone(),
                applied_tick: None,
                finished: false,
            },
            lease: None,
            created: Instant::now(),
            released: None,
        });
        Ok(Reservation::New(Permit {
            registry: self.clone(),
            op,
        }))
    }

    /// Read or release an accepted operation belonging to this key only.
    /// Callers must separately require the operator role and global scope.
    #[must_use]
    pub fn status(&self, owner: &str, id: &str, release: bool) -> Option<ReturnStatus> {
        let mut entries = self.entries();
        let e = entries
            .iter_mut()
            .find(|e| e.owner == owner && e.status.operation_id.as_str() == id)?;
        if e.status.finished {
            return (e.released?.elapsed() < RETAIN).then(|| e.status.clone());
        }
        let lease = e.lease.as_ref()?;
        e.status.applied_tick = lease.applied_tick();
        if release || !e.epoch.current() || lease.finished() || e.created.elapsed() >= WATCHDOG {
            e.status.applied_tick = lease.close_before_release();
            e.status.finished = true;
            e.released = Some(Instant::now());
            let retired = e.lease.take();
            let status = e.status.clone();
            drop(entries);
            drop(retired);
            return Some(status);
        }
        Some(e.status.clone())
    }
}

// The runtime may shut down before the observer is first polled. Capture a
// guard in the future itself, so cancellation always releases control.
struct Observer {
    registry: std::sync::Weak<Registry>,
    op: OperationId,
    owner: String,
}

impl Observer {
    fn finished(&self, release: bool) -> bool {
        self.registry
            .upgrade()
            .and_then(|r| r.status(&self.owner, self.op.as_str(), release))
            .is_none_or(|s| s.finished)
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        self.finished(true);
    }
}

impl Permit {
    /// Transfer the enqueued lease to its controller on a Tokio runtime.
    /// A weak observer reclaims retired histories without client polling.
    ///
    /// # Errors
    /// Missing runtime or invalidated reservation. Drops the lease on error.
    pub fn commit(self, lease: Box<dyn ReturnControl>) -> ControlResult<ReturnStatus> {
        let runtime =
            tokio::runtime::Handle::try_current().map_err(|_| ControlError::EngineBusy)?;
        let (owner, status) = {
            let mut entries = self.registry.entries();
            let e = entries
                .iter_mut()
                .find(|e| e.status.operation_id == self.op)
                .ok_or(ControlError::EngineBusy)?;
            if !e.epoch.current() {
                return Err(ControlError::Unauthenticated);
            }
            e.status.applied_tick = lease.applied_tick();
            e.lease = Some(lease);
            (e.owner.clone(), e.status.clone())
        };
        let observer = Observer {
            registry: Arc::downgrade(&self.registry),
            op: self.op.clone(),
            owner,
        };
        runtime.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if observer.finished(false) {
                    break;
                }
            }
        });
        Ok(status)
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.registry
            .entries()
            .retain(|e| e.status.operation_id != self.op || e.lease.is_some() || e.status.finished);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{ApiKeyStore, Principal, Role};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Lease(Arc<AtomicUsize>);
    impl ReturnControl for Lease {
        fn applied_tick(&self) -> Option<u64> {
            Some(45)
        }
        fn finished(&self) -> bool {
            false
        }
    }
    impl Drop for Lease {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[tokio::test]
    async fn reserves_before_allocation_replays_and_reaps_without_a_client() {
        let mut keys = ApiKeyStore::new(b"test");
        let op = Principal {
            key_id: "op".into(),
            role: Role::Operator,
            scoped_object_ids: None,
            scoped_output_ids: None,
            scoped_discovery_domains: None,
        };
        keys.register("op", "test", op.clone());
        let epoch = keys.epoch_for(&op).unwrap();
        let registry = Arc::new(Registry::default());
        let reserve = |k, r| registry.reserve("op", [k; 32], [r; 32], epoch.clone());
        let slots: Vec<_> = (0..MAX_ACTIVE)
            .map(|i| reserve(u8::try_from(i).unwrap(), 1).unwrap())
            .collect();
        assert!(matches!(reserve(99, 1), Err(ControlError::EngineBusy)));
        assert!(matches!(reserve(0, 1), Err(ControlError::EngineBusy)));
        assert!(matches!(reserve(0, 2), Err(ControlError::Conflict(_))));
        drop(slots);
        let drops = Arc::new(AtomicUsize::new(0));
        let Reservation::New(permit) = reserve(0, 1).unwrap() else {
            panic!()
        };
        let status = permit.commit(Box::new(Lease(drops.clone()))).unwrap();
        let id = status.operation_id.as_str();
        assert!(registry.status("other", id, true).is_none());
        let Reservation::Replay(retry) = reserve(0, 1).unwrap() else {
            panic!()
        };
        assert_eq!(retry.operation_id.as_str(), id);
        assert_eq!(retry.applied_tick, Some(45));
        assert!(!retry.finished);
        assert_eq!(drops.load(Ordering::Relaxed), 0);
        assert!(keys.revoke("op"));
        tokio::time::timeout(Duration::from_secs(2), async {
            while drops.load(Ordering::Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(registry.status("op", id, false).unwrap().finished);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn observer_shutdown_releases_even_before_first_poll() {
        let mut keys = ApiKeyStore::new(b"test");
        let op = Principal {
            key_id: "op".into(),
            role: Role::Operator,
            scoped_object_ids: None,
            scoped_output_ids: None,
            scoped_discovery_domains: None,
        };
        keys.register("op", "test", op.clone());
        let registry = Arc::new(Registry::default());
        let drops = Arc::new(AtomicUsize::new(0));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let reserve = || {
            registry
                .reserve("op", [1; 32], [2; 32], keys.epoch_for(&op).unwrap())
                .unwrap()
        };
        let Reservation::New(permit) = reserve() else {
            panic!()
        };
        let status =
            runtime.block_on(async { permit.commit(Box::new(Lease(drops.clone()))).unwrap() });
        assert_eq!(drops.load(Ordering::Relaxed), 0);
        drop(runtime);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        let Reservation::Replay(replay) = reserve() else {
            panic!()
        };
        assert!(replay.finished);
        assert_eq!(replay.operation_id, status.operation_id);
        assert_eq!(replay.applied_tick, Some(45));
    }
}
