//! Durable completed/pending PGM/PVW switcher state for warm restart (#747).
//!
//! This module is a dedicated store adapter. It performs no engine or route
//! operations. Callers must serialize admissions and run all I/O off the output
//! clock. Pending state is never sufficient to restore a bus: boot restores only
//! `completed` and records a validated pending operation as interrupted.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const STORE_VERSION: u32 = 1;
// 256 operation IDs with two hex SHA-256 values and status metadata
// already exceed 64 KiB. Keep space for both bus pairs and the pending intent.
const MAX_RECORD_BYTES: u64 = 128 * 1024;
const MAX_HISTORY: usize = 256;
const MAX_FIELD_BYTES: usize = 1024;
const STORE_FILE: &str = "switcher-restart.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    record: SwitcherRestartRecord,
    sha256: [u8; 32],
}

fn checksum(record: &SwitcherRestartRecord) -> Result<[u8; 32], StoreError> {
    let bytes = serde_json::to_vec(record).map_err(|_| StoreError::InvalidRecord)?;
    Ok(Sha256::digest(bytes).into())
}

fn decode(bytes: &[u8], me: &str) -> Result<SwitcherRestartRecord, StoreError> {
    let envelope: Envelope =
        serde_json::from_slice(bytes).map_err(|_| StoreError::InvalidRecord)?;
    if checksum(&envelope.record)? != envelope.sha256 {
        return Err(StoreError::InvalidRecord);
    }
    envelope.record.validate(me)?;
    Ok(envelope.record)
}

/// Stable pair of Program and Preview source references.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BusPair {
    /// Source selected on Program.
    pub program: String,
    /// Source selected on Preview.
    pub preview: String,
}

/// A command admitted to the engine but not yet durably completed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingOperation {
    /// Store generation assigned to this operation.
    pub generation: u64,
    /// Stable operation identifier returned to the caller.
    pub operation_id: String,
    /// Canonical request hash for durable idempotency.
    pub request_hash: String,
    /// Scoped idempotency key.
    pub idempotency_key: String,
    /// Requested terminal bus pair.
    pub target: BusPair,
    /// Operation kind, such as `select_program`, `cut`, or `auto`.
    pub kind: String,
}

/// Durable status for the one accepted operation tracked by the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationStatus {
    /// Command was durably recorded and admitted to the engine mailbox.
    Pending,
    /// Engine applied the command and the completed pair was durably recorded.
    Completed,
    /// Engine refused the command; the completed pair did not change.
    Refused,
    /// Restart or post-commit enqueue failure interrupted the operation.
    Interrupted,
}

/// Durable idempotency history entry for accepted switcher operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationHistory {
    /// Scoped idempotency key.
    pub idempotency_key: String,
    /// Canonical request hash bound to the key.
    pub request_hash: String,
    /// Stable operation identifier returned to callers.
    pub operation_id: String,
    /// Latest durable operation status.
    pub status: OperationStatus,
    /// Pending operation generation.
    pub generation: u64,
}

/// Complete versioned store state. `store_generation` advances for each record;
/// `completed_generation` advances only when the engine reports applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitcherRestartRecord {
    /// Disk schema version.
    pub store_version: u32,
    /// Identity of the switcher M/E covered by this record.
    pub me_id: String,
    /// Strictly monotonic generation for durable record transitions.
    pub store_generation: u64,
    /// Generation of the last durably applied pair.
    pub completed_generation: u64,
    /// Last durably applied Program/Preview pair.
    pub completed: BusPair,
    /// At most one operation awaiting a durable terminal result.
    pub pending: Option<PendingOperation>,
    /// Durable idempotency history for the most recent 256 accepted operations.
    /// Older keys are no longer replayable after eviction.
    #[serde(default)]
    pub history: Vec<OperationHistory>,
    /// Last terminal/admission status.
    pub status: OperationStatus,
}

impl SwitcherRestartRecord {
    /// Construct the first-boot record from validated configured defaults.
    pub fn first_boot(me_id: impl Into<String>, completed: BusPair) -> Self {
        Self {
            store_version: STORE_VERSION,
            me_id: me_id.into(),
            store_generation: 0,
            completed_generation: 0,
            completed,
            pending: None,
            history: Vec::new(),
            status: OperationStatus::Completed,
        }
    }

    /// Validate schema, identity, generation ordering and field bounds.
    /// # Errors
    /// Rejects mismatched identity, unsupported format or inconsistent operation history.
    pub fn validate(&self, expected_me_id: &str) -> Result<(), StoreError> {
        if self.store_version != STORE_VERSION
            || self.me_id != expected_me_id
            || self.me_id.is_empty()
            || self.store_generation < self.completed_generation
            || self.completed.program.is_empty()
            || self.completed.preview.is_empty()
        {
            return Err(StoreError::InvalidRecord);
        }
        if self.history.len() > MAX_HISTORY {
            return Err(StoreError::InvalidRecord);
        }
        for (index, entry) in self.history.iter().enumerate() {
            if entry.idempotency_key.is_empty()
                || entry.request_hash.is_empty()
                || entry.operation_id.is_empty()
                || entry.idempotency_key.len() > MAX_FIELD_BYTES
                || entry.request_hash.len() > MAX_FIELD_BYTES
                || entry.operation_id.len() > MAX_FIELD_BYTES
                || entry.generation == 0
                || entry.generation > self.store_generation
                || self.history.iter().take(index).any(|old| {
                    old.idempotency_key == entry.idempotency_key
                        || old.operation_id == entry.operation_id
                })
            {
                return Err(StoreError::InvalidRecord);
            }
        }
        if let Some(pending) = &self.pending {
            if pending.generation != self.store_generation
                || pending.generation <= self.completed_generation
                || pending.operation_id.is_empty()
                || pending.request_hash.is_empty()
                || pending.idempotency_key.is_empty()
                || pending.kind.is_empty()
                || pending.target.program.is_empty()
                || pending.target.preview.is_empty()
                || self.status != OperationStatus::Pending
                || !self.history.iter().any(|entry| {
                    entry.idempotency_key == pending.idempotency_key
                        && entry.request_hash == pending.request_hash
                        && entry.operation_id == pending.operation_id
                        && entry.status == OperationStatus::Pending
                        && entry.generation == pending.generation
                })
            {
                return Err(StoreError::InvalidRecord);
            }
        } else if self.status == OperationStatus::Pending {
            return Err(StoreError::InvalidRecord);
        }
        Ok(())
    }

    /// Find a durable operation by key, for retry/replay handling.
    #[must_use]
    pub fn operation_for_key(&self, key: &str) -> Option<&OperationHistory> {
        self.history
            .iter()
            .rev()
            .find(|entry| entry.idempotency_key == key)
    }

    /// Build the bounded history entry for one accepted request.
    /// # Errors
    /// Rejects stale generations, duplicate keys and concurrent operations.
    pub fn with_pending(&self, pending: PendingOperation) -> Result<Self, StoreError> {
        if self.pending.is_some()
            || pending.generation <= self.store_generation
            || pending.idempotency_key.len() > MAX_FIELD_BYTES
            || pending.request_hash.len() > MAX_FIELD_BYTES
            || pending.operation_id.len() > MAX_FIELD_BYTES
            || self.history.iter().any(|old| {
                old.idempotency_key == pending.idempotency_key
                    || old.operation_id == pending.operation_id
            })
        {
            return Err(StoreError::BusyOrStaleGeneration);
        }
        let mut next = self.clone();
        if next.history.len() == MAX_HISTORY {
            next.history.remove(0);
        }
        next.store_generation = pending.generation;
        next.pending = Some(pending);
        next.status = OperationStatus::Pending;
        let pending = next.pending.as_ref().ok_or(StoreError::NoPending)?;
        next.history.push(OperationHistory {
            idempotency_key: pending.idempotency_key.clone(),
            request_hash: pending.request_hash.clone(),
            operation_id: pending.operation_id.clone(),
            status: OperationStatus::Pending,
            generation: pending.generation,
        });
        Ok(next)
    }

    /// Replace the pending envelope after a queue admission failure. The
    /// operation is retained as interrupted and never replayed on restart.
    /// # Errors
    /// Fails if no pending operation can be interrupted or the generation overflows.
    pub fn interrupt_enqueue_failure(&self) -> Result<Self, StoreError> {
        self.terminal_without_apply(OperationStatus::Interrupted)
    }

    /// Create terminal state after engine apply. The caller must persist this
    /// result before it releases the one-in-flight admission fence.
    /// # Errors
    /// Fails if no intent is pending or the generation overflows.
    pub fn applied(&self, resulting_pair: BusPair) -> Result<Self, StoreError> {
        let pending = self.pending.as_ref().ok_or(StoreError::NoPending)?;
        let mut next = self.clone();
        next.store_generation = next
            .store_generation
            .checked_add(1)
            .ok_or(StoreError::GenerationOverflow)?;
        next.completed_generation = pending.generation;
        next.completed = resulting_pair;
        next.pending = None;
        next.status = OperationStatus::Completed;
        next.update_history(OperationStatus::Completed)?;
        Ok(next)
    }

    /// Create terminal refusal state without changing the completed pair.
    /// # Errors
    /// Fails if no operation is pending or the generation overflows.
    pub fn refused(&self) -> Result<Self, StoreError> {
        self.terminal_without_apply(OperationStatus::Refused)
    }

    /// Mark an operation interrupted, preserving completed generation and pair.
    /// # Errors
    /// Fails if no operation is pending or the generation overflows.
    pub fn interrupted(&self) -> Result<Self, StoreError> {
        self.terminal_without_apply(OperationStatus::Interrupted)
    }

    fn terminal_without_apply(&self, status: OperationStatus) -> Result<Self, StoreError> {
        if self.pending.is_none() {
            return Err(StoreError::NoPending);
        }
        let mut next = self.clone();
        next.store_generation = next
            .store_generation
            .checked_add(1)
            .ok_or(StoreError::GenerationOverflow)?;
        next.pending = None;
        next.status = status;
        next.update_history(status)?;
        Ok(next)
    }

    fn update_history(&mut self, status: OperationStatus) -> Result<(), StoreError> {
        let pending_generation = self
            .history
            .iter()
            .rev()
            .find(|entry| entry.status == OperationStatus::Pending)
            .map(|entry| entry.generation)
            .ok_or(StoreError::InvalidRecord)?;
        let entry = self
            .history
            .iter_mut()
            .rev()
            .find(|entry| {
                entry.generation == pending_generation && entry.status == OperationStatus::Pending
            })
            .ok_or(StoreError::InvalidRecord)?;
        entry.status = status;
        Ok(())
    }
}

/// Classification of a complete atomic replacement attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitState {
    /// Rename did not replace the target; no state can be published.
    NotReplaced,
    /// Rename made the new envelope visible, but directory durability is unknown.
    VisibleUnconfirmed,
    /// File data and replacement directory entry were synced.
    Durable,
}

/// Result of a validated boot read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootState {
    /// No record or establishment marker exists; explicit policy may initialize.
    FirstBoot,
    /// Store was established but its record is missing; startup must fail closed.
    MissingEstablished,
    /// Valid existing record, with pending operation marked for interruption.
    Existing {
        /// Validated stored envelope.
        record: Box<SwitcherRestartRecord>,
        /// Whether caller must durably classify pending as interrupted.
        had_pending: bool,
    },
}

/// Errors from the dedicated switcher restart store.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// Filesystem or serialization I/O failed.
    #[error("switcher restart store I/O: {0}")]
    Io(#[from] io::Error),
    /// Stored JSON is malformed, unsupported, or violates invariants.
    #[error("switcher restart record is invalid")]
    InvalidRecord,
    /// No operation is pending for a terminal transition.
    #[error("no pending switcher operation")]
    NoPending,
    /// Attempt would overwrite a pending op or use a stale generation.
    #[error("switcher restart record is busy or generation is stale")]
    BusyOrStaleGeneration,
    /// Monotonic generation cannot advance.
    #[error("switcher restart generation overflow")]
    GenerationOverflow,
    /// The target does not match the exact envelope expected by the caller.
    #[error("visible switcher restart record does not match expected envelope")]
    VisibleMismatch,
}

/// Dedicated filesystem store for one switcher M/E.
#[derive(Debug, Clone)]
pub struct SwitcherRestartStore {
    path: PathBuf,
    #[cfg(test)]
    failpoint: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) enum StoreFailpoint {
    BeforeRename = 1,
    DirectorySync = 2,
}

impl SwitcherRestartStore {
    /// Store state in `<state_dir>/switcher-restart.json`.
    #[must_use]
    pub fn new(state_dir: impl AsRef<Path>) -> Self {
        Self {
            path: state_dir.as_ref().join(STORE_FILE),
            #[cfg(test)]
            failpoint: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
        }
    }

    /// Return the exact storage path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[cfg(test)]
    pub(crate) fn set_test_failpoint(&self, point: StoreFailpoint) {
        let code = match point {
            StoreFailpoint::BeforeRename => 1,
            StoreFailpoint::DirectorySync => 2,
        };
        self.failpoint
            .store(code, std::sync::atomic::Ordering::SeqCst);
    }

    /// Read, parse and validate the record, distinguishing absent storage.
    /// # Errors
    /// Rejects unreadable, corrupt, oversized or incompatible envelopes.
    pub fn load(&self, expected_me_id: &str) -> Result<BootState, StoreError> {
        let Some(bytes) = read_bounded(&self.path)? else {
            return if self.established_marker().try_exists()? {
                Ok(BootState::MissingEstablished)
            } else {
                Ok(BootState::FirstBoot)
            };
        };
        let record = decode(&bytes, expected_me_id)?;
        let had_pending = record.pending.is_some();
        Ok(BootState::Existing {
            record: Box::new(record),
            had_pending,
        })
    }

    fn established_marker(&self) -> PathBuf {
        self.path.with_extension("established")
    }

    /// Write a complete envelope with file sync, atomic rename and directory
    /// sync. If directory sync fails after rename, report `VisibleUnconfirmed`.
    /// # Errors
    /// Rejects invalid state or a failed file write before replacement.
    pub fn commit(&self, record: &SwitcherRestartRecord) -> Result<CommitState, StoreError> {
        record.validate(&record.me_id)?;
        let parent = self.path.parent().ok_or(StoreError::InvalidRecord)?;
        fs::create_dir_all(parent)?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        let bytes = serde_json::to_vec(&Envelope {
            record: record.clone(),
            sha256: checksum(record)?,
        })
        .map_err(|_| StoreError::InvalidRecord)?;
        if u64::try_from(bytes.len()).map_err(|_| StoreError::InvalidRecord)? > MAX_RECORD_BYTES {
            return Err(StoreError::InvalidRecord);
        }
        tmp.write_all(&bytes)?;
        tmp.as_file().sync_all()?;
        #[cfg(test)]
        if self
            .failpoint
            .compare_exchange(
                1,
                0,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
            .is_ok()
        {
            return Err(StoreError::Io(io::Error::other("injected before rename")));
        }
        match tmp.persist(&self.path) {
            Ok(file) => {
                #[cfg(test)]
                if self
                    .failpoint
                    .compare_exchange(
                        2,
                        0,
                        std::sync::atomic::Ordering::SeqCst,
                        std::sync::atomic::Ordering::SeqCst,
                    )
                    .is_ok()
                {
                    return Ok(CommitState::VisibleUnconfirmed);
                }
                if file.sync_all().is_err() {
                    return Ok(CommitState::VisibleUnconfirmed);
                }
                if File::open(parent).and_then(|dir| dir.sync_all()).is_err() {
                    return Ok(CommitState::VisibleUnconfirmed);
                }
                if self.write_established_marker(parent).is_err() {
                    return Ok(CommitState::VisibleUnconfirmed);
                }
                Ok(CommitState::Durable)
            }
            Err(error) => Err(StoreError::Io(error.error)),
        }
    }

    fn write_established_marker(&self, parent: &Path) -> Result<(), StoreError> {
        let marker = self.established_marker();
        if marker.try_exists()? {
            return Ok(());
        }
        let mut marker_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&marker)?;
        marker_file.write_all(b"switcher-restart-established-v1\n")?;
        marker_file.sync_all()?;
        File::open(parent)?.sync_all()?;
        Ok(())
    }

    /// Re-read the currently visible file on the caller's blocking worker and
    /// require exact envelope equality before any reconciliation action.
    /// # Errors
    /// Fails on read errors, invalid records or any mismatch with the expected record.
    pub fn validate_visible_exact(
        &self,
        expected: &SwitcherRestartRecord,
    ) -> Result<SwitcherRestartRecord, StoreError> {
        let record = decode(
            &read_bounded(&self.path)?.ok_or(StoreError::VisibleMismatch)?,
            &expected.me_id,
        )?;
        if &record != expected {
            return Err(StoreError::VisibleMismatch);
        }
        Ok(record)
    }

    /// Confirm an uncertain replacement without writing another generation.
    pub(crate) fn confirm_exact(&self, expected: &SwitcherRestartRecord) -> Result<(), StoreError> {
        self.validate_visible_exact(expected)?;
        File::open(&self.path)?.sync_all()?;
        let parent = self.path.parent().ok_or(StoreError::InvalidRecord)?;
        File::open(parent)?.sync_all()?;
        self.write_established_marker(parent)
    }

    /// Persist an interrupted operation only after its pending replacement is durable.
    /// # Errors
    /// Fails if the exact generation cannot be confirmed, interrupted or persisted.
    pub fn interrupt_exact(
        &self,
        expected_visible: &SwitcherRestartRecord,
    ) -> Result<(SwitcherRestartRecord, CommitState), StoreError> {
        self.confirm_exact(expected_visible)?;
        let interrupted = expected_visible.interrupted()?;
        let result = self.commit(&interrupted)?;
        Ok((interrupted, result))
    }
}

fn read_bounded(path: &Path) -> Result<Option<Vec<u8>>, StoreError> {
    let file = match OpenOptions::new().read(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(StoreError::Io(error)),
    };
    let size = file.metadata()?.len();
    if size > MAX_RECORD_BYTES {
        return Err(StoreError::InvalidRecord);
    }
    let mut bytes =
        Vec::with_capacity(usize::try_from(size).map_err(|_| StoreError::InvalidRecord)?);
    file.take(MAX_RECORD_BYTES + 1).read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).map_err(|_| StoreError::InvalidRecord)? > MAX_RECORD_BYTES {
        return Err(StoreError::InvalidRecord);
    }
    Ok(Some(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn pair(program: &str, preview: &str) -> BusPair {
        BusPair {
            program: program.into(),
            preview: preview.into(),
        }
    }

    fn first() -> SwitcherRestartRecord {
        SwitcherRestartRecord::first_boot("me1", pair("source-a", "source-b"))
    }

    fn pending(base: &SwitcherRestartRecord) -> SwitcherRestartRecord {
        base.with_pending(PendingOperation {
            generation: base.store_generation + 1,
            operation_id: "op-1".into(),
            request_hash: "sha256:request".into(),
            idempotency_key: "switcher:key-1".into(),
            target: pair("source-c", "source-b"),
            kind: "select_program".into(),
        })
        .unwrap()
    }

    #[test]
    fn first_boot_and_missing_store_are_distinguishable_by_boot_marker() {
        let dir = TempDir::new().unwrap();
        let store = SwitcherRestartStore::new(dir.path());
        assert_eq!(store.load("me1").unwrap(), BootState::FirstBoot);
        store.commit(&first()).unwrap();
        assert!(matches!(
            store.load("me1").unwrap(),
            BootState::Existing { .. }
        ));
        fs::remove_file(store.path()).unwrap();
        assert_eq!(store.load("me1").unwrap(), BootState::MissingEstablished);
    }

    #[test]
    fn valid_pending_boot_restores_only_completed_and_interrupts_exact_record() {
        let dir = TempDir::new().unwrap();
        let store = SwitcherRestartStore::new(dir.path());
        let expected = pending(&first());
        assert_eq!(store.commit(&expected).unwrap(), CommitState::Durable);
        let BootState::Existing {
            record,
            had_pending,
        } = store.load("me1").unwrap()
        else {
            panic!("expected existing record");
        };
        assert!(had_pending);
        assert_eq!(record.completed, pair("source-a", "source-b"));
        let (interrupted, state) = store.interrupt_exact(&expected).unwrap();
        assert_eq!(state, CommitState::Durable);
        assert_eq!(interrupted.status, OperationStatus::Interrupted);
        assert!(interrupted.pending.is_none());
        assert_eq!(interrupted.completed_generation, 0);
        assert_eq!(interrupted.completed, pair("source-a", "source-b"));
        assert_eq!(interrupted.store_generation, 2);
    }

    #[test]
    fn post_rename_reconciliation_requires_exact_visible_envelope() {
        let dir = TempDir::new().unwrap();
        let store = SwitcherRestartStore::new(dir.path());
        let prior = first();
        store.commit(&prior).unwrap();
        let intended = pending(&prior);
        store.set_test_failpoint(StoreFailpoint::DirectorySync);
        assert_eq!(
            store.commit(&intended).unwrap(),
            CommitState::VisibleUnconfirmed
        );
        assert_eq!(store.validate_visible_exact(&intended).unwrap(), intended);
        let mismatch = SwitcherRestartRecord::first_boot("me1", pair("different", "pair"));
        assert_eq!(
            store
                .validate_visible_exact(&mismatch)
                .unwrap_err()
                .to_string(),
            StoreError::VisibleMismatch.to_string()
        );
    }

    #[test]
    fn pre_rename_failure_leaves_previous_generation_visible() {
        let dir = TempDir::new().unwrap();
        let store = SwitcherRestartStore::new(dir.path());
        let prior = first();
        store.commit(&prior).unwrap();
        let intended = pending(&prior);
        store.set_test_failpoint(StoreFailpoint::BeforeRename);
        assert!(store.commit(&intended).is_err());
        assert_eq!(
            store.load("me1").unwrap(),
            BootState::Existing {
                record: Box::new(prior),
                had_pending: false,
            }
        );
    }

    #[test]
    fn applied_advances_completed_but_refused_does_not() {
        let pending = pending(&first());
        let applied = pending.applied(pair("source-c", "source-b")).unwrap();
        assert_eq!(applied.completed_generation, 1);
        assert_eq!(applied.completed, pair("source-c", "source-b"));
        assert_eq!(applied.store_generation, 2);
        let refused = pending.refused().unwrap();
        assert_eq!(refused.completed_generation, 0);
        assert_eq!(refused.completed, pair("source-a", "source-b"));
        assert_eq!(refused.store_generation, 2);
    }

    #[test]
    fn valid_json_with_changed_program_fails_boot_and_reconciliation() {
        let dir = TempDir::new().unwrap();
        let store = SwitcherRestartStore::new(dir.path());
        let original = first();
        store.commit(&original).unwrap();
        let text = fs::read_to_string(store.path()).unwrap();
        let changed = text.replace("source-a", "source-c");
        assert_ne!(text, changed);
        fs::write(store.path(), changed).unwrap();
        assert!(matches!(store.load("me1"), Err(StoreError::InvalidRecord)));
        assert!(matches!(
            store.validate_visible_exact(&original),
            Err(StoreError::InvalidRecord)
        ));
    }

    #[test]
    fn realistic_history_rolls_over_without_exhausting_the_record_limit() {
        let dir = TempDir::new().unwrap();
        let store = SwitcherRestartStore::new(dir.path());
        let mut current = first();
        for index in 0..=MAX_HISTORY {
            let next = current
                .with_pending(PendingOperation {
                    generation: current.store_generation + 1,
                    operation_id: format!("{index:036}"),
                    idempotency_key: format!("{index:064x}"),
                    request_hash: "a".repeat(64),
                    kind: "cut".into(),
                    target: pair("source-b", "source-a"),
                })
                .unwrap();
            if index == MAX_HISTORY {
                assert_eq!(store.commit(&next).unwrap(), CommitState::Durable);
            }
            current = next.refused().unwrap();
        }
        assert_eq!(current.history.len(), MAX_HISTORY);
        assert!(current.operation_for_key(&"0".repeat(64)).is_none());
        assert_eq!(store.commit(&current).unwrap(), CommitState::Durable);
        assert_eq!(store.validate_visible_exact(&current).unwrap(), current);
    }

    #[test]
    fn rejects_wrong_me_version_and_malformed_generation() {
        let mut record = first();
        assert_eq!(
            record.validate("me2").unwrap_err().to_string(),
            StoreError::InvalidRecord.to_string()
        );
        record.store_version += 1;
        assert!(record.validate("me1").is_err());
        let mut record = first();
        record.completed_generation = 1;
        assert!(record.validate("me1").is_err());
    }

    #[test]
    fn missing_established_record_is_not_first_boot() {
        let dir = TempDir::new().unwrap();
        let store = SwitcherRestartStore::new(dir.path());
        assert_eq!(store.load("me1").unwrap(), BootState::FirstBoot);
        store.commit(&first()).unwrap();
        fs::remove_file(store.path()).unwrap();
        assert_eq!(store.load("me1").unwrap(), BootState::MissingEstablished);
    }
}
