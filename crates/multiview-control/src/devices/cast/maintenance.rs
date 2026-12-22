//! Durable desired Cast casts ("intents") plus in-memory retry info.
//!
//! Intents persist to `<dir>/cast-intents.json` (atomic, `0600`, fsynced).
//! Nothing secret is stored: only id, owning key id, address, receiver id, name
//! and feed.
//! File I/O runs on the blocking pool behind an async single-writer lock; the
//! sync state lock is never held across I/O.

use std::collections::BTreeMap;
use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const FILE: &str = "cast-intents.json";
/// Maximum number of maintained intents.
pub const MAX_INTENTS: usize = 32;

/// A desired, persisted cast.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Intent {
    /// Stable intent id.
    pub id: String,
    /// Owning API key id.
    pub owner: String,
    /// Device address. With a `receiver_id` this is only where the display was
    /// when the assignment was made; it is never dialled again unresolved.
    pub address: String,
    /// The stable receiver id. Absent in older and address-only assignments,
    /// which keep their address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receiver_id: Option<String>,
    /// Optional friendly name.
    pub name: Option<String>,
    /// Feed being cast.
    pub feed: multiview_config::VideoFeed,
    /// Preserve the compatible picture across restarts without saving discovery metadata.
    #[serde(default)]
    pub limit_to_720p: bool,
    /// One-way fingerprint of the last accepted media, never a usable URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_media: Option<[u8; 32]>,
}

/// Retry status of an intent (in-memory only).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Retry {
    /// Attempt number.
    pub attempt: u32,
    /// Delay before the next attempt, seconds.
    pub delay_seconds: u64,
    /// Next attempt, unix milliseconds.
    pub next_retry_unix_ms: u64,
    /// Last failure reason.
    pub reason: String,
}

#[derive(Debug, Default)]
struct State {
    dir: Option<PathBuf>,
    intents: Vec<Intent>,
    retries: BTreeMap<String, Retry>,
}

/// Bounded durable intents with in-memory retry info.
#[derive(Debug, Default)]
pub struct Maintenance {
    state: Arc<Mutex<State>>,
    writer: tokio::sync::Mutex<()>,
}

fn lock(s: &Mutex<State>) -> std::sync::MutexGuard<'_, State> {
    s.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write_atomic(dir: &Path, intents: &[Intent]) -> Result<()> {
    use std::io::Write;
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(dir)?;
    let bytes = serde_json::to_vec(intents).map_err(Error::other)?;
    let tmp = dir.join(format!("{FILE}.{}.tmp", uuid::Uuid::new_v4()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let res = (|| {
        let mut f = opts.open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, dir.join(FILE))?;
        #[cfg(unix)]
        if let Err(err) = std::fs::File::open(dir).and_then(|f| f.sync_all()) {
            // Rename has committed. Keep readers consistent with the file.
            tracing::warn!(%err,"cast state directory sync failed after atomic replacement");
        }
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await.map_err(Error::other)?
}

impl Maintenance {
    /// Load `dir/cast-intents.json` (missing = empty). Idempotent.
    ///
    /// # Errors
    /// Returns an error for a failed state-file operation or invalid assignment.
    pub async fn load(&self, dir: &Path) -> Result<()> {
        let _w = self.writer.lock().await;
        if lock(&self.state).dir.is_some() {
            return Ok(());
        }
        let p = dir.join(FILE);
        let intents: Vec<Intent> = blocking(move || match std::fs::read(&p) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| Error::new(ErrorKind::InvalidData, e)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        })
        .await?;
        let mut s = lock(&self.state);
        if intents.len() > MAX_INTENTS || intents.iter().any(|v| !v.id.starts_with("cast-session-"))
        {
            return Err(Error::other("invalid cast intents"));
        }
        s.dir = Some(dir.to_path_buf());
        s.retries.retain(|k, _| intents.iter().any(|i| &i.id == k));
        s.intents = intents;
        Ok(())
    }

    /// Persist then add an intent; rejects duplicates, overflow, unloaded dir.
    ///
    /// # Errors
    /// Returns an error for a failed state-file operation or invalid assignment.
    pub async fn insert(&self, intent: Intent) -> Result<()> {
        let _w = self.writer.lock().await;
        let (dir, mut next) = {
            let s = lock(&self.state);
            let dir = s
                .dir
                .clone()
                .ok_or_else(|| Error::other("cast intents store not loaded"))?;
            if s.intents.iter().any(|i| {
                i.id == intent.id
                    || super::same_display(
                        (i.receiver_id.as_deref(), &i.address),
                        (intent.receiver_id.as_deref(), &intent.address),
                    )
            }) {
                return Err(Error::new(
                    ErrorKind::AlreadyExists,
                    "duplicate cast intent",
                ));
            }
            if s.intents.len() >= MAX_INTENTS {
                return Err(Error::other("too many cast intents"));
            }
            (dir, s.intents.clone())
        };
        next.push(intent);
        let (d, n) = (dir, next.clone());
        blocking(move || write_atomic(&d, &n)).await?;
        lock(&self.state).intents = next;
        Ok(())
    }

    /// Remember the accepted grant only if its assignment still exists.
    pub(crate) async fn remember(&self, id: &str, digest: [u8; 32]) -> Result<()> {
        let _guard = self.writer.lock().await;
        let (dir, mut next) = {
            let s = lock(&self.state);
            (s.dir.clone(), s.intents.clone())
        };
        let Some(intent) = next.iter_mut().find(|i| i.id == id) else {
            return Ok(());
        };
        if intent.prior_media == Some(digest) {
            return Ok(());
        }
        intent.prior_media = Some(digest);
        let dir = dir.ok_or_else(|| Error::other("cast state unavailable"))?;
        let copy = next.clone();
        blocking(move || write_atomic(&dir, &copy)).await?;
        lock(&self.state).intents = next;
        Ok(())
    }

    /// Remove an intent; idempotent.
    ///
    /// # Errors
    /// Returns an error for a failed state-file operation or invalid assignment.
    pub async fn remove(&self, id: &str) -> Result<()> {
        let _w = self.writer.lock().await;
        let (dir, next) = {
            let s = lock(&self.state);
            if !s.intents.iter().any(|i| i.id == id) {
                return Ok(());
            }
            let dir = s
                .dir
                .clone()
                .ok_or_else(|| Error::other("cast intents store not loaded"))?;
            let next: Vec<Intent> = s.intents.iter().filter(|i| i.id != id).cloned().collect();
            (dir, next)
        };
        let n = next.clone();
        blocking(move || write_atomic(&dir, &n)).await?;
        let mut s = lock(&self.state);
        s.intents = next;
        s.retries.remove(id);
        Ok(())
    }

    /// All intents.
    pub fn all(&self) -> Vec<Intent> {
        lock(&self.state).intents.clone()
    }

    /// One intent by id.
    pub fn get(&self, id: &str) -> Option<Intent> {
        lock(&self.state)
            .intents
            .iter()
            .find(|i| i.id == id)
            .cloned()
    }

    /// Set or clear retry info (ignored for unknown ids).
    pub fn set_retry(&self, id: &str, retry: Option<Retry>) {
        let mut s = lock(&self.state);
        match retry {
            Some(r) if s.intents.iter().any(|i| i.id == id) => {
                s.retries.insert(id.to_owned(), r);
            }
            Some(_) => {}
            None => {
                s.retries.remove(id);
            }
        }
    }

    /// Current retry info.
    pub fn retry(&self, id: &str) -> Option<Retry> {
        lock(&self.state).retries.get(id).cloned()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn intent(n: usize) -> Intent {
        Intent {
            id: format!("cast-session-{n}"),
            owner: "k".into(),
            prior_media: None,
            limit_to_720p: false,
            receiver_id: None,
            address: format!("10.0.0.{n}"),
            name: None,
            feed: multiview_config::VideoFeed::Source("cam".into()),
        }
    }

    #[tokio::test]
    async fn persists_across_reload_and_removes() {
        let d = tempfile::tempdir().unwrap();
        let m = Maintenance::default();
        m.load(d.path()).await.unwrap();
        m.load(d.path()).await.unwrap();
        m.insert(intent(1)).await.unwrap();
        m.insert(intent(2)).await.unwrap();
        let m2 = Maintenance::default();
        m2.load(d.path()).await.unwrap();
        assert_eq!(m2.all().len(), 2);
        assert_eq!(m2.get("cast-session-2").unwrap().address, "10.0.0.2");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let p = std::fs::metadata(d.path().join(FILE))
                .unwrap()
                .permissions();
            assert_eq!(p.mode() & 0o777, 0o600);
        }
        m2.remove("cast-session-1").await.unwrap();
        m2.remove("cast-session-1").await.unwrap();
        let m3 = Maintenance::default();
        m3.load(d.path()).await.unwrap();
        assert_eq!(m3.all().len(), 1);
    }

    #[tokio::test]
    async fn rejects_duplicates_cap_and_unloaded() {
        let m = Maintenance::default();
        assert!(m.insert(intent(1)).await.is_err());
        m.remove("nope").await.unwrap();
        let d = tempfile::tempdir().unwrap();
        m.load(d.path()).await.unwrap();
        m.insert(intent(1)).await.unwrap();
        assert!(m.insert(intent(1)).await.is_err());
        let mut same_addr = intent(9);
        same_addr.address = intent(1).address;
        assert!(m.insert(same_addr).await.is_err());
        for n in 2..=MAX_INTENTS {
            m.insert(intent(n)).await.unwrap();
        }
        assert!(m.insert(intent(100)).await.is_err());
        assert_eq!(m.all().len(), MAX_INTENTS);
    }

    #[tokio::test]
    async fn retry_lifecycle() {
        let d = tempfile::tempdir().unwrap();
        let m = Maintenance::default();
        m.load(d.path()).await.unwrap();
        m.insert(intent(1)).await.unwrap();
        let r = Retry {
            attempt: 2,
            delay_seconds: 4,
            next_retry_unix_ms: 9,
            reason: "x".into(),
        };
        m.set_retry("cast-session-1", Some(r.clone()));
        m.set_retry("ghost", Some(r));
        assert_eq!(m.retry("cast-session-1").unwrap().attempt, 2);
        assert!(m.retry("ghost").is_none());
        m.set_retry("cast-session-1", None);
        assert!(m.retry("cast-session-1").is_none());
    }
}
