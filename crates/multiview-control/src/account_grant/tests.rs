//! Negative-first tests for account grants and engine sessions.
#![allow(clippy::many_single_char_names)]

use super::*;
use ed25519_dalek::{Signer as _, SigningKey};
use std::sync::atomic::{AtomicUsize, Ordering};

const ENGINE: &str = "mch_engine1";
const NOW: u64 = 1_800_000_000;

fn now() -> SystemTime {
    from_unix(NOW)
}

fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn trust() -> GrantTrust {
    let mut keys = HashMap::new();
    keys.insert("k1".to_owned(), key(1).verifying_key());
    GrantTrust {
        issuer: DEFAULT_ISSUER.to_owned(),
        engine_id: ENGINE.to_owned(),
        keys,
    }
}

fn claims() -> serde_json::Value {
    serde_json::json!({
        "iss": DEFAULT_ISSUER,
        "aud": format!("conspect-engine:{ENGINE}"),
        "sub": "usr_1", "org": "org_1", "ins": "ins_1", "eng": ENGINE,
        "obj": "phone-cam", "ops": ["publish_camera", "publish_mic"],
        "jti": "grt_1", "iat": NOW, "exp": NOW + 60, "sxp": NOW + 4 * 3600,
    })
}

fn sign_with(header: &serde_json::Value, body: &serde_json::Value, k: &SigningKey) -> String {
    let h = URL_SAFE_NO_PAD.encode(serde_json::to_vec(header).unwrap());
    let p = URL_SAFE_NO_PAD.encode(serde_json::to_vec(body).unwrap());
    let input = format!("{h}.{p}");
    let sig = k.sign(input.as_bytes());
    format!(
        "{GRANT_PREFIX}{input}.{}",
        URL_SAFE_NO_PAD.encode(sig.to_bytes())
    )
}

fn header() -> serde_json::Value {
    serde_json::json!({"alg": "EdDSA", "kid": "k1", "typ": GRANT_TYP})
}

fn sign(body: &serde_json::Value) -> String {
    sign_with(&header(), body, &key(1))
}

fn with(f: impl FnOnce(&mut serde_json::Value)) -> String {
    let mut c = claims();
    f(&mut c);
    sign(&c)
}

fn store() -> AccountGrants {
    AccountGrants::new(trust())
}

fn rv(id: &str, reason: EndReason) -> Revoke {
    Revoke {
        grant_id: id.to_owned(),
        reason,
    }
}

#[test]
fn redeems_once_and_publish_check_admits_its_object() {
    let s = store();
    let opened = s.redeem(&sign(&claims()), now()).unwrap();
    assert!(opened.session_token.starts_with(SESSION_PREFIX));
    assert_eq!(opened.session_token.len(), SESSION_PREFIX.len() + 43);
    assert_eq!(opened.object_id, "phone-cam");
    let a = s
        .authorize_publish(&opened.session_token, "phone-cam", now())
        .unwrap();
    assert_eq!(a.grant_id, opened.session_id);
    assert_eq!(a.installation, "ins_1");
    assert!(a.camera && a.mic);
    assert_eq!(a.expires_at, from_unix(NOW + 4 * 3600));
    // Repeatable while the session lives.
    assert!(s
        .authorize_publish(&opened.session_token, "phone-cam", now())
        .is_ok());
}

#[test]
fn debug_never_prints_the_token() {
    let s = store();
    let opened = s.redeem(&sign(&claims()), now()).unwrap();
    let printed = format!("{opened:?} {:?}", s.sessions());
    assert!(!printed.contains(&opened.session_token));
    assert!(!printed.contains(&opened.session_token[SESSION_PREFIX.len()..]));
}

#[test]
fn replay_is_refused() {
    let s = store();
    let g = sign(&claims());
    s.redeem(&g, now()).unwrap();
    assert_eq!(s.redeem(&g, now()).err(), Some(AccountReject::Forbidden));
}

#[test]
fn disabled_store_is_unavailable() {
    let s = AccountGrants::disabled();
    assert_eq!(
        s.redeem(&sign(&claims()), now()).err(),
        Some(AccountReject::Unavailable)
    );
    assert_eq!(
        s.authorize_publish("ces1.x", "phone-cam", now()).err(),
        Some(AccountReject::Unavailable)
    );
}

#[test]
fn malformed_credentials_are_unauthorized() {
    let s = store();
    for bad in [
        "",
        "Bearer x",
        "cgr1.",
        "cgr1.a.b",
        "cgr1.a.b.c.d",
        "eyJ.a.b",
    ] {
        assert_eq!(
            s.verify(bad, now()).err(),
            Some(AccountReject::Unauthorized),
            "{bad}"
        );
    }
    let long = format!("{GRANT_PREFIX}{}", "a".repeat(MAX_CREDENTIAL_BYTES));
    assert_eq!(
        s.verify(&long, now()).err(),
        Some(AccountReject::Unauthorized)
    );
}

#[test]
fn bad_signature_unknown_kid_wrong_alg_and_typ_are_forbidden() {
    let s = store();
    let forged = sign_with(&header(), &claims(), &key(2));
    assert_eq!(
        s.verify(&forged, now()).err(),
        Some(AccountReject::Forbidden)
    );
    let mut h = header();
    h["kid"] = "k9".into();
    assert_eq!(
        s.verify(&sign_with(&h, &claims(), &key(1)), now()).err(),
        Some(AccountReject::Forbidden)
    );
    let mut h = header();
    h["alg"] = "HS256".into();
    assert_eq!(
        s.verify(&sign_with(&h, &claims(), &key(1)), now()).err(),
        Some(AccountReject::Forbidden)
    );
    let mut h = header();
    h["typ"] = "JWT".into();
    assert_eq!(
        s.verify(&sign_with(&h, &claims(), &key(1)), now()).err(),
        Some(AccountReject::Forbidden)
    );
    // A payload swapped under a valid signature.
    let good = sign(&claims());
    let parts: Vec<&str> = good.split('.').collect();
    let other = URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&{
            let mut c = claims();
            c["obj"] = "program".into();
            c
        })
        .unwrap(),
    );
    let tampered = format!("{}.{}.{other}.{}", parts[0], parts[1], parts[3]);
    assert_eq!(
        s.verify(&tampered, now()).err(),
        Some(AccountReject::Forbidden)
    );
}

#[test]
fn wrong_issuer_audience_or_engine_is_forbidden() {
    let s = store();
    for g in [
        with(|c| c["iss"] = "https://evil.example".into()),
        with(|c| c["aud"] = "conspect-engine:other".into()),
        with(|c| c["eng"] = "other".into()),
    ] {
        assert_eq!(s.verify(&g, now()).err(), Some(AccountReject::Forbidden));
    }
}

#[test]
fn expiry_and_lifetime_bounds_are_enforced() {
    let s = store();
    let g = sign(&claims());
    assert_eq!(
        s.verify(&g, from_unix(NOW + 60)).err(),
        Some(AccountReject::Forbidden),
        "redeem window passed"
    );
    for g in [
        with(|c| c["exp"] = (NOW + 3600).into()),
        with(|c| c["sxp"] = (NOW + 13 * 3600).into()),
        with(|c| c["exp"] = NOW.into()),
        with(|c| {
            c["iat"] = (NOW + 600).into();
            c["exp"] = (NOW + 660).into();
        }),
    ] {
        assert_eq!(s.verify(&g, now()).err(), Some(AccountReject::Forbidden));
    }
}

#[test]
fn malformed_operations_are_forbidden() {
    let s = store();
    for ops in [
        serde_json::json!([]),
        serde_json::json!(["delete_everything"]),
        serde_json::json!(["publish_camera", "publish_camera"]),
        serde_json::json!(["play_return", "publish_mic"]),
    ] {
        let g = with(|c| c["ops"] = ops.clone());
        assert_eq!(
            s.verify(&g, now()).err(),
            Some(AccountReject::Forbidden),
            "{ops}"
        );
    }
    let g = with(|c| c["pub"] = "phone-cam".into());
    assert_eq!(s.verify(&g, now()).err(), Some(AccountReject::Forbidden));
}

#[test]
fn session_refuses_other_objects_and_operations() {
    let s = store();
    let t = s.redeem(&sign(&claims()), now()).unwrap().session_token;
    assert_eq!(
        s.authorize_publish(&t, "studio-cam", now()).err(),
        Some(AccountReject::Forbidden)
    );
    assert_eq!(
        s.authorize_play(&t, "phone-cam", now()).err(),
        Some(AccountReject::Forbidden)
    );
}

#[test]
fn mic_only_grant_admits_mic_only() {
    let s = store();
    let g = with(|c| c["ops"] = serde_json::json!(["publish_mic"]));
    let t = s.redeem(&g, now()).unwrap().session_token;
    let a = s.authorize_publish(&t, "phone-cam", now()).unwrap();
    assert!(!a.camera && a.mic);
}

#[test]
fn unknown_or_guessed_tokens_are_unauthorized() {
    let s = store();
    s.redeem(&sign(&claims()), now()).unwrap();
    for t in ["ces1.AAAA", "cgr1.x", "static-token"] {
        assert_eq!(
            s.authorize_publish(t, "phone-cam", now()).err(),
            Some(AccountReject::Unauthorized)
        );
    }
}

#[test]
fn ends_at_never_ends_a_running_session() {
    // Draft 3: `endsAt` only bounds starting; a live session continues and
    // redials with the same token after it.
    let s = store();
    let o = s.redeem(&sign(&claims()), now()).unwrap();
    let fired = Arc::new(AtomicUsize::new(0));
    let f = fired.clone();
    assert!(s.bind_session(
        &o.session_id,
        SessionTransport::Moq,
        Box::new(move |_| {
            f.fetch_add(1, Ordering::SeqCst);
        })
    ));
    let long_after = from_unix(NOW + 30 * 3600);
    assert!(s
        .authorize_publish(&o.session_token, "phone-cam", long_after)
        .is_ok());
    assert_eq!(s.sweep(long_after), 0);
    assert_eq!(fired.load(Ordering::SeqCst), 0);
    assert_eq!(s.session_count(), 1);
}

#[test]
fn the_grant_itself_cannot_be_redeemed_after_its_session_end() {
    let s = store();
    let late = with(|c| {
        c["exp"] = (NOW + 7200).into();
        c["sxp"] = (NOW + 3600).into();
    });
    assert_eq!(
        s.redeem(&late, from_unix(NOW + 3600)).err(),
        Some(AccountReject::Forbidden)
    );
}

#[test]
fn revoke_ends_live_session_and_refuses_later_redeem() {
    let s = store();
    let o = s.redeem(&sign(&claims()), now()).unwrap();
    let fired = Arc::new(AtomicUsize::new(0));
    let f = fired.clone();
    s.bind_session(
        &o.session_id,
        SessionTransport::WebRtc,
        Box::new(move |_| {
            f.fetch_add(1, Ordering::SeqCst);
        }),
    );
    assert_eq!(
        s.revoke_grants(&[rv("grt_1", EndReason::MemberRemoved)], now())
            .map(|o| o.ended),
        Ok(1)
    );
    assert_eq!(fired.load(Ordering::SeqCst), 1);
    assert_eq!(
        s.authorize_publish(&o.session_token, "phone-cam", now())
            .err(),
        Some(AccountReject::Ended(EndReason::MemberRemoved))
    );
    // Revoked before it was ever redeemed.
    let g2 = with(|c| c["jti"] = "grt_2".into());
    s.revoke_grants(&[rv("grt_2", EndReason::UserStopped)], now())
        .unwrap();
    assert_eq!(s.redeem(&g2, now()).err(), Some(AccountReject::Forbidden));
}

#[test]
fn one_active_transport_per_session() {
    let s = store();
    let o = s.redeem(&sign(&claims()), now()).unwrap();
    let moq = Arc::new(AtomicUsize::new(0));
    let rtc = Arc::new(AtomicUsize::new(0));
    let (m, r) = (moq.clone(), rtc.clone());
    s.bind_session(
        &o.session_id,
        SessionTransport::Moq,
        Box::new(move |_| {
            m.fetch_add(1, Ordering::SeqCst);
        }),
    );
    s.bind_session(
        &o.session_id,
        SessionTransport::WebRtc,
        Box::new(move |_| {
            r.fetch_add(1, Ordering::SeqCst);
        }),
    );
    assert_eq!(
        moq.load(Ordering::SeqCst),
        1,
        "MoQ leg closed by the WebRTC bind"
    );
    assert_eq!(rtc.load(Ordering::SeqCst), 0);
}

#[test]
fn same_transport_keeps_make_before_break_pair() {
    let s = store();
    let o = s.redeem(&sign(&claims()), now()).unwrap();
    let fired = Arc::new(AtomicUsize::new(0));
    for _ in 0..3 {
        let f = fired.clone();
        s.bind_session(
            &o.session_id,
            SessionTransport::Moq,
            Box::new(move |_| {
                f.fetch_add(1, Ordering::SeqCst);
            }),
        );
    }
    assert_eq!(
        fired.load(Ordering::SeqCst),
        1,
        "only the oldest of three closed"
    );
}

#[test]
fn bind_unknown_session_refuses_and_closes() {
    let s = store();
    let fired = Arc::new(AtomicUsize::new(0));
    let f = fired.clone();
    assert!(!s.bind_session(
        "ses_nope",
        SessionTransport::Moq,
        Box::new(move |_| {
            f.fetch_add(1, Ordering::SeqCst);
        })
    ));
    assert_eq!(fired.load(Ordering::SeqCst), 1);
}

#[test]
fn close_own_requires_the_owning_token() {
    let s = store();
    let a = s.redeem(&sign(&claims()), now()).unwrap();
    let b = s
        .redeem(
            &with(|c| {
                c["jti"] = "grt_b".into();
                c["obj"] = "phone-cam-2".into();
            }),
            now(),
        )
        .unwrap();
    assert_eq!(
        s.close_own(&b.session_token, &a.session_id).err(),
        Some(AccountReject::Unauthorized)
    );
    assert!(s.close_own(&a.session_token, &a.session_id).is_ok());
    assert_eq!(s.session_count(), 1);
    assert_eq!(
        s.authorize_publish(&a.session_token, "phone-cam", now())
            .err(),
        Some(AccountReject::Ended(EndReason::UserStopped))
    );
    assert!(!s.end_session(&a.session_id));
}

#[test]
fn key_rotation_accepts_new_kid_and_keeps_live_sessions() {
    let s = store();
    let o = s.redeem(&sign(&claims()), now()).unwrap();
    let mut t = trust();
    t.keys.clear();
    t.keys.insert("k2".to_owned(), key(2).verifying_key());
    s.set_trust(t);
    assert!(s
        .authorize_publish(&o.session_token, "phone-cam", now())
        .is_ok());
    assert_eq!(
        s.verify(&with(|c| c["jti"] = "grt_x".into()), now()).err(),
        Some(AccountReject::Forbidden),
        "old kid no longer trusted"
    );
    let mut h = header();
    h["kid"] = "k2".into();
    let g = sign_with(&h, &with_claims(|c| c["jti"] = "grt_y".into()), &key(2));
    assert!(s.redeem(&g, now()).is_ok());
}

fn with_claims(f: impl FnOnce(&mut serde_json::Value)) -> serde_json::Value {
    let mut c = claims();
    f(&mut c);
    c
}

fn play(publishing: Option<&str>, jti: &str) -> String {
    with(|c| {
        c["obj"] = "return-1".into();
        c["ops"] = serde_json::json!(["play_return"]);
        c["jti"] = jti.into();
        if let Some(p) = publishing {
            c["pub"] = p.into();
        }
    })
}

#[test]
fn play_return_refused_when_it_includes_the_publisher() {
    let s = store();
    s.set_return_excludes(Arc::new(|id: &str| {
        (id == "return-1").then(|| vec!["someone-else".to_owned()])
    }));
    assert_eq!(
        s.redeem(&play(Some("phone-cam"), "p1"), now()).err(),
        Some(AccountReject::Forbidden)
    );
    // Programme audio chosen explicitly.
    assert!(s.redeem(&play(Some("programme"), "p2"), now()).is_ok());
}

#[test]
fn play_return_checks_the_installations_live_mic_session() {
    let s = store();
    s.set_return_excludes(Arc::new(|_: &str| Some(vec!["other".to_owned()])));
    // This installation is publishing mic on phone-cam right now.
    s.redeem(&sign(&claims()), now()).unwrap();
    assert_eq!(
        s.redeem(&play(None, "p3"), now()).err(),
        Some(AccountReject::Forbidden)
    );
}

#[test]
fn play_return_unknown_excludes_refuses_when_publishing() {
    let s = store();
    assert_eq!(
        s.redeem(&play(Some("phone-cam"), "p4"), now()).err(),
        Some(AccountReject::Forbidden)
    );
}

#[test]
fn play_return_admitted_when_excluded() {
    let s = store();
    s.set_return_excludes(Arc::new(|_: &str| Some(vec!["phone-cam".to_owned()])));
    let o = s.redeem(&play(Some("phone-cam"), "p5"), now()).unwrap();
    assert_eq!(o.excludes, Some(vec!["phone-cam".to_owned()]));
    let a = s
        .authorize_play(&o.session_token, "return-1", now())
        .unwrap();
    assert_eq!(a.output_id, "return-1");
    assert_eq!(
        s.authorize_play(&o.session_token, "return-2", now()).err(),
        Some(AccountReject::Forbidden)
    );
    assert_eq!(
        s.authorize_publish(&o.session_token, "return-1", now())
            .err(),
        Some(AccountReject::Forbidden)
    );
}

#[test]
fn parse_keys_rejects_bad_input() {
    assert!(GrantTrust::parse_keys("").is_err());
    assert!(GrantTrust::parse_keys("nokid").is_err());
    assert!(GrantTrust::parse_keys("k:!!!").is_err());
    assert!(GrantTrust::parse_keys("k:AAAA").is_err());
    let pk = URL_SAFE_NO_PAD.encode(key(1).verifying_key().to_bytes());
    let keys = GrantTrust::parse_keys(&format!("k1:{pk}, k2:{pk}")).unwrap();
    assert_eq!(keys.len(), 2);
}

#[test]
fn session_bound_is_enforced() {
    let s = store();
    for i in 0..MAX_SESSIONS {
        s.redeem(
            &with(|c| {
                c["jti"] = format!("g{i}").into();
                c["obj"] = format!("cam-{i}").into();
            }),
            now(),
        )
        .unwrap();
    }
    assert_eq!(
        s.redeem(&with(|c| c["jti"] = "overflow".into()), now())
            .err(),
        Some(AccountReject::Unavailable)
    );
}

fn counter() -> (Arc<std::sync::Mutex<Vec<EndReason>>>, Closer) {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let s2 = seen.clone();
    (seen, Box::new(move |r| s2.lock().unwrap().push(r)))
}

#[test]
fn revoke_reasons_reach_closers_and_later_calls() {
    for (backend, reason, slug) in [
        ("explicit", EndReason::UserStopped, "user-stopped"),
        ("explicit-self", EndReason::UserStopped, "user-stopped"),
        ("explicit-other", EndReason::Revoked, "revoked"),
        (
            "membership-ended",
            EndReason::MemberRemoved,
            "member-removed",
        ),
        (
            "engine-unbound",
            EndReason::EngineUnlinked,
            "engine-unlinked",
        ),
        (
            "organisation-ended",
            EndReason::OrganisationEnded,
            "organisation-ended",
        ),
        ("account-ended", EndReason::AccountEnded, "account-ended"),
        ("something-new", EndReason::Ended, "session-ended"),
    ] {
        let s = store();
        let o = s.redeem(&sign(&claims()), now()).unwrap();
        let (seen, closer) = counter();
        s.bind_session(&o.session_id, SessionTransport::Moq, closer);
        let r = EndReason::from_backend(backend);
        assert_eq!(r, reason);
        assert_eq!(
            s.revoke_grants(&[rv("grt_1", r)], now()).map(|o| o.ended),
            Ok(1)
        );
        assert_eq!(*seen.lock().unwrap(), vec![reason]);
        assert_eq!(
            s.authorize_publish(&o.session_token, "phone-cam", now())
                .err(),
            Some(AccountReject::Ended(reason))
        );
        assert_eq!(reason.slug(), slug);
    }
}

#[test]
fn operator_end_and_user_stop_carry_their_reasons() {
    let s = store();
    let a = s.redeem(&sign(&claims()), now()).unwrap();
    let (seen, closer) = counter();
    s.bind_session(&a.session_id, SessionTransport::WebRtc, closer);
    assert!(s.end_session(&a.session_id));
    assert_eq!(*seen.lock().unwrap(), vec![EndReason::OperatorEnded]);
    assert_eq!(
        s.authorize_publish(&a.session_token, "phone-cam", now())
            .err(),
        Some(AccountReject::Ended(EndReason::OperatorEnded))
    );
}

#[test]
fn a_new_publish_grant_for_the_object_takes_it_over() {
    let s = store();
    let a = s.redeem(&sign(&claims()), now()).unwrap();
    let (seen, closer) = counter();
    s.bind_session(&a.session_id, SessionTransport::Moq, closer);
    let b = s
        .redeem(&with(|c| c["jti"] = "grt_new".into()), now())
        .unwrap();
    assert_eq!(*seen.lock().unwrap(), vec![EndReason::TakenOver]);
    assert_eq!(
        s.authorize_publish(&a.session_token, "phone-cam", now())
            .err(),
        Some(AccountReject::Ended(EndReason::TakenOver))
    );
    assert!(s
        .authorize_publish(&b.session_token, "phone-cam", now())
        .is_ok());
}

#[test]
fn replacing_a_leg_says_so_and_keeps_the_session() {
    let s = store();
    let o = s.redeem(&sign(&claims()), now()).unwrap();
    let (moq_seen, moq) = counter();
    s.bind_session(&o.session_id, SessionTransport::Moq, moq);
    let (_, rtc) = counter();
    s.bind_session(&o.session_id, SessionTransport::WebRtc, rtc);
    assert_eq!(*moq_seen.lock().unwrap(), vec![EndReason::LegReplaced]);
    assert!(s
        .authorize_publish(&o.session_token, "phone-cam", now())
        .is_ok());
}

#[test]
fn redial_grace_is_monotonic_and_reserves_the_session() {
    let s = store();
    let o = s.redeem(&sign(&claims()), now()).unwrap();
    let (_, closer) = counter();
    s.bind_session(&o.session_id, SessionTransport::Moq, closer);
    s.leg_closed(&o.session_id, SessionTransport::Moq);
    let t0 = Instant::now();
    // A wall clock jumping a day (or back) does nothing; only monotonic time counts.
    assert_eq!(s.sweep_at(from_unix(NOW + 86_400), t0), 0);
    assert_eq!(s.sweep_at(from_unix(NOW - 86_400), t0), 0);
    assert_eq!(
        s.sweep_at(
            now(),
            t0 + REDIAL_GRACE.saturating_sub(Duration::from_secs(1))
        ),
        0
    );
    // Redial inside the grace with the same token re-attaches.
    assert!(s
        .authorize_publish(&o.session_token, "phone-cam", now())
        .is_ok());
    let (_, again) = counter();
    assert!(s.bind_session(&o.session_id, SessionTransport::WebRtc, again));
    assert_eq!(s.sweep_at(now(), t0 + REDIAL_GRACE * 3), 0, "attached");
    // Away again past the grace: ends with GraceElapsed.
    s.leg_closed(&o.session_id, SessionTransport::WebRtc);
    assert_eq!(s.sweep_at(now(), Instant::now() + REDIAL_GRACE), 1);
    assert_eq!(
        s.authorize_publish(&o.session_token, "phone-cam", now())
            .err(),
        Some(AccountReject::Ended(EndReason::GraceElapsed))
    );
}

#[test]
fn a_never_attached_session_has_the_grace_too() {
    let s = store();
    s.redeem(&sign(&claims()), now()).unwrap();
    assert_eq!(s.sweep_at(now(), Instant::now() + REDIAL_GRACE), 1);
}

#[test]
fn no_new_session_until_the_revoke_sync_is_final_running_ones_continue() {
    let s = store();
    let o = s.redeem(&sign(&claims()), now()).unwrap();
    s.uplink_connecting();
    assert_eq!(
        s.redeem(
            &with(|c| {
                c["jti"] = "grt_wait".into();
                c["obj"] = "cam-2".into();
            }),
            now()
        )
        .err(),
        Some(AccountReject::Unavailable)
    );
    assert!(s
        .authorize_publish(&o.session_token, "phone-cam", now())
        .is_ok());
    s.revoke_sync_complete(now());
    assert!(s
        .redeem(
            &with(|c| {
                c["jti"] = "grt_wait".into();
                c["obj"] = "cam-2".into();
            }),
            now()
        )
        .is_ok());
}

#[test]
fn authorisation_refreshed_tracks_the_backend_and_never_ends_sessions() {
    let s = store();
    let o = s.redeem(&sign(&claims()), now()).unwrap();
    assert!(!s.authorisation_refreshed(now()));
    s.revoke_sync_complete(now());
    assert!(s.authorisation_refreshed(now() + Duration::from_secs(60)));
    let stale = now() + REFRESH_STALE;
    assert!(!s.authorisation_refreshed(stale));
    // A wall clock set back before the refresh reads as fresh (indicator only).
    assert!(s.authorisation_refreshed(now() - Duration::from_secs(3600)));
    assert!(s
        .authorize_publish(&o.session_token, "phone-cam", stale)
        .is_ok());
    s.confirm_refreshed(stale);
    assert!(s.authorisation_refreshed(stale));
}

#[test]
fn sessions_and_revokes_survive_a_restart_with_hashes_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("account-sessions.json");
    let s = AccountGrants::persistent(trust(), path.clone()).unwrap();
    assert_eq!(
        s.redeem(&sign(&claims()), now()).err(),
        Some(AccountReject::Unavailable),
        "a fresh engine waits for its first revoke sync"
    );
    s.revoke_sync_complete(now());
    let live = s.redeem(&sign(&claims()), now()).unwrap();
    let gone = s
        .redeem(
            &with(|c| {
                c["jti"] = "grt_gone".into();
                c["obj"] = "cam-2".into();
            }),
            now(),
        )
        .unwrap();
    assert_eq!(
        s.revoke_grants(&[rv("grt_gone", EndReason::MemberRemoved)], now())
            .map(|o| o.ended),
        Ok(1)
    );
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains(&live.session_token[SESSION_PREFIX.len()..]));
    assert!(!text.contains(&gone.session_token[SESSION_PREFIX.len()..]));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o077,
            0
        );
    }
    drop(s);
    // Restart: no backend yet. Redial works with the same token, after endsAt too.
    let r = AccountGrants::persistent(trust(), path.clone()).unwrap();
    let later = from_unix(NOW + 20 * 3600);
    let a = r
        .authorize_publish(&live.session_token, "phone-cam", later)
        .unwrap();
    assert_eq!(a.grant_id, live.session_id);
    assert_eq!(
        r.authorize_publish(&gone.session_token, "cam-2", now())
            .err(),
        Some(AccountReject::Ended(EndReason::MemberRemoved))
    );
    // The grant is still single use, and still refused when revoked.
    r.revoke_sync_complete(now());
    assert_eq!(
        r.redeem(&sign(&claims()), now()).err(),
        Some(AccountReject::Forbidden)
    );
    // The restarted session is detached: its grace runs from the restart.
    assert_eq!(r.sweep_at(now(), Instant::now() + REDIAL_GRACE), 1);
}

/// Was `a_corrupt_store_refuses_to_start`: decision D1 replaced "refuse to
/// start" (grants OFF for every phone until an operator deletes the file)
/// with keep-aside plus a strict, untrusting start. What stays: a damaged
/// store never silently restores sessions and never redeems on trust.
#[test]
fn a_corrupt_store_starts_untrusting_and_keeps_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("account-sessions.json");
    std::fs::write(&path, "{not json").unwrap();
    let r = AccountGrants::persistent(trust(), path.clone()).unwrap();
    assert!(r.sessions().is_empty());
    assert_eq!(r.store_status().restored_from, StoreSource::Empty);
    assert!(!path.exists(), "moved aside, not overwritten");
    assert_eq!(
        r.redeem(&sign(&claims()), now()).err(),
        Some(AccountReject::Unavailable)
    );
}

#[test]
fn a_backend_that_never_finishes_the_sync_delays_new_sessions_for_sync_wait_only() {
    let s = store();
    let t0 = Instant::now();
    s.uplink_connecting_at(t0);
    let grant = |jti: &str| {
        with(|c| {
            c["jti"] = jti.into();
        })
    };
    // Inside the bound: refused (the route answers 503 with Retry-After).
    assert_eq!(
        s.redeem_at(
            &grant("grt_w1"),
            now(),
            t0 + SYNC_WAIT.saturating_sub(Duration::from_secs(1))
        )
        .err(),
        Some(AccountReject::Unavailable)
    );
    // Past it: admitted (degraded); the operator view says "not refreshed".
    assert!(s.redeem_at(&grant("grt_w2"), now(), t0 + SYNC_WAIT).is_ok());
    assert!(!s.authorisation_refreshed(now()));
    // A sync that finally lands still ends what it revokes.
    assert_eq!(
        s.revoke_grants(
            &[Revoke {
                grant_id: "grt_w2".to_owned(),
                reason: EndReason::MemberRemoved,
            }],
            now()
        )
        .map(|o| o.ended),
        Ok(1)
    );
}

#[test]
fn every_reconnect_restarts_the_sync_wait() {
    let s = store();
    let t0 = Instant::now();
    s.uplink_connecting_at(t0);
    let later = t0 + SYNC_WAIT * 3;
    s.uplink_connecting_at(later);
    assert_eq!(
        s.redeem_at(
            &with(|c| {
                c["jti"] = "grt_w3".into();
            }),
            now(),
            later + Duration::from_secs(1)
        )
        .err(),
        Some(AccountReject::Unavailable)
    );
}

/// Review finding 3: a revoke the store cannot remember (its bounded memory is
/// full) is never reported as applied, so the uplink does not acknowledge it
/// and the backend resends; a running session it names is still ended.
#[test]
fn a_revoke_beyond_the_memory_bound_is_not_reported_applied_but_still_ends_sessions() {
    let s = store();
    let o = s.redeem(&sign(&claims()), now()).unwrap();
    let filler: Vec<Revoke> = (0..MAX_REMEMBERED)
        .map(|i| rv(&format!("grt_fill_{i}"), EndReason::UserStopped))
        .collect();
    let applied = s.revoke_grants(&filler, now()).unwrap();
    assert_eq!(applied.stored.len(), MAX_REMEMBERED);
    let applied = s
        .revoke_grants(
            &[
                rv("grt_1", EndReason::MemberRemoved),
                rv("grt_never_seen", EndReason::MemberRemoved),
                rv("grt_fill_0", EndReason::UserStopped),
            ],
            now(),
        )
        .unwrap();
    assert_eq!(applied.ended, 1, "the live session still ends");
    assert_eq!(
        applied.stored,
        vec!["grt_fill_0".to_owned()],
        "only an id already remembered counts as stored"
    );
    assert_eq!(
        s.authorize_publish(&o.session_token, "phone-cam", now())
            .err(),
        Some(AccountReject::Ended(EndReason::MemberRemoved))
    );
    // Once memory frees (the old revokes age out), the resend is stored.
    let later = now() + MAX_SESSION + Duration::from_secs(1);
    let applied = s
        .revoke_grants(&[rv("grt_never_seen", EndReason::MemberRemoved)], later)
        .unwrap();
    assert_eq!(applied.stored, vec!["grt_never_seen".to_owned()]);
}

/// Review finding 1: a play admitted before this installation published (no
/// self-hearing then) is ended `return-would-echo` the moment the mic publish
/// is admitted, before its leg exists; the publish itself is untouched.
#[test]
fn a_mic_publish_after_the_play_ends_only_the_echoing_play() {
    let s = store();
    s.set_return_excludes(Arc::new(|_: &str| Some(vec!["other".to_owned()])));
    let p = s.redeem(&play(None, "p_echo"), now()).unwrap();
    let closed = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&closed);
    assert!(s.bind_session(
        &p.session_id,
        SessionTransport::WebRtc,
        Box::new(move |r| seen.lock().unwrap().push(r)),
    ));
    let m = s.redeem(&sign(&claims()), now()).unwrap();
    assert_eq!(*closed.lock().unwrap(), vec![EndReason::ReturnWouldEcho]);
    assert_eq!(
        s.authorize_play(&p.session_token, "return-1", now()).err(),
        Some(AccountReject::Ended(EndReason::ReturnWouldEcho))
    );
    assert!(s
        .authorize_publish(&m.session_token, "phone-cam", now())
        .is_ok());
    assert_eq!(EndReason::ReturnWouldEcho.slug(), "return-would-echo");
}

/// Review finding 1: the check is re-run on every play admission and when the
/// excludes lookup is replaced (each config the engine starts with, restored
/// sessions included), not only at redeem.
#[test]
fn a_changed_return_exclude_ends_the_play_on_reload_and_play_admission() {
    let s = store();
    s.set_return_excludes(Arc::new(|_: &str| Some(vec!["phone-cam".to_owned()])));
    let m = s.redeem(&sign(&claims()), now()).unwrap();
    let p = s.redeem(&play(Some("phone-cam"), "p_ok"), now()).unwrap();
    assert!(s
        .authorize_play(&p.session_token, "return-1", now())
        .is_ok());
    let q = s.redeem(&play(Some("programme"), "p_prog"), now()).unwrap();
    // The return no longer leaves the phone out.
    s.set_return_excludes(Arc::new(|_: &str| Some(vec!["other".to_owned()])));
    assert_eq!(
        s.authorize_play(&p.session_token, "return-1", now()).err(),
        Some(AccountReject::Ended(EndReason::ReturnWouldEcho))
    );
    assert!(
        s.authorize_play(&q.session_token, "return-1", now())
            .is_ok(),
        "programme audio chosen explicitly stays"
    );
    assert!(s
        .authorize_publish(&m.session_token, "phone-cam", now())
        .is_ok());
}

/// Review finding 1: restored sessions are re-checked against the lookup of the
/// config the engine starts with.
#[test]
fn a_restored_echoing_play_is_ended_when_the_lookup_is_installed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("account-sessions.json");
    let s = AccountGrants::persistent(trust(), path.clone()).unwrap();
    s.revoke_sync_complete(now());
    s.set_return_excludes(Arc::new(|_: &str| Some(vec!["phone-cam".to_owned()])));
    s.redeem(&sign(&claims()), now()).unwrap();
    let p = s.redeem(&play(Some("phone-cam"), "p_rest"), now()).unwrap();
    drop(s);
    let r = AccountGrants::persistent(trust(), path).unwrap();
    r.set_return_excludes(Arc::new(|_: &str| Some(vec!["other".to_owned()])));
    assert_eq!(
        r.authorize_play(&p.session_token, "return-1", now()).err(),
        Some(AccountReject::Ended(EndReason::ReturnWouldEcho))
    );
}

/// Review finding 2: a leg whose transport died on its own (ICE death, idle
/// reap, `MoQ` lease expiry) is dropped by the sweep exactly once, without
/// firing its closer, and starts the redial grace.
#[test]
fn a_dead_leg_is_dropped_once_by_the_sweep_and_starts_the_grace() {
    let s = store();
    let o = s.redeem(&sign(&claims()), now()).unwrap();
    let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let probe = Arc::clone(&alive);
    let (fired, closer) = counter();
    assert!(s.bind_leg(
        &o.session_id,
        SessionTransport::WebRtc,
        "whip-1",
        Arc::new(move || probe.load(Ordering::SeqCst)),
        closer,
    ));
    let t0 = Instant::now();
    assert_eq!(
        s.sweep_at(now(), t0 + REDIAL_GRACE * 2),
        0,
        "alive: attached"
    );
    alive.store(false, Ordering::SeqCst);
    assert_eq!(s.sweep_at(now(), t0), 0, "dropped; the grace starts now");
    assert!(fired.lock().unwrap().is_empty(), "a dead leg is not fired");
    assert!(!s.sessions()[0].connected);
    assert_eq!(s.sweep_at(now(), Instant::now() + REDIAL_GRACE), 1);
}

/// Review finding 2: the client's DELETE removes exactly its own leg (by the
/// transport's session id), never a newer make-before-break leg, and the
/// later sweep does not count it again.
#[test]
fn a_deleted_leg_is_closed_by_key_and_only_once() {
    let s = store();
    let o = s.redeem(&sign(&claims()), now()).unwrap();
    let (old_fired, old) = counter();
    let (new_fired, new) = counter();
    assert!(s.bind_leg(
        &o.session_id,
        SessionTransport::WebRtc,
        "whip-old",
        Arc::new(|| false),
        old
    ));
    assert!(s.bind_leg(
        &o.session_id,
        SessionTransport::WebRtc,
        "whip-new",
        Arc::new(|| true),
        new
    ));
    // The app DELETEs the NEWER leg (the old one is already dead but not yet
    // swept): the old leg must not stand in for it.
    assert!(s.leg_gone(&o.session_id, "whip-new"));
    assert!(!s.leg_gone(&o.session_id, "whip-new"), "exactly once");
    assert_eq!(s.sweep_at(now(), Instant::now()), 0);
    assert!(!s.sessions()[0].connected, "both legs gone: detached");
    assert!(
        !s.leg_gone(&o.session_id, "whip-old"),
        "the sweep already dropped it"
    );
    assert!(old_fired.lock().unwrap().is_empty());
    assert!(new_fired.lock().unwrap().is_empty());
}

/// Decision D1: a damaged store is kept aside (never overwritten), the last
/// good generation is restored, and the engine says so.
#[test]
fn a_damaged_store_is_kept_and_the_previous_generation_restored() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("account-sessions.json");
    let s = AccountGrants::persistent(trust(), path.clone()).unwrap();
    s.revoke_sync_complete(now());
    let first = s.redeem(&sign(&claims()), now()).unwrap();
    // A second write moves the first generation to `.prev`.
    let second = s.redeem(&play(Some("programme"), "p_gen2"), now()).unwrap();
    drop(s);
    std::fs::write(&path, "{not json").unwrap();
    let r = AccountGrants::persistent(trust(), path.clone()).unwrap();
    let status = r.store_status();
    assert_eq!(status.restored_from, StoreSource::Previous);
    let kept = status.damaged_copy.expect("the damaged file is kept");
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), "{not json");
    assert!(kept.starts_with(dir.path()));
    // The previous generation (before the second redeem) is back: the phone
    // with the first session redials with its token; the second is unknown.
    assert!(r
        .authorize_publish(&first.session_token, "phone-cam", now())
        .is_ok());
    assert_eq!(
        r.authorize_play(&second.session_token, "return-1", now())
            .err(),
        Some(AccountReject::Unauthorized)
    );
}

/// Decision D1: with both generations unreadable the engine starts empty,
/// says so loudly, and redeems nothing until a full revoke sync (no timeout).
#[test]
fn with_no_readable_generation_the_store_starts_empty_and_waits_for_a_full_sync() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("account-sessions.json");
    std::fs::write(&path, "{not json").unwrap();
    std::fs::write(dir.path().join("account-sessions.json.prev"), "garbage").unwrap();
    let r = AccountGrants::persistent(trust(), path).unwrap();
    let status = r.store_status();
    assert_eq!(status.restored_from, StoreSource::Empty);
    assert!(status.damaged_copy.is_some());
    assert!(r.sessions().is_empty());
    let t0 = Instant::now();
    assert_eq!(
        r.redeem_at(&sign(&claims()), now(), t0 + SYNC_WAIT * 10)
            .err(),
        Some(AccountReject::Unavailable),
        "no SYNC_WAIT timeout after a lost store"
    );
    r.revoke_sync_complete(now());
    assert!(r.redeem_at(&sign(&claims()), now(), t0).is_ok());
}

/// Decision D3: the backend's clock (its HTTP `Date`) against ours; more than
/// [`CLOCK_SKEW_WARN`] apart is flagged for the operator.
#[test]
fn clock_skew_is_measured_and_flagged_beyond_thirty_seconds() {
    let s = store();
    assert_eq!(s.clock_skew(), None);
    let server = parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT").unwrap();
    assert_eq!(server, from_unix(784_111_777));
    s.note_backend_time(server, server + Duration::from_secs(12));
    assert_eq!(
        s.clock_skew(),
        Some(ClockSkew {
            seconds: 12,
            warning: false
        })
    );
    s.note_backend_time(server, server - Duration::from_secs(45));
    assert_eq!(
        s.clock_skew(),
        Some(ClockSkew {
            seconds: -45,
            warning: true
        })
    );
    assert!(parse_http_date("not a date").is_none());
    assert!(parse_http_date(&"x".repeat(200)).is_none());
}
