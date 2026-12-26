//! Who sends a token or revocation request (#1139). Decided before any other
//! rule, so a registered app's code or token without its secret changes
//! nothing.

use axum::http::{header, HeaderMap, HeaderValue};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;

use super::http::Params;
use super::registered::AppId;
use super::table::Caller;
use super::OAuth;

/// Why a request has no caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refusal {
    /// `invalid_request`: two methods, or two client ids.
    Malformed,
    /// `invalid_client`: no secret where one is needed, a wrong one, or one
    /// where none is allowed. Names the registered app whose secret was wrong.
    Client(Option<AppId>),
}

const ASSERTION: [&str; 2] = ["client_assertion", "client_assertion_type"];

/// Whether the request carries any client credential.
pub(super) fn any(headers: &HeaderMap, params: &Params) -> bool {
    headers.contains_key(header::AUTHORIZATION)
        || params.has("client_secret")
        || ASSERTION.iter().any(|name| params.has(name))
}

/// The caller of a request without repeated parameters. `None` when it names
/// no client at all.
///
/// Only a registered app has a secret. Every other client is public, and one
/// that sends a credential is refused, not served as if it had been checked.
pub(super) fn caller(
    oauth: &OAuth,
    headers: &HeaderMap,
    params: &Params,
) -> Result<Option<Caller>, Refusal> {
    let header = headers.get(header::AUTHORIZATION);
    let basic = header.and_then(basic);
    let stated = params.one("client_id");
    let app = |id: Option<&str>| id.and_then(AppId::parse).and_then(|id| oauth.app(id));
    let from_basic = basic.as_ref().map(|(id, _)| id.as_str());
    let Some(app) = app(stated).or_else(|| app(from_basic)) else {
        if any(headers, params) {
            return Err(Refusal::Client(None));
        }
        return Ok(stated.map(|id| Caller::Public(id.to_owned())));
    };
    let posted = params.one("client_secret");
    let asserted = ASSERTION.iter().any(|name| params.has(name));
    let methods = headers.get_all(header::AUTHORIZATION).iter().count()
        + usize::from(posted.is_some())
        + usize::from(asserted);
    let differs = matches!((stated, from_basic), (Some(a), Some(b)) if a != b);
    if methods > 1 || differs {
        return Err(Refusal::Malformed);
    }
    let secret = posted.or(basic.as_ref().map(|(_, secret)| secret.as_str()));
    match secret {
        Some(secret) if app.has_secret(secret) => Ok(Some(Caller::App(app.id))),
        Some(_) => Err(Refusal::Client(Some(app.id))),
        None => Err(Refusal::Client(None)),
    }
}

/// The client id and secret of a `Basic` header (RFC 6749 section 2.3.1).
fn basic(value: &HeaderValue) -> Option<(String, String)> {
    let (scheme, encoded) = value.to_str().ok()?.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let pair = String::from_utf8(STANDARD.decode(encoded.trim()).ok()?).ok()?;
    let (id, secret) = pair.split_once(':')?;
    Some((form_decoded(id)?, form_decoded(secret)?))
}

/// Undo `application/x-www-form-urlencoded` for one value.
fn form_decoded(text: &str) -> Option<String> {
    if text.contains('&') {
        return None;
    }
    let pair = format!("v={text}");
    let (_, value) = url::form_urlencoded::parse(pair.as_bytes()).next()?;
    Some(value.into_owned())
}
