//! A front door with browser sign-in, a fake client document and a test clock.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use multiview_control::oauth::client::{Fetcher, Unverified};
use multiview_control::oauth::service::Clock;
use multiview_control::oauth::{self, OAuth};
use multiview_control::{command_bus, router_with, AppState, InMemoryRepository, Surface};
use multiview_engine::EnginePublisher;
use serde_json::{json, Value};

use super::support::{body_bytes, seeded_keys_with, send};

pub(crate) const ORIGIN: &str = "https://conspect.example";
pub(crate) const RESOURCE: &str = "https://conspect.example/mcp";
pub(crate) const CLIENT: &str = "https://app.example/client.json";
pub(crate) const REDIRECT: &str = "https://app.example/cb";
pub(crate) const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
pub(crate) const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
pub(crate) const STATE: &str = "s t&a=t#e\"'<>%2B+é";

/// A limit puts each address, app or key in one of 4096 cells at random, and two
/// in one cell share it. So a test that shows that one is not limited with
/// another tries this many and needs one: chance alone then fails it about once
/// in 4096^3 runs. If they really were counted together, all would be limited.
pub(crate) const APART: usize = 3;

pub(crate) struct TestClock(AtomicU64);

impl TestClock {
    pub(crate) fn advance(&self, seconds: u64) {
        self.0.fetch_add(seconds, Ordering::SeqCst);
    }
}

impl Clock for TestClock {
    fn unix(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
    fn monotonic(&self) -> Duration {
        Duration::from_secs(self.unix())
    }
}

/// The client document server.
pub(crate) struct Documents(pub(crate) Mutex<HashMap<String, String>>);

impl Fetcher for Documents {
    fn fetch<'a>(
        &'a self,
        url: &'a url::Url,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<u8>, Unverified>> + Send + 'a>>
    {
        let body = self.0.lock().unwrap().get(url.as_str()).cloned();
        Box::pin(async move {
            body.map(String::into_bytes)
                .ok_or(Unverified("no document"))
        })
    }
}

pub(crate) struct Fixture {
    temp_dir: Arc<tempfile::TempDir>,
    pub(crate) dir: PathBuf,
    pub(crate) clock: Arc<TestClock>,
    pub(crate) documents: Arc<Documents>,
    pub(crate) oauth: Arc<OAuth>,
    pub(crate) state: AppState,
    pub(crate) front: Router,
    /// Keeps the command bus open.
    _commands: multiview_control::CommandReceiver,
}

pub(crate) fn fixture() -> Fixture {
    fixture_with(|state| state)
}

pub(crate) fn fixture_with(customize: impl FnOnce(AppState) -> AppState) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    // The store refuses a symlink anywhere in its path, and on macOS the
    // temporary directory is behind one.
    let dir = std::fs::canonicalize(temp.path()).unwrap().join("oauth");
    let keys = |pepper| seeded_keys_with(Some(pepper));
    fixture_at(Arc::new(temp), dir, 1_800_000_000, keys, customize)
}

/// A server on an existing store directory.
fn fixture_at(
    temp: Arc<tempfile::TempDir>,
    dir: PathBuf,
    now: u64,
    keys: impl FnOnce(oauth::MacKey) -> multiview_control::ApiKeyStore,
    customize: impl FnOnce(AppState) -> AppState,
) -> Fixture {
    let clock = Arc::new(TestClock(AtomicU64::new(now)));
    let documents = Arc::new(Documents(Mutex::new(HashMap::from([(
        CLIENT.to_owned(),
        json!({"client_id":CLIENT,"client_name":"Test <b>App</b>",
            "redirect_uris":[REDIRECT,"http://localhost/callback","http://[::1]/callback"],
            "token_endpoint_auth_method":"none"})
        .to_string(),
    )]))));
    let table = oauth::load(&dir).unwrap();
    let keys = Arc::new(keys(table.pepper().clone()));
    let (oauth, _) = OAuth::start(
        dir.clone(),
        table,
        keys.clone(),
        documents.clone(),
        clock.clone(),
    )
    .unwrap();
    let (tx, commands) = command_bus(64);
    let state = AppState::new(
        Arc::new(EnginePublisher::new(64)),
        tx,
        Arc::new(InMemoryRepository::new()),
        keys,
    )
    .with_base_document(network())
    .with_oauth(oauth.clone());
    let state = customize(state);
    Fixture {
        temp_dir: temp,
        dir,
        clock,
        documents,
        oauth,
        front: router_with(state.clone(), Surface::FrontDoor),
        state,
        _commands: commands,
    }
}

pub(crate) fn network() -> Value {
    json!({"network":{"mode":"direct","public_host":"conspect.example","https_port":443}})
}

/// An answer, read completely.
pub(crate) struct Answer {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) text: String,
}

impl Answer {
    pub(crate) fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap()
    }
    pub(crate) fn header(&self, name: &str) -> &str {
        self.headers.get(name).unwrap().to_str().unwrap()
    }
    /// The single-use request id in the form.
    pub(crate) fn request_id(&self) -> String {
        let (_, rest) = self.text.split_once("name=\"request\" value=\"").unwrap();
        rest.split('"').next().unwrap().to_owned()
    }
    /// Where the app is told the outcome, as (address, parameters).
    pub(crate) fn sent_to(&self) -> (String, HashMap<String, String>) {
        split(self.header("location"))
    }
}

pub(crate) fn split(url: &str) -> (String, HashMap<String, String>) {
    let mut url = url::Url::parse(url).unwrap();
    let pairs = url.query_pairs().into_owned().collect();
    url.set_query(None);
    (url.into(), pairs)
}

pub(crate) fn form(pairs: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish()
}

pub(crate) async fn answer(router: &Router, request: Request<Body>) -> Answer {
    let response = send(router, request).await;
    let (status, headers) = (response.status(), response.headers().clone());
    let text = String::from_utf8(body_bytes(response).await).unwrap();
    Answer {
        status,
        headers,
        text,
    }
}

pub(crate) fn from_peer(mut request: Request<Body>, peer: &str) -> Request<Body> {
    let peer: SocketAddr = format!("[{peer}]:4000").parse().unwrap();
    request.extensions_mut().insert(ConnectInfo(peer));
    request
}

pub(crate) fn get(path: &str) -> Request<Body> {
    Request::get(path).body(Body::empty()).unwrap()
}

/// Set or, with `None`, remove a parameter.
pub(crate) fn edit<'a>(
    base: &[(&'a str, &'a str)],
    changes: &[(&'a str, Option<&'a str>)],
) -> Vec<(&'a str, &'a str)> {
    let mut out: Vec<_> = base
        .iter()
        .filter(|(k, _)| !changes.iter().any(|(c, _)| c == k))
        .copied()
        .collect();
    out.extend(changes.iter().filter_map(|(k, v)| v.map(|v| (*k, v))));
    out
}

pub(crate) const AUTHORIZE: [(&str, &str); 7] = [
    ("response_type", "code"),
    ("client_id", CLIENT),
    ("redirect_uri", REDIRECT),
    ("code_challenge", CHALLENGE),
    ("code_challenge_method", "S256"),
    ("resource", RESOURCE),
    ("state", STATE),
];

pub(crate) fn authorize(changes: &[(&str, Option<&str>)]) -> Request<Body> {
    let query = form(&edit(&AUTHORIZE, changes));
    get(&format!("/oauth/authorize?{query}"))
}

pub(crate) fn post(path: &str, pairs: &[(&str, &str)]) -> Request<Body> {
    Request::post(path)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form(pairs)))
        .unwrap()
}

/// The form, submitted by a browser on our own page.
pub(crate) fn submit(id: &str, changes: &[(&str, Option<&str>)]) -> Request<Body> {
    let base = [
        ("request", id),
        ("key", super::support::OPERATOR_TOKEN),
        ("access", "view"),
        ("action", "connect"),
    ];
    let mut request = post("/oauth/authorize", &edit(&base, changes));
    request
        .headers_mut()
        .insert(header::ORIGIN, ORIGIN.parse().unwrap());
    request
}

pub(crate) struct Tokens {
    pub(crate) access: String,
    pub(crate) refresh: String,
}

impl Tokens {
    pub(crate) fn of(answer: &Answer) -> Self {
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
        let body = answer.json();
        Self {
            access: body["access_token"].as_str().unwrap().to_owned(),
            refresh: body["refresh_token"].as_str().unwrap().to_owned(),
        }
    }
}

impl Fixture {
    /// The server after a restart, with the same keys.
    pub(crate) fn restart(&self) -> Self {
        self.restart_with(|pepper| seeded_keys_with(Some(pepper)))
    }

    /// The server after a restart with these keys.
    pub(crate) fn restart_with(
        &self,
        keys: impl FnOnce(oauth::MacKey) -> multiview_control::ApiKeyStore,
    ) -> Self {
        let (temp, dir) = (Arc::clone(&self.temp_dir), self.dir.clone());
        fixture_at(temp, dir, self.clock.unix(), keys, |state| state)
    }

    /// Send from a new address each time, unless the request names one.
    pub(crate) async fn send(&self, mut request: Request<Body>) -> Answer {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        if request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .is_none()
        {
            let n = NEXT.fetch_add(1, Ordering::SeqCst);
            request = from_peer(request, &format!("2001:db8:1:{:x}::1", n % 0xffff));
        }
        answer(&self.front, request).await
    }

    /// Open the page; returns its request id.
    pub(crate) async fn open(&self, changes: &[(&str, Option<&str>)]) -> String {
        let page = self.send(authorize(changes)).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.text);
        page.request_id()
    }

    /// Sign in as far as the one-time code.
    pub(crate) async fn code(&self, key: &str, access: &str) -> String {
        let id = self.open(&[]).await;
        let changes = [("key", Some(key)), ("access", Some(access))];
        let done = self.send(submit(&id, &changes)).await;
        assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.text);
        done.sent_to().1.remove("code").unwrap()
    }

    pub(crate) async fn exchange(&self, code: &str, changes: &[(&str, Option<&str>)]) -> Answer {
        let base = [
            ("grant_type", "authorization_code"),
            ("code", code),
            ("client_id", CLIENT),
            ("redirect_uri", REDIRECT),
            ("code_verifier", VERIFIER),
            ("resource", RESOURCE),
        ];
        self.send(post("/oauth/token", &edit(&base, changes))).await
    }

    pub(crate) async fn refresh(&self, token: &str, changes: &[(&str, Option<&str>)]) -> Answer {
        let base = [
            ("grant_type", "refresh_token"),
            ("refresh_token", token),
            ("client_id", CLIENT),
            ("resource", RESOURCE),
        ];
        self.send(post("/oauth/token", &edit(&base, changes))).await
    }

    pub(crate) async fn sign_in(&self, key: &str, access: &str) -> Tokens {
        let code = self.code(key, access).await;
        Tokens::of(&self.exchange(&code, &[]).await)
    }
}
