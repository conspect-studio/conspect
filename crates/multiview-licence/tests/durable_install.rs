//! Durable API lease install (issue #758): a binding persisted before apply is
//! restored by the boot watcher after a restart; a corrupt persisted file is
//! rejected without a half-applied state; a storage failure returns an error
//! and publishes nothing.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::missing_panics_doc
)]

use std::sync::Arc;

use chrono::{DateTime, Utc};
use ed25519_dalek::rand_core::UnwrapErr;
use ed25519_dalek::{Signer, SigningKey};
use getrandom::SysRng;
use multiview_licence::entitlement::{
    Entitlement, EntitlementFlags, GpuLimit, HardwareClass, Tier,
};
use multiview_licence::lease::{Lease, LeaseSource};
use multiview_licence::store::{LeaseBinding, LeaseStore};
use multiview_licence::verify::{PinnedKey, SignedLease};
use multiview_licence::watcher::{
    persist_binding, persist_binding_with, LeaseDirectoryWatcher, PollOutcome,
};
use multiview_licence::ACTIVATION_WINDOW_DAYS;

fn epoch() -> DateTime<Utc> {
    DateTime::from_timestamp(1_700_000_000, 0).unwrap()
}

fn keypair() -> (SigningKey, PinnedKey) {
    let mut rng = UnwrapErr(SysRng);
    let key = SigningKey::generate(&mut rng);
    let pinned = PinnedKey::from_verifying_key(&key.verifying_key());
    (key, pinned)
}

fn binding(key: &SigningKey, serial: &str, granted: DateTime<Utc>) -> LeaseBinding {
    let lease = Lease::new_full(
        serial.to_owned(),
        granted,
        LeaseSource::Online,
        ACTIVATION_WINDOW_DAYS,
    );
    let msg = SignedLease::signing_bytes(&lease, None);
    let sig = key.sign(&msg);
    LeaseBinding::new(
        SignedLease::new(lease.clone(), sig.to_bytes()),
        Entitlement::new(
            Tier::new("studio".to_owned()),
            HardwareClass::Standard,
            HardwareClass::Standard,
            GpuLimit::Unlimited,
            lease,
            EntitlementFlags::default(),
        ),
        100,
        None,
    )
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("conspect-durable-{tag}-{nanos}"));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn a_persisted_api_install_is_restored_by_the_boot_watcher() {
    let (key, pinned) = keypair();
    let now = epoch();
    let dir = temp_dir("restart");
    let b = binding(&key, "serial-RESTART", now);

    // The API install writes the verified binding before it applies it.
    persist_binding(&dir, &b).expect("durable write succeeds");

    // A restart: a fresh empty store and a boot watcher over the same directory.
    let fresh = Arc::new(LeaseStore::with_clock(Arc::new(move || now)));
    assert!(fresh.current().is_none(), "a restart starts with no lease");
    let watcher = LeaseDirectoryWatcher::new(dir.clone(), pinned, Arc::clone(&fresh));
    let outcome = watcher.poll_once(now);
    assert!(
        matches!(outcome, PollOutcome::Installed { ref serial } if serial == "serial-RESTART"),
        "the boot watcher restores the persisted install, got {outcome:?}"
    );
    assert_eq!(
        fresh.current().expect("restored lease").lease.serial,
        "serial-RESTART"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_corrupt_persisted_file_is_rejected_and_never_half_applied() {
    let (key, pinned) = keypair();
    let now = epoch();
    let dir = temp_dir("corrupt");
    persist_binding(&dir, &binding(&key, "serial-GOOD", now)).expect("write");
    // Corrupt the persisted file in place (truncate to garbage).
    for entry in std::fs::read_dir(&dir).expect("read dir").flatten() {
        std::fs::write(entry.path(), [0xFF_u8, 0x00, 0x13]).expect("corrupt");
    }

    let fresh = Arc::new(LeaseStore::with_clock(Arc::new(move || now)));
    let watcher = LeaseDirectoryWatcher::new(dir.clone(), pinned, Arc::clone(&fresh));
    let outcome = watcher.poll_once(now);
    assert!(
        matches!(outcome, PollOutcome::Rejected { .. }),
        "corrupt state is rejected, got {outcome:?}"
    );
    assert!(fresh.current().is_none(), "no half-applied lease");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn post_rename_directory_sync_failure_reports_applied_visible_state_truthfully() {
    let (key, pinned) = keypair();
    let now = epoch();
    let dir = temp_dir("post-rename-sync");
    let store = LeaseStore::with_clock(Arc::new(move || now));
    let incoming = binding(&key, "serial-VISIBLE", now);
    let persisted = persist_binding_with(&dir, &incoming, |_| {
        Err(std::io::Error::other("injected directory fsync failure"))
    });

    assert!(
        persisted.is_ok(),
        "rename commits visible state despite failed directory durability barrier"
    );
    let path = dir.join("api-current.lease");
    assert!(path.is_file(), "the authoritative path is visible");
    store
        .install_binding_durable(&incoming, &pinned, now, || {
            persist_binding_with(&dir, &incoming, |_| {
                Err(std::io::Error::other("injected directory fsync failure"))
            })
            .map(|_| ())
        })
        .expect("visible post-rename state must be applied, not falsely refused");
    assert_eq!(
        store.current().expect("live lease").lease.serial,
        "serial-VISIBLE"
    );

    let fresh = Arc::new(LeaseStore::with_clock(Arc::new(move || now)));
    let watcher = LeaseDirectoryWatcher::new(dir.clone(), pinned, Arc::clone(&fresh));
    assert!(
        matches!(watcher.poll_once(now), PollOutcome::Installed { ref serial } if serial == "serial-VISIBLE")
    );
    assert_eq!(
        fresh.current().expect("boot-restored lease").lease.serial,
        "serial-VISIBLE"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_storage_failure_returns_an_error_and_publishes_nothing() {
    let (key, _pinned) = keypair();
    let now = epoch();
    // A regular file where the lease directory should be: creating the
    // directory fails, so the durable write must fail, not succeed in memory.
    let base = temp_dir("storage");
    let blocker = base.join("not-a-dir");
    std::fs::write(&blocker, b"x").expect("write blocker");

    let result = persist_binding(&blocker, &binding(&key, "serial-STORAGE", now));
    assert!(
        result.is_err(),
        "a storage failure is reported, not swallowed"
    );
    let _ = std::fs::remove_dir_all(&base);
}
