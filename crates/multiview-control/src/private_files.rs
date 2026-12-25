//! Owner-private state files (ADR-0107 section 5a): a 0700 directory owned by
//! the effective user, 0600 files, never read through a symlink, replaced
//! atomically (temp file, fsync, rename, directory fsync).
//!
//! Shared by the ACME state directory and the connected-app store (#1072).

use std::io::{Read, Write};
use std::path::{Component, Path};

/// Largest state file read.
const READ_CAP: u64 = 1024 * 1024;

/// The path is not private to this user, or could not be read or written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("private state could not be read or persisted")]
pub struct Insecure;

/// Ensure `path` is an owner-private 0700 directory (created if missing).
///
/// # Errors
/// [`Insecure`] on `..`, a symlink, a foreign owner or wider mode.
pub fn private_dir(path: &Path) -> Result<(), Insecure> {
    use rustix::fs::{FileType, Mode, OFlags};
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(Insecure);
    }
    crate::web_capture_startup::reject_symlink(path).map_err(|_| Insecure)?;
    create_missing_private(path)?;
    crate::web_capture_startup::reject_symlink(path).map_err(|_| Insecure)?;
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| Insecure)?;
    let stat = rustix::fs::fstat(&fd).map_err(|_| Insecure)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory
        || stat.st_uid != rustix::process::geteuid().as_raw()
        || stat.st_mode & 0o777 != 0o700
    {
        return Err(Insecure);
    }
    Ok(())
}

/// Create every missing component of `path`, root first, each one 0700 by an
/// explicit `fchmod` (never trusting the process umask) and owned by the
/// effective user. Existing ancestors are left exactly as they are.
fn create_missing_private(path: &Path) -> Result<(), Insecure> {
    use rustix::fs::{Mode, OFlags};
    let mut missing: Vec<&Path> = path
        .ancestors()
        .take_while(|p| std::fs::symlink_metadata(p).is_err())
        .collect();
    missing.reverse();
    for dir in missing {
        match rustix::fs::mkdir(dir, Mode::from_raw_mode(0o700)) {
            Ok(()) => {}
            // Created concurrently: the leaf check in `private_dir` judges it.
            Err(rustix::io::Errno::EXIST) => continue,
            Err(_) => return Err(Insecure),
        }
        let fd = rustix::fs::open(
            dir,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| Insecure)?;
        let stat = rustix::fs::fstat(&fd).map_err(|_| Insecure)?;
        if stat.st_uid != rustix::process::geteuid().as_raw() {
            return Err(Insecure);
        }
        rustix::fs::fchmod(&fd, Mode::from_raw_mode(0o700)).map_err(|_| Insecure)?;
    }
    Ok(())
}

/// Refuse a name that is not one plain path component.
///
/// # Errors
/// [`Insecure`].
pub fn plain_name(name: &str) -> Result<(), Insecure> {
    if name.is_empty()
        || name.starts_with('.')
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(Insecure);
    }
    Ok(())
}

/// Atomically write `data` to `dir/name` with mode 0600.
///
/// # Errors
/// [`Insecure`] on any I/O or permission failure.
pub fn write_private(dir: &Path, name: &str, data: &[u8]) -> Result<(), Insecure> {
    use std::os::unix::fs::PermissionsExt;
    plain_name(name)?;
    private_dir(dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(|_| Insecure)?;
    temp.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(|_| Insecure)?;
    temp.write_all(data).map_err(|_| Insecure)?;
    temp.as_file().sync_all().map_err(|_| Insecure)?;
    temp.persist(dir.join(name)).map_err(|_| Insecure)?;
    std::fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|_| Insecure)
}

/// Read `dir/name` if it exists: a regular 0600 file owned by the effective
/// user, opened without following a symlink.
///
/// # Errors
/// [`Insecure`] when the file is insecure or unreadable.
pub fn read_private(dir: &Path, name: &str) -> Result<Option<Vec<u8>>, Insecure> {
    plain_name(name)?;
    private_dir(dir)?;
    read_owner_file(&dir.join(name))
}

/// Open a 0600, euid-owned, regular non-symlink file. `Ok(None)` if absent.
///
/// # Errors
/// [`Insecure`] when the file is insecure, too large or unreadable.
pub fn read_owner_file(path: &Path) -> Result<Option<Vec<u8>>, Insecure> {
    use rustix::fs::{FileType, Mode, OFlags};
    let fd = match rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(_) => return Err(Insecure),
    };
    let stat = rustix::fs::fstat(&fd).map_err(|_| Insecure)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_uid != rustix::process::geteuid().as_raw()
        || stat.st_mode & 0o777 != 0o600
    {
        return Err(Insecure);
    }
    let mut data = Vec::new();
    std::fs::File::from(fd)
        .take(READ_CAP + 1)
        .read_to_end(&mut data)
        .map_err(|_| Insecure)?;
    if u64::try_from(data.len()).unwrap_or(u64::MAX) > READ_CAP {
        return Err(Insecure);
    }
    Ok(Some(data))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// The base is canonical, so the link made here is the only one in the
    /// path; the same directory without it is accepted.
    #[test]
    fn a_symlink_in_any_ancestor_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(temp.path()).unwrap();
        let real = base.join("real");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, base.join("link")).unwrap();
        for below in ["state", "deeper/state"] {
            let (direct, linked) = (real.join(below), base.join("link").join(below));
            // Refused before anything is created behind the link.
            assert_eq!(private_dir(&linked), Err(Insecure));
            assert_eq!(write_private(&linked, "f", b"new"), Err(Insecure));
            assert!(!direct.exists());

            write_private(&direct, "f", b"old").unwrap();
            assert_eq!(read_private(&linked, "f"), Err(Insecure));
            assert_eq!(write_private(&linked, "f", b"new"), Err(Insecure));
            assert_eq!(read_private(&direct, "f").unwrap().unwrap(), b"old");
        }
    }
}
