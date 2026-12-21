//! Durable, one-use operator restart handoff, not an alternative startup policy.
use multiview_config::{MultiviewConfig, SourceKind};
use multiview_control::boot_model::{state_dir_for, write_atomic_checked};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicU8, Ordering},
    Arc,
};

/// `EX_TEMPFAIL`: ask an opted-in supervisor to start the engine again.
pub const RESTART_EXIT_CODE: u8 = 75;

/// One decision per run. An external stop can cancel a pending request.
#[derive(Clone, Default)]
pub struct Intent(Arc<AtomicU8>);

impl Intent {
    /// Bind only when the operator explicitly configured a restart supervisor.
    #[must_use]
    pub fn install(
        &self,
        caps: multiview_control::LiveApplyCaps,
        stop: &multiview_engine::StopSignal,
    ) -> multiview_control::LiveApplyCaps {
        if std::env::var("MULTIVIEW_SUPERVISED_RESTART").as_deref() != Ok("1") {
            return caps;
        }
        let intent = self.clone();
        let stop = stop.clone();
        caps.with_restart(move || {
            if stop.is_stopped() || crate::exit_watchdog::armed().is_some() || !intent.request() {
                return false;
            }
            crate::exit_watchdog::arm(crate::exit_watchdog::ExitCause::Stop);
            stop.stop();
            true
        })
    }

    fn request(&self) -> bool {
        self.0
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// A signal or failure wins over pending restart intent.
    pub fn cancel(&self) {
        self.0.store(2, Ordering::Release);
    }

    /// Whether this run should demand a checked shutdown save.
    #[must_use]
    pub fn pending(&self) -> bool {
        self.0.load(Ordering::Acquire) == 1
    }

    /// Consume a single request only once the run and tenant teardown succeeded.
    /// # Errors
    /// Missing or replaced save, failed marker commit or failed blocking task.
    pub async fn finish(
        &self,
        saved: Option<multiview_control::boot_model::RunningSave>,
        faltered: bool,
    ) -> anyhow::Result<bool> {
        if self
            .0
            .compare_exchange(1, 2, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
            || faltered
            || crate::exit_watchdog::armed() == Some(crate::exit_watchdog::ExitCause::Fatal)
        {
            return Ok(false);
        }
        let saved =
            saved.ok_or_else(|| anyhow::anyhow!("restart requires a fresh shutdown save"))?;
        tokio::task::spawn_blocking(move || commit(saved))
            .await?
            .map_err(anyhow::Error::msg)?;
        Ok(true)
    }
}

fn marker_path(path: &Path) -> PathBuf {
    state_dir_for(path).join("restart-resume-v1")
}

#[cfg(test)]
#[tokio::test]
async fn cancellation_falter_and_missing_save_never_commit() {
    let cancelled = Intent::default();
    assert!(cancelled.request());
    assert!(!cancelled.request());
    cancelled.cancel();
    assert!(matches!(cancelled.finish(None, false).await, Ok(false)));
    assert!(!cancelled.request());
    let failed = Intent::default();
    assert!(failed.request());
    assert!(matches!(failed.finish(None, true).await, Ok(false)));
    assert!(!failed.pending());
    let missing = Intent::default();
    assert!(missing.request());
    assert!(missing.finish(None, false).await.is_err());
    assert!(!missing.pending());
}

// Fixed-size, domain-separated record. No configuration secrets in the marker.
fn record(path: &Path, boot: &str, active: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(b"multiview-restart-v1\0");
    digest.update(Sha256::digest(
        path.file_name().unwrap_or_default().as_encoded_bytes(),
    ));
    digest.update(Sha256::digest(boot.as_bytes()));
    digest.update(Sha256::digest(active.as_bytes()));
    let mut text = String::with_capacity(65);
    for byte in digest.finalize() {
        let _ = write!(text, "{byte:02x}");
    }
    text.push('\n');
    text
}

fn candidate(text: &str) -> Option<MultiviewConfig> {
    let config = MultiviewConfig::load_from_toml(text).ok()?;
    config.validate().ok()?;
    if config
        .sources
        .iter()
        .any(|source| matches!(source.kind, SourceKind::Device { .. }))
    {
        return None;
    }
    Some(config)
}

/// Consume a successful final persistence receipt on the blocking pool.
/// # Errors
/// Refuses any snapshot other than the one actually saved at teardown.
fn commit(saved: multiview_control::boot_model::RunningSave) -> Result<(), String> {
    let (path, text) = saved.into_parts();
    arm_exact(&path, &text)
}

#[cfg(test)]
pub(crate) fn arm(path: &Path) -> Result<(), String> {
    let text = std::fs::read_to_string(state_dir_for(path).join("active.toml"))
        .map_err(|e| e.to_string())?;
    arm_exact(path, &text)
}

/// Commit one operator restart **only after** successful final Running persistence.
/// # Errors
/// Refuses a missing, invalid or local-capture snapshot or a failed durable write.
fn arm_exact(path: &Path, expected: &str) -> Result<(), String> {
    let boot = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let active = std::fs::read_to_string(state_dir_for(path).join("active.toml"))
        .map_err(|e| e.to_string())?;
    if expected != active {
        return Err("Running snapshot changed after shutdown save".into());
    }
    candidate(&active).ok_or("running snapshot is not eligible for restart")?;
    write_atomic_checked(&marker_path(path), &record(path, &boot, &active))
        .map_err(|e| e.to_string())
}

// Claim *before* reading. On macOS two racing remove_file calls on the
// same name both reported success in CI. Only one distinct destination can
// actually receive the marker. A crash leaves an inert, never-read claim.
fn claim(path: &Path) -> Result<Option<PathBuf>, String> {
    use std::sync::atomic::AtomicU64;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let marker = marker_path(path);
    // No write operation at all for ordinary starts (read-only boot media).
    match std::fs::symlink_metadata(&marker) {
        Ok(meta) if meta.is_dir() => return Err("restart marker is a directory".into()),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot inspect restart marker: {e}")),
    }
    let target = marker.with_extension(format!(
        "claim-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    match std::fs::rename(&marker, &target) {
        Ok(()) => Ok(Some(target)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot claim restart marker: {e}")),
    }
}

pub(crate) fn take_marker(path: &Path, boot: &str) -> Result<Option<MultiviewConfig>, String> {
    let Some(marker) = claim(path)? else {
        return Ok(None);
    };
    let meta = match std::fs::symlink_metadata(&marker) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot inspect restart marker: {e}")),
    };
    let expected = if meta.is_file() && meta.len() == 65 {
        std::fs::read_to_string(&marker).ok()
    } else {
        None
    };
    // Require durable removal as well as exclusive ownership.
    if let Err(e) = std::fs::remove_file(&marker) {
        if e.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(format!("cannot consume restart marker: {e}"));
    }
    #[cfg(unix)]
    std::fs::File::open(state_dir_for(path))
        .and_then(|dir| dir.sync_all())
        .map_err(|e| format!("cannot sync restart marker removal: {e}"))?;
    let Some(expected) = expected else {
        return Ok(None);
    };
    let Ok(active) = std::fs::read_to_string(state_dir_for(path).join("active.toml")) else {
        return Ok(None);
    };
    if record(path, boot, &active) != expected {
        return Ok(None);
    }
    Ok(candidate(&active))
}
