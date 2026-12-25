//! Browser sign-in for MCP clients (#1072) shares the front-door runtime with
//! HLS and the API. A disk that hangs under the connected-app store must not
//! take those down (invariant 10): with every save blocked and 600 anonymous
//! token requests at once, the door still answers a playlist and an API read,
//! over TCP and HTTP/3, within 2 s; and it recovers when the disk does.
//!
//! The real wiring (`bind_and_serve_with_moq`) on a static certificate. The
//! save is blocked through multiview-control's `_test-seams` hook.
//!
//! Linux only: each caller has its own loopback address in 127.1.0.0/16, and
//! macOS has only 127.0.0.1.
#![cfg(all(feature = "tls", feature = "catalogue", target_os = "linux"))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[allow(dead_code)] // reason: shared with `oauth_door`, which uses all of it.
#[path = "support/oauth_run.rs"]
mod oauth_run;

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use multiview_control::oauth::client::{Fetcher, Unverified};
use multiview_control::oauth::service::{SystemClock, ADMIN_QUEUED, MAX_QUEUED};
use multiview_control::oauth::{self, OAuth};
use oauth_run::{client_from, Run};

const SECRET: &str = "isolation-test-secret";
const CLIENT: &str = "https://app.example/client.json";
const REDIRECT: &str = "https://app.example/cb";
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
const ORIGIN: &str = "https://door.example.org";
const FLOOD: usize = 600;
const LIMIT: Duration = Duration::from_secs(2);

struct Document;
impl Fetcher for Document {
    fn fetch<'a>(
        &'a self,
        _: &'a reqwest::Url,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Unverified>> + Send + 'a>> {
        let body = format!(
            r#"{{"client_id":"{CLIENT}","client_name":"App","redirect_uris":["{REDIRECT}"],"token_endpoint_auth_method":"none"}}"#
        );
        Box::pin(async move { Ok(body.into_bytes()) })
    }
}

fn form(pairs: &[(&str, &str)]) -> String {
    let mut url = reqwest::Url::parse("http://x/").unwrap();
    url.query_pairs_mut().extend_pairs(pairs);
    url.query().unwrap().to_owned()
}

fn post(client: &reqwest::Client, url: String, pairs: &[(&str, &str)]) -> reqwest::RequestBuilder {
    client
        .post(url)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(form(pairs))
}

/// The value after `"name":"` in a JSON answer.
fn field(json: &str, name: &str) -> String {
    let (_, rest) = json.split_once(&format!("\"{name}\":\"")).unwrap();
    rest.split('"').next().unwrap().to_owned()
}

/// Connect an app in the run's own store, before the run starts: the running
/// server only reads client documents from the internet. Returns its refresh
/// token.
async fn connect_app(dir: &Path) -> String {
    let store = dir.join(".multiview/oauth");
    let table = oauth::load(&store).unwrap();
    let pepper = table.pepper().clone();
    let (keys, _) =
        multiview_control::auth::provision_admin_keys_with(Some(SECRET.to_owned()), Some(pepper));
    let keys = Arc::new(keys);
    let clock = Arc::new(SystemClock::default());
    let (service, _) = OAuth::start(store, table, keys.clone(), Arc::new(Document), clock).unwrap();
    let network =
        r#"{"network":{"mode":"direct","public_host":"door.example.org","https_port":443}}"#;
    let state = multiview_control::AppState::new(
        Arc::new(multiview_engine::EnginePublisher::new(8)),
        multiview_control::command_bus(1).0,
        Arc::new(multiview_control::InMemoryRepository::new()),
        keys,
    )
    .with_base_document(serde_json::from_str(network).unwrap())
    .with_oauth(service);
    let app = multiview_control::router_with(state, multiview_control::Surface::FrontDoor);
    let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(multiview_control::serve_router(listener, app, async {
        let _ = stopped.await;
    }));

    let http = client_from(None);
    let resource = format!("{ORIGIN}/mcp");
    let query = form(&[
        ("response_type", "code"),
        ("client_id", CLIENT),
        ("redirect_uri", REDIRECT),
        ("code_challenge", CHALLENGE),
        ("code_challenge_method", "S256"),
        ("resource", &resource),
    ]);
    let page = http.get(format!("{base}/oauth/authorize?{query}")).send();
    let page = page.await.unwrap().text().await.unwrap();
    let (_, id) = page.split_once("name=\"request\" value=\"").unwrap();
    let id = id.split('"').next().unwrap();
    let key = format!("admin.{SECRET}");
    let answer = post(
        &http,
        format!("{base}/oauth/authorize"),
        &[
            ("request", id),
            ("key", &key),
            ("access", "view"),
            ("action", "connect"),
        ],
    )
    .header("origin", ORIGIN)
    .send()
    .await
    .unwrap();
    let to = answer.headers()["location"].to_str().unwrap().to_owned();
    let to = reqwest::Url::parse(&to).unwrap();
    let code = to.query_pairs().find(|(k, _)| k == "code").unwrap().1;
    let tokens = post(
        &http,
        format!("{base}/oauth/token"),
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("client_id", CLIENT),
            ("redirect_uri", REDIRECT),
            ("code_verifier", VERIFIER),
            ("resource", &resource),
        ],
    );
    let tokens = tokens.send().await.unwrap().text().await.unwrap();
    let _ = stop.send(());
    let _ = server.await;
    field(&tokens, "refresh_token")
}

/// Blocks every save until released; also released when a check fails.
struct Stall(Arc<(Mutex<bool>, Condvar)>);

impl Stall {
    fn on(oauth: &OAuth) -> Self {
        let gate = Arc::new((Mutex::new(true), Condvar::new()));
        let hook = Arc::clone(&gate);
        oauth.set_save_hook(Arc::new(move || {
            let mut held = hook.0.lock().unwrap();
            while *held {
                held = hook.1.wait(held).unwrap();
            }
        }));
        Self(gate)
    }

    fn release(&self) {
        *self.0 .0.lock().unwrap() = false;
        self.0 .1.notify_all();
    }
}

impl Drop for Stall {
    fn drop(&mut self) {
        self.release();
    }
}

async fn until(what: &str, done: impl Fn() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < Duration::from_secs(20), "{what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hanging_disk_under_sign_in_leaves_the_door_working() {
    std::env::set_var("MULTIVIEW_CONTROL_TOKEN", SECRET);
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let refresh = connect_app(&dir).await;
    let run = Run::start(&dir, false).await;
    let service = Arc::clone(run.state.oauth.as_ref().expect("sign-in is on"));
    assert_eq!(service.grants().len(), 1, "the app survived into the run");
    let playlist = run.write_playlist();
    let port = run.door.port();
    let resource = format!("{ORIGIN}:{port}/mcp");

    let stall = Stall::on(&service);
    // One loopback address per caller, so that no per-address limit helps.
    let callers: Vec<_> = (0..FLOOD)
        .map(|n| {
            let (block, host) = (u8::try_from(n / 250), u8::try_from(n % 250 + 1));
            let address = Ipv4Addr::new(127, 1, block.unwrap(), host.unwrap());
            client_from(Some(IpAddr::V4(address)))
        })
        .collect();
    let start = Arc::new(tokio::sync::Barrier::new(FLOOD + 1));
    let flood: Vec<_> = callers
        .into_iter()
        .map(|http| {
            let start = Arc::clone(&start);
            let request = post(
                &http,
                format!("https://127.0.0.1:{port}/oauth/token"),
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", &refresh),
                    ("client_id", CLIENT),
                    ("resource", &resource),
                ],
            )
            .timeout(Duration::from_secs(60));
            tokio::spawn(async move {
                start.wait().await;
                let answer = request.send().await.unwrap();
                let status = answer.status().as_u16();
                (status, answer.headers().contains_key("retry-after"))
            })
        })
        .collect();
    start.wait().await;
    until("the queue fills", || service.queued() == MAX_QUEUED).await;

    // The door works while the flood is on it and while the queue is full.
    let door = run.door_url();
    let mut slowest = Duration::ZERO;
    for round in 0..20 {
        for path in [playlist.as_str(), "/api/v1/auth/status"] {
            let started = Instant::now();
            let tcp = tokio::time::timeout(LIMIT, oauth_run::status(&door, path)).await;
            assert_eq!(tcp, Ok(200), "round {round}: TCP {path}");
            slowest = slowest.max(started.elapsed());
            let started = Instant::now();
            let h3 = tokio::time::timeout(LIMIT, run.h3_status(path)).await;
            assert_eq!(h3, Ok(200), "round {round}: HTTP/3 {path}");
            slowest = slowest.max(started.elapsed());
        }
        assert!(service.queued() <= MAX_QUEUED + ADMIN_QUEUED);
    }
    println!("slowest answer during the stall: {slowest:?}");
    // Everybody without a place was answered at once, not held.
    until("the rest is answered", || {
        flood.iter().filter(|call| call.is_finished()).count() == FLOOD - MAX_QUEUED
    })
    .await;

    stall.release();
    let mut served = 0;
    for call in flood {
        match call.await.unwrap() {
            (200, _) => served += 1,
            (503, true) => {}
            other => panic!("unexpected answer {other:?}"),
        }
    }
    assert_eq!(served, MAX_QUEUED);
    until("the queue empties", || service.queued() == 0).await;

    let stored = || oauth::load(&dir.join(".multiview/oauth")).unwrap();
    let (memory, file) = (service.grants(), stored());
    let ids = |grants: &[oauth::table::Grant]| {
        let seen = |g: &oauth::table::Grant| (g.id, g.created_at, g.last_used_at);
        grants.iter().map(seen).collect::<Vec<_>>()
    };
    assert_eq!(ids(&memory), ids(file.grants()));
    // And it still takes changes: the app signs out.
    let gone = post(
        &client_from(None),
        format!("{door}/oauth/revoke"),
        &[("token", &refresh), ("client_id", CLIENT)],
    );
    assert_eq!(gone.send().await.unwrap().status().as_u16(), 200);
    assert!(service.grants().is_empty() && stored().grants().is_empty());
    run.stop().await;
}
