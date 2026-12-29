//! Private attribution snapshots. Only this worker owns the directory lock.
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};

use super::{AuditEntry, InMemoryAuditLog, DEFAULT_AUDIT_CAPACITY};

const CAP: usize = 1024 * 1024;
const QUEUE: usize = 256;
const MAX_FIELDS: usize = 8192;

#[derive(Debug)]
pub(super) struct Writer {
    tx: mpsc::Sender<Message>,
    lost: Arc<AtomicU64>,
}

enum Message {
    Entry(AuditEntry),
    Stop(oneshot::Sender<()>),
}

/// Single listener-owned barrier; independent of long-lived `AppState` clones.
pub struct AuditDrain {
    tx: mpsc::Sender<Message>,
    lost: Arc<AtomicU64>,
}

impl AuditDrain {
    /// Number of offers dropped or rows not confirmed in their first snapshot.
    #[must_use]
    pub fn failures(&self) -> u64 {
        self.lost.load(Ordering::Relaxed)
    }

    /// Finish all preceding offers, but never pin service exit to a stalled disk.
    pub async fn shutdown(self) {
        let (done, wait) = oneshot::channel();
        let flush = async {
            self.tx.send(Message::Stop(done)).await.ok()?;
            wait.await.ok()
        };
        if !matches!(
            tokio::time::timeout(Duration::from_secs(2), flush).await,
            Ok(Some(()))
        ) {
            tracing::warn!(failures = self.failures(), "audit shutdown not confirmed");
        }
    }
}

pub(super) fn warn_loss(total: u64) {
    if total.is_power_of_two() {
        tracing::warn!(
            failures = total,
            "audit persistence offer dropped; live history retained"
        );
    }
}

fn fits(entry: &AuditEntry) -> bool {
    entry.actor.len()
        + entry.object_kind.len()
        + entry.object_id.len()
        + entry.request_id.as_ref().map_or(0, String::len)
        + entry.parent_key_id.as_ref().map_or(0, String::len)
        <= MAX_FIELDS
}

impl Writer {
    pub(super) fn offer(&self, entry: &AuditEntry) -> Option<u64> {
        // Never clone detail (possibly a full document) for persistence.
        if fits(entry) {
            let row = AuditEntry {
                actor: entry.actor.clone(),
                action: entry.action,
                object_kind: entry.object_kind.clone(),
                object_id: entry.object_id.clone(),
                at_nanos: entry.at_nanos,
                request_id: entry.request_id.clone(),
                parent_key_id: entry.parent_key_id.clone(),
                detail: None,
            };
            if self.tx.try_send(Message::Entry(row)).is_ok() {
                return None;
            }
        }
        Some(self.lost.fetch_add(1, Ordering::Relaxed).wrapping_add(1))
    }
}

fn private(path: &Path, directory: bool) -> io::Result<()> {
    let m = fs::symlink_metadata(path)?;
    let valid = if directory {
        m.is_dir()
    } else {
        m.is_file() && m.nlink() == 1
    };
    if !valid || m.mode() & 0o077 != 0 || m.uid() != rustix::process::geteuid().as_raw() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn restore(path: &Path) -> io::Result<VecDeque<AuditEntry>> {
    match private(path, false) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(VecDeque::new()),
        other => other?,
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(u64::try_from(CAP + 1).unwrap_or(u64::MAX))
        .read_to_end(&mut bytes)?;
    if bytes.len() > CAP {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let rows: VecDeque<AuditEntry> = serde_json::from_slice(&bytes)?;
    if rows.len() > DEFAULT_AUDIT_CAPACITY || rows.iter().any(|e| e.detail.is_some() || !fits(e)) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(rows)
}

impl InMemoryAuditLog {
    /// Restore before serving (blocking; use the startup blocking pool). Live
    /// detail stays in memory. Disk contains only the newest attribution rows.
    ///
    /// # Errors
    /// Refuses insecure, busy, corrupt or inaccessible stores and thread failures.
    pub fn persistent(root: &Path) -> io::Result<(Self, AuditDrain)> {
        crate::boot_model::create_state_dir(root)?;
        if !fs::symlink_metadata(root)?.is_dir() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let dir = root.join("audit");
        crate::boot_model::create_state_dir(&dir)?;
        private(&dir, true)?;
        let lock = File::open(&dir)?;
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive)?;
        let path = dir.join("history.json");
        let rows = restore(&path)?;
        let history = Snapshot::from_rows(&rows)?;
        let (writer, drain) = start(history, move |contents| {
            let _held = &lock;
            crate::boot_model::write_atomic(&path, contents)
        })?;
        Ok((
            Self {
                capacity: DEFAULT_AUDIT_CAPACITY,
                entries: Mutex::new(rows),
                writer: Some(writer),
            },
            drain,
        ))
    }
}

// Cache serialized lengths to evict in O(1) per row, even at byte capacity.
#[derive(Default)]
struct Snapshot {
    rows: VecDeque<String>,
    bytes: usize,
}

impl Snapshot {
    fn from_rows(rows: &VecDeque<AuditEntry>) -> io::Result<Self> {
        let mut history = Self::default();
        for row in rows.iter().rev() {
            history.push(row)?;
        }
        Ok(history)
    }

    fn push(&mut self, row: &AuditEntry) -> io::Result<()> {
        let encoded = serde_json::to_string(row)?;
        self.bytes += encoded.len() + 1;
        self.rows.push_front(encoded);
        // One byte per separator, one more for the bracket pair.
        while self.rows.len() > DEFAULT_AUDIT_CAPACITY || self.bytes >= CAP {
            let Some(old) = self.rows.pop_back() else {
                break;
            };
            self.bytes -= old.len() + 1;
        }
        Ok(())
    }

    fn render(&self) -> String {
        let mut result = String::with_capacity(self.bytes + 1);
        result.push('[');
        for (i, row) in self.rows.iter().enumerate() {
            if i != 0 {
                result.push(',');
            }
            result.push_str(row);
        }
        result.push(']');
        result
    }
}

fn start(
    mut history: Snapshot,
    mut save: impl FnMut(&str) -> io::Result<()> + Send + 'static,
) -> io::Result<(Writer, AuditDrain)> {
    let (tx, mut rx) = mpsc::channel(QUEUE);
    let lost = Arc::new(AtomicU64::new(0));
    let failures = Arc::clone(&lost);
    std::thread::Builder::new()
        .name("audit-store".into())
        .spawn(move || {
            while let Some(first) = rx.blocking_recv() {
                let mut stop = None;
                let mut count = 0_u64;
                for msg in std::iter::once(first)
                    .chain(std::iter::from_fn(|| rx.try_recv().ok()))
                    .take(QUEUE)
                {
                    match msg {
                        Message::Entry(row) => {
                            if history.push(&row).is_ok() {
                                count += 1;
                            } else {
                                warn_loss(failures.fetch_add(1, Ordering::Relaxed).wrapping_add(1));
                            }
                        }
                        Message::Stop(done) => {
                            stop = Some(done);
                            break;
                        }
                    }
                }
                if count > 0 && save(&history.render()).is_err() {
                    let total = failures
                        .fetch_add(count, Ordering::Relaxed)
                        .wrapping_add(count);
                    tracing::warn!(
                        failures = total,
                        "audit snapshot failed; live history retained"
                    );
                }
                if let Some(done) = stop {
                    drop(rx);
                    drop(save);
                    let _ = done.send(());
                    return;
                }
            }
        })?;
    Ok((
        Writer {
            tx: tx.clone(),
            lost: Arc::clone(&lost),
        },
        AuditDrain { tx, lost },
    ))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::{AuditAction, AuditLog};
    use multiview_core::time::MediaTime;

    fn record(log: &InMemoryAuditLog, n: i64) {
        log.record(
            "operator",
            AuditAction::Delete,
            "source",
            &format!("cam-{n}"),
            MediaTime::from_nanos(n),
            Some(serde_json::json!({"body":"live-only"})),
        );
    }

    #[tokio::test]
    async fn survives_process_restart() {
        const CHILD: &str = "MULTIVIEW_TEST_AUDIT_CHILD_DIR";
        if let Some(path) = std::env::var_os(CHILD) {
            let (log, drain) = InMemoryAuditLog::persistent(Path::new(&path)).unwrap();
            super::super::REQUEST_ID
                .scope("server-id".into(), async {
                    record(&log, 1);
                    record(&log, 2);
                })
                .await;
            assert!(log.list(None).unwrap().iter().all(|e| e.detail.is_some()));
            drain.shutdown().await;
            return;
        }
        let root = tempfile::tempdir().unwrap();
        assert!(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "audit::store::tests::survives_process_restart"])
            .env(CHILD, root.path())
            .status()
            .unwrap()
            .success());
        let file = root.path().join("audit/history.json");
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
        assert!(!fs::read_to_string(&file).unwrap().contains("live-only"));
        let (log, drain) = InMemoryAuditLog::persistent(root.path()).unwrap();
        assert!(InMemoryAuditLog::persistent(root.path()).is_err());
        let entries = log.list(None).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries.first().unwrap().object_id, "cam-2");
        let filtered = log.list(Some("cam-1")).unwrap();
        assert_eq!(filtered.len(), 1);
        let e = filtered.first().unwrap();
        assert_eq!(e.actor, "operator");
        assert_eq!(e.action, AuditAction::Delete);
        assert_eq!(e.object_kind, "source");
        assert_eq!(e.at_nanos, 1);
        assert_eq!(e.request_id.as_deref(), Some("server-id"));
        assert!(e.detail.is_none());
        drain.shutdown().await;
    }

    #[test]
    fn refuses_unsafe_or_corrupt_history() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("audit");
        crate::boot_model::create_state_dir(&dir).unwrap();
        let file = dir.join("history.json");
        fs::write(&file, "[]").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(InMemoryAuditLog::persistent(root.path()).is_err());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&file, "[").unwrap();
        assert!(InMemoryAuditLog::persistent(root.path()).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "[");
        let other = tempfile::tempdir().unwrap();
        symlink(&dir, other.path().join("audit")).unwrap();
        assert!(InMemoryAuditLog::persistent(other.path()).is_err());
    }

    #[tokio::test]
    async fn byte_cap_evicts_oldest_on_disk() {
        let root = tempfile::tempdir().unwrap();
        let (log, drain) = InMemoryAuditLog::persistent(root.path()).unwrap();
        for i in 0..200 {
            log.record(
                "operator",
                AuditAction::Create,
                "source",
                &"x".repeat(7000),
                MediaTime::from_nanos(i),
                None,
            );
        }
        let lost = Arc::clone(&drain.lost);
        drain.shutdown().await;
        assert_eq!(lost.load(Ordering::Relaxed), 0);
        let bytes = fs::read(root.path().join("audit/history.json")).unwrap();
        assert!(bytes.len() <= CAP);
        let rows: Vec<AuditEntry> = serde_json::from_slice(&bytes).unwrap();
        assert!((140..150).contains(&rows.len()));
        for (at, e) in (0..200).rev().zip(rows) {
            assert_eq!(e.at_nanos, at);
        }
    }

    #[tokio::test]
    async fn stalled_and_failed_writes_never_gate_live_mutations() {
        let (started, waiting) = std::sync::mpsc::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let (writer, drain) = start(Snapshot::default(), move |_| {
            started.send(()).unwrap();
            blocked
                .recv_timeout(Duration::from_secs(10))
                .expect("request path blocked on disk");
            Err(io::ErrorKind::StorageFull.into())
        })
        .unwrap();
        let log = InMemoryAuditLog {
            writer: Some(writer),
            ..InMemoryAuditLog::new()
        };
        record(&log, -1);
        waiting.recv_timeout(Duration::from_secs(10)).unwrap();
        for n in 0..10_000 {
            record(&log, n);
        }
        assert_eq!(drain.failures(), 10_000 - u64::try_from(QUEUE).unwrap());
        let current = log.list(None).unwrap();
        assert_eq!(current.len(), DEFAULT_AUDIT_CAPACITY);
        assert_eq!(current.first().unwrap().at_nanos, 9999);
        let lost = Arc::clone(&drain.lost);
        release.send(()).unwrap();
        release.send(()).unwrap();
        drain.shutdown().await;
        assert_eq!(lost.load(Ordering::Relaxed), 10_001);
    }
}
