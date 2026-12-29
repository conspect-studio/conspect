//! Fixtures shared by the unit tests.
#![allow(clippy::unwrap_used)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use super::flow::Pending;
use super::redirect::Redirect;
use super::secret::{Digest, MacKey};
use super::service::Clock;
use super::table::{Caller, Client, DocumentClient, Parent, Parents};
use crate::auth::{Principal, Role};

pub(crate) const CLIENT: &str = "https://app.example/client.json";
pub(crate) const REDIRECT: &str = "https://app.example/cb";
pub(crate) const RESOURCE: &str = "https://conspect.example/mcp";
/// The RFC 7636 appendix B pair.
pub(crate) const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
pub(crate) const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

/// Both clocks, moved together.
pub(crate) struct TestClock(pub(crate) AtomicU64);

impl TestClock {
    pub(crate) fn new() -> Self {
        Self(AtomicU64::new(1_800_000_000))
    }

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

/// Parent keys that a test can change.
#[derive(Default)]
pub(crate) struct Keys(pub(crate) Mutex<HashMap<String, Parent>>);

impl Keys {
    pub(crate) fn set(&self, pepper: &MacKey, id: &str, secret: &str, role: Role) -> Parent {
        let parent = Parent {
            principal: Principal {
                key_id: id.to_owned(),
                role,
                scoped_object_ids: None,
                scoped_output_ids: None,
                scoped_discovery_domains: None,
            },
            verifier: pepper.verifier(secret).unwrap(),
        };
        self.0.lock().unwrap().insert(id.to_owned(), parent.clone());
        parent
    }

    pub(crate) fn remove(&self, id: &str) {
        self.0.lock().unwrap().remove(id);
    }
}

impl Parents for Keys {
    fn parent(&self, key_id: &str) -> Option<Parent> {
        self.0.lock().unwrap().get(key_id).cloned()
    }
}

pub(crate) fn client() -> Client {
    Client::Document(DocumentClient {
        id: CLIENT.to_owned(),
        host: "app.example".to_owned(),
        name: "App".to_owned(),
    })
}

/// The caller that [`client`] is.
pub(crate) fn caller() -> Caller {
    Caller::Public(CLIENT.to_owned())
}

pub(crate) fn code() -> Digest {
    Digest::of(&super::secret::generate().unwrap())
}

pub(crate) fn pending() -> Pending {
    Pending {
        client: client(),
        redirect: Redirect::matching(REDIRECT, &[REDIRECT.to_owned()]).unwrap(),
        challenge: CHALLENGE.to_owned(),
        resource: RESOURCE.to_owned(),
        state: Some("s".to_owned()),
        expires_at: Duration::MAX,
    }
}

/// A fetcher serving fixed documents.
pub(crate) struct Documents {
    entries: HashMap<String, String>,
    fetched: AtomicU64,
}

impl Documents {
    pub(crate) fn one(url: &str, body: String) -> Self {
        Self {
            entries: HashMap::from([(url.to_owned(), body)]),
            fetched: AtomicU64::new(0),
        }
    }

    pub(crate) fn count(&self) -> u64 {
        self.fetched.load(Ordering::SeqCst)
    }
}

impl super::client::Fetcher for Documents {
    fn fetch<'a>(
        &'a self,
        url: &'a url::Url,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Vec<u8>, super::client::Unverified>>
                + Send
                + 'a,
        >,
    > {
        self.fetched.fetch_add(1, Ordering::SeqCst);
        let body = self.entries.get(url.as_str()).cloned();
        Box::pin(async move {
            body.map(String::into_bytes)
                .ok_or(super::client::Unverified("no such document"))
        })
    }
}
