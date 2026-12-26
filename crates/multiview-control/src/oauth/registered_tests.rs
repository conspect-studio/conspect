#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
use super::super::table::{Access, Approval, Caller, Client, Parents as _, Table, MAX_GRANTS};
use super::super::testing::{code, Keys};
use super::*;
use crate::auth::Role;

const T0: u64 = 1_800_000_000;

fn new_app(uri: &str) -> Result<NewApp, Unusable> {
    NewApp::new("App", vec![uri.to_owned()])
}

#[test]
fn an_app_id_is_random_and_can_never_be_a_url() {
    let id = AppId::generate().unwrap();
    assert_ne!(id, AppId::generate().unwrap());
    let text = id.to_string();
    assert_eq!(text.len(), 4 + 32, "128 bits in hex");
    assert!(!text.contains([':', '/']) && url::Url::parse(&text).is_err());
    assert_eq!(AppId::parse(&text), Some(id));
    let upper = format!("app-{}", text[4..].to_uppercase());
    for other in [&text[4..], &upper, "app-", "https://a.example/app-1", ""] {
        assert_eq!(AppId::parse(other), None, "{other}");
    }
}

#[test]
fn redirects_are_https_with_a_name_or_http_to_this_computer() {
    for good in [
        "https://app.example/cb",
        "https://app.example:8443/cb?x=1",
        "https://localhost:8123/cb",
        "http://localhost/cb",
        "http://127.0.0.1:1/cb",
        "http://[::1]:8123/cb",
        MY_HOME_ASSISTANT,
    ] {
        assert!(new_app(good).is_ok(), "{good}");
    }
    let long = format!("https://app.example/{}", "a".repeat(500));
    for bad in [
        "http://app.example/cb",
        "http://homeassistant.local:8123/cb",
        "https://192.0.2.1/cb",
        "https://127.0.0.1/cb",
        "https://[::1]/cb",
        "https://[2001:db8::1]/cb",
        "https://localhost./cb",
        "https://x.localhost/cb",
        "https://user@app.example/cb",
        "https://app.example/cb#x",
        "https://APP.example/cb",
        "https://app.example/a/../cb",
        "app://callback",
        "javascript:alert(1)",
        "",
        &long,
    ] {
        assert_eq!(new_app(bad), Err(Unusable::Redirect), "{bad}");
    }
    let many = |n: usize| (0..n).map(|n| format!("https://app.example/{n}")).collect();
    assert!(NewApp::new("App", many(MAX_APP_REDIRECTS)).is_ok());
    for n in [0, MAX_APP_REDIRECTS + 1] {
        assert_eq!(NewApp::new("App", many(n)), Err(Unusable::RedirectCount));
    }
    let twice = vec!["https://app.example/".to_owned(); 2];
    assert_eq!(NewApp::new("App", twice), Err(Unusable::RepeatedRedirect));
}

#[test]
fn home_assistant_returns_through_its_page_or_to_its_own_origin() {
    let redirect = |address| NewApp::home_assistant("HA", address).map(|app| app.redirect_uris);
    assert_eq!(redirect(None).unwrap(), [MY_HOME_ASSISTANT]);
    for (address, expected) in [
        (
            "https://home.example",
            "https://home.example/auth/external/callback",
        ),
        (
            " https://home.example:8123/ ",
            "https://home.example:8123/auth/external/callback",
        ),
        (
            "http://localhost:8123",
            "http://localhost:8123/auth/external/callback",
        ),
    ] {
        assert_eq!(redirect(Some(address)).unwrap(), [expected]);
    }
    for bad in [
        "http://homeassistant.local:8123",
        "https://192.0.2.1:8123",
        "https://home.example/lovelace",
        "https://home.example?x=1",
        "https://home.example/#x",
        "https://user@home.example",
        "https://home.example//",
        "home.example",
        "",
    ] {
        assert_eq!(redirect(Some(bad)), Err(Unusable::HomeAssistant), "{bad}");
    }
}

#[test]
fn a_name_is_visible_text_of_80_characters_at_most() {
    let name = |name: &str| NewApp::new(name, vec![MY_HOME_ASSISTANT.to_owned()]);
    assert_eq!(name("  Küche <1>  ").unwrap().name, "Küche <1>");
    assert!(name(&"é".repeat(80)).is_ok());
    assert_eq!(name(&"é".repeat(81)), Err(Unusable::LongName));
    assert_eq!(name(" \n "), Err(Unusable::NoName));
    for hidden in ["a\u{202e}b", "a\nb", "a\u{0}b", "a\u{200b}b"] {
        assert_eq!(name(hidden), Err(Unusable::HiddenCharacters));
    }
}

#[test]
fn a_secret_has_256_bits_and_only_its_digest_is_kept() {
    let mut registry = Registry::create().unwrap();
    let app = || new_app("https://app.example/cb").unwrap();
    let added = registry.add(app(), T0).unwrap();
    let other = registry.add(app(), T0).unwrap();
    assert_eq!(added.secret.len(), 43, "32 bytes in base64url");
    assert!(added.app.has_secret(&added.secret));
    for wrong in [&other.secret, &added.secret[1..], ""] {
        assert!(!added.app.has_secret(wrong));
    }
    let stored = String::from_utf8(registry.to_bytes().unwrap()).unwrap();
    let debug = format!("{added:?} {registry:?}");
    for text in [stored, debug] {
        assert!(!text.contains(&added.secret));
    }
}

/// The largest possible file must still be readable at the next start.
#[test]
fn a_full_file_is_accepted_by_the_store() {
    use super::super::store;
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap().join("oauth");
    let mut table = store::load(&dir).unwrap();
    let keys = Keys::default();
    let key_id = "k".repeat(200);
    keys.set(table.pepper(), &key_id, "secret", Role::Operator);
    let registry = table.registered_mut().unwrap();
    let host = format!("https://{}.example/", vec!["a".repeat(60); 4].join("."));
    let mut last = None;
    for _ in 0..MAX_APPS {
        let uris = (0..MAX_APP_REDIRECTS)
            .map(|n| format!("{host}{n}{}", "b".repeat(511 - host.len())))
            .collect();
        let new = NewApp::new(&"\u{1f3e0}".repeat(MAX_APP_NAME), uris).unwrap();
        last = Some(registry.add(new, T0).unwrap());
    }
    let more = new_app("https://app.example/cb").unwrap();
    assert_eq!(registry.add(more, T0).unwrap_err(), OAuthError::Full);
    let app = last.unwrap().app;
    let return_host = "a".repeat(250);
    for _ in 0..MAX_GRANTS {
        let approval = Approval {
            client: Client::Registered(app.client(&return_host)),
            parent: keys.parent(&key_id).unwrap(),
            access: Access::View,
        };
        let first = table.open(approval, code(), &keys, T0).unwrap();
        let caller = Caller::App(app.id);
        table
            .refresh(&first.refresh, &caller, &keys, T0)
            .unwrap()
            .unwrap();
    }
    store::save(&dir, &table, Kind::Registered).unwrap();
    let loaded = store::load(&dir).unwrap();
    assert_eq!(loaded.registered().unwrap().apps().len(), MAX_APPS);
    assert_eq!(loaded.all_grants().count(), MAX_GRANTS);
}

#[test]
fn a_malformed_registered_file_is_refused() {
    let mut table = Table::create().unwrap();
    let keys = Keys::default();
    let parent = keys.set(table.pepper(), "op", "secret", Role::Operator);
    let registry = table.registered_mut().unwrap();
    let new = new_app("https://app.example/cb").unwrap();
    let app = registry.add(new, T0).unwrap().app;
    let approval = |client| Approval {
        client,
        parent: parent.clone(),
        access: Access::View,
    };
    let ours = approval(Client::Registered(app.client("app.example")));
    table.open(ours, code(), &keys, T0).unwrap();
    let document = approval(super::super::testing::client());
    table.open(document, code(), &keys, T0).unwrap();

    let raw = table.registered().unwrap().to_bytes().unwrap();
    let good: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    let foreign: serde_json::Value = serde_json::from_slice(&table.to_bytes().unwrap()).unwrap();
    assert_eq!(good["grants"].as_array().unwrap().len(), 1);
    assert_eq!(foreign["grants"].as_array().unwrap().len(), 1);
    let edit = |change: &dyn Fn(&mut serde_json::Value)| {
        let mut value = good.clone();
        change(&mut value);
        Registry::parse(value.to_string().as_bytes()).err()
    };
    assert_eq!(edit(&|_| {}), None);
    let bad: [&dyn Fn(&mut serde_json::Value); 8] = [
        &|v| v["version"] = 2.into(),
        &|v| v["extra"] = 1.into(),
        &|v| v["refresh_key"] = "short".into(),
        &|v| v["apps"][0]["id"] = "https://app.example/c".into(),
        &|v| v["apps"][0]["secret"] = "short".into(),
        // A grant of an app that is not here, and one of the other kind.
        &|v| v["apps"] = serde_json::json!([]),
        &|v| v["grants"][0] = foreign["grants"][0].clone(),
        &|v| {
            let twin = v["apps"][0].clone();
            v["apps"].as_array_mut().unwrap().push(twin);
        },
    ];
    for (n, change) in bad.into_iter().enumerate() {
        assert_eq!(edit(change), Some(OAuthError::Storage), "{n}");
    }
    // Nor does `grants.json` take a registered app's grant.
    let mut mixed = foreign;
    mixed["grants"][0] = good["grants"][0].clone();
    assert!(Table::parse(mixed.to_string().as_bytes()).is_err());
}

#[test]
fn removing_an_app_removes_its_grants_and_no_others() {
    let mut table = Table::create().unwrap();
    let keys = Keys::default();
    let parent = keys.set(table.pepper(), "op", "secret", Role::Operator);
    let mut add = || {
        let new = new_app("https://app.example/cb").unwrap();
        table.registered_mut().unwrap().add(new, T0).unwrap().app
    };
    let (gone, kept) = (add(), add());
    let mut open = |client| {
        let approval = Approval {
            client,
            parent: parent.clone(),
            access: Access::View,
        };
        table.open(approval, code(), &keys, T0)
    };
    let of = |app: &App| Client::Registered(app.client("app.example"));
    open(of(&gone)).unwrap();
    open(of(&gone)).unwrap();
    let other = open(of(&kept)).unwrap();
    let document = open(super::super::testing::client()).unwrap();
    let removed = table.registered_mut().unwrap().remove(gone.id).unwrap();
    assert_eq!(removed.grants.len(), 2);
    assert!(table.registered_mut().unwrap().remove(gone.id).is_none());
    let left: Vec<_> = table.all_grants().map(|g| g.id).collect();
    assert_eq!(left, [document.grant, other.grant]);
    // A code approved before the removal opens nothing after it.
    let approval = Approval {
        client: of(&gone),
        parent,
        access: Access::View,
    };
    let late = table.open(approval, code(), &keys, T0);
    assert_eq!(late.unwrap_err(), OAuthError::Refused);
}
