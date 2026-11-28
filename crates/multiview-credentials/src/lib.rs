//! Encrypted, owner-bound credential references. The caller supplies a master key
//! from an external secret service; this crate never persists that key. Run file
//! operations on a management-plane blocking worker, never on the media clock.
// `store`/`open` are unix-only (POSIX owner-only permissions; no weaker
// fallback), so their imports are too.
#[cfg(unix)]
use chacha20poly1305::aead::Generate;
use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    ChaCha20Poly1305, Nonce,
};
use serde::{Deserialize, Serialize};
use std::{fmt, fs, path::PathBuf};
#[cfg(unix)]
use std::{fs::OpenOptions, io::Write, path::Path};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

const MAX_CIPHERTEXT: usize = 16384;
const ENCRYPTION_OVERHEAD: usize = 28;
#[cfg(unix)]
fn valid_header(value: &str) -> bool {
    !value.trim().is_empty() && !value.chars().any(char::is_control)
}

#[derive(Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Credential {
    Bearer {
        token: String,
    },
    GlobalKey {
        email: String,
        key: String,
    },
    /// Site login (e.g. the Windy Premium account). Resolved only for a trusted
    /// producer's private stdin; never echoed by any API.
    Password {
        username: String,
        password: String,
    },
}
impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Credential([REDACTED])")
    }
}
#[derive(Debug, thiserror::Error)]
pub enum VaultError {
    #[error("credential store unavailable")]
    Storage,
    #[error("invalid credential or reference")]
    Invalid,
    #[error("credential unavailable for this owner or key")]
    Unavailable,
}
/// Safe to persist in application configuration. Not a bearer capability:
/// resolution also requires the authenticated owner and external master key.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct SecretRef(String);
impl SecretRef {
    pub fn parse(value: &str) -> Result<Self, VaultError> {
        let id = value.strip_prefix("vault:").ok_or(VaultError::Invalid)?;
        if uuid::Uuid::parse_str(id)
            .map_err(|_| VaultError::Invalid)?
            .to_string()
            != id
        {
            return Err(VaultError::Invalid);
        }
        Ok(Self(value.to_owned()))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Read an exactly-32-byte master key from an owner-private regular file
/// (no symlink, no group/other bits, inode unchanged across open). Errors
/// never carry key material or the path.
/// # Errors
/// Missing, loose, non-regular, swapped or wrongly sized key file.
#[cfg(unix)]
pub fn read_master_key_file(path: &Path) -> std::io::Result<Zeroizing<[u8; 32]>> {
    use std::io::{Error, ErrorKind, Read};
    use std::os::unix::fs::MetadataExt;
    let before = fs::symlink_metadata(path)?;
    if !before.is_file() || before.file_type().is_symlink() || before.mode() & 0o077 != 0 {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            "master-key file must be a private regular file",
        ));
    }
    // A swap to a symlink/other file after the check changes dev/ino below.
    let mut file = fs::File::open(path)?;
    let opened = file.metadata()?;
    if opened.dev() != before.dev() || opened.ino() != before.ino() || opened.mode() & 0o077 != 0 {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            "master-key file changed during open",
        ));
    }
    let mut key = Zeroizing::new([0u8; 32]);
    file.read_exact(key.as_mut())?;
    let mut trailing = [0u8; 1];
    if file.read(&mut trailing)? != 0 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "master key must contain exactly 32 bytes",
        ));
    }
    Ok(key)
}
pub struct Vault {
    root: PathBuf,
    key: Zeroizing<[u8; 32]>,
}
impl Vault {
    /// Root must already exist, be owned by this service, and be inaccessible to
    /// other users. No insecure cross-platform fallback is provided.
    #[cfg(unix)]
    pub fn open(root: impl AsRef<Path>, key: [u8; 32]) -> Result<Self, VaultError> {
        use std::os::unix::fs::PermissionsExt;
        let metadata = fs::symlink_metadata(root.as_ref()).map_err(|_| VaultError::Storage)?;
        if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
            return Err(VaultError::Storage);
        }
        Ok(Self {
            root: root.as_ref().to_owned(),
            key: Zeroizing::new(key),
        })
    }
    fn path(&self, reference: &SecretRef) -> Result<PathBuf, VaultError> {
        SecretRef::parse(reference.as_str())?;
        Ok(self.root.join(&reference.0[6..]))
    }
    fn aad(owner: &str, reference: &SecretRef) -> Result<Vec<u8>, VaultError> {
        if owner.is_empty() || owner.len() > 256 {
            return Err(VaultError::Invalid);
        }
        Ok(format!("conspect-credential-v1:{}:{}", owner.len(), owner)
            .into_bytes()
            .into_iter()
            .chain(reference.0.bytes())
            .collect())
    }
    #[cfg(unix)]
    pub fn store(&self, owner: &str, credential: &Credential) -> Result<SecretRef, VaultError> {
        use std::os::unix::fs::OpenOptionsExt;
        let valid = match credential {
            Credential::Bearer { token } => valid_header(token) && token.len() <= 8192,
            Credential::GlobalKey { email, key } => {
                valid_header(email)
                    && email.contains('@')
                    && email.len() <= 320
                    && valid_header(key)
                    && key.len() <= 8192
            }
            Credential::Password { username, password } => {
                valid_header(username)
                    && username.len() <= 256
                    && !password.is_empty()
                    && !password.contains('\0')
                    && password.len() <= 1024
            }
        };
        if !valid {
            return Err(VaultError::Invalid);
        }
        let reference = SecretRef(format!("vault:{}", uuid::Uuid::new_v4()));
        let aad = Self::aad(owner, &reference)?;
        let plain =
            Zeroizing::new(serde_json::to_vec(credential).map_err(|_| VaultError::Invalid)?);
        if plain.len() > MAX_CIPHERTEXT - ENCRYPTION_OVERHEAD {
            return Err(VaultError::Invalid);
        }
        let cipher =
            ChaCha20Poly1305::new_from_slice(self.key.as_ref()).map_err(|_| VaultError::Invalid)?;
        let nonce = chacha20poly1305::Nonce::generate();
        let encrypted = cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: &plain,
                    aad: &aad,
                },
            )
            .map_err(|_| VaultError::Storage)?;
        let path = self.path(&reference)?;
        // A private staging file is not resolvable as a SecretRef. Publish only
        // after fsync; hard_link atomically creates without replacing a file.
        let staging = self.root.join(format!(".pending-{}", uuid::Uuid::new_v4()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staging)
            .map_err(|_| VaultError::Storage)?;
        let result = file
            .write_all(&nonce)
            .and_then(|()| file.write_all(&encrypted))
            .and_then(|()| file.sync_all())
            .and_then(|()| fs::hard_link(&staging, &path));
        // Both paths were constructed inside the validated private store.
        let cleanup = fs::remove_file(&staging);
        result
            .and(cleanup)
            .and_then(|()| fs::File::open(&self.root)?.sync_all())
            .map_err(|_| VaultError::Storage)?;
        Ok(reference)
    }
    pub fn resolve(&self, owner: &str, reference: &SecretRef) -> Result<Credential, VaultError> {
        let aad = Self::aad(owner, reference)?;
        let path = self.path(reference)?;
        let meta = fs::symlink_metadata(&path).map_err(|_| VaultError::Unavailable)?;
        if !meta.is_file() || meta.len() > MAX_CIPHERTEXT as u64 {
            return Err(VaultError::Unavailable);
        }
        let bytes = fs::read(path).map_err(|_| VaultError::Unavailable)?;
        if bytes.len() < ENCRYPTION_OVERHEAD {
            return Err(VaultError::Unavailable);
        }
        let cipher = ChaCha20Poly1305::new_from_slice(self.key.as_ref())
            .map_err(|_| VaultError::Unavailable)?;
        let plain = Zeroizing::new(
            cipher
                .decrypt(
                    <&Nonce>::try_from(&bytes[..12]).map_err(|_| VaultError::Unavailable)?,
                    Payload {
                        msg: &bytes[12..],
                        aad: &aad,
                    },
                )
                .map_err(|_| VaultError::Unavailable)?,
        );
        serde_json::from_slice(&plain).map_err(|_| VaultError::Unavailable)
    }
    /// Resume a previously owner-authorized, durably recorded cleanup intent.
    /// The caller MUST authorize the intent before calling: an absent file cannot
    /// prove ownership. This is not an unauthenticated deletion endpoint.
    /// Existing credentials must authenticate successfully; only an actual
    /// filesystem NotFound is idempotent success. Directory sync also runs on a
    /// retry, making a previous unlink durable before the caller clears intent.
    pub fn delete_if_present(&self, owner: &str, reference: &SecretRef) -> Result<(), VaultError> {
        Self::aad(owner, reference)?;
        let path = self.path(reference)?;
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if !meta.is_file() {
                    return Err(VaultError::Unavailable);
                }
                self.resolve(owner, reference)?;
                match fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return Err(VaultError::Storage),
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(VaultError::Storage),
        }
        fs::File::open(&self.root)
            .and_then(|directory| directory.sync_all())
            .map_err(|_| VaultError::Storage)
    }

    /// Proves owner binding before removal; caller still enforces object ACLs.
    pub fn delete(&self, owner: &str, reference: &SecretRef) -> Result<(), VaultError> {
        self.resolve(owner, reference)?;
        fs::remove_file(self.path(reference)?).map_err(|_| VaultError::Storage)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[test]
    fn encrypted_roundtrip_owner_binding_tamper_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let vault = Vault::open(dir.path(), [7; 32]).unwrap();
        let secret = Credential::GlobalKey {
            email: "me@example.com".into(),
            key: "super-secret".into(),
        };
        let reference = vault.store("alice", &secret).unwrap();
        let path = vault.path(&reference).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert!(!bytes.windows(12).any(|w| w == b"super-secret"));
        assert!(!format!("{secret:?}").contains("super-secret"));
        assert!(matches!(
            vault.resolve("alice", &reference).unwrap(),
            Credential::GlobalKey { .. }
        ));
        assert!(vault.resolve("bob", &reference).is_err());
        assert!(vault.delete("bob", &reference).is_err());
        assert!(Vault::open(dir.path(), [8; 32])
            .unwrap()
            .resolve("alice", &reference)
            .is_err());
        let mut damaged = bytes.clone();
        damaged[15] ^= 1;
        fs::write(&path, damaged).unwrap();
        assert!(vault.resolve("alice", &reference).is_err());
        fs::write(&path, bytes).unwrap();
        vault.delete("alice", &reference).unwrap();
        assert!(vault.resolve("alice", &reference).is_err());
    }
    #[test]
    fn serialized_bounds_and_control_characters() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let vault = Vault::open(dir.path(), [7; 32]).unwrap();
        for token in [
            "\\".repeat(8192),
            "\"".repeat(8192),
            format!("{}x", "\n".repeat(8191)),
        ] {
            let secret = Credential::Bearer { token };
            assert!(matches!(
                vault.store("alice", &secret),
                Err(VaultError::Invalid)
            ));
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        }
        assert!(vault
            .store(
                "alice",
                &Credential::Bearer {
                    token: "bad\r\nheader".into()
                }
            )
            .is_err());
        let reference = vault
            .store(
                "alice",
                &Credential::Bearer {
                    token: "x".repeat(8192),
                },
            )
            .unwrap();
        let resolved = vault.resolve("alice", &reference).unwrap();
        match &resolved {
            Credential::Bearer { token } => assert_eq!(token, &"x".repeat(8192)),
            _ => panic!("wrong credential kind"),
        }
        vault.delete("alice", &reference).unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
    fn cleanup_fixture() -> (tempfile::TempDir, Vault, SecretRef) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let vault = Vault::open(dir.path(), [7; 32]).unwrap();
        let reference = vault
            .store(
                "alice",
                &Credential::Bearer {
                    token: "secret".into(),
                },
            )
            .unwrap();
        (dir, vault, reference)
    }
    #[test]
    fn cleanup_authorized_delete_and_missing_retry() {
        let (dir, vault, reference) = cleanup_fixture();
        vault.delete_if_present("alice", &reference).unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        // A new process may resume the same durable authorized cleanup intent.
        let reopened = Vault::open(dir.path(), [7; 32]).unwrap();
        reopened.delete_if_present("alice", &reference).unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
    #[test]
    fn cleanup_rejects_other_owner_tamper_and_invalid_reference() {
        let (_dir, vault, reference) = cleanup_fixture();
        let path = vault.path(&reference).unwrap();
        let original = fs::read(&path).unwrap();
        assert!(vault.delete_if_present("bob", &reference).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        let mut tampered = original;
        tampered[12] ^= 1;
        fs::write(&path, &tampered).unwrap();
        assert!(vault.delete_if_present("alice", &reference).is_err());
        assert_eq!(fs::read(&path).unwrap(), tampered);
        assert!(matches!(
            vault.delete_if_present("alice", &SecretRef("vault:../escape".into())),
            Err(VaultError::Invalid)
        ));
        assert!(matches!(
            vault.delete_if_present("", &reference),
            Err(VaultError::Invalid)
        ));
    }
    #[test]
    fn cleanup_rejects_symlinks_including_dangling_links() {
        use std::os::unix::fs::symlink;
        let (dir, vault, reference) = cleanup_fixture();
        let link_ref = SecretRef(format!("vault:{}", uuid::Uuid::new_v4()));
        let link_path = vault.path(&link_ref).unwrap();
        symlink(vault.path(&reference).unwrap(), &link_path).unwrap();
        assert!(vault.delete_if_present("alice", &link_ref).is_err());
        assert!(fs::symlink_metadata(&link_path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(vault.resolve("alice", &reference).is_ok());
        let dangling_ref = SecretRef(format!("vault:{}", uuid::Uuid::new_v4()));
        let dangling_path = vault.path(&dangling_ref).unwrap();
        symlink(dir.path().join("absent"), &dangling_path).unwrap();
        assert!(vault.delete_if_present("alice", &dangling_ref).is_err());
        assert!(fs::symlink_metadata(dangling_path)
            .unwrap()
            .file_type()
            .is_symlink());
    }
    #[test]
    fn password_credential_roundtrips_encrypted_and_bounded() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let vault = Vault::open(dir.path(), [7; 32]).unwrap();
        let secret = Credential::Password {
            username: "ops@example.com".into(),
            password: "pw-not-on-disk".into(),
        };
        let reference = vault.store("system", &secret).unwrap();
        let bytes = fs::read(vault.path(&reference).unwrap()).unwrap();
        assert!(!bytes.windows(14).any(|w| w == b"pw-not-on-disk"));
        assert!(!bytes.windows(15).any(|w| w == b"ops@example.com"));
        match &vault.resolve("system", &reference).unwrap() {
            Credential::Password { username, password } => {
                assert_eq!(username, "ops@example.com");
                assert_eq!(password, "pw-not-on-disk");
            }
            _ => panic!("wrong credential kind"),
        }
        for (username, password) in [("", "x"), ("a@b", ""), ("bad\nname", "x"), ("a@b", "nul\0")] {
            let bad = Credential::Password {
                username: username.into(),
                password: password.into(),
            };
            assert!(matches!(
                vault.store("system", &bad),
                Err(VaultError::Invalid)
            ));
        }
        let long = Credential::Password {
            username: "a@b".into(),
            password: "p".repeat(1025),
        };
        assert!(vault.store("system", &long).is_err());
    }
    #[test]
    fn master_key_file_must_be_private_and_exact() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        fs::write(&path, [9u8; 32]).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_master_key_file(&path).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(*read_master_key_file(&path).unwrap(), [9u8; 32]);
        fs::write(&path, [9u8; 33]).unwrap();
        assert!(read_master_key_file(&path).is_err());
        fs::write(&path, [9u8; 31]).unwrap();
        assert!(read_master_key_file(&path).is_err());
        let link = dir.path().join("link");
        fs::write(&path, [9u8; 32]).unwrap();
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(read_master_key_file(&link).is_err());
    }
    #[test]
    fn rejects_traversal_and_public_directory() {
        use std::os::unix::fs::PermissionsExt;
        assert!(SecretRef::parse("vault:../../secret").is_err());
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(Vault::open(dir.path(), [0; 32]).is_err());
    }
}
