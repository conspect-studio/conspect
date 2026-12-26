//! From v0.1.10 to this version and back (#1139).

use axum::http::StatusCode;
use multiview_control::auth::provision_admin_keys_with;
use multiview_control::oauth;
use serde_json::json;

use super::fixture::*;
use super::registered::add;
use super::support::OPERATOR_TOKEN;

/// `grants.json` as the published v0.1.10 binary wrote it on 2026-12-26, after
/// two sign-ins and a refresh. The key `admin.upgrade-fixture`, the peppers and
/// the tokens belong to a server that existed for one second.
const V0_1_10: &str = r#"{"version":1,"pepper":"nG-t3I778XKVqvC4BLc42Qcd2RC9-MH0u4pQvWatf7k","refresh_key":"9k4T36WetKESvp5bsJmiU0oK_gVGm4E-96N7srqQDIo","grants":[{"id":"b42bc5dc8ab03ed69974b862ce2b01af","client":{"id":"https://claude.ai/oauth/claude-code-client-metadata","host":"claude.ai","name":"Claude Code"},"parent_key_id":"admin","parent_verifier":"Ct9-4vqLTw8EgeYtBYJg_0RhmOeV7fvVMFtZXIL-KC4","access":"operate","created_at":1798253448,"last_used_at":1798253448,"refresh":"Py8xXHhrfNLewIqkHR_T36senG_aA-SA6EONMBuLFzM","refreshed_at":1798253448,"previous":{"digest":"P4ULjQIP6mfSy02qodG_meArsN05XP9Bsi1c1l68F3c","rotated_at":1798253448},"tokens":[{"digest":"YQlh9Nz_RzDt5445SUQwa3Z-OW_3jX7ewnj_F5cHdF0","expires_at":1798254348},{"digest":"FR9yGIbT-WMabGwJBZiUolP0qKm1vmYuJghQrkpHwZ0","expires_at":1798254348}]},{"id":"11866d2cf0ef0d7ad1ef1750e3aa913f","client":{"id":"https://claude.ai/oauth/claude-code-client-metadata","host":"claude.ai","name":"Claude Code"},"parent_key_id":"admin","parent_verifier":"Ct9-4vqLTw8EgeYtBYJg_0RhmOeV7fvVMFtZXIL-KC4","access":"view","created_at":1798253449,"last_used_at":null,"refresh":"6Gmh5_gUx8u2hxPiB3-FPTo966ZK5MpteyBSZ1isJbs","refreshed_at":1798253449,"previous":null,"tokens":[{"digest":"8l4WAbbVCfn8-DJfyVtazHsus53GAEayXrmaHkaoPhQ","expires_at":1798254349}]}]}"#;
/// The refresh token of its first grant.
const V0_1_10_REFRESH: &str =
    "fM5ijj9jfgz6Y-pwAPwylw_EmmeWtWOXDyep2TB6sPC0K8XcirA-1pl0uGLOKwGvSONXgZipOfuGQFCvb4cOJw";
const CLAUDE_CODE: &str = "https://claude.ai/oauth/claude-code-client-metadata";

/// The parser of v0.1.10, copied from its `oauth/table.rs`: any other field,
/// version or shape turned sign-in off as a whole.
mod v0_1_10 {
    #![allow(dead_code)] // reason: the fields are here to be checked by serde.
    use serde::Deserialize;

    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum Access {
        View,
        Operate,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Client {
        id: String,
        host: String,
        name: String,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct AccessToken {
        digest: String,
        expires_at: u64,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Previous {
        digest: String,
        rotated_at: u64,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Grant {
        id: String,
        client: Client,
        parent_key_id: String,
        parent_verifier: String,
        access: Access,
        created_at: u64,
        last_used_at: Option<u64>,
        refresh: String,
        refreshed_at: u64,
        previous: Option<Previous>,
        tokens: Vec<AccessToken>,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Table {
        version: u32,
        pepper: String,
        refresh_key: String,
        grants: Vec<Grant>,
    }

    /// The number of grants v0.1.10 would load, or its refusal.
    pub(super) fn load(raw: &str) -> Result<usize, String> {
        let table: Table = serde_json::from_str(raw).map_err(|e| e.to_string())?;
        if table.version != 1 {
            return Err("version".to_owned());
        }
        Ok(table.grants.len())
    }
}

fn stored(f: &Fixture, file: &str) -> String {
    std::fs::read_to_string(f.dir.join(file)).unwrap()
}

#[tokio::test]
async fn a_file_from_v0_1_10_loads_unchanged_and_its_apps_still_work() {
    let f = fixture();
    std::fs::write(f.dir.join("grants.json"), V0_1_10).unwrap();
    let keys =
        |pepper| provision_admin_keys_with(Some("upgrade-fixture".to_owned()), Some(pepper)).0;
    let f = f.restart_with(keys);
    assert_eq!(f.oauth.grants().len(), 2);
    assert_eq!(stored(&f, "grants.json"), V0_1_10, "loading writes nothing");
    assert!(!f.dir.join("registered.json").exists());

    // Written back, the untouched grants are the same bytes.
    f.sign_in("admin.upgrade-fixture", "view").await;
    let ours = f
        .oauth
        .grants()
        .into_iter()
        .find(|g| g.created_at == 1_800_000_000);
    f.oauth.revoke(ours.unwrap().id).await.unwrap().unwrap();
    assert_eq!(stored(&f, "grants.json"), V0_1_10);

    let as_claude = [("client_id", Some(CLAUDE_CODE))];
    let renewed = f.refresh(V0_1_10_REFRESH, &as_claude).await;
    Tokens::of(&renewed);
    assert_eq!(v0_1_10::load(&stored(&f, "grants.json")), Ok(2));
}

#[tokio::test]
async fn v0_1_10_reads_our_grants_and_never_sees_a_registered_app() {
    let f = fixture();
    let document = f.sign_in(OPERATOR_TOKEN, "operate").await;
    let app = add(&f).await;
    let ours = app.sign_in(&f).await;
    let grants = stored(&f, "grants.json");
    assert_eq!(v0_1_10::load(&grants), Ok(1), "only the metadata client");
    for hidden in [&app.id, "registered", "app-"] {
        assert!(!grants.contains(hidden));
    }
    // The proof that the copied parser is strict.
    let extra = grants.replacen("{", "{\"apps\":[],", 1);
    assert!(v0_1_10::load(&extra).is_err());
    assert!(v0_1_10::load(&stored(&f, "registered.json")).is_err());

    // v0.1.10 runs in between and rewrites its file: it ends the connection of
    // the metadata client. It leaves the other file alone.
    let mut table: serde_json::Value = serde_json::from_str(&grants).unwrap();
    table["grants"] = json!([]);
    std::fs::write(f.dir.join("grants.json"), table.to_string()).unwrap();
    let f = f.restart();
    let gone = f.refresh(&document.refresh, &[]).await;
    assert_eq!(gone.json()["error"], "invalid_grant");
    Tokens::of(&app.refresh(&f, &ours.refresh).await);
}

#[tokio::test]
async fn a_restart_keeps_registered_apps_and_a_changed_key_ends_their_connections() {
    let f = fixture();
    let app = add(&f).await;
    let tokens = app.sign_in(&f).await;
    let f = f.restart();
    let tokens = Tokens::of(&app.refresh(&f, &tokens.refresh).await);
    let old = stored(&f, "registered.json");

    let changed = |pepper| {
        let mut keys = super::support::seeded_keys_with(Some(pepper));
        let principal = keys.principal_for_key("operator-key").unwrap();
        keys.register("operator-key", "changed", principal);
        keys
    };
    let f = f.restart_with(changed);
    assert!(f.oauth.grants().is_empty());
    let refused = app.refresh(&f, &tokens.refresh).await;
    assert_eq!(
        refused.json()["error"],
        "invalid_grant",
        "the app itself stays"
    );
    // A copy of the file from before the change does not bring them back.
    std::fs::write(f.dir.join("registered.json"), &old).unwrap();
    assert!(f.restart_with(changed).oauth.grants().is_empty());
    // It was ended durably: the old key does not revive it either.
    let f = f.restart();
    assert!(f.oauth.grants().is_empty());
    assert_eq!(f.oauth.apps().unwrap().len(), 1);
}

#[tokio::test]
async fn losing_either_file_fails_closed() {
    // Without `grants.json` there is a new pepper: no verifier matches.
    let f = fixture();
    let app = add(&f).await;
    let tokens = app.sign_in(&f).await;
    std::fs::remove_file(f.dir.join("grants.json")).unwrap();
    let f = f.restart();
    assert!(f.oauth.grants().is_empty());
    let refused = app.refresh(&f, &tokens.refresh).await;
    assert_eq!(refused.json()["error"], "invalid_grant");
    app.sign_in(&f).await;

    // Without `registered.json` the app is gone:
    // nothing knows its secret.
    std::fs::remove_file(f.dir.join("registered.json")).unwrap();
    let f = f.restart();
    assert!(f.oauth.grants().is_empty() && f.oauth.apps().unwrap().is_empty());
    let refused = app.refresh(&f, &tokens.refresh).await;
    assert_eq!(refused.json()["error"], "invalid_client");
}

#[tokio::test]
async fn an_unusable_registered_file_turns_off_registered_apps_only() {
    use std::os::unix::fs::PermissionsExt as _;
    let f = fixture();
    let app = add(&f).await;
    let ours = app.sign_in(&f).await;
    let mut document = f.sign_in(OPERATOR_TOKEN, "view").await;
    let path = f.dir.join("registered.json");
    let good = stored(&f, "registered.json");
    let mode =
        |mode| std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    for (content, permissions) in [("{", 0o600), (good.as_str(), 0o644)] {
        std::fs::write(&path, content).unwrap();
        mode(permissions);
        let f = f.restart();
        assert!(f.oauth.apps().is_none());
        assert_eq!(f.oauth.grants().len(), 1);
        document = Tokens::of(&f.refresh(&document.refresh, &[]).await);
        let refused = app.refresh(&f, &ours.refresh).await;
        assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
        assert_eq!(app.page(&f, &[]).await.status, StatusCode::BAD_REQUEST);
        let listed = f.send(super::registered::list()).await.json();
        assert_eq!(listed, json!({"available":false,"apps":[]}));
        for request in [
            super::registered::add_home(),
            super::registered::remove(&app.id),
        ] {
            let failed = f.send(request).await;
            assert_eq!(failed.status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(
                failed.json()["type"],
                "/problems/registered-apps-unavailable"
            );
        }
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            content,
            "left alone"
        );
    }
    // Repaired, it works again.
    mode(0o600);
    let f = f.restart();
    Tokens::of(&app.refresh(&f, &ours.refresh).await);
}

#[tokio::test]
async fn an_unusable_grant_file_turns_off_sign_in_and_changes_neither_file() {
    let f = fixture();
    let app = add(&f).await;
    app.sign_in(&f).await;
    let registered = stored(&f, "registered.json");
    std::fs::write(f.dir.join("grants.json"), "{").unwrap();
    assert!(oauth::load(&f.dir).is_err());
    assert_eq!(stored(&f, "grants.json"), "{");
    assert_eq!(stored(&f, "registered.json"), registered);
}
