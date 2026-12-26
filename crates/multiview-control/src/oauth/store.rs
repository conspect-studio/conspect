//! The two private files, each replaced atomically and fsynced: `grants.json`
//! for apps with a metadata document (the v0.1.10 format), `registered.json`
//! for registered apps and their grants.

use std::path::Path;

use super::registered::Registry;
use super::table::{Kind, Table};
use super::OAuthError;

const FILE: &str = "grants.json";
const REGISTERED: &str = "registered.json";

/// Run blocking file work on a thread of its own. `None` when it panicked or
/// no thread could be started.
///
/// Not on a runtime's blocking pool: that pool also serves HLS files, and a
/// runtime that shuts down waits for it, so a disk that hangs would keep the
/// process from stopping.
pub async fn detached<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (done, result) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("oauth-store".to_owned())
        .spawn(move || {
            let _ = done.send(work());
        })
        .ok()?;
    result.await.ok()
}

/// Load the table, creating it (with a fresh pepper) when there is none.
///
/// `registered.json` is created when the first app is added. An unusable one
/// is left as it is and turns off registered apps only.
///
/// Blocking. Call it before keys are registered: they need the pepper.
///
/// # Errors
/// [`OAuthError::Storage`] when the directory or file is insecure, unreadable
/// or corrupt, `registered.json` aside. The files are left as they are;
/// sign-in stays off.
#[cfg(unix)]
pub fn load(dir: &Path) -> Result<Table, OAuthError> {
    if let Some(raw) =
        crate::private_files::read_private(dir, FILE).map_err(|_| OAuthError::Storage)?
    {
        let mut table = Table::parse(&raw)?;
        let registered = match crate::private_files::read_private(dir, REGISTERED) {
            // Keep the fresh one that `parse` made.
            Ok(None) => return Ok(table),
            Ok(Some(raw)) => Registry::parse(&raw).ok(),
            Err(_) => None,
        };
        if registered.is_none() {
            tracing::warn!(
                "registered apps are off: check .multiview/oauth/registered.json beside the \
                 configuration file (0600, no symlink)"
            );
        }
        table.set_registered(registered);
        return Ok(table);
    }
    save(dir, &Table::create()?, Kind::Document)?;
    load(dir)
}

#[cfg(unix)]
pub(crate) fn save(dir: &Path, table: &Table, kind: Kind) -> Result<(), OAuthError> {
    let (file, data) = match kind {
        Kind::Document => (FILE, table.to_bytes()?),
        Kind::Registered => {
            let registered = table.registered().ok_or(OAuthError::Storage)?;
            (REGISTERED, registered.to_bytes()?)
        }
    };
    crate::private_files::write_private(dir, file, &data).map_err(|_| OAuthError::Storage)
}

/// Private files need unix permissions; elsewhere sign-in stays off.
///
/// # Errors
/// Always [`OAuthError::Storage`].
#[cfg(not(unix))]
pub fn load(_dir: &Path) -> Result<Table, OAuthError> {
    Err(OAuthError::Storage)
}

#[cfg(not(unix))]
pub(crate) fn save(_dir: &Path, _table: &Table, _kind: Kind) -> Result<(), OAuthError> {
    Err(OAuthError::Storage)
}
