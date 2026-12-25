//! The grant file: one private file, replaced atomically and fsynced.

use std::path::Path;

use super::table::Table;
use super::OAuthError;

const FILE: &str = "grants.json";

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
/// Blocking. Call it before keys are registered: they need the pepper.
///
/// # Errors
/// [`OAuthError::Storage`] when the directory or file is insecure, unreadable
/// or corrupt. The file is left as it is; sign-in stays off.
#[cfg(unix)]
pub fn load(dir: &Path) -> Result<Table, OAuthError> {
    if let Some(raw) =
        crate::private_files::read_private(dir, FILE).map_err(|_| OAuthError::Storage)?
    {
        return Table::parse(&raw);
    }
    let table = Table::create()?;
    save(dir, &table)?;
    Ok(table)
}

#[cfg(unix)]
pub(crate) fn save(dir: &Path, table: &Table) -> Result<(), OAuthError> {
    crate::private_files::write_private(dir, FILE, &table.to_bytes()?)
        .map_err(|_| OAuthError::Storage)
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
pub(crate) fn save(_dir: &Path, _table: &Table) -> Result<(), OAuthError> {
    Err(OAuthError::Storage)
}
