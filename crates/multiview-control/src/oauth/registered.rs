//! Apps that an administrator registered (#1139): a client id and a secret.
//!
//! A registered app is never fetched and its id is never a URL. Its record and
//! all its grants are in one file, `registered.json`, so that one save removes
//! both and so that a rollback to v0.1.10 still reads `grants.json`.
//!
//! The file has its own refresh key and no pepper: a grant's parent verifier
//! is made with the pepper in `grants.json`. Without that file every
//! registered grant ends at the next start, and the apps stay.

use serde::{Deserialize, Serialize};

use super::redirect::registrable;
use super::secret::{self, Digest, GrantId, MacKey};
use super::table::{Grant, Kind, Ledger, RegisteredClient};
use super::OAuthError;

/// Most registered apps. A full list refuses another.
pub const MAX_APPS: usize = 64;
/// Most redirect URIs of one app.
pub const MAX_APP_REDIRECTS: usize = 8;
/// Longest name, characters.
pub const MAX_APP_NAME: usize = 80;
/// Where Home Assistant asks to return: this page forwards to the Home
/// Assistant saved in the browser.
pub const MY_HOME_ASSISTANT: &str = "https://my.home-assistant.io/redirect/oauth";
/// Where it asks to return without that page, after its own origin.
pub const HOME_ASSISTANT_CALLBACK: &str = "/auth/external/callback";

const FILE_VERSION: u32 = 1;
const ID_PREFIX: &str = "app-";

/// The client id of a registered app, `app-<32 hex digits>`. Not secret. It
/// has no colon or slash, so it can never be the URL of a client document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AppId(GrantId);

impl AppId {
    fn generate() -> Result<Self, OAuthError> {
        GrantId::generate().map(Self)
    }

    /// Parse the one spelling that [`std::fmt::Display`] writes.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        GrantId::parse(text.strip_prefix(ID_PREFIX)?).map(Self)
    }
}

impl std::fmt::Display for AppId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{ID_PREFIX}{}", self.0)
    }
}

impl From<AppId> for String {
    fn from(id: AppId) -> Self {
        id.to_string()
    }
}

impl TryFrom<String> for AppId {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::parse(&text).ok_or("invalid app id")
    }
}

/// Why an app cannot be registered as asked. Safe to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Unusable {
    /// Empty, or nothing visible.
    #[error("name: enter a name")]
    NoName,
    /// Over [`MAX_APP_NAME`].
    #[error("name: use at most 80 characters")]
    LongName,
    /// Control or text-direction characters.
    #[error("name: remove invisible characters")]
    HiddenCharacters,
    /// None, or over [`MAX_APP_REDIRECTS`].
    #[error("redirect_uris: give 1 to 8 addresses")]
    RedirectCount,
    /// The same address twice.
    #[error("redirect_uris: remove the repeated address")]
    RepeatedRedirect,
    /// Not an address that a sign-in may return to.
    #[error(
        "redirect_uris: each address must start with https:// and a host name (not an IP \
         address), or with http:// and localhost, 127.0.0.1 or [::1]; no user name, no \
         fragment, at most 512 characters"
    )]
    Redirect,
    /// Not the origin of a Home Assistant.
    #[error(
        "address: use only the start of your Home Assistant address, for example \
         https://home.example.com. It must be https:// with a host name (not an IP address), or \
         http:// with localhost, 127.0.0.1 or [::1]. For any other address, leave this out and \
         use My Home Assistant"
    )]
    HomeAssistant,
}

/// What an administrator typed, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewApp {
    name: String,
    redirect_uris: Vec<String>,
}

impl NewApp {
    /// Check a name and the addresses the app may return to.
    ///
    /// # Errors
    /// [`Unusable`], naming the field.
    pub fn new(name: &str, redirect_uris: Vec<String>) -> Result<Self, Unusable> {
        let name = name.trim();
        if name.is_empty() {
            return Err(Unusable::NoName);
        }
        if name.chars().count() > MAX_APP_NAME {
            return Err(Unusable::LongName);
        }
        if name.chars().any(super::client::hidden) {
            return Err(Unusable::HiddenCharacters);
        }
        if redirect_uris.is_empty() || redirect_uris.len() > MAX_APP_REDIRECTS {
            return Err(Unusable::RedirectCount);
        }
        if !redirect_uris.iter().all(|uri| registrable(uri)) {
            return Err(Unusable::Redirect);
        }
        let unique: std::collections::HashSet<_> = redirect_uris.iter().collect();
        if unique.len() != redirect_uris.len() {
            return Err(Unusable::RepeatedRedirect);
        }
        Ok(Self {
            name: name.to_owned(),
            redirect_uris,
        })
    }

    /// Home Assistant: through My Home Assistant, or with `address` straight
    /// back to the origin its users open.
    ///
    /// # Errors
    /// [`Unusable`], naming the field.
    pub fn home_assistant(name: &str, address: Option<&str>) -> Result<Self, Unusable> {
        let redirect = match address {
            None => MY_HOME_ASSISTANT.to_owned(),
            Some(address) => {
                let origin = address.trim();
                let origin = origin.strip_suffix('/').unwrap_or(origin);
                let is_origin = super::redirect::strict_url(origin)
                    .is_some_and(|url| url.origin().ascii_serialization() == origin);
                let redirect = format!("{origin}{HOME_ASSISTANT_CALLBACK}");
                if !is_origin || !registrable(&redirect) {
                    return Err(Unusable::HomeAssistant);
                }
                redirect
            }
        };
        Self::new(name, vec![redirect])
    }
}

/// One registered app.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct App {
    /// Its client id.
    pub id: AppId,
    /// The name the administrator typed.
    pub name: String,
    /// Where a sign-in may return.
    pub redirect_uris: Vec<String>,
    /// When it was added, Unix seconds.
    pub added_at: u64,
    secret: Digest,
}

impl App {
    /// Whether `secret` is this app's client secret. Constant time.
    pub(crate) fn has_secret(&self, secret: &str) -> bool {
        self.secret == Digest::of(secret)
    }

    pub(crate) fn client(&self, return_host: &str) -> RegisteredClient {
        RegisteredClient {
            id: self.id,
            name: self.name.clone(),
            return_host: return_host.to_owned(),
        }
    }
}

/// A new app. The only place its plaintext secret exists.
pub struct Added {
    /// The app.
    pub app: App,
    /// Its client secret.
    pub secret: String,
}

impl std::fmt::Debug for Added {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Added")
            .field("app", &self.app.id)
            .finish_non_exhaustive()
    }
}

/// A removed app and the connections that ended with it.
#[derive(Debug, Clone)]
pub struct Removed {
    /// The app.
    pub app: App,
    /// Its connections.
    pub grants: Vec<Grant>,
}

/// Every registered app, and their grants.
#[derive(Debug, Clone)]
pub(crate) struct Registry {
    apps: Vec<App>,
    pub(super) ledger: Ledger,
}

/// `registered.json`.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegisteredFile {
    version: u32,
    refresh_key: MacKey,
    apps: Vec<App>,
    grants: Vec<Grant>,
}

impl Registry {
    pub(crate) fn create() -> Result<Self, OAuthError> {
        Ok(Self {
            apps: Vec::new(),
            ledger: Ledger::create()?,
        })
    }

    /// Parse the stored form. Anything unexpected is [`OAuthError::Storage`].
    pub(crate) fn parse(raw: &[u8]) -> Result<Self, OAuthError> {
        let file: RegisteredFile = serde_json::from_slice(raw).map_err(|_| OAuthError::Storage)?;
        let ids: std::collections::HashSet<_> = file.apps.iter().map(|app| app.id).collect();
        let ledger = Ledger {
            refresh_key: file.refresh_key,
            grants: file.grants,
        };
        let known = |grant: &Grant| grant.client.app().is_some_and(|id| ids.contains(&id));
        if file.version != FILE_VERSION
            || file.apps.len() > MAX_APPS
            || ids.len() != file.apps.len()
            || file
                .apps
                .iter()
                .any(|app| app.redirect_uris.len() > MAX_APP_REDIRECTS)
            || !ledger.well_formed(Kind::Registered)
            || !ledger.grants.iter().all(known)
        {
            return Err(OAuthError::Storage);
        }
        Ok(Self {
            apps: file.apps,
            ledger,
        })
    }

    pub(crate) fn to_bytes(&self) -> Result<Vec<u8>, OAuthError> {
        serde_json::to_vec(&RegisteredFile {
            version: FILE_VERSION,
            refresh_key: self.ledger.refresh_key.clone(),
            apps: self.apps.clone(),
            grants: self.ledger.grants.clone(),
        })
        .map_err(|_| OAuthError::Storage)
    }

    pub(crate) fn apps(&self) -> &[App] {
        &self.apps
    }

    /// Register an app under a new id with a new secret.
    pub(crate) fn add(&mut self, new: NewApp, now: u64) -> Result<Added, OAuthError> {
        if self.apps.len() >= MAX_APPS {
            return Err(OAuthError::Full);
        }
        let secret = secret::generate()?;
        let app = App {
            id: AppId::generate()?,
            name: new.name,
            redirect_uris: new.redirect_uris,
            added_at: now,
            secret: Digest::of(&secret),
        };
        self.apps.push(app.clone());
        Ok(Added { app, secret })
    }

    /// Remove an app and all its grants.
    pub(crate) fn remove(&mut self, id: AppId) -> Option<Removed> {
        let index = self.apps.iter().position(|app| app.id == id)?;
        let app = self.apps.remove(index);
        let (grants, others) = std::mem::take(&mut self.ledger.grants)
            .into_iter()
            .partition(|grant| grant.client.app() == Some(id));
        self.ledger.grants = others;
        Some(Removed { app, grants })
    }
}

#[cfg(test)]
#[path = "registered_tests.rs"]
mod tests;
