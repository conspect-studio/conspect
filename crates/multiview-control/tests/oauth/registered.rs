//! Registered apps (#1139): the admin API, and signing in with a client secret.

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use base64::Engine as _;
use multiview_control::{router, router_with, Surface};
use serde_json::{json, Value};

use super::fixture::*;
use super::support::{
    delete_if_match, get as get_as, post_json, ADMIN_TOKEN, OPERATOR_TOKEN,
    TALLY_SCOPED_ADMIN_TOKEN, VIEWER_TOKEN,
};

const APPS: &str = "/api/v1/registered-apps";
pub(crate) const MY: &str = "https://my.home-assistant.io/redirect/oauth";

pub(crate) fn list() -> Request<Body> {
    get_as(APPS, ADMIN_TOKEN)
}

pub(crate) fn add_home() -> Request<Body> {
    post_json(APPS, ADMIN_TOKEN, &json!({"app":"home_assistant"}))
}

pub(crate) fn remove(id: &str) -> Request<Body> {
    delete_if_match(&format!("{APPS}/{id}"), ADMIN_TOKEN, None)
}

/// A registered app as its owner holds it.
pub(crate) struct Signed {
    pub(crate) id: String,
    pub(crate) secret: String,
}

pub(crate) async fn add(f: &Fixture) -> Signed {
    added(&f.send(add_home()).await)
}

fn added(answer: &Answer) -> Signed {
    assert_eq!(answer.status, StatusCode::CREATED, "{}", answer.text);
    let body = answer.json();
    let text = |field: &str| body[field].as_str().unwrap().to_owned();
    Signed {
        id: text("client_id"),
        secret: text("client_secret"),
    }
}

fn basic(id: &str, secret: &str) -> String {
    let pair = base64::engine::general_purpose::STANDARD.encode(format!("{id}:{secret}"));
    format!("Basic {pair}")
}

fn with_header(mut request: Request<Body>, value: &str) -> Request<Body> {
    let headers = request.headers_mut();
    headers.append(header::AUTHORIZATION, value.parse().unwrap());
    request
}

impl Signed {
    /// The authorize request exactly as Home Assistant sends it.
    pub(crate) async fn page(&self, f: &Fixture, changes: &[(&str, Option<&str>)]) -> Answer {
        let mut all = vec![
            ("client_id", Some(self.id.as_str())),
            ("redirect_uri", Some(MY)),
            ("access_type", Some("offline")),
            ("prompt", Some("consent")),
        ];
        all.retain(|(name, _)| !changes.iter().any(|(changed, _)| changed == name));
        all.extend_from_slice(changes);
        f.send(authorize(&all)).await
    }

    pub(crate) async fn code(&self, f: &Fixture) -> String {
        let page = self.page(f, &[]).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.text);
        let done = f.send(submit(&page.request_id(), &[])).await;
        let (to, mut query) = done.sent_to();
        assert_eq!(to, MY);
        assert_eq!((&*query["state"], &*query["iss"]), (STATE, ORIGIN));
        query.remove("code").unwrap()
    }

    /// The form fields that prove who the app is.
    fn post(&self) -> [(&str, &str); 2] {
        [("client_id", &self.id), ("client_secret", &self.secret)]
    }

    pub(crate) async fn exchange(&self, f: &Fixture, code: &str) -> Answer {
        f.send(exchange(code, &self.post())).await
    }

    pub(crate) async fn refresh(&self, f: &Fixture, token: &str) -> Answer {
        f.send(refresh(token, &self.post())).await
    }

    pub(crate) async fn sign_in(&self, f: &Fixture) -> Tokens {
        Tokens::of(&self.exchange(f, &self.code(f).await).await)
    }
}

fn token_request(fields: &[(&str, &str)], proof: &[(&str, &str)]) -> Request<Body> {
    post("/oauth/token", &[fields, proof].concat())
}

fn exchange(code: &str, proof: &[(&str, &str)]) -> Request<Body> {
    let fields = [
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", MY),
        ("code_verifier", VERIFIER),
        ("resource", RESOURCE),
    ];
    token_request(&fields, proof)
}

fn refresh(token: &str, proof: &[(&str, &str)]) -> Request<Body> {
    let fields = [
        ("grant_type", "refresh_token"),
        ("refresh_token", token),
        ("resource", RESOURCE),
    ];
    token_request(&fields, proof)
}

fn revoke(token: &str, proof: &[(&str, &str)]) -> Request<Body> {
    post("/oauth/revoke", &[&[("token", token)], proof].concat())
}

fn ping(token: &str) -> Request<Body> {
    Request::post("/mcp")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header("mcp-protocol-version", "2025-11-25")
        .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
        .unwrap()
}

fn stored(f: &Fixture) -> String {
    std::fs::read_to_string(f.dir.join("registered.json")).unwrap()
}

#[tokio::test]
async fn an_admin_adds_lists_and_removes_apps_on_either_listener() {
    let f = fixture();
    let admin = router(f.state.clone());
    let before = std::fs::read_to_string(f.dir.join("grants.json")).unwrap();
    assert!(!f.dir.join("registered.json").exists());
    let answered = f.send(add_home()).await;
    assert_eq!(answered.header("cache-control"), "no-store");
    let home = added(&answered);
    let expected = json!({"client_id":home.id,"name":"Home Assistant","redirect_uris":[MY],
        "added_at":1_800_000_000_u64});
    let mut body = answered.json();
    body.as_object_mut().unwrap().remove("client_secret");
    assert_eq!(body, expected);
    let other = json!({"app":"other","name":"  Tool ","redirect_uris":["http://localhost/cb"]});
    let other = added(&answer(&admin, post_json(APPS, ADMIN_TOKEN, &other)).await);
    let own = json!({"app":"home_assistant","name":"Kitchen","address":"https://home.example/"});
    let own = f.send(post_json(APPS, ADMIN_TOKEN, &own)).await.json();
    let callback = "https://home.example/auth/external/callback";
    assert_eq!(own["redirect_uris"], json!([callback]));

    let listed = answer(&admin, list()).await;
    assert_eq!(listed.text, f.send(list()).await.text);
    let apps = listed.json();
    assert_eq!(apps["available"], true);
    assert_eq!(apps["apps"][0], expected);
    assert_eq!(apps["apps"][1]["name"], "Tool");
    assert_eq!(apps["apps"].as_array().unwrap().len(), 3);

    // Only the registered file changed, and it holds no secret.
    assert_eq!(
        std::fs::read_to_string(f.dir.join("grants.json")).unwrap(),
        before
    );
    let audit = |id: &str| f.state.audit.list(Some(id)).unwrap();
    for app in [&home, &other] {
        assert!(stored(&f).contains(&app.id));
        for text in [&listed.text, &stored(&f), &format!("{:?}", audit(&app.id))] {
            assert!(!text.contains(&app.secret));
        }
    }

    let gone = answer(&admin, remove(&home.id)).await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT);
    for id in [home.id.as_str(), "nonsense", &home.id[4..]] {
        let gone = f.send(remove(id)).await;
        assert_eq!(gone.status, StatusCode::NOT_FOUND, "{id}");
    }
    assert!(!stored(&f).contains(&home.id));
    let entries = audit(&home.id);
    let seen: Vec<_> = entries
        .iter()
        .map(|e| (serde_json::to_value(e.action).unwrap(), &*e.actor))
        .collect();
    let expected = [
        (json!("delete"), "admin-key"),
        (json!("create"), "admin-key"),
    ];
    assert_eq!(seen, expected, "one entry for each change");
    assert_eq!(entries[0].object_kind, "registered-app");
}

#[tokio::test]
async fn only_an_unscoped_admin_key_may_use_registered_apps() {
    let f = fixture();
    let app = add(&f).await;
    let token = app.sign_in(&f).await.access;
    let listener = router(f.state.clone());
    for (key, status) in [
        (OPERATOR_TOKEN, StatusCode::FORBIDDEN),
        (VIEWER_TOKEN, StatusCode::FORBIDDEN),
        (TALLY_SCOPED_ADMIN_TOKEN, StatusCode::FORBIDDEN),
        (token.as_str(), StatusCode::UNAUTHORIZED),
        ("junk", StatusCode::UNAUTHORIZED),
    ] {
        for door in [&f.front, &listener] {
            for request in [
                get_as(APPS, key),
                post_json(APPS, key, &json!({"app":"home_assistant"})),
                delete_if_match(&format!("{APPS}/{}", app.id), key, None),
            ] {
                assert_eq!(answer(door, request).await.status, status);
            }
        }
    }
    // With authentication off there is an administrator but no key.
    let open = router_with(f.state.clone().with_auth_disabled(true), Surface::FrontDoor);
    assert_eq!(answer(&open, list()).await.status, StatusCode::FORBIDDEN);
    assert_eq!(f.oauth.apps().unwrap().len(), 1);
}

#[tokio::test]
async fn an_app_that_cannot_be_used_is_refused_with_the_reason() {
    let f = fixture();
    let many: Vec<_> = (0..9).map(|n| format!("https://a.example/{n}")).collect();
    for (body, field) in [
        (
            json!({"app":"home_assistant","address":"http://192.168.1.4:8123"}),
            "address",
        ),
        (json!({"app":"home_assistant","name":" "}), "name"),
        (
            json!({"app":"other","name":"X","redirect_uris":[]}),
            "redirect_uris",
        ),
        (
            json!({"app":"other","name":"X","redirect_uris":many}),
            "redirect_uris",
        ),
        (
            json!({"app":"other","name":"X","redirect_uris":["https://192.0.2.1/cb"]}),
            "redirect_uris",
        ),
    ] {
        let refused = f.send(post_json(APPS, ADMIN_TOKEN, &body)).await;
        assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let detail = refused.json()["detail"].as_str().unwrap().to_owned();
        assert!(detail.starts_with(&format!("{field}: ")), "{detail}");
    }
    for body in [
        json!({"app":"other","name":"X"}),
        json!({"app":"home_assistant","redirect_uris":[MY]}),
        json!({"app":"home_assistant","client_secret":"mine"}),
        json!({"app":"unknown"}),
        json!({}),
    ] {
        let refused = f.send(post_json(APPS, ADMIN_TOKEN, &body)).await;
        assert!(refused.status.is_client_error(), "{body}");
    }
    assert!(f.oauth.apps().unwrap().is_empty());
    for _ in 0..64 {
        add(&f).await;
    }
    let full = f.send(add_home()).await;
    assert_eq!(full.status, StatusCode::CONFLICT);
    assert_eq!(full.json()["type"], "/problems/registered-apps-full");
    let first = f.oauth.apps().unwrap()[0].id.to_string();
    assert_eq!(f.send(remove(&first)).await.status, StatusCode::NO_CONTENT);
    add(&f).await;
}

#[tokio::test]
async fn home_assistant_signs_in_with_either_method_and_uses_mcp_only() {
    let f = fixture();
    let app = add(&f).await;
    let page = app
        .page(&f, &[("scope", Some("admin operate everything"))])
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.text);
    assert!(page.text.contains("Added by an administrator"));
    assert!(page.text.contains("<bdi>Home Assistant</bdi>"));
    assert!(page.text.contains("saved in this browser"));
    assert!(page
        .header("content-security-policy")
        .contains("'self' https://my.home-assistant.io;"));
    let done = f.send(submit(&page.request_id(), &[])).await;
    let code = done.sent_to().1.remove("code").unwrap();
    let issued = app.exchange(&f, &code).await;
    assert_eq!(
        issued.json()["scope"],
        "view",
        "a requested scope grants nothing"
    );
    let first = Tokens::of(&issued);
    assert_eq!(f.send(ping(&first.access)).await.status, StatusCode::OK);
    let rest = f.send(get_as("/api/v1/sources", &first.access)).await;
    assert_eq!(rest.status, StatusCode::UNAUTHORIZED);

    // The same with HTTP Basic, with and without the id in the body.
    let proof = basic(&app.id, &app.secret);
    let code = app.code(&f).await;
    let other = Tokens::of(&f.send(with_header(exchange(&code, &[]), &proof)).await);
    let named = refresh(&other.refresh, &[("client_id", &app.id)]);
    let other = Tokens::of(&f.send(with_header(named, &proof)).await);
    let gone = f
        .send(with_header(revoke(&other.refresh, &[]), &proof))
        .await;
    assert_eq!(gone.status, StatusCode::OK);
    assert_eq!(f.oauth.grants().len(), 1);

    let connected = f.send(get_as("/api/v1/connected-apps", ADMIN_TOKEN)).await;
    let shown = &connected.json()["apps"][0];
    assert_eq!(shown["registered_app_id"], *app.id);
    assert_eq!(shown["client_id"], *app.id);
    assert_eq!(shown["claimed_name"], "Home Assistant");
    assert_eq!(shown["client_host"], "my.home-assistant.io");
    // An administrator can also end only the connection.
    let id = shown["id"].as_str().unwrap();
    let cut = delete_if_match(&format!("/api/v1/connected-apps/{id}"), ADMIN_TOKEN, None);
    assert_eq!(f.send(cut).await.status, StatusCode::NO_CONTENT);
    assert_eq!(
        f.send(ping(&first.access)).await.status,
        StatusCode::UNAUTHORIZED
    );
    app.sign_in(&f).await;
}

#[tokio::test]
async fn authorize_matches_the_registered_app_exactly() {
    let f = fixture();
    let app = add(&f).await;
    let unknown = format!("app-{}", "0".repeat(32));
    for change in [
        ("client_id", Some(unknown.as_str())),
        ("client_id", Some(&app.id[4..])),
        (
            "redirect_uri",
            Some("https://my.home-assistant.io/redirect/oauth/"),
        ),
        (
            "redirect_uri",
            Some("https://my.home-assistant.io/redirect/oauth?x=1"),
        ),
        ("redirect_uri", Some(REDIRECT)),
        ("redirect_uri", None),
    ] {
        let page = app.page(&f, &[change]).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{change:?}");
        assert!(page.text.contains("could not verify this app"));
        assert!(!page.headers.contains_key("location"));
    }
    for (change, error) in [
        (("code_challenge", None), "invalid_request"),
        (("code_challenge_method", Some("plain")), "invalid_request"),
        (("resource", None), "invalid_target"),
        (("resource", Some(ORIGIN)), "invalid_target"),
    ] {
        let page = app.page(&f, &[change]).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST);
        assert!(page.text.contains(&format!("error={error}")), "{change:?}");
    }
    let fields = [
        ("client_id", Some(app.id.as_str())),
        ("redirect_uri", Some(MY)),
    ];
    let query = form(&edit(&AUTHORIZE, &fields));
    for name in ["scope", "access_type", "prompt", "resource"] {
        let once = format!("/oauth/authorize?{query}&{name}=x");
        let twice = f.send(get(&format!("{once}&{name}=x"))).await;
        assert!(twice.text.contains("error=invalid_request"), "{name}");
        if name != "resource" {
            assert_eq!(f.send(get(&once)).await.status, StatusCode::OK, "{name}");
        }
    }
    // A program on this computer: any port, and the usual warning.
    let tool = json!({"app":"other","name":"Tool","redirect_uris":["http://localhost/cb"]});
    let tool = added(&f.send(post_json(APPS, ADMIN_TOKEN, &tool)).await);
    let local = [("redirect_uri", Some("http://localhost:5123/cb"))];
    let page = tool.page(&f, &local).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.text.contains("This goes to an app on this computer"));
    assert!(page.text.contains("Added by an administrator"));
}

/// Every way to fail, against a code, the current and an old refresh token,
/// and revocation. None may change anything.
#[tokio::test]
async fn a_request_without_the_right_secret_changes_nothing() {
    // A server for each way: ten wrong secrets would spend the app's limit.
    for case in 0..CASES {
        without_the_right_secret(case).await;
    }
}

const CASES: usize = 15;
/// Form fields, `Authorization` headers, and the answer.
type Case<'a> = (&'a [(&'a str, &'a str)], Vec<String>, (StatusCode, &'a str));

async fn without_the_right_secret(case: usize) {
    let f = fixture();
    let (app, other) = (add(&f).await, add(&f).await);
    let first = app.sign_in(&f).await;
    let second = Tokens::of(&app.refresh(&f, &first.refresh).await);
    // The first use closes the retry window: `first` is now a replay.
    assert_eq!(f.send(ping(&second.access)).await.status, StatusCode::OK);
    let code = app.code(&f).await;
    let before = stored(&f);

    let (id, secret) = (app.id.as_str(), app.secret.as_str());
    let upper = secret.to_uppercase();
    let right = basic(id, secret);
    let unauthorized = (StatusCode::UNAUTHORIZED, "invalid_client");
    let malformed = (StatusCode::BAD_REQUEST, "invalid_request");
    let none: &[(&str, &str)] = &[];
    let cases: [Case<'_>; CASES] = [
        (&[("client_id", id)], vec![], unauthorized),
        (
            &[("client_id", id), ("client_secret", "")],
            vec![],
            unauthorized,
        ),
        (
            &[("client_id", id), ("client_secret", "wrong")],
            vec![],
            unauthorized,
        ),
        (
            &[("client_id", id), ("client_secret", &upper)],
            vec![],
            unauthorized,
        ),
        (
            &[("client_id", id), ("client_secret", &other.secret)],
            vec![],
            unauthorized,
        ),
        (
            &[("client_id", id), ("client_assertion", "a.b.c")],
            vec![],
            unauthorized,
        ),
        (none, vec![basic(id, "wrong")], unauthorized),
        (
            &[("client_id", id)],
            vec![format!("Bearer {secret}")],
            unauthorized,
        ),
        (
            &[("client_id", id)],
            vec!["Basic !!".to_owned()],
            unauthorized,
        ),
        // Two methods, even when both are right.
        (&app.post(), vec![right.clone()], malformed),
        (&app.post(), vec!["Bearer x".to_owned()], malformed),
        (none, vec![right.clone(), right.clone()], malformed),
        // Two ids, and repeated parameters.
        (&[("client_id", &other.id)], vec![right.clone()], malformed),
        (&[("client_id", CLIENT)], vec![right.clone()], malformed),
        (
            &[
                ("client_id", id),
                ("client_secret", secret),
                ("client_secret", secret),
            ],
            vec![],
            malformed,
        ),
    ];
    let (fields, headers, (status, error)) = &cases[case];
    for request in [
        exchange(&code, fields),
        refresh(&second.refresh, fields),
        refresh(&first.refresh, fields),
        revoke(&second.refresh, fields),
        revoke(&first.access, fields),
    ] {
        let request = headers.iter().fold(request, |r, h| with_header(r, h));
        let refused = f.send(request).await;
        assert_eq!(refused.status, *status, "{case}");
        assert_eq!(refused.json()["error"], *error, "{case}");
        assert!(!refused.text.contains(secret));
    }
    // Another app with its own right secret, and a public client, get nowhere.
    for request in [
        exchange(&code, &other.post()),
        refresh(&second.refresh, &other.post()),
        refresh(&first.refresh, &other.post()),
        exchange(&code, &[("client_id", CLIENT)]),
        refresh(&first.refresh, &[("client_id", CLIENT)]),
    ] {
        assert_eq!(f.send(request).await.json()["error"], "invalid_grant");
    }
    let nothing = f.send(revoke(&second.refresh, &other.post())).await;
    assert_eq!(nothing.status, StatusCode::OK);
    assert_eq!(stored(&f), before);
    // All of it still works for the app itself.
    Tokens::of(&app.exchange(&f, &code).await);
    Tokens::of(&app.refresh(&f, &second.refresh).await);
}

#[tokio::test]
async fn a_failed_attempt_leaves_the_code_and_tokens_usable() {
    let f = fixture();
    let app = add(&f).await;
    let code = app.code(&f).await;
    let wrong = [("client_id", app.id.as_str()), ("client_secret", "wrong")];
    let refused = f.send(exchange(&code, &wrong)).await;
    assert_eq!(refused.json()["error"], "invalid_client");
    assert_eq!(refused.header("www-authenticate"), "Basic");
    let public = f.send(exchange(&code, &[("client_id", CLIENT)])).await;
    assert_eq!(public.json()["error"], "invalid_grant");
    let first = Tokens::of(&app.exchange(&f, &code).await);
    for request in [
        // Nor can a thief end the grant with the spent code.
        exchange(&code, &[("client_id", CLIENT)]),
        refresh(&first.refresh, &wrong),
        revoke(&first.refresh, &wrong),
    ] {
        assert_ne!(f.send(request).await.status, StatusCode::OK);
    }
    let second = Tokens::of(&app.refresh(&f, &first.refresh).await);
    let third = Tokens::of(&app.refresh(&f, &second.refresh).await);
    // An old refresh token alone ends nothing; with the secret it does.
    for proof in [&wrong[..], &wrong[..1], &[("client_id", CLIENT)]] {
        assert_ne!(
            f.send(refresh(&first.refresh, proof)).await.status,
            StatusCode::OK
        );
    }
    assert_eq!(f.send(ping(&third.access)).await.status, StatusCode::OK);
    let replay = app.refresh(&f, &first.refresh).await;
    assert_eq!(replay.json()["error"], "invalid_grant");
    assert_eq!(
        f.send(ping(&third.access)).await.status,
        StatusCode::UNAUTHORIZED
    );

    // The app itself using a code twice still ends the grant.
    let code = app.code(&f).await;
    let tokens = Tokens::of(&app.exchange(&f, &code).await);
    assert_eq!(
        app.exchange(&f, &code).await.json()["error"],
        "invalid_grant"
    );
    assert_eq!(
        f.send(ping(&tokens.access)).await.status,
        StatusCode::UNAUTHORIZED
    );
}

/// The other rules hold with a right secret too.
#[tokio::test]
async fn an_authenticated_app_still_needs_pkce_the_redirect_and_the_resource() {
    let f = fixture();
    let app = add(&f).await;
    for (name, value, error) in [
        ("code_verifier", CHALLENGE, "invalid_grant"),
        ("redirect_uri", REDIRECT, "invalid_grant"),
        ("resource", ORIGIN, "invalid_target"),
    ] {
        let code = app.code(&f).await;
        let base = [
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("redirect_uri", MY),
            ("code_verifier", VERIFIER),
            ("resource", RESOURCE),
        ];
        let fields = edit(&base, &[(name, Some(value))]);
        let refused = f.send(token_request(&fields, &app.post())).await;
        assert_eq!(refused.json()["error"], error, "{name}");
    }
    let unnamed = f.send(refresh("x", &[])).await;
    assert_eq!(unnamed.json()["error"], "invalid_request");
}

#[tokio::test]
async fn only_wrong_secrets_count_and_a_right_one_always_passes() {
    let f = fixture();
    let app = add(&f).await;
    let id = app.id.as_str();
    let mut tokens = app.sign_in(&f).await;
    // Not an attempt at this app's secret: these never count for the app.
    let both = basic(id, "wrong");
    for _ in 0..15 {
        let two = with_header(
            refresh("x", &[("client_id", id), ("client_secret", "x")]),
            &both,
        );
        assert_eq!(f.send(two).await.status, StatusCode::BAD_REQUEST);
        let missing = f.send(refresh("x", &[("client_id", id)])).await;
        assert_eq!(missing.status, StatusCode::UNAUTHORIZED);
    }
    // Ten wrong ones from ten networks, then the app's bucket is spent.
    let wrong = [("client_id", id), ("client_secret", "wrong")];
    for _ in 0..10 {
        let refused = f.send(refresh("x", &wrong)).await;
        assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    }
    let limited = f.send(refresh("x", &wrong)).await;
    assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(limited.header("retry-after"), "30");
    // The app itself is never refused for it.
    for _ in 0..3 {
        tokens = Tokens::of(&app.refresh(&f, &tokens.refresh).await);
        f.send(ping(&tokens.access)).await;
    }
    // Nor are other apps (see `APART`).
    let mut others = Vec::new();
    for _ in 0..APART {
        let other = add(&f).await;
        let wrong = [("client_id", other.id.as_str()), ("client_secret", "wrong")];
        others.push(f.send(refresh("x", &wrong)).await.status);
    }
    assert!(others.contains(&StatusCode::UNAUTHORIZED), "{others:?}");
}

/// On a server where no other address has failed yet.
#[tokio::test]
async fn failures_count_for_their_address_and_a_right_secret_passes_from_it() {
    let f = fixture();
    let app = add(&f).await;
    let tokens = app.sign_in(&f).await;
    // Unknown apps and public clients with a secret count.
    let peer = "2001:db8:0:77::1";
    let unknown = format!("app-{}", "0".repeat(32));
    let mut statuses = Vec::new();
    for n in 0..11 {
        let named = if n % 2 == 0 { unknown.as_str() } else { CLIENT };
        let attempt = refresh("x", &[("client_id", named), ("client_secret", "x")]);
        statuses.push(f.send(from_peer(attempt, peer)).await.status);
    }
    assert_eq!(statuses[..10], [StatusCode::UNAUTHORIZED; 10]);
    assert_eq!(statuses[10], StatusCode::TOO_MANY_REQUESTS);
    // The app's right secret passes from there as well.
    let right = refresh(&tokens.refresh, &app.post());
    Tokens::of(&f.send(from_peer(right, peer)).await);
}

#[tokio::test]
async fn removing_an_app_ends_everything_it_had_at_once_and_after_a_restart() {
    let f = fixture();
    let (app, kept) = (add(&f).await, add(&f).await);
    let tokens = app.sign_in(&f).await;
    let id = f.oauth.grants()[0].id.key_id();
    let others = kept.sign_in(&f).await;
    let code = app.code(&f).await;
    let page = app.page(&f, &[]).await.request_id();
    assert_eq!(f.send(remove(&app.id)).await.status, StatusCode::NO_CONTENT);
    let check = async |f: &Fixture| {
        assert_eq!(
            f.send(ping(&tokens.access)).await.status,
            StatusCode::UNAUTHORIZED
        );
        for request in [
            exchange(&code, &app.post()),
            refresh(&tokens.refresh, &app.post()),
        ] {
            assert_eq!(f.send(request).await.json()["error"], "invalid_client");
        }
        assert_eq!(app.page(f, &[]).await.status, StatusCode::BAD_REQUEST);
    };
    check(&f).await;
    // The page was open: it no longer connects.
    let late = f.send(submit(&page, &[])).await;
    assert_eq!(late.status, StatusCode::BAD_REQUEST);
    assert!(!late.headers.contains_key("location"));
    let ended = f.state.audit.list(Some(&id)).unwrap();
    assert_eq!(ended[0].actor, "admin-key");
    assert_eq!(ended[0].parent_key_id.as_deref(), Some("operator-key"));
    let f = f.restart();
    check(&f).await;
    Tokens::of(&kept.refresh(&f, &others.refresh).await);
}

/// A save of `registered.json` fails while something is in its place.
fn blocked(f: &Fixture, during: bool) {
    let (path, away) = (f.dir.join("registered.json"), f.dir.join("away"));
    if during {
        std::fs::rename(&path, &away).unwrap();
        std::fs::create_dir(&path).unwrap();
    } else {
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&away, &path).unwrap();
    }
}

#[tokio::test]
async fn a_removal_that_cannot_be_saved_is_a_503_and_can_be_repeated() {
    let f = fixture();
    let app = add(&f).await;
    let tokens = app.sign_in(&f).await;
    let document = f.sign_in(OPERATOR_TOKEN, "view").await;
    let code = app.code(&f).await;
    blocked(&f, true);
    let failed = f.send(remove(&app.id)).await;
    assert_eq!(failed.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(failed.json()["type"], "/problems/connected-app-storage");
    assert_eq!(failed.header("retry-after"), "5");
    // Refused all the same, and still listed.
    assert_eq!(
        f.send(ping(&tokens.access)).await.status,
        StatusCode::UNAUTHORIZED
    );
    for request in [
        exchange(&code, &app.post()),
        refresh(&tokens.refresh, &app.post()),
    ] {
        assert_eq!(f.send(request).await.json()["error"], "invalid_client");
    }
    assert_eq!(app.page(&f, &[]).await.status, StatusCode::BAD_REQUEST);
    let listed: Value = f.send(list()).await.json();
    assert_eq!(listed["apps"][0]["client_id"], *app.id);
    assert!(
        f.state.audit.list(Some(&app.id)).unwrap().len() == 1,
        "only the add"
    );
    // Nothing can be added, and the other kind of app is not affected.
    let add = f.send(add_home()).await;
    assert_eq!(add.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!add.text.contains("client_secret"));
    let document = Tokens::of(&f.refresh(&document.refresh, &[]).await);

    blocked(&f, false);
    assert!(stored(&f).contains(&app.id));
    assert_eq!(f.send(remove(&app.id)).await.status, StatusCode::NO_CONTENT);
    assert!(!stored(&f).contains(&app.id));
    assert_eq!(f.send(remove(&app.id)).await.status, StatusCode::NOT_FOUND);
    let f = f.restart();
    assert!(f.oauth.apps().unwrap().is_empty());
    Tokens::of(&f.refresh(&document.refresh, &[]).await);
}

/// The client secret pasted as the key: the page says what a key looks like.
#[tokio::test]
async fn a_key_without_a_dot_is_explained_to_a_registered_app() {
    let f = fixture();
    let app = add(&f).await;
    for (key, incomplete) in [(app.secret.as_str(), true), ("operator-key.WRONG", false)] {
        let page = app.page(&f, &[]).await;
        let again = f
            .send(submit(&page.request_id(), &[("key", Some(key))]))
            .await;
        assert_eq!(again.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            again.text.contains("That is not a complete Conspect key."),
            incomplete
        );
        assert_eq!(
            again.text.contains("That key was not accepted."),
            !incomplete
        );
        assert!(!again.text.contains(key));
    }
}
