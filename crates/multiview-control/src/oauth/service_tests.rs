#![allow(clippy::unwrap_used, clippy::panic)]
use std::path::Path;

use super::super::testing::{
    pending, Documents, Keys, TestClock, CLIENT, REDIRECT, RESOURCE, VERIFIER,
};
use super::*;
use crate::auth::Role;

struct Fixture {
    _temp: tempfile::TempDir,
    dir: PathBuf,
    keys: Arc<Keys>,
    clock: Arc<TestClock>,
    oauth: Arc<OAuth>,
}

fn start(dir: &Path, keys: &Arc<Keys>, clock: &Arc<TestClock>) -> (Arc<OAuth>, usize) {
    let table = store::load(dir).unwrap();
    let (oauth, dropped) = OAuth::start(
        dir.to_owned(),
        table,
        keys.clone(),
        Arc::new(Documents::one("", String::new())),
        clock.clone(),
    )
    .unwrap();
    (oauth, dropped.len())
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("oauth");
        let keys = Arc::new(Keys::default());
        let clock = Arc::new(TestClock::new());
        let (oauth, _) = start(&dir, &keys, &clock);
        let f = Self {
            _temp: temp,
            dir,
            keys,
            clock,
            oauth,
        };
        f.key("secret");
        f
    }

    fn key(&self, secret: &str) {
        let pepper = self.oauth.table().pepper().clone();
        self.keys.set(&pepper, "op", secret, Role::Operator);
    }

    fn restart(&mut self) -> usize {
        let (oauth, dropped) = start(&self.dir, &self.keys, &self.clock);
        self.oauth = oauth;
        dropped
    }

    fn code(&self) -> String {
        let id = self.oauth.begin(pending()).unwrap();
        let request = self.oauth.take(&id).unwrap();
        let parent = self.oauth.parent("op").unwrap();
        self.oauth
            .approve(request, parent, Access::Operate)
            .unwrap()
    }

    async fn redeem(&self, code: &str) -> Result<Issued, CodeRefused> {
        self.oauth
            .redeem(Redemption {
                code: code.to_owned(),
                client_id: CLIENT.to_owned(),
                redirect_uri: REDIRECT.to_owned(),
                verifier: VERIFIER.to_owned(),
                resource: RESOURCE.to_owned(),
            })
            .await
            .unwrap()
    }

    async fn sign_in(&self) -> Issued {
        self.redeem(&self.code()).await.unwrap()
    }

    async fn refresh(&self, token: &str) -> Result<Issued, Refused> {
        self.oauth
            .refresh(token.to_owned(), CLIENT.to_owned())
            .await
            .unwrap()
    }

    async fn accepts(&self, token: &str) -> bool {
        self.oauth.accept(token).await.unwrap().is_some()
    }
}

#[tokio::test]
async fn a_grant_survives_a_restart_and_rotation_is_durable() {
    let mut f = Fixture::new();
    let first = f.sign_in().await;
    assert_eq!(f.restart(), 0);
    assert!(f.accepts(&first.access).await);
    let second = f.refresh(&first.refresh).await.unwrap();
    f.restart();
    assert!(f.accepts(&second.access).await);
    // First use of the successor closed the retry window, durably.
    f.restart();
    assert!(matches!(
        f.refresh(&first.refresh).await,
        Err(Refused::Ended { .. })
    ));
    f.restart();
    assert!(f.oauth.grants().is_empty(), "revocation is durable");
}

#[tokio::test]
async fn a_restart_with_a_changed_or_missing_parent_drops_the_grant() {
    let mut f = Fixture::new();
    f.sign_in().await;
    f.key("changed");
    assert_eq!(f.restart(), 1);
    // Durably: the old secret coming back does not revive it.
    f.key("secret");
    assert_eq!(f.restart(), 0);
    assert!(f.oauth.grants().is_empty());

    f.sign_in().await;
    f.keys.remove("op");
    assert_eq!(f.restart(), 1);
}

#[tokio::test]
async fn a_lost_grant_file_means_a_new_pepper_and_no_grants() {
    let mut f = Fixture::new();
    let issued = f.sign_in().await;
    std::fs::remove_file(f.dir.join("grants.json")).unwrap();
    f.restart();
    assert!(!f.accepts(&issued.access).await);
}

#[test]
fn a_corrupt_or_insecure_file_fails_closed_and_is_left_alone() {
    use std::os::unix::fs::{symlink, PermissionsExt as _};
    let f = Fixture::new();
    let file = f.dir.join("grants.json");
    std::fs::write(&file, "{").unwrap();
    assert_eq!(store::load(&f.dir).err(), Some(OAuthError::Storage));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{");

    let good = Table::create().unwrap().to_bytes().unwrap();
    std::fs::write(&file, &good).unwrap();
    assert!(store::load(&f.dir).is_ok());
    let mode = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    mode(&file, 0o644);
    assert!(store::load(&f.dir).is_err());
    mode(&file, 0o600);
    mode(&f.dir, 0o755);
    assert!(store::load(&f.dir).is_err());
    mode(&f.dir, 0o700);
    let moved = f.dir.join("moved");
    std::fs::rename(&file, &moved).unwrap();
    symlink(&moved, &file).unwrap();
    assert!(store::load(&f.dir).is_err());
}

#[test]
fn the_file_and_directory_are_private() {
    use std::os::unix::fs::PermissionsExt as _;
    let f = Fixture::new();
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&f.dir), 0o700);
    assert_eq!(mode(&f.dir.join("grants.json")), 0o600);
}

#[tokio::test]
async fn reusing_a_code_revokes_its_grant() {
    let f = Fixture::new();
    let code = f.code();
    let issued = f.redeem(&code).await.unwrap();
    assert!(matches!(
        f.redeem(&code).await,
        Err(CodeRefused::Reused(grant)) if grant.id == issued.grant
    ));
    assert!(!f.accepts(&issued.access).await);
    assert!(matches!(f.redeem("junk").await, Err(CodeRefused::Invalid)));
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_code_exchanges_leave_no_grant_behind() {
    let f = Fixture::new();
    let code = f.code();
    let (a, b) = tokio::join!(f.redeem(&code), f.redeem(&code));
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    assert!(f.oauth.grants().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_refreshes_are_serialised_to_one_live_pair() {
    let f = Fixture::new();
    let first = f.sign_in().await;
    let (a, b) = tokio::join!(f.refresh(&first.refresh), f.refresh(&first.refresh));
    let (a, b) = (a.unwrap(), b.unwrap());
    let live = [f.accepts(&a.access).await, f.accepts(&b.access).await];
    assert_eq!(live.iter().filter(|live| **live).count(), 1, "{live:?}");
    assert_eq!(f.oauth.grants().len(), 1);
}

/// The first use of a new token races a rotation or a retry of its own pair.
#[tokio::test(flavor = "multi_thread")]
async fn first_use_racing_a_refresh_is_decided_by_the_final_state() {
    for _ in 0..50 {
        // A rotation keeps the token as the older of two: always accepted.
        let f = Fixture::new();
        let first = f.sign_in().await;
        let second = f.refresh(&first.refresh).await.unwrap();
        let (used, rotated) = tokio::join!(f.accepts(&second.access), f.refresh(&second.refresh));
        assert!(used && rotated.is_ok());
        assert!(f.accepts(&second.access).await);

        // A retry replaces the token, or its use ends the retry: never both.
        let f = Fixture::new();
        let first = f.sign_in().await;
        let second = f.refresh(&first.refresh).await.unwrap();
        let (used, retried) = tokio::join!(f.accepts(&second.access), f.refresh(&first.refresh));
        assert!(!(used && retried.is_ok()), "both pairs were live");
    }
}

#[tokio::test]
async fn nothing_is_issued_when_it_cannot_be_stored() {
    let f = Fixture::new();
    let first = f.sign_in().await;
    let away = f.dir.with_extension("away");
    std::fs::rename(&f.dir, &away).unwrap();
    std::fs::write(&f.dir, "not a directory").unwrap();

    // A rotation that is not durable is not answered and changes nothing.
    let refresh = f
        .oauth
        .refresh(first.refresh.clone(), CLIENT.to_owned())
        .await;
    assert_eq!(refresh.err(), Some(OAuthError::Storage));
    assert!(f.accepts(&first.access).await);

    // A revocation takes effect at once but is reported as failed.
    let gone = f.oauth.revoke(first.grant).await;
    assert_eq!(gone.err(), Some(OAuthError::Storage));
    assert!(!f.accepts(&first.access).await);

    // Repeating it, once storage works, makes it durable.
    std::fs::remove_file(&f.dir).unwrap();
    std::fs::rename(&away, &f.dir).unwrap();
    assert!(f.oauth.revoke(first.grant).await.unwrap().is_none());
    let stored = store::load(&f.dir).unwrap();
    assert!(stored.grants().is_empty());
}

#[tokio::test]
async fn sign_ins_stop_at_the_grant_limit_counting_open_codes() {
    let f = Fixture::new();
    // MAX_CODES equals MAX_GRANTS, so codes alone can use up the room.
    let codes: Vec<_> = (0..MAX_GRANTS).map(|_| f.code()).collect();
    assert_eq!(f.oauth.begin(pending()), Err(OAuthError::Full));
    let kept = f.redeem(codes.first().unwrap()).await.unwrap();
    assert_eq!(f.oauth.begin(pending()), Err(OAuthError::Full));
    f.clock.advance(60);
    assert!(f.oauth.begin(pending()).is_ok());
    assert!(f.accepts(&kept.access).await);
}

#[tokio::test]
async fn a_retried_page_keeps_the_original_expiry() {
    let f = Fixture::new();
    let id = f.oauth.begin(pending()).unwrap();
    f.clock.advance(299);
    let request = f.oauth.take(&id).unwrap();
    let id = f.oauth.again(request).unwrap();
    f.clock.advance(1);
    assert!(f.oauth.take(&id).is_none());
}

#[tokio::test]
async fn revocation_by_token_needs_the_right_client() {
    let f = Fixture::new();
    let issued = f.sign_in().await;
    let revoke = |client: &str| {
        f.oauth
            .revoke_token(issued.refresh.clone(), client.to_owned())
    };
    assert!(revoke("https://other.example/c").await.unwrap().is_none());
    assert!(f.accepts(&issued.access).await);
    assert!(revoke(CLIENT).await.unwrap().is_some());
    assert!(!f.accepts(&issued.access).await);
    assert!(revoke(CLIENT).await.unwrap().is_none());
}

#[tokio::test]
async fn use_is_recorded_for_the_connected_app_list() {
    let f = Fixture::new();
    let issued = f.sign_in().await;
    let used = || f.oauth.grants().first().unwrap().last_used_at;
    assert_eq!(used(), None);
    f.clock.advance(5);
    assert!(f.accepts(&issued.access).await);
    assert_eq!(used(), Some(f.clock.unix()));
}

#[test]
fn a_registered_key_keeps_only_its_verifier_and_needs_the_pepper() {
    let table = Table::create().unwrap();
    let (store, _) = crate::auth::provision_admin_keys_with(
        Some("s3cret".to_owned()),
        Some(table.pepper().clone()),
    );
    let parent = store.parent("admin").unwrap();
    assert_eq!(Some(parent.verifier), table.pepper().verifier("s3cret"));
    assert!(!format!("{store:?}").contains("s3cret"));
    // A process with another random key-store pepper computes the same one.
    let (again, _) = crate::auth::provision_admin_keys_with(
        Some("s3cret".to_owned()),
        Some(table.pepper().clone()),
    );
    assert_eq!(again.parent("admin").unwrap().verifier, parent.verifier);
    // Without the pepper no key can be a parent.
    let (without, _) = crate::auth::provision_admin_keys(Some("s3cret".to_owned()));
    assert!(without.parent("admin").is_none());
}
