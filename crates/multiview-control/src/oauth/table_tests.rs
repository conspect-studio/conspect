#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
use super::super::testing::{caller, client, code, Keys};
use super::*;

const T0: u64 = 1_800_000_000;

struct Fixture {
    table: Table,
    keys: Keys,
}

impl Fixture {
    fn new() -> Self {
        let table = Table::create().unwrap();
        let keys = Keys::default();
        keys.set(table.pepper(), "op", "secret", Role::Operator);
        Self { table, keys }
    }

    fn open(&mut self, access: Access) -> Issued {
        let parent = self.keys.parent("op").unwrap();
        let approval = Approval {
            client: client(),
            parent,
            access,
        };
        self.table.open(approval, code(), &self.keys, T0).unwrap()
    }

    fn refresh(&mut self, token: &str, now: u64) -> Result<Issued, Refused> {
        self.table
            .refresh(token, &caller(), &self.keys, now)
            .unwrap()
    }

    fn accept(&self, token: &str, now: u64) -> Option<Accepted> {
        self.table.accept(token, &self.keys, now)
    }

    /// Use an access token the way the service does.
    fn use_token(&mut self, token: &str, now: u64) {
        assert!(self.accept(token, now).is_some());
        self.table.close_retry(token);
    }
}

fn replayed<T>(outcome: &Result<T, Refused>) -> bool {
    matches!(outcome, Err(Refused::Ended { reason, .. }) if reason.contains("replayed"))
}

#[test]
fn role_is_the_lower_of_grant_and_parent_and_scopes_follow_the_parent() {
    for (access, parent, expected) in [
        (Access::View, Role::Admin, Role::Viewer),
        (Access::Operate, Role::Admin, Role::Operator),
        (Access::Operate, Role::Viewer, Role::Viewer),
        (Access::View, Role::ReadOnly, Role::ReadOnly),
    ] {
        let mut f = Fixture::new();
        let issued = f.open(access);
        // The parent changes after sign-in; its secret stays.
        let mut now = f.keys.set(f.table.pepper(), "op", "secret", parent);
        now.principal.scoped_object_ids = Some(vec!["cam".to_owned()]);
        f.keys.0.lock().unwrap().insert("op".to_owned(), now);
        let principal = f.accept(&issued.access, T0).unwrap().principal;
        assert_eq!(principal.role, expected);
        assert_eq!(principal.scoped_object_ids.unwrap(), ["cam"]);
        assert_eq!(principal.key_id, format!("oauth:{}", issued.grant));
    }
}

#[test]
fn a_removed_parent_or_a_changed_secret_kills_the_grant() {
    let mut f = Fixture::new();
    let issued = f.open(Access::View);
    f.keys.set(f.table.pepper(), "op", "other", Role::Operator);
    assert!(f.accept(&issued.access, T0).is_none());
    assert!(matches!(
        f.refresh(&issued.refresh, T0),
        Err(Refused::Ended { .. })
    ));
    assert!(f.table.grants().is_empty());

    let mut f = Fixture::new();
    let issued = f.open(Access::View);
    f.keys.remove("op");
    assert!(f.accept(&issued.access, T0).is_none());
    assert_eq!(f.table.live(&f.keys, T0).count(), 0);
    assert_eq!(f.table.reconcile(Kind::Document, &f.keys, T0).len(), 1);
}

#[test]
fn a_key_revoked_after_approval_opens_no_grant() {
    let mut f = Fixture::new();
    let approval = Approval {
        client: client(),
        parent: f.keys.parent("op").unwrap(),
        access: Access::View,
    };
    f.keys
        .set(f.table.pepper(), "op", "rotated", Role::Operator);
    let outcome = f.table.open(approval, code(), &f.keys, T0);
    assert_eq!(outcome.unwrap_err(), OAuthError::Refused);
}

#[test]
fn access_tokens_last_15_minutes() {
    let mut f = Fixture::new();
    let issued = f.open(Access::View);
    assert_eq!(issued.expires_in, 900);
    assert!(f.accept(&issued.access, T0 + 899).is_some());
    assert!(f.accept(&issued.access, T0 + 900).is_none());
    // A refresh token is not an access token.
    assert!(f.accept(&issued.refresh, T0).is_none());
    assert!(f.accept("", T0).is_none());
}

#[test]
fn refresh_rotates_and_the_older_access_token_overlaps() {
    let mut f = Fixture::new();
    let first = f.open(Access::Operate);
    let second = f.refresh(&first.refresh, T0 + 10).unwrap();
    assert_ne!(first.refresh, second.refresh);
    assert_eq!(second.scope, Access::Operate);
    // Requests in flight with the older token still pass, and do not close
    // the retry window: they do not prove the new pair arrived.
    assert!(!f.accept(&first.access, T0 + 11).unwrap().closes_retry);
    assert!(f.accept(&second.access, T0 + 11).unwrap().closes_retry);
    let third = f.refresh(&second.refresh, T0 + 20).unwrap();
    assert!(f.accept(&first.access, T0 + 21).is_none(), "only two kept");
    assert!(f.accept(&third.access, T0 + 21).is_some());
}

#[test]
fn a_lost_response_can_be_retried_and_replaces_the_unused_successor() {
    let mut f = Fixture::new();
    let first = f.open(Access::View);
    let lost = f.refresh(&first.refresh, T0).unwrap();
    let retried = f.refresh(&first.refresh, T0 + 59).unwrap();
    assert!(f.accept(&lost.access, T0 + 59).is_none(), "replaced");
    assert!(f.accept(&retried.access, T0 + 59).is_some());
    assert!(f.accept(&first.access, T0 + 59).is_some(), "still overlaps");
    // The replaced successor is now a replay.
    assert!(replayed(&f.refresh(&lost.refresh, T0 + 59)));
    assert!(f.accept(&retried.access, T0 + 59).is_none(), "grant ended");
}

#[test]
fn the_retry_window_is_60_seconds_from_the_first_rotation() {
    let mut f = Fixture::new();
    let first = f.open(Access::View);
    f.refresh(&first.refresh, T0).unwrap();
    f.refresh(&first.refresh, T0 + 30).unwrap();
    // A retry does not extend the window.
    assert!(replayed(&f.refresh(&first.refresh, T0 + 60)));
    assert!(f.table.grants().is_empty());
}

#[test]
fn using_the_successor_ends_the_retry() {
    // Its access token is used.
    let mut f = Fixture::new();
    let first = f.open(Access::View);
    let second = f.refresh(&first.refresh, T0).unwrap();
    f.use_token(&second.access, T0 + 1);
    assert!(!f.accept(&second.access, T0 + 1).unwrap().closes_retry);
    assert!(replayed(&f.refresh(&first.refresh, T0 + 2)));
    // The successor refresh token is used.
    let mut f = Fixture::new();
    let first = f.open(Access::View);
    let second = f.refresh(&first.refresh, T0).unwrap();
    f.refresh(&second.refresh, T0 + 1).unwrap();
    assert!(replayed(&f.refresh(&first.refresh, T0 + 2)));
}

#[test]
fn a_retry_that_won_leaves_the_replaced_token_unable_to_close_the_window() {
    let mut f = Fixture::new();
    let first = f.open(Access::View);
    let lost = f.refresh(&first.refresh, T0).unwrap();
    f.refresh(&first.refresh, T0 + 1).unwrap();
    assert!(!f.table.close_retry(&lost.access));
}

#[test]
fn any_retired_refresh_token_is_a_replay_however_old() {
    let mut f = Fixture::new();
    let first = f.open(Access::View);
    let mut token = first.refresh.clone();
    for n in 1..20 {
        token = f.refresh(&token, T0 + n * 1000).unwrap().refresh;
    }
    assert!(replayed(&f.refresh(&first.refresh, T0 + 50_000)));
    assert!(f.table.grants().is_empty());
}

#[test]
fn a_foreign_client_or_unknown_token_changes_nothing() {
    let mut f = Fixture::new();
    let issued = f.open(Access::View);
    let stranger = Caller::Public("https://other.example/c".to_owned());
    let other = f
        .table
        .refresh(&issued.refresh, &stranger, &f.keys, T0)
        .unwrap();
    assert_eq!(other.unwrap_err(), Refused::Unknown);
    assert_eq!(f.refresh("junk", T0).unwrap_err(), Refused::Unknown);
    assert_eq!(f.refresh(&issued.access, T0).unwrap_err(), Refused::Unknown);
    assert!(f.refresh(&issued.refresh, T0).is_ok());
}

#[test]
fn grants_end_after_30_idle_or_90_total_days() {
    const DAY: u64 = 24 * 60 * 60;
    let mut f = Fixture::new();
    let issued = f.open(Access::View);
    assert!(matches!(
        f.refresh(&issued.refresh, T0 + 30 * DAY),
        Err(Refused::Ended {
            reason: "expired",
            ..
        })
    ));

    let mut f = Fixture::new();
    let mut token = f.open(Access::View).refresh;
    for day in [29, 58, 87] {
        token = f.refresh(&token, T0 + day * DAY).unwrap().refresh;
    }
    // Close to the end the access token is cut to the grant's lifetime.
    let last = f.refresh(&token, T0 + 90 * DAY - 60).unwrap();
    assert_eq!(last.expires_in, 60);
    assert!(f.accept(&last.access, T0 + 90 * DAY).is_none());
    assert!(matches!(
        f.refresh(&last.refresh, T0 + 90 * DAY),
        Err(Refused::Ended {
            reason: "expired",
            ..
        })
    ));
}

#[test]
fn a_full_table_refuses_and_only_dead_grants_make_room() {
    let mut f = Fixture::new();
    let first = f.open(Access::View);
    while f.table.grants().len() < MAX_GRANTS {
        f.open(Access::View);
    }
    let approval = |f: &Fixture| Approval {
        client: client(),
        parent: f.keys.parent("op").unwrap(),
        access: Access::View,
    };
    let refused = f.table.open(approval(&f), code(), &f.keys, T0);
    assert_eq!(refused.unwrap_err(), OAuthError::Full);
    assert!(f.accept(&first.access, T0).is_some(), "nothing evicted");
    // All of them idle out; the next sign-in fits.
    let later = T0 + IDLE_TTL;
    assert!(f.table.open(approval(&f), code(), &f.keys, later).is_ok());
    assert_eq!(f.table.grants().len(), 1);
}

#[test]
fn tokens_resolve_to_their_grant_for_revocation() {
    let mut f = Fixture::new();
    let first = f.open(Access::View);
    let second = f.refresh(&first.refresh, T0).unwrap();
    for token in [
        &first.access,
        &first.refresh,
        &second.access,
        &second.refresh,
    ] {
        assert_eq!(f.table.by_token(token, &caller()).unwrap().id, first.grant);
    }
    assert!(f.table.by_token("junk", &caller()).is_none());
    assert!(f.table.revoke(first.grant).is_some());
    assert!(f.table.revoke(first.grant).is_none());
    assert!(f.accept(&second.access, T0).is_none());
}

#[test]
fn the_stored_form_round_trips_and_holds_no_token() {
    let mut f = Fixture::new();
    let first = f.open(Access::Operate);
    let second = f.refresh(&first.refresh, T0).unwrap();
    let raw = f.table.to_bytes().unwrap();
    let text = String::from_utf8(raw.clone()).unwrap();
    for secret in [
        &first.access,
        &first.refresh,
        &second.access,
        &second.refresh,
        &"\"secret\"".to_owned(),
    ] {
        assert!(!text.contains(secret.as_str()));
    }
    let loaded = Table::parse(&raw).unwrap();
    assert!(loaded.accept(&second.access, &f.keys, T0).is_some());
    let debug = format!("{:?} {first:?}", f.table);
    assert!(!debug.contains(&first.access) && !debug.contains(&first.refresh));
}

#[test]
fn a_malformed_stored_table_is_refused() {
    let mut f = Fixture::new();
    f.open(Access::View);
    let good: serde_json::Value = serde_json::from_slice(&f.table.to_bytes().unwrap()).unwrap();
    let edit = |change: &dyn Fn(&mut serde_json::Value)| {
        let mut value = good.clone();
        change(&mut value);
        Table::parse(value.to_string().as_bytes()).err()
    };
    assert_eq!(edit(&|_| {}), None);
    let bad: [&dyn Fn(&mut serde_json::Value); 6] = [
        &|v| v["version"] = 2.into(),
        &|v| v["pepper"] = "short".into(),
        &|v| v["extra"] = 1.into(),
        &|v| v["grants"][0]["access"] = "admin".into(),
        &|v| {
            let twin = v["grants"][0].clone();
            v["grants"].as_array_mut().unwrap().push(twin);
        },
        &|v| {
            let token = v["grants"][0]["tokens"][0].clone();
            v["grants"][0]["tokens"] = vec![token; 3].into();
        },
    ];
    for change in bad {
        assert_eq!(edit(change), Some(OAuthError::Storage));
    }
    for raw in [&b""[..], b"{", b"[]", b"null"] {
        assert!(Table::parse(raw).is_err());
    }
}

#[test]
fn a_clock_that_was_wrong_for_one_refresh_does_not_expire_the_grant() {
    let mut f = Fixture::new();
    let first = f.open(Access::View);
    // The clock falls back to 1970 for one refresh, then is right again.
    let second = f.refresh(&first.refresh, 100).unwrap();
    let third = f.refresh(&second.refresh, T0 + 1000).unwrap();
    assert!(f.accept(&third.access, T0 + 1001).is_some());
    // The idle time counts from the latest refresh, not from 1970.
    assert!(f.refresh(&third.refresh, T0 + IDLE_TTL).is_ok());
}

#[test]
fn a_token_from_a_clock_that_was_ahead_does_not_outlive_15_minutes() {
    let mut f = Fixture::new();
    let first = f.open(Access::View);
    let day = 24 * 60 * 60;
    let ahead = f.refresh(&first.refresh, T0 + day).unwrap();
    assert!(f.accept(&ahead.access, T0 + day + 1).is_some());
    assert!(f.accept(&ahead.access, T0).is_none());
    // The client refreshes, and its new token is valid as usual.
    let right = f.refresh(&ahead.refresh, T0 + 1).unwrap();
    assert!(f.accept(&right.access, T0 + 2).is_some());
    // A rotation time in the future does not hold the retry window open.
    assert!(replayed(&f.refresh(&ahead.refresh, T0 + 120)));
}
