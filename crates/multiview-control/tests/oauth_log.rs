//! What browser sign-in (#1072) logs. The only test in this binary: a test
//! running beside it without a subscriber could make `tracing` cache a log
//! point as disabled, and the capture would miss it.
#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[allow(dead_code)] // reason: shared with `tests/oauth`, which uses all of it.
#[path = "oauth/fixture.rs"]
mod fixture;
mod support;

use fixture::{authorize, fixture, submit, Tokens, STATE, VERIFIER};

/// Everything logged at TRACE through a sign-in, a refresh, a replay and a
/// wrong key holds no key, code, token, verifier or state.
#[tokio::test]
async fn nothing_secret_is_logged_at_any_level() {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);
    impl Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    let _capturing = tracing::subscriber::set_default(subscriber);

    // Prove the capture before relying on it: every level, from this crate's
    // targets, also after an await.
    let captured = || String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    tokio::task::yield_now().await;
    tracing::error!(target: "multiview_control::oauth", "probe-error");
    tracing::warn!(target: "multiview_control::oauth", "probe-warn");
    tracing::info!(target: "multiview_control::oauth", "probe-info");
    tracing::debug!(target: "multiview_control::oauth", "probe-debug");
    tracing::trace!(target: "multiview_control::oauth", "probe-trace");
    for level in ["error", "warn", "info", "debug", "trace"] {
        let probe = format!("probe-{level}");
        assert!(captured().contains(&probe), "{level} is not captured");
    }

    let f = fixture();
    let id = f.open(&[]).await;
    let wrong = f
        .send(submit(&id, &[("key", Some("operator-key.WRONGKEY"))]))
        .await;
    let id = wrong.request_id();
    let (_, query) = f.send(submit(&id, &[])).await.sent_to();
    let first = Tokens::of(&f.exchange(&query["code"], &[]).await);
    let second = Tokens::of(&f.refresh(&first.refresh, &[]).await);
    f.refresh(&second.refresh, &[]).await;
    f.refresh(&first.refresh, &[]).await;
    f.send(authorize(&[("resource", None)])).await;

    // A registered app: its secret, right and wrong, in both places.
    let admin = support::post_json(
        "/api/v1/registered-apps",
        support::ADMIN_TOKEN,
        &serde_json::json!({"app":"home_assistant"}),
    );
    let added = f.send(admin).await.json();
    let (app, secret) = (
        added["client_id"].as_str().unwrap(),
        added["client_secret"].as_str().unwrap(),
    );
    let mine = [
        ("client_id", Some(app)),
        (
            "redirect_uri",
            Some("https://my.home-assistant.io/redirect/oauth"),
        ),
    ];
    let id = f.open(&mine).await;
    let (_, registered) = f.send(submit(&id, &[])).await.sent_to();
    let wrong = [mine[0], mine[1], ("client_secret", Some("WRONGSECRET"))];
    f.exchange(&registered["code"], &wrong).await;
    let right = [mine[0], mine[1], ("client_secret", Some(secret))];
    let third = Tokens::of(&f.exchange(&registered["code"], &right).await);
    let path = format!("/api/v1/registered-apps/{app}");
    f.send(support::delete_if_match(&path, support::ADMIN_TOKEN, None))
        .await;

    let text = captured();
    // The server's own lines for each step, so an empty run cannot pass.
    for line in [
        "MCP sign-in: key not accepted",
        "MCP sign-in approved",
        "connected app ended",
        "MCP sign-in refused",
        "MCP sign-in: wrong client secret",
        "registered app added",
        "registered app removed",
    ] {
        assert!(text.contains(line), "{line:?} was not captured");
    }
    for secret in [
        "WRONGKEY",
        "WRONGSECRET",
        "operator-secret",
        "admin-secret",
        secret,
        &registered["code"],
        &third.access,
        &third.refresh,
        &id,
        &query["code"],
        &first.access,
        &first.refresh,
        &second.access,
        &second.refresh,
        VERIFIER,
        STATE,
    ] {
        assert!(!text.contains(secret), "{secret} was logged");
    }
}
