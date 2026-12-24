//! Metadata, the page, the token and revocation endpoints.

use axum::body::Body;
use axum::http::{header, StatusCode};
use base64::Engine as _;
use multiview_control::{router, router_with, Surface};
use serde_json::json;
use sha2::Digest as _;

use super::fixture::*;
use super::support::{ADMIN_TOKEN, OPERATOR_TOKEN, VIEWER_TOKEN};

const PATHS: [&str; 6] = [
    "/.well-known/oauth-protected-resource",
    "/.well-known/oauth-protected-resource/mcp",
    "/.well-known/oauth-authorization-server",
    "/oauth/authorize",
    "/oauth/token",
    "/oauth/revoke",
];

#[tokio::test]
async fn metadata_uses_only_the_trusted_origin() {
    let f = fixture();
    let spoofed = |path: &str| {
        let mut request = get(path);
        let headers = request.headers_mut();
        headers.insert(header::HOST, "evil.example".parse().unwrap());
        headers.insert("x-forwarded-host", "evil.example".parse().unwrap());
        headers.insert("x-forwarded-proto", "http".parse().unwrap());
        request
    };
    let root = f.send(spoofed(PATHS[0])).await;
    let resource = f.send(spoofed(PATHS[1])).await;
    assert_eq!(root.text, resource.text);
    assert_eq!(resource.header("content-type"), "application/json");
    let resource = resource.json();
    assert_eq!(resource["resource"], RESOURCE);
    assert_eq!(resource["authorization_servers"], json!([ORIGIN]));
    assert_eq!(resource["bearer_methods_supported"], json!(["header"]));

    let server = f.send(spoofed(PATHS[2])).await.json();
    assert_eq!(server["issuer"], ORIGIN);
    for (field, path) in [
        ("authorization_endpoint", "/oauth/authorize"),
        ("token_endpoint", "/oauth/token"),
        ("revocation_endpoint", "/oauth/revoke"),
    ] {
        assert_eq!(server[field], format!("{ORIGIN}{path}"));
    }
    assert_eq!(server["code_challenge_methods_supported"], json!(["S256"]));
    assert_eq!(
        server["token_endpoint_auth_methods_supported"],
        json!(["none"])
    );
    assert_eq!(
        server["authorization_response_iss_parameter_supported"],
        true
    );
    assert_eq!(server["client_id_metadata_document_supported"], true);
    assert!(server.get("registration_endpoint").is_none());
}

#[tokio::test]
async fn every_path_is_404_where_sign_in_is_not_served() {
    let f = fixture();
    let front = |state| router_with(state, Surface::FrontDoor);
    let http = json!({"network":{"mode":"direct"}});
    let mut off = f.state.clone();
    off.oauth = None;
    for (name, app) in [
        ("admin listener", router(f.state.clone())),
        ("off", front(off)),
        (
            "authentication disabled",
            front(f.state.clone().with_auth_disabled(true)),
        ),
        (
            "no origin",
            front(f.state.clone().with_base_document(json!({}))),
        ),
        (
            "plain HTTP origin",
            front(
                f.state
                    .clone()
                    .with_base_document(http)
                    .with_public_host(Some("localhost".to_owned()))
                    .with_public_scheme(Some("http".to_owned())),
            ),
        ),
    ] {
        for path in PATHS {
            for request in [get(path), post(path, &[])] {
                let method = request.method().clone();
                let status = answer(&app, request).await.status;
                assert_eq!(status, StatusCode::NOT_FOUND, "{name}: {method} {path}");
            }
        }
    }
}

fn assert_protected(page: &Answer) {
    assert_eq!(page.header("cache-control"), "no-store");
    assert_eq!(page.header("referrer-policy"), "no-referrer");
    assert_eq!(page.header("x-frame-options"), "DENY");
    assert_eq!(page.header("x-content-type-options"), "nosniff");
    let policy = page.header("content-security-policy");
    assert!(policy.starts_with("default-src 'none'"), "{policy}");
    assert!(policy.contains("frame-ancestors 'none'"), "{policy}");
    assert!(!policy.contains("unsafe") && !policy.contains("script-src"));
    assert!(!page.headers.contains_key("set-cookie"));
    assert!(!page.headers.contains_key("access-control-allow-origin"));
}

fn form_action(page: &Answer) -> &str {
    let policy = page.header("content-security-policy");
    let (_, rest) = policy.split_once("form-action ").unwrap();
    rest.split(';').next().unwrap()
}

#[tokio::test]
async fn the_page_is_locked_down_and_names_the_app() {
    let f = fixture();
    let page = f.send(authorize(&[])).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_protected(&page);
    assert_eq!(form_action(&page), "'self' https://app.example");
    // The one inline style is allowed by hash only.
    let (_, style) = page.text.split_once("<style>").unwrap();
    let style = style.split("</style>").next().unwrap();
    let hash = base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(style));
    assert!(page
        .header("content-security-policy")
        .contains(&format!("style-src 'sha256-{hash}'")));
    // Without this a browser sends `Origin: null`, which the POST refuses.
    assert!(page
        .text
        .contains("<meta name=\"referrer\" content=\"same-origin\">"));
    assert!(page.text.contains("Test &lt;b&gt;App&lt;/b&gt;"));
    assert!(page.text.contains("Server: conspect.example"));
    assert!(!page.text.contains("<script") && !page.text.contains(STATE));

    let local = [("redirect_uri", Some("http://localhost:53682/callback"))];
    let page = f.send(authorize(&local)).await;
    assert_eq!(form_action(&page), "'self' http://localhost:53682");
    assert!(page.text.contains("This goes to an app on this computer"));
    // CSP cannot name an IPv6 literal, and is never widened to a scheme.
    let page = f.send(authorize(&V6)).await;
    assert_eq!(form_action(&page), "'self'");
}

const V6: [(&str, Option<&str>); 1] = [("redirect_uri", Some("http://[::1]:53682/callback"))];

#[tokio::test]
async fn an_unverified_app_gets_a_page_and_never_a_redirect() {
    let f = fixture();
    for changes in [
        [("client_id", None)],
        [("client_id", Some("https://unknown.example/c.json"))],
        [("client_id", Some("not a url"))],
        [("redirect_uri", None)],
        [("redirect_uri", Some("https://evil.example/cb"))],
        [("redirect_uri", Some("http://localhost:1/other"))],
    ] {
        let page = f.send(authorize(&changes)).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{changes:?}");
        assert!(!page.headers.contains_key("location"));
        assert!(page.text.contains("could not verify this app"));
        assert!(!page.text.contains("evil.example"));
        assert_eq!(form_action(&page), "'none'");
        assert_protected(&page);
    }
    let twice = format!(
        "/oauth/authorize?{}&redirect_uri=https%3A%2F%2Fevil.example%2Fcb",
        form(&AUTHORIZE)
    );
    assert_eq!(f.send(get(&twice)).await.status, StatusCode::BAD_REQUEST);
}

/// The one link of a "request not usable" page. Nothing goes there by itself.
fn link_back(page: &Answer) -> (String, std::collections::HashMap<String, String>) {
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.text);
    assert!(!page.headers.contains_key("location") && !page.headers.contains_key("refresh"));
    assert!(!page.text.contains("<meta http-equiv") && !page.text.contains("<form"));
    assert!(!page.text.contains("<script"));
    assert!(page.text.contains("This request cannot be used"));
    assert_eq!(form_action(page), "'none'");
    assert_protected(page);
    assert_eq!(page.text.matches("href=").count(), 1);
    let (_, rest) = page.text.split_once("<a href=\"").unwrap();
    split(&unescape(rest.split('"').next().unwrap()))
}

#[tokio::test]
async fn other_errors_link_back_with_iss_and_the_verbatim_state() {
    let f = fixture();
    for (changes, expected) in [
        (("response_type", None), "invalid_request"),
        (
            ("response_type", Some("token")),
            "unsupported_response_type",
        ),
        (("code_challenge", None), "invalid_request"),
        (("code_challenge", Some("short")), "invalid_request"),
        (("code_challenge_method", None), "invalid_request"),
        (("code_challenge_method", Some("plain")), "invalid_request"),
        (("resource", None), "invalid_target"),
        (("resource", Some(ORIGIN)), "invalid_target"),
        (
            ("resource", Some("https://other.example/mcp")),
            "invalid_target",
        ),
    ] {
        let (to, query) = link_back(&f.send(authorize(&[changes])).await);
        assert_eq!(to, REDIRECT);
        assert_eq!(query["error"], expected, "{changes:?}");
        assert_eq!(query["iss"], ORIGIN);
        assert_eq!(query["state"], STATE);
    }
    let long = "x".repeat(4097);
    let (_, query) = link_back(&f.send(authorize(&[("state", Some(&long))])).await);
    assert_eq!(query["error"], "invalid_request");
    let twice = format!("/oauth/authorize?{}&resource=x", form(&AUTHORIZE));
    let (_, query) = link_back(&f.send(get(&twice)).await);
    assert_eq!(query["error"], "invalid_request");
    // Without a state, none is invented.
    let changes = [("state", None), ("resource", None)];
    let (_, query) = link_back(&f.send(authorize(&changes)).await);
    assert!(!query.contains_key("state"));
    // A full server is no reason to redirect either.
    for _ in 0..256 {
        f.code(OPERATOR_TOKEN, "view").await;
    }
    let (_, query) = link_back(&f.send(authorize(&[])).await);
    assert_eq!(query["error"], "temporarily_unavailable");
}

/// Anyone can host a client document, so a verified app is not a trusted one:
/// this server must not send a visitor to it by itself.
#[tokio::test]
async fn a_hostile_client_cannot_use_the_server_as_an_open_redirect() {
    const ID: &str = "https://evil.example/c.json";
    const TO: &str = "https://evil.example/x?u=%22%3E%3Cscript%3E";
    let f = fixture();
    let document = json!({"client_id":ID,"client_name":"\"><script>x</script>",
        "redirect_uris":[TO],"token_endpoint_auth_method":"none"});
    f.documents
        .0
        .lock()
        .unwrap()
        .insert(ID.to_owned(), document.to_string());
    for bad in [
        ("response_type", Some("x")),
        ("resource", Some("https://evil.example/mcp")),
        ("code_challenge", None),
    ] {
        let page = f
            .send(authorize(&[
                ("client_id", Some(ID)),
                ("redirect_uri", Some(TO)),
                ("state", Some("\"><meta http-equiv=refresh content=0>")),
                bad,
            ]))
            .await;
        let (to, query) = link_back(&page);
        assert_eq!(to, "https://evil.example/x");
        assert_eq!(query["u"], "\"><script>");
        assert!(page.text.contains("goes to <strong>evil.example</strong>"));
    }
}

#[tokio::test]
async fn signing_in_returns_tokens_once_and_the_key_never_leaves() {
    let f = fixture();
    let id = f.open(&[]).await;
    let done = f.send(submit(&id, &[])).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER);
    assert_protected(&done);
    let (to, query) = done.sent_to();
    assert_eq!(to, REDIRECT);
    assert_eq!(query["iss"], ORIGIN);
    assert_eq!(query["state"], STATE);
    let issued = f.exchange(&query["code"], &[]).await;
    assert_protected(&issued);
    let body = issued.json();
    assert_eq!(body["token_type"], "Bearer");
    assert_eq!(body["expires_in"], 900);
    assert_eq!(body["scope"], "view");
    for text in [&done.text, &format!("{:?}", done.headers), &issued.text] {
        assert!(!text.contains("operator-secret"));
    }
    // The stored file holds neither the key nor a token.
    let stored = std::fs::read_to_string(f.dir.join("grants.json")).unwrap();
    for secret in ["operator-secret", body["access_token"].as_str().unwrap()] {
        assert!(!stored.contains(secret));
    }
    // The page's request and the code are both spent.
    let again = f.send(submit(&id, &[])).await;
    assert_eq!(again.status, StatusCode::BAD_REQUEST);
    assert!(again.text.contains("This request has expired"));
    assert!(!again.headers.contains_key("location"));
    let reused = f.exchange(&query["code"], &[]).await;
    assert_eq!(reused.json()["error"], "invalid_grant");
    assert!(f.oauth.grants().is_empty(), "reuse revokes the grant");
}

#[tokio::test]
async fn the_post_needs_our_own_origin_and_a_live_request() {
    let f = fixture();
    let id = f.open(&[]).await;
    for origin in [
        None,
        Some("null"),
        Some("https://evil.example"),
        Some("http://conspect.example"),
        Some("https://conspect.example:8443"),
    ] {
        let mut request = submit(&id, &[]);
        request.headers_mut().remove(header::ORIGIN);
        if let Some(origin) = origin {
            request
                .headers_mut()
                .insert(header::ORIGIN, origin.parse().unwrap());
        }
        let page = f.send(request).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{origin:?}");
        assert!(!page.headers.contains_key("location"));
    }
    let mut two = submit(&id, &[]);
    two.headers_mut()
        .append(header::ORIGIN, "https://evil.example".parse().unwrap());
    assert_eq!(f.send(two).await.status, StatusCode::FORBIDDEN);

    for changes in [
        [("request", Some("made-up"))],
        [("request", None)],
        [("access", Some("admin"))],
        [("access", None)],
        [("action", None)],
    ] {
        let page = f.send(submit(&id, &changes)).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{changes:?}");
        assert!(!page.headers.contains_key("location"));
        assert_protected(&page);
    }
    let mut json = submit(&id, &[]);
    json.headers_mut()
        .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    assert_eq!(f.send(json).await.status, StatusCode::BAD_REQUEST);
    let mut huge = submit(&id, &[]);
    *huge.body_mut() = Body::from("a".repeat(17 * 1024));
    assert_eq!(f.send(huge).await.status, StatusCode::BAD_REQUEST);

    // None of that spent the request; only time ends it.
    f.clock.advance(300);
    let page = f.send(submit(&id, &[])).await;
    assert!(page.text.contains("This request has expired"));
}

#[tokio::test]
async fn a_wrong_key_offers_a_new_attempt_with_the_same_choice_and_expiry() {
    let f = fixture();
    let id = f.open(&[]).await;
    f.clock.advance(200);
    let mut id = id;
    for key in ["operator-key.WRONG", "nonsense", "", "  "] {
        let changes = [("key", Some(key)), ("access", Some("operate"))];
        let page = f.send(submit(&id, &changes)).await;
        assert_eq!(page.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(page.text.contains("That key was not accepted"));
        assert!(page.text.contains("value=\"operate\" checked"));
        assert!(page
            .text
            .contains("<meta name=\"referrer\" content=\"same-origin\">"));
        assert!(!page.text.contains("WRONG") && !page.text.contains("nonsense"));
        assert_eq!(form_action(&page), "'self' https://app.example");
        assert_protected(&page);
        let next = page.request_id();
        assert_ne!(next, id);
        // The used id is dead.
        let old = f.send(submit(&id, &[])).await;
        assert!(old.text.contains("This request has expired"));
        id = next;
    }
    // The new request still works, but keeps the original five minutes.
    f.clock.advance(100);
    let page = f.send(submit(&id, &[])).await;
    assert!(page.text.contains("This request has expired"));
}

#[tokio::test]
async fn a_view_only_key_cannot_grant_operate() {
    let f = fixture();
    let id = f.open(&[]).await;
    let changes = [("key", Some(VIEWER_TOKEN)), ("access", Some("operate"))];
    let page = f.send(submit(&id, &changes)).await;
    assert_eq!(page.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.text.contains("That key can only view"));
    assert!(page.text.contains("value=\"view\" checked"));
    assert!(!page.text.contains("viewer-secret"));
    let changes = [("key", Some(VIEWER_TOKEN))];
    let done = f.send(submit(&page.request_id(), &changes)).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn cancel_tells_the_app_and_needs_no_key() {
    let f = fixture();
    let id = f.open(&[]).await;
    let changes = [("key", None), ("action", Some("cancel"))];
    let sent = f.send(submit(&id, &changes)).await;
    assert_eq!(sent.status, StatusCode::SEE_OTHER);
    let (to, query) = sent.sent_to();
    assert_eq!(
        (to.as_str(), query["error"].as_str()),
        (REDIRECT, "access_denied")
    );
    assert_eq!(
        (query["iss"].as_str(), query["state"].as_str()),
        (ORIGIN, STATE)
    );
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

/// The address in the hand-back page, checked to be the same in both places.
fn hand_back_url(page: &Answer) -> String {
    let (_, rest) = page
        .text
        .split_once("<meta http-equiv=\"refresh\" content=\"0;url=")
        .unwrap();
    let refresh = unescape(rest.split('"').next().unwrap());
    let (_, rest) = page.text.split_once("<a href=\"").unwrap();
    assert_eq!(unescape(rest.split('"').next().unwrap()), refresh);
    refresh
}

#[tokio::test]
async fn an_ipv6_loopback_app_gets_the_hand_back_page_for_every_result() {
    let f = fixture();
    for state in [
        STATE,
        "\"><script>alert(1)</script>",
        "0;url=https://evil.example/",
        "';url=\"https://evil.example\"",
        "\r\nLocation: https://evil.example\r\n",
        "&code=forged&iss=https://evil.example",
        "\u{202e}\u{0}é",
        "&quot;&#x22;",
    ] {
        for (changes, key, value) in [
            ([("action", Some("connect"))], "code", None),
            ([("action", Some("cancel"))], "error", Some("access_denied")),
        ] {
            let id = f.open(&[V6[0], ("state", Some(state))]).await;
            let page = f.send(submit(&id, &changes)).await;
            f.clock.advance(60);
            assert_eq!(page.status, StatusCode::OK);
            assert!(!page.headers.contains_key("location"));
            assert_protected(&page);
            assert_eq!(form_action(&page), "'none'");
            assert!(!page.text.contains("<form") && !page.text.contains("<script"));
            assert!(!page.text.contains("name=\"referrer\""));
            let (to, query) = split(&hand_back_url(&page));
            assert_eq!(to, "http://[::1]:53682/callback");
            assert_eq!(query["state"], state);
            assert_eq!(query["iss"], ORIGIN);
            assert_eq!(query.len(), 3);
            if let Some(value) = value {
                assert_eq!(query[key], value);
            } else {
                assert_eq!(query[key].len(), 43);
            }
        }
    }
    // Before any POST there is no hand-back, only a link.
    let sent = f.send(authorize(&[V6[0], ("resource", None)])).await;
    assert_eq!(link_back(&sent).0, "http://[::1]:53682/callback");
}

#[tokio::test]
async fn an_error_after_the_post_also_uses_the_hand_back_page() {
    let f = fixture();
    let id = f.open(&V6).await;
    // The table fills while the page is open.
    for _ in 0..256 {
        f.code(OPERATOR_TOKEN, "view").await;
    }
    let page = f.send(submit(&id, &[])).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.text);
    let (_, query) = split(&hand_back_url(&page));
    assert_eq!(query["error"], "temporarily_unavailable");
    assert_eq!(query["iss"], ORIGIN);
}

#[tokio::test]
async fn a_code_only_works_for_the_request_it_answered() {
    let f = fixture();
    for (changes, expected) in [
        (
            ("client_id", Some("https://other.example/c")),
            "invalid_grant",
        ),
        (
            ("redirect_uri", Some("https://app.example/other")),
            "invalid_grant",
        ),
        (("code_verifier", Some(CHALLENGE)), "invalid_grant"),
        (("resource", Some(ORIGIN)), "invalid_target"),
        (("resource", None), "invalid_request"),
        (("client_id", None), "invalid_request"),
        (("redirect_uri", None), "invalid_request"),
        (("code_verifier", None), "invalid_request"),
        (("grant_type", Some("password")), "unsupported_grant_type"),
        (("grant_type", None), "invalid_request"),
    ] {
        let code = f.code(OPERATOR_TOKEN, "view").await;
        let refused = f.exchange(&code, &[changes]).await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST);
        assert_eq!(refused.json()["error"], expected, "{changes:?}");
        assert_protected(&refused);
        f.clock.advance(60);
    }
    let code = f.code(OPERATOR_TOKEN, "view").await;
    f.clock.advance(60);
    assert_eq!(
        f.exchange(&code, &[]).await.json()["error"],
        "invalid_grant"
    );
    assert!(f.oauth.grants().is_empty());
}

/// `ChatGPT` prefers `private_key_jwt` and also lists `none`. Its live document.
#[tokio::test]
async fn chatgpt_signs_in_without_a_client_assertion() {
    const ID: &str = "https://chatgpt.com/oauth/client.json";
    const BACK: &str = "https://chatgpt.com/connector_platform_oauth_redirect";
    let f = fixture();
    f.documents.0.lock().unwrap().insert(
        ID.to_owned(),
        include_str!("../../src/oauth/chatgpt-client.json").to_owned(),
    );
    let chatgpt = [("client_id", Some(ID)), ("redirect_uri", Some(BACK))];
    let id = f.open(&chatgpt).await;
    let (to, query) = f.send(submit(&id, &[])).await.sent_to();
    assert_eq!(to, BACK);
    let tokens = Tokens::of(&f.exchange(&query["code"], &chatgpt).await);
    let renewed = f.refresh(&tokens.refresh, &[("client_id", Some(ID))]).await;
    assert_eq!(renewed.status, StatusCode::OK);
}

#[tokio::test]
async fn a_client_credential_is_refused_not_ignored() {
    let f = fixture();
    let code = f.code(OPERATOR_TOKEN, "view").await;
    for extra in [
        ("client_assertion", Some("x.y.z")),
        (
            "client_assertion_type",
            Some("urn:ietf:params:oauth:client-assertion-type:jwt-bearer"),
        ),
        ("client_secret", Some("x")),
    ] {
        let refused = f.exchange(&code, &[extra]).await;
        assert_eq!(refused.status, StatusCode::UNAUTHORIZED, "{extra:?}");
        assert_eq!(refused.json()["error"], "invalid_client");
        assert!(refused.headers.contains_key("www-authenticate"));
    }
    for path in ["/oauth/token", "/oauth/revoke"] {
        let mut basic = post(path, &[("client_id", CLIENT)]);
        basic
            .headers_mut()
            .insert(header::AUTHORIZATION, "Basic eDp5".parse().unwrap());
        assert_eq!(f.send(basic).await.json()["error"], "invalid_client");
    }
    // None of that spent the code.
    Tokens::of(&f.exchange(&code, &[]).await);
}

#[tokio::test]
async fn refresh_rotates_and_replay_ends_the_connection() {
    let f = fixture();
    let first = f.sign_in(OPERATOR_TOKEN, "operate").await;
    for (changes, expected) in [
        (
            ("client_id", Some("https://other.example/c")),
            "invalid_grant",
        ),
        (("resource", Some(ORIGIN)), "invalid_target"),
        (("resource", None), "invalid_request"),
        (("refresh_token", Some("junk")), "invalid_grant"),
        (("refresh_token", None), "invalid_request"),
    ] {
        let refused = f.refresh(&first.refresh, &[changes]).await;
        assert_eq!(refused.json()["error"], expected, "{changes:?}");
    }
    let second = Tokens::of(&f.refresh(&first.refresh, &[]).await);
    assert_ne!(first.refresh, second.refresh);
    let third = Tokens::of(&f.refresh(&second.refresh, &[]).await);
    let replay = f.refresh(&first.refresh, &[]).await;
    assert_eq!(replay.json()["error"], "invalid_grant");
    let dead = f.refresh(&third.refresh, &[]).await;
    assert_eq!(dead.json()["error"], "invalid_grant");
}

#[tokio::test]
async fn an_app_can_sign_itself_out() {
    let f = fixture();
    let tokens = f.sign_in(OPERATOR_TOKEN, "view").await;
    let revoke = |token: &str, client: &str| {
        post("/oauth/revoke", &[("token", token), ("client_id", client)])
    };
    let other = f
        .send(revoke(&tokens.refresh, "https://other.example/c"))
        .await;
    assert_eq!(other.status, StatusCode::OK);
    assert_eq!(f.oauth.grants().len(), 1, "another app cannot revoke it");
    let done = f.send(revoke(&tokens.refresh, CLIENT)).await;
    assert_eq!(done.status, StatusCode::OK);
    assert!(f.oauth.grants().is_empty());
    let unknown = f.send(revoke("junk", CLIENT)).await;
    assert_eq!(unknown.status, StatusCode::OK);
    let bad = f
        .send(post("/oauth/revoke", &[("client_id", CLIENT)]))
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn each_address_is_limited_on_its_own() {
    let f = fixture();
    // Key attempts: ten, then one every 30 seconds.
    let mut id = f.open(&[]).await;
    for _ in 0..10 {
        let wrong = submit(&id, &[("key", Some("operator-key.no"))]);
        let page = f.send(from_peer(wrong, "2001:db8:0:1::1")).await;
        assert_eq!(page.status, StatusCode::UNPROCESSABLE_ENTITY);
        id = page.request_id();
    }
    let page = f.send(from_peer(submit(&id, &[]), "2001:db8:0:1::2")).await;
    assert_eq!(page.status, StatusCode::TOO_MANY_REQUESTS, "same /64");
    assert_eq!(page.header("retry-after"), "30");
    assert!(page.text.contains("Wait 30 seconds"));
    assert!(!page.headers.contains_key("location"));
    assert_protected(&page);
    let id = f.open(&[]).await;
    let other = f.send(from_peer(submit(&id, &[]), "2001:db8:0:2::1")).await;
    assert_eq!(other.status, StatusCode::SEE_OTHER);
    let id = f.open(&[]).await;
    f.clock.advance(30);
    let later = f.send(from_peer(submit(&id, &[]), "2001:db8:0:1::1")).await;
    assert_eq!(later.status, StatusCode::SEE_OTHER);

    let limited = |request: fn() -> axum::http::Request<Body>| {
        let f = &f;
        async move {
            for _ in 0..100 {
                let page = f.send(from_peer(request(), "2001:db8:0:9::1")).await;
                if page.status == StatusCode::TOO_MANY_REQUESTS {
                    assert!(page.header("retry-after").parse::<u64>().unwrap() > 0);
                    return true;
                }
            }
            false
        }
    };
    assert!(limited(|| authorize(&[])).await);
    assert!(limited(|| post("/oauth/token", &[])).await);
}

#[tokio::test]
async fn sign_ins_and_their_ends_are_audited_with_grant_and_parent_key() {
    let f = fixture();
    let tokens = f.sign_in(ADMIN_TOKEN, "operate").await;
    let id = f.oauth.grants()[0].id.key_id();
    f.send(post(
        "/oauth/revoke",
        &[("token", &tokens.access), ("client_id", CLIENT)],
    ))
    .await;
    let entries = f.state.audit.list(Some(&id)).unwrap();
    assert_eq!(entries.len(), 2);
    let created = serde_json::to_value(&entries[1]).unwrap();
    assert_eq!(created["actor"], "admin-key");
    assert_eq!(created["action"], "create");
    assert_eq!(created["parent_key_id"], "admin-key");
    let ended = serde_json::to_value(&entries[0]).unwrap();
    assert_eq!(ended["actor"], id);
    assert_eq!(ended["action"], "delete");
    assert_eq!(ended["parent_key_id"], "admin-key");
}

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

    let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(text.contains("MCP sign-in approved"), "capturing works");
    for secret in [
        "WRONGKEY",
        "operator-secret",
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
