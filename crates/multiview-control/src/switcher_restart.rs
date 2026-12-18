//! Shared per-M/E coordinator for durable switcher operation admission.
//!
//! The route and the off-clock outcome relay share this exact coordinator. Its
//! gate spans the durable pending commit through a durable terminal update.

use crate::switcher_restart_store::{
    BusPair, CommitState, OperationStatus, PendingOperation, SwitcherRestartRecord,
    SwitcherRestartStore,
};
use std::sync::{Arc, Mutex};

/// A process-local serialization fence and the durable state it owns.
#[derive(Debug)]
pub struct SwitcherRestartCoordinator {
    store: SwitcherRestartStore,
    me_id: String,
    state: Mutex<SwitcherRestartRecord>,
    gate: Arc<tokio::sync::Mutex<()>>,
    initialized: std::sync::atomic::AtomicBool,
    boot_layouts: Mutex<Option<Vec<String>>>,
    // Process-only proof of actual enqueue; never inferred from a journal load.
    enqueued: std::sync::atomic::AtomicU64,
    uncertain: std::sync::atomic::AtomicBool,
}

impl SwitcherRestartCoordinator {
    /// Create an uninitialized coordinator. Startup must call `initialize_checked`
    /// before publishing it to routes.
    #[must_use]
    pub fn new(store: SwitcherRestartStore, me_id: impl Into<String>) -> Self {
        Self {
            store,
            me_id: me_id.into(),
            state: Mutex::new(SwitcherRestartRecord::first_boot(
                "uninitialized",
                BusPair {
                    program: "uninitialized".into(),
                    preview: "uninitialized".into(),
                },
            )),
            gate: Arc::new(tokio::sync::Mutex::new(())),
            initialized: std::sync::atomic::AtomicBool::new(false),
            boot_layouts: Mutex::new(None),
            enqueued: std::sync::atomic::AtomicU64::new(0),
            uncertain: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Validate the restored pair and stage all resources before any boot write.
    /// A rejected pair or failed lease leaves pending and completed generations intact.
    ///
    /// # Errors
    /// Refuses repeat initialization, invalid storage or failed resource admission.
    pub async fn initialize_checked<T, F>(
        &self,
        defaults: BusPair,
        prepare: F,
    ) -> Result<T, crate::switcher_restart_store::StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&BusPair) -> Result<T, crate::switcher_restart_store::StoreError>
            + Send
            + 'static,
    {
        self.stage_checked(defaults, move |pair| {
            prepare(pair).map(|value| (value, Vec::new()))
        })
        .await
    }

    /// Stage resolved layout ids until the authoritative library is installed.
    /// The caller must finish layout admission before serving or starting output.
    /// # Errors
    /// Rejects repeated startup, invalid storage or failed resource admission.
    pub async fn stage_checked<T, F>(
        &self,
        defaults: BusPair,
        prepare: F,
    ) -> Result<T, crate::switcher_restart_store::StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&BusPair) -> Result<(T, Vec<String>), crate::switcher_restart_store::StoreError>
            + Send
            + 'static,
    {
        use crate::switcher_restart_store::{BootState, StoreError};
        let _guard = self.gate.lock().await;
        if self.initialized.load(std::sync::atomic::Ordering::Acquire)
            || self
                .boot_layouts
                .lock()
                .map_err(|_| StoreError::InvalidRecord)?
                .is_some()
        {
            return Err(StoreError::BusyOrStaleGeneration);
        }
        let store = self.store.clone();
        let me_id = self.me_id.clone();
        let (record, prepared, layouts) = tokio::task::spawn_blocking(move || {
            let (mut record, write) = match store.load(&me_id)? {
                BootState::MissingEstablished => return Err(StoreError::InvalidRecord),
                BootState::FirstBoot => (SwitcherRestartRecord::first_boot(&me_id, defaults), true),
                BootState::Existing {
                    record,
                    had_pending,
                } => (*record, had_pending),
            };
            record.validate(&me_id)?;
            let (prepared, layouts) = prepare(&record.completed)?;
            if !layouts.is_empty() {
                // A first boot must not establish a journal from a dynamic
                // reference before the library exists.
                if write && record.pending.is_none() {
                    return Err(StoreError::InvalidRecord);
                }
                return Ok((record, prepared, layouts));
            }
            if record.pending.is_some() {
                record = record.interrupted()?;
            }
            if write && store.commit(&record)? != CommitState::Durable {
                return Err(StoreError::VisibleMismatch);
            }
            Ok((record, prepared, layouts))
        })
        .await
        .map_err(|_| StoreError::InvalidRecord)??;
        *self.state.lock().map_err(|_| StoreError::InvalidRecord)? = record;
        if !layouts.is_empty() {
            *self
                .boot_layouts
                .lock()
                .map_err(|_| StoreError::InvalidRecord)? = Some(layouts);
            return Ok(prepared);
        }
        self.initialized
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(prepared)
    }

    /// Bind the current authoritative layout bodies and their source leases
    /// before either the HTTP router or output clock can observe this run.
    /// # Errors
    /// Missing, inadmissible or unavailable layouts abort the entire startup.
    pub async fn finish_layout_boot(
        &self,
        state: &crate::AppState,
    ) -> Result<(), crate::switcher_restart_store::StoreError> {
        use crate::switcher_restart_store::StoreError;
        let _guard = self.gate.lock().await;
        if self.initialized.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(());
        }
        let layouts = self
            .boot_layouts
            .lock()
            .map_err(|_| StoreError::InvalidRecord)?
            .clone()
            .ok_or(StoreError::InvalidRecord)?;
        let registry = state.me_layouts.as_ref().ok_or(StoreError::InvalidRecord)?;
        let demand = state
            .source_demand
            .as_ref()
            .ok_or(StoreError::InvalidRecord)?;
        for id in layouts {
            let read = crate::routes::output_routing::read_layout(state, &id)
                .await
                .map_err(|_| StoreError::InvalidRecord)?;
            let body = crate::routes::output_routing::resolve_me_layout_body(
                state,
                &id,
                &read.body.ok_or(StoreError::InvalidRecord)?,
            )
            .map_err(|_| StoreError::InvalidRecord)?;
            let revision = body.0.revision;
            if registry
                .ensure(body, Some(demand), std::time::Instant::now())
                .map_err(|_| StoreError::InvalidRecord)?
                != revision
            {
                return Err(StoreError::InvalidRecord);
            }
        }
        if !registry
            .adopted_within(std::time::Duration::from_secs(3))
            .await
        {
            return Err(StoreError::InvalidRecord);
        }
        let record = self
            .state
            .lock()
            .map_err(|_| StoreError::InvalidRecord)?
            .clone();
        if record.pending.is_some() {
            self.compensate(record).await?;
        } else {
            let store = self.store.clone();
            tokio::task::spawn_blocking(move || store.validate_visible_exact(&record))
                .await
                .map_err(|_| StoreError::InvalidRecord)??;
        }
        self.initialized
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    #[cfg(test)]
    async fn initialize(
        &self,
        defaults: BusPair,
    ) -> Result<BusPair, crate::switcher_restart_store::StoreError> {
        self.initialize_checked(defaults, |pair| Ok(pair.clone()))
            .await
    }

    /// Admission gate for routes. Nonblocking acquisition rejects rather than
    /// queueing mutations behind a pending durable transaction.
    pub(crate) fn try_gate(&self) -> Result<tokio::sync::OwnedMutexGuard<()>, ()> {
        let gate = self.gate.clone().try_lock_owned().map_err(|_| ())?;
        if !self.initialized.load(std::sync::atomic::Ordering::Acquire)
            || self.uncertain.load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(());
        }
        if self.state.lock().map_err(|_| ())?.pending.is_some() {
            return Err(());
        }
        Ok(gate)
    }

    /// Latch terminal uncertainty; no later durable operation is admitted.
    pub fn latch_uncertain(&self) {
        self.uncertain
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Whether terminal durability is uncertain and restart admission is
    /// permanently fail-closed for this process.
    pub fn is_uncertain(&self) -> bool {
        self.uncertain.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Commit one durable pending intent. Call only after authorizations,
    /// source leases and a mailbox permit have been acquired.
    async fn commit_pending(
        &self,
        pending: PendingOperation,
        expected: BusPair,
    ) -> Result<bool, crate::switcher_restart_store::StoreError> {
        let current = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if current.completed != expected || current.pending.is_some() {
            return Err(crate::switcher_restart_store::StoreError::BusyOrStaleGeneration);
        }
        let record = current.with_pending(pending)?;
        let store = self.store.clone();
        let saved = record.clone();
        let result = tokio::task::spawn_blocking(move || {
            store.validate_visible_exact(&current)?;
            store.commit(&saved)
        })
        .await
        .map_err(|_| crate::switcher_restart_store::StoreError::InvalidRecord)??;
        if result == CommitState::VisibleUnconfirmed {
            self.compensate(record).await?;
            return Ok(false);
        }
        if result == CommitState::NotReplaced {
            return Ok(false);
        }
        *self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = record;
        Ok(true)
    }

    /// Commit a pending operation and return its reserved generation.
    async fn admit(
        &self,
        operation_id: String,
        key: String,
        request_hash: String,
        kind: String,
        target: BusPair,
        expected: BusPair,
    ) -> Result<Option<u64>, crate::switcher_restart_store::StoreError> {
        let generation = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .store_generation
            .checked_add(1)
            .ok_or(crate::switcher_restart_store::StoreError::GenerationOverflow)?;
        let pending = PendingOperation {
            generation,
            operation_id,
            request_hash,
            idempotency_key: key,
            target,
            kind,
        };
        Ok(self
            .commit_pending(pending, expected)
            .await?
            .then_some(generation))
    }

    async fn compensate(
        &self,
        record: SwitcherRestartRecord,
    ) -> Result<(), crate::switcher_restart_store::StoreError> {
        use crate::switcher_restart_store::StoreError;
        let store = self.store.clone();
        let (interrupted, status) =
            tokio::task::spawn_blocking(move || store.interrupt_exact(&record))
                .await
                .map_err(|_| StoreError::InvalidRecord)??;
        if status != CommitState::Durable {
            return Err(StoreError::VisibleMismatch);
        }
        *self.state.lock().map_err(|_| StoreError::InvalidRecord)? = interrupted;
        Ok(())
    }

    /// Persist a terminal engine outcome before allowing the next mutation.
    async fn finish(
        &self,
        operation_id: &str,
        generation: u64,
        applied: bool,
        actual: BusPair,
    ) -> Result<(), crate::switcher_restart_store::StoreError> {
        let current = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let pending = current
            .pending
            .as_ref()
            .ok_or(crate::switcher_restart_store::StoreError::NoPending)?;
        if pending.operation_id != operation_id || pending.generation != generation {
            return Err(crate::switcher_restart_store::StoreError::BusyOrStaleGeneration);
        }
        let record = if applied {
            current.applied(actual)?
        } else {
            if actual != current.completed {
                return Err(crate::switcher_restart_store::StoreError::VisibleMismatch);
            }
            current.refused()?
        };
        let store = self.store.clone();
        let saved = record.clone();
        let result = tokio::task::spawn_blocking(move || {
            store.validate_visible_exact(&current)?;
            match store.commit(&saved)? {
                CommitState::VisibleUnconfirmed => {
                    store.confirm_exact(&saved)?;
                    Ok::<_, crate::switcher_restart_store::StoreError>(CommitState::Durable)
                }
                other => Ok(other),
            }
        })
        .await
        .map_err(|_| crate::switcher_restart_store::StoreError::InvalidRecord)??;
        if result != CommitState::Durable {
            return Err(crate::switcher_restart_store::StoreError::VisibleMismatch);
        }
        *self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = record;
        Ok(())
    }

    /// A pending write alone never establishes successful admission.
    pub(crate) fn lookup(&self, key: &str, hash: &str) -> Result<Option<String>, ()> {
        let state = self.state.lock().map_err(|_| ())?;
        let Some(entry) = state.operation_for_key(key) else {
            return Ok(None);
        };
        if entry.request_hash != hash
            || entry.status == OperationStatus::Interrupted
            || (entry.status == OperationStatus::Pending
                && (entry.generation == 0
                    || self.enqueued.load(std::sync::atomic::Ordering::Acquire)
                        != entry.generation))
        {
            return Err(());
        }
        Ok(Some(entry.operation_id.clone()))
    }

    /// Monotonic floor including pending operations interrupted at boot.
    #[must_use]
    pub fn generation_floor(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .store_generation
    }

    /// Only an applied terminal can seed the restored engine's bus generation.
    /// The storage revision also counts pending, refused and interrupted writes.
    #[must_use]
    pub fn completed_generation(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .completed_generation
    }

    /// Current durable completed pair, for startup/readiness and route guards.
    pub fn completed(&self) -> BusPair {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .completed
            .clone()
    }
}

// The spawned task owns this guard even after the HTTP future is dropped.
// A panic or cancellation must fence new work before unlocking admission.
struct Flight {
    owner: Arc<SwitcherRestartCoordinator>,
    _gate: tokio::sync::OwnedMutexGuard<()>,
    settled: bool,
}
impl Drop for Flight {
    fn drop(&mut self) {
        if !self.settled {
            self.owner.latch_uncertain();
        }
    }
}

pub(crate) struct Intent {
    pub operation_id: String,
    pub key: String,
    pub hash: String,
    pub kind: String,
    pub target: BusPair,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AdmissionError {
    DurabilityUncertain,
    NotEnqueued,
}

impl SwitcherRestartCoordinator {
    pub(crate) async fn submit<F>(
        self: Arc<Self>,
        gate: tokio::sync::OwnedMutexGuard<()>,
        intent: Intent,
        enqueue: F,
    ) -> Result<(), AdmissionError>
    where
        F: FnOnce(
                u64,
            ) -> Result<
                tokio::sync::oneshot::Receiver<multiview_engine::switcher_control::SwitcherOutcome>,
                (),
            > + Send
            + 'static,
    {
        let (reply, response) = tokio::sync::oneshot::channel();
        let flight = Flight {
            owner: self.clone(),
            _gate: gate,
            settled: false,
        };
        tokio::spawn(async move {
            // Capture the entire drop guard, not just its status flag. The
            // worker, never the HTTP request, owns the gate through fsync.
            let mut flight = flight;
            let Intent {
                operation_id,
                key,
                hash,
                kind,
                target,
            } = intent;
            let generation = match self
                .admit(
                    operation_id.clone(),
                    key,
                    hash,
                    kind,
                    target,
                    self.completed(),
                )
                .await
            {
                Ok(Some(generation)) => generation,
                Ok(None) => {
                    flight.settled = true;
                    return;
                }
                Err(_) => return,
            };
            let Ok(terminal) = enqueue(generation) else {
                let record = self.state.lock().ok().map(|record| record.clone());
                if let Some(record) = record {
                    flight.settled = self.compensate(record).await.is_ok();
                }
                if flight.settled {
                    let _ = reply.send(Err(AdmissionError::NotEnqueued));
                }
                return;
            };
            self.enqueued
                .store(generation, std::sync::atomic::Ordering::Release);
            let _ = reply.send(Ok(()));
            let Ok(outcome) = terminal.await else {
                return;
            };
            if outcome.operation_id != operation_id || outcome.generation != Some(generation) {
                return;
            }
            let Some((program, preview)) = outcome.buses else {
                return;
            };
            let actual = BusPair {
                program: program.as_str().to_owned(),
                preview: preview.as_str().to_owned(),
            };
            flight.settled = self
                .finish(&operation_id, generation, outcome.completed, actual)
                .await
                .is_ok();
        });
        response
            .await
            .unwrap_or(Err(AdmissionError::DurabilityUncertain))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    async fn ready() -> (TempDir, Arc<SwitcherRestartCoordinator>, Intent) {
        let dir = TempDir::new().unwrap();
        let owner = Arc::new(SwitcherRestartCoordinator::new(
            SwitcherRestartStore::new(dir.path()),
            "me1",
        ));
        let mut target = owner
            .initialize(BusPair {
                program: "left".into(),
                preview: "right".into(),
            })
            .await
            .unwrap();
        std::mem::swap(&mut target.program, &mut target.preview);
        (
            dir,
            owner,
            Intent {
                operation_id: "op1".into(),
                key: "key1".into(),
                hash: "hash1".into(),
                kind: "cut".into(),
                target,
            },
        )
    }

    #[tokio::test]
    async fn restart_validates_resources_before_interrupting_an_unconfirmed_take() {
        use crate::switcher_restart_store::StoreError;
        let (_dir, owner, intent) = ready().await;
        let old = owner.completed();
        let generation = owner
            .admit(
                intent.operation_id,
                intent.key,
                intent.hash,
                "auto".into(),
                intent.target,
                old.clone(),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(owner.lookup("key1", "hash1").is_err());
        let restarted = SwitcherRestartCoordinator::new(owner.store.clone(), "me1");
        let defaults = BusPair {
            program: "new-a".into(),
            preview: "new-b".into(),
        };
        assert!(restarted
            .initialize_checked(defaults.clone(), |pair| {
                assert_eq!(
                    pair,
                    &BusPair {
                        program: "left".into(),
                        preview: "right".into()
                    }
                );
                Err::<(), _>(StoreError::InvalidRecord)
            })
            .await
            .is_err());
        assert!(restarted.try_gate().is_err());
        assert_eq!(restarted.initialize(defaults).await.unwrap(), old);
        assert_eq!(restarted.generation_floor(), generation + 1);
        assert_eq!(
            restarted.state.lock().unwrap().status,
            OperationStatus::Interrupted
        );
        assert!(restarted.lookup("key1", "hash1").is_err());
        assert!(restarted.try_gate().is_ok());
    }

    #[tokio::test]
    async fn uncertain_pending_is_never_acknowledged_or_queued() {
        use crate::switcher_restart_store::StoreFailpoint;
        let (_dir, owner, intent) = ready().await;
        owner
            .store
            .set_test_failpoint(StoreFailpoint::DirectorySync);
        let gate = owner.try_gate().unwrap();
        let (sent, mut observed) = tokio::sync::oneshot::channel();
        let result = owner
            .clone()
            .submit(gate, intent, move |_| {
                let _ = sent.send(());
                Err(())
            })
            .await;
        assert_eq!(result, Err(AdmissionError::DurabilityUncertain));
        drop(owner.gate.lock().await);
        assert!(matches!(
            observed.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));
        let record = owner.state.lock().unwrap().clone();
        assert_eq!(record.status, OperationStatus::Interrupted);
        assert_eq!(record.completed.program, "left");
        assert_eq!(owner.store.validate_visible_exact(&record).unwrap(), record);
        assert!(owner.lookup("key1", "hash1").is_err());
    }

    #[tokio::test]
    async fn enqueue_failure_interrupts_exact_record_without_advancing_program() {
        let (_dir, owner, intent) = ready().await;
        let gate = owner.try_gate().unwrap();
        assert_eq!(
            owner.clone().submit(gate, intent, |_| Err(())).await,
            Err(AdmissionError::NotEnqueued)
        );
        let _guard = owner.gate.lock().await;
        assert!(!owner.is_uncertain());
        assert_eq!(owner.completed().program, "left");
        assert_eq!(
            owner.state.lock().unwrap().status,
            OperationStatus::Interrupted
        );
        assert!(owner.lookup("key1", "hash1").is_err());
    }

    #[tokio::test]
    async fn admission_remains_fenced_when_terminal_sender_disappears() {
        let (_dir, owner, intent) = ready().await;
        let (tx, rx) = tokio::sync::oneshot::channel();
        owner
            .clone()
            .submit(owner.try_gate().unwrap(), intent, move |_| Ok(rx))
            .await
            .unwrap();
        assert!(owner.try_gate().is_err());
        assert_eq!(
            owner.lookup("key1", "hash1").unwrap().as_deref(),
            Some("op1")
        );
        assert!(owner.lookup("key1", "different").is_err());
        drop(tx);
        drop(owner.gate.lock().await);
        assert!(owner.is_uncertain());
        assert!(owner.try_gate().is_err());
        assert_eq!(owner.completed().program, "left");
    }
    #[tokio::test]
    async fn dropped_response_still_persists_exact_terminal_pair() {
        use multiview_core::switcher::SourceRef;
        use multiview_engine::switcher_control::SwitcherOutcome;
        let (_dir, owner, intent) = ready().await;
        let (started, accepted) = tokio::sync::oneshot::channel();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let gate = owner.try_gate().unwrap();
        let mut response = Box::pin(owner.clone().submit(gate, intent, move |generation| {
            started.send(generation).unwrap();
            Ok(rx)
        }));
        // On this current-thread runtime the worker cannot run before we drop
        // the response future. A raced abort after enqueue wouldn't prove it.
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(response.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        drop(response);
        let generation = accepted.await.unwrap();
        assert!(owner.try_gate().is_err());
        tx.send(SwitcherOutcome {
            operation_id: "op1".into(),
            generation: Some(generation),
            buses: Some((SourceRef::new("right"), SourceRef::new("left"))),
            tick: 42,
            completed: true,
            error: None,
        })
        .unwrap();
        drop(owner.gate.lock().await);
        assert_eq!(owner.completed().program, "right");
        assert_eq!(
            owner.lookup("key1", "hash1").unwrap().as_deref(),
            Some("op1")
        );
        assert!(owner.lookup("key1", "changed").is_err());
        assert!(owner.try_gate().is_ok());
        let restarted = SwitcherRestartCoordinator::new(owner.store.clone(), "me1");
        let defaults = BusPair {
            program: "default-a".into(),
            preview: "default-b".into(),
        };
        assert_eq!(
            restarted.initialize(defaults).await.unwrap(),
            owner.completed()
        );
    }
}
