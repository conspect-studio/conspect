//! Client ID Metadata Documents: the client id is an HTTPS URL, and the JSON
//! at that URL describes the app.

use std::future::Future;
use std::pin::Pin;

use serde::Deserialize;
use url::{Host, Url};

use super::redirect::{strict_url, Redirect};
use super::table::{Client, DocumentClient};

/// Largest accepted document, bytes.
pub const MAX_DOCUMENT: usize = 32 * 1024;
/// Most redirect URIs one document may list.
const MAX_REDIRECTS: usize = 64;
/// Longest shown name, characters.
const MAX_NAME: usize = 80;

/// The app or its redirect could not be verified. The reason is for the log;
/// the page shows one message and never redirects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Unverified(pub &'static str);

/// Fetches one client document.
pub trait Fetcher: Send + Sync {
    /// The body of a successful JSON answer, at most [`MAX_DOCUMENT`] bytes.
    fn fetch<'a>(
        &'a self,
        url: &'a Url,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Unverified>> + Send + 'a>>;
}

/// Validate a client id: an HTTPS URL with a path and a DNS host.
fn client_url(client_id: &str) -> Result<Url, Unverified> {
    let url = strict_url(client_id).ok_or(Unverified("client_id is not a plain URL"))?;
    if url.scheme() != "https" {
        return Err(Unverified("client_id is not HTTPS"));
    }
    if url.path() == "/" {
        return Err(Unverified("client_id has no path"));
    }
    if !matches!(url.host(), Some(Host::Domain(_))) {
        return Err(Unverified("client_id host is an IP address"));
    }
    Ok(url)
}

#[derive(Deserialize)]
struct Document {
    client_id: String,
    client_name: String,
    redirect_uris: Vec<String>,
    token_endpoint_auth_method: Option<String>,
    #[serde(default)]
    token_endpoint_auth_methods_supported: Vec<String>,
    grant_types: Option<Vec<String>>,
    response_types: Option<Vec<String>>,
    client_secret: Option<serde::de::IgnoredAny>,
}

/// Characters that a shown name must not have: control and text direction.
pub(super) fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

/// The claimed name, safe to show: no control or direction characters, cut.
fn shown_name(claimed: &str) -> String {
    let clean: String = claimed.chars().filter(|c| !hidden(*c)).collect();
    let clean = clean.trim();
    if clean.chars().count() <= MAX_NAME {
        return clean.to_owned();
    }
    clean.chars().take(MAX_NAME - 1).chain(['…']).collect()
}

/// Fetch and validate the client, and match the requested redirect. Never
/// cached: every authorization request asks again.
///
/// # Errors
/// [`Unverified`]; the caller must not redirect.
pub(crate) async fn verify(
    fetcher: &dyn Fetcher,
    client_id: &str,
    redirect_uri: &str,
) -> Result<(Client, Redirect), Unverified> {
    let url = client_url(client_id)?;
    let raw = fetcher.fetch(&url).await?;
    if raw.len() > MAX_DOCUMENT {
        return Err(Unverified("client document is too large"));
    }
    let document: Document =
        serde_json::from_slice(&raw).map_err(|_| Unverified("client document is malformed"))?;
    if document.client_id != client_id {
        return Err(Unverified("client document names another client_id"));
    }
    let lists = |list: &Option<Vec<String>>, wanted: &str| {
        list.as_ref()
            .is_none_or(|list| list.iter().any(|entry| entry == wanted))
    };
    if document.client_secret.is_some()
        || !(document.token_endpoint_auth_method.as_deref() == Some("none")
            || document
                .token_endpoint_auth_methods_supported
                .iter()
                .any(|method| method == "none"))
    {
        return Err(Unverified("client is not a public client"));
    }
    if !lists(&document.grant_types, "authorization_code")
        || !lists(&document.response_types, "code")
    {
        return Err(Unverified("client does not use authorization codes"));
    }
    let name = shown_name(&document.client_name);
    if name.is_empty() {
        return Err(Unverified("client has no name"));
    }
    if document.redirect_uris.len() > MAX_REDIRECTS {
        return Err(Unverified("client lists too many redirect URIs"));
    }
    let redirect = Redirect::matching(redirect_uri, &document.redirect_uris)
        .ok_or(Unverified("redirect_uri is not registered or not allowed"))?;
    let client = Client::Document(DocumentClient {
        id: client_id.to_owned(),
        host: url.host_str().unwrap_or_default().to_owned(),
        name,
    });
    Ok((client, redirect))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use serde_json::{json, Value};

    use super::super::testing::{Documents, CLIENT, REDIRECT};
    use super::*;

    fn document() -> Value {
        json!({"client_id":CLIENT,"client_name":"App","redirect_uris":[REDIRECT],
            "token_endpoint_auth_method":"none"})
    }

    async fn check(document: Value) -> Result<(Client, Redirect), Unverified> {
        let fetcher = Documents::one(CLIENT, document.to_string());
        verify(&fetcher, CLIENT, REDIRECT).await
    }

    #[tokio::test]
    async fn real_client_documents_are_accepted() {
        // As served on 2026-12-24.
        for (id, redirect, document) in [
            (
                "https://chatgpt.com/oauth/client.json",
                "https://chatgpt.com/connector_platform_oauth_redirect",
                include_str!("chatgpt-client.json"),
            ),
            (
                "https://claude.ai/oauth/mcp-oauth-client-metadata",
                "https://claude.ai/api/mcp/auth_callback",
                r#"{"client_id":"https://claude.ai/oauth/mcp-oauth-client-metadata","client_name":"Claude","client_uri":"https://claude.ai","redirect_uris":["https://claude.ai/api/mcp/auth_callback"],"grant_types":["authorization_code","refresh_token","urn:ietf:params:oauth:grant-type:jwt-bearer"],"response_types":["code"],"token_endpoint_auth_method":"none"}"#,
            ),
            (
                "https://claude.ai/oauth/claude-code-client-metadata",
                "http://localhost:53682/callback",
                r#"{"client_id":"https://claude.ai/oauth/claude-code-client-metadata","client_name":"Claude Code","client_uri":"https://claude.ai","redirect_uris":["http://localhost/callback","http://127.0.0.1/callback"],"grant_types":["authorization_code","refresh_token"],"response_types":["code"],"application_type":"native","token_endpoint_auth_method":"none"}"#,
            ),
            (
                "https://vscode.dev/oauth/client-metadata.json",
                "http://127.0.0.1:33419/",
                r#"{"client_name":"Visual Studio Code","logo_uri":"https://code.visualstudio.com/assets/branding/code-stable.png","grant_types":["authorization_code","refresh_token","urn:ietf:params:oauth:grant-type:device_code"],"response_types":["code"],"token_endpoint_auth_method":"none","application_type":"native","client_id":"https://vscode.dev/oauth/client-metadata.json","client_uri":"https://vscode.dev/product","redirect_uris":["http://127.0.0.1:33418/","https://vscode.dev/redirect"]}"#,
            ),
        ] {
            let fetcher = Documents::one(id, document.to_owned());
            let (client, matched) = verify(&fetcher, id, redirect).await.unwrap();
            assert!(matches!(client, Client::Document(app) if app.id == id));
            assert_eq!(matched.is_local(), redirect.starts_with("http://"));
        }
    }

    #[tokio::test]
    async fn the_auth_method_or_its_supported_list_must_include_none() {
        assert!(check(document()).await.is_ok());
        let with = |method: Value, supported: Value| {
            let mut d = document();
            d["token_endpoint_auth_method"] = method;
            d["token_endpoint_auth_methods_supported"] = supported;
            d
        };
        let both = with(json!("private_key_jwt"), json!(["private_key_jwt", "none"]));
        assert!(check(both).await.is_ok());
        assert!(check(with(Value::Null, json!(["none"]))).await.is_ok());
        for refused in [
            with(Value::Null, json!([])),
            with(json!("private_key_jwt"), json!(["private_key_jwt"])),
            with(json!("client_secret_basic"), json!([])),
        ] {
            assert!(check(refused).await.is_err());
        }
    }

    #[tokio::test]
    async fn invalid_documents_are_refused() {
        let edits: [(&str, Value); 9] = [
            ("client_id", json!("https://app.example/other.json")),
            ("client_id", Value::Null),
            ("client_name", json!(" \u{202e}\n ")),
            ("client_name", Value::Null),
            ("redirect_uris", json!([])),
            ("redirect_uris", json!("https://app.example/cb")),
            ("redirect_uris", json!(vec![REDIRECT; 65])),
            ("client_secret", json!("x")),
            ("grant_types", json!(["client_credentials"])),
        ];
        for (field, value) in edits {
            let mut d = document();
            d[field] = value.clone();
            assert!(check(d).await.is_err(), "{field}={value}");
        }
        assert!(check(json!([])).await.is_err());
        let huge = Documents::one(CLIENT, " ".repeat(MAX_DOCUMENT + 1));
        assert!(verify(&huge, CLIENT, REDIRECT).await.is_err());
    }

    #[tokio::test]
    async fn a_bad_client_id_is_never_fetched() {
        for id in [
            "http://app.example/c.json",
            "https://app.example",
            "https://app.example/",
            "https://a@app.example/c.json",
            "https://app.example/c.json#x",
            "https://app.example/../c.json",
            "https://192.0.2.1/c.json",
            "https://[2001:db8::1]/c.json",
            "https://2130706433/c.json",
            "client-1",
            "",
        ] {
            let fetcher = Documents::one(id, document().to_string());
            assert!(verify(&fetcher, id, REDIRECT).await.is_err(), "{id}");
            assert_eq!(fetcher.count(), 0, "{id}");
        }
    }

    #[tokio::test]
    async fn the_document_is_fetched_for_every_request() {
        let fetcher = Documents::one(CLIENT, document().to_string());
        for _ in 0..2 {
            verify(&fetcher, CLIENT, REDIRECT).await.unwrap();
        }
        assert_eq!(fetcher.count(), 2);
    }

    #[test]
    fn names_are_cut_and_cleaned() {
        assert_eq!(shown_name("  A\u{202e}B\r\n"), "AB");
        let long = shown_name(&"é".repeat(200));
        assert_eq!(long.chars().count(), 80);
        assert!(long.ends_with('…'));
    }
}
