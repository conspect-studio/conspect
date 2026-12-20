//! Durable, one-use operator restart handoff, not an alternative startup policy.
use multiview_config::{MultiviewConfig, SourceKind};
use multiview_control::boot_model::{state_dir_for, write_atomic_checked};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

fn marker_path(path: &Path) -> PathBuf {
    state_dir_for(path).join("restart-resume-v1")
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

/// Commit one operator restart **only after** successful final Running persistence.
/// # Errors
/// Refuses a missing, invalid or local-capture snapshot or a failed durable write.
pub fn arm(path: &Path) -> Result<(), String> {
    let boot = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let active = std::fs::read_to_string(state_dir_for(path).join("active.toml"))
        .map_err(|e| e.to_string())?;
    candidate(&active).ok_or("running snapshot is not eligible for restart")?;
    write_atomic_checked(&marker_path(path), &record(path, &boot, &active))
        .map_err(|e| e.to_string())
}

// Claim *before* reading. On macOS two racing remove_file calls on the
// same name both reported success in CI. Only one distinct destination can
// actually receive the marker. A crash leaves an inert, never-read claim.
fn claim(path: &Path) -> Result<Option<PathBuf>, String> {
    use std::sync::atomic::{AtomicU64, Ordering};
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
