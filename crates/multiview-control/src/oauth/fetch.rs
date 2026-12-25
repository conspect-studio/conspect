//! The guarded HTTPS fetcher for client documents.
//!
//! An anonymous visitor chooses the URL, so this is an SSRF surface: public
//! addresses only, dialling exactly the addresses that were screened; no
//! redirects, no environment proxy, and bounds on size, time and concurrency.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use multiview_config::device::net_guard::DialPolicy;
use url::Url;

use super::client::{Fetcher, Unverified, MAX_DOCUMENT};
use crate::catalogue::guard::DialGuard;

const TIMEOUT: Duration = Duration::from_secs(5);
/// Fetches at once. More are refused, not queued.
const MAX_FETCHES: usize = 8;

/// Fetches client documents from public HTTPS hosts.
pub struct GuardedFetcher {
    client: reqwest::Client,
    guard: DialGuard,
    slots: tokio::sync::Semaphore,
}

impl std::fmt::Debug for GuardedFetcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuardedFetcher").finish_non_exhaustive()
    }
}

impl GuardedFetcher {
    /// Build the fetcher. `None` when the TLS client cannot be built.
    #[must_use]
    pub fn new() -> Option<Self> {
        Self::with(|builder| builder)
    }

    fn with(adjust: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder) -> Option<Self> {
        let guard = DialGuard::new(Arc::new(DialPolicy::deny_all_allowlistable()));
        let builder = reqwest::Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .referer(false)
            // A new connection each time, so each fetch is screened.
            .pool_max_idle_per_host(0)
            .timeout(TIMEOUT)
            .user_agent(concat!("Conspect/", env!("CARGO_PKG_VERSION")))
            .dns_resolver(guard.resolver());
        Some(Self {
            client: adjust(builder).build().ok()?,
            guard,
            slots: tokio::sync::Semaphore::new(MAX_FETCHES),
        })
    }

    async fn get(&self, url: &Url) -> Result<Vec<u8>, Unverified> {
        let _slot = self
            .slots
            .try_acquire()
            .map_err(|_| Unverified("too many client documents in flight"))?;
        self.guard
            .screen_url(url)
            .map_err(|_| Unverified("client document address refused"))?;
        let mut response = self
            .client
            .get(url.clone())
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|_| Unverified("client document could not be fetched"))?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(Unverified("client document answer was not 200"));
        }
        let json = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .map(|v| v.trim().to_ascii_lowercase())
            .is_some_and(|v| v == "application/json" || v.ends_with("+json"));
        if !json {
            return Err(Unverified("client document is not JSON"));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| Unverified("client document could not be read"))?
        {
            if body.len().saturating_add(chunk.len()) > MAX_DOCUMENT {
                return Err(Unverified("client document is too large"));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

impl Fetcher for GuardedFetcher {
    fn fetch<'a>(
        &'a self,
        url: &'a Url,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Unverified>> + Send + 'a>> {
        Box::pin(self.get(url))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;

    /// An HTTPS server for `app.test` that answers each path in its own way,
    /// and a fetcher that trusts and finds it. Everything else is production.
    async fn fixture() -> (GuardedFetcher, Url) {
        let key = rcgen::generate_simple_self_signed(["app.test".to_owned()]).unwrap();
        let der = key.cert.der().clone();
        let secret = tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer::from(
            key.signing_key.serialize_der(),
        );
        let provider = Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
        let config = tokio_rustls::rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![der.clone()], secret.into())
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut head = vec![0_u8; 4096];
                    let n = tls.read(&mut head).await.unwrap_or(0);
                    let head = String::from_utf8_lossy(&head[..n]).into_owned();
                    let ok = |kind: &str, body: &str| {
                        format!("HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\nconnection: close\r\n\r\n{body}")
                    };
                    let answer = match head.split(' ').nth(1).unwrap_or_default() {
                        "/ok" => ok("application/json; charset=utf-8", "{}"),
                        "/html" => ok("text/html", "{}"),
                        "/big" => ok("application/json", &" ".repeat(MAX_DOCUMENT + 1)),
                        "/moved" => {
                            "HTTP/1.1 302 Found\r\nlocation: /ok\r\ncontent-length: 0\r\n\r\n"
                                .to_owned()
                        }
                        "/slow" => {
                            tokio::time::sleep(TIMEOUT * 3).await;
                            ok("application/json", "{}")
                        }
                        _ => "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n".to_owned(),
                    };
                    let _ = tls.write_all(answer.as_bytes()).await;
                    let _ = tls.shutdown().await;
                });
            }
        });
        let root = reqwest::Certificate::from_der(&der).unwrap();
        let fetcher =
            GuardedFetcher::with(|b| b.add_root_certificate(root).resolve("app.test", addr))
                .unwrap();
        let base = Url::parse(&format!("https://app.test:{}/", addr.port())).unwrap();
        (fetcher, base)
    }

    #[tokio::test]
    async fn fetches_json_without_an_environment_proxy() {
        let (fetcher, base) = fixture().await;
        let body = fetcher.fetch(&base.join("ok").unwrap()).await;
        assert_eq!(body.unwrap(), b"{}");
        // Again in a process whose environment names a dead proxy.
        if std::env::var_os("OAUTH_FETCH_CHILD").is_none() {
            let child = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "oauth::fetch::tests::fetches_json_without_an_environment_proxy",
                ])
                .env("OAUTH_FETCH_CHILD", "1")
                .env("HTTPS_PROXY", "http://127.0.0.1:1")
                .env("ALL_PROXY", "http://127.0.0.1:1")
                .output()
                .await
                .unwrap();
            assert!(child.status.success());
            assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
        }
    }

    #[tokio::test]
    async fn redirects_errors_other_types_and_large_bodies_are_refused() {
        let (fetcher, base) = fixture().await;
        for path in ["moved", "missing", "html", "big"] {
            let url = base.join(path).unwrap();
            assert!(fetcher.fetch(&url).await.is_err(), "{path}");
        }
    }

    #[tokio::test]
    async fn a_slow_host_is_cut_off_and_concurrency_is_bounded() {
        let (fetcher, base) = fixture().await;
        let slow = base.join("slow").unwrap();
        let ok = base.join("ok").unwrap();
        let started = std::time::Instant::now();
        let held = (0..MAX_FETCHES).map(|_| fetcher.fetch(&slow));
        let held = async {
            for result in futures_join(held.collect()).await {
                assert!(result.is_err());
            }
        };
        let extra = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(
                fetcher.fetch(&ok).await,
                Err(Unverified("too many client documents in flight"))
            );
        };
        tokio::join!(held, extra);
        assert!(started.elapsed() < TIMEOUT * 2);
        assert!(fetcher.fetch(&ok).await.is_ok(), "slots are returned");
    }

    type Fetch<'a> = Pin<Box<dyn Future<Output = Result<Vec<u8>, Unverified>> + Send + 'a>>;

    async fn futures_join(mut futures: Vec<Fetch<'_>>) -> Vec<Result<Vec<u8>, Unverified>> {
        let mut done: Vec<Option<_>> = futures.iter().map(|_| None).collect();
        std::future::poll_fn(|cx| {
            for (future, done) in futures.iter_mut().zip(&mut done) {
                if done.is_none() {
                    if let std::task::Poll::Ready(value) = future.as_mut().poll(cx) {
                        *done = Some(value);
                    }
                }
            }
            if done.iter().all(Option::is_some) {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        })
        .await;
        done.into_iter().flatten().collect()
    }

    #[tokio::test]
    async fn private_and_plain_http_targets_are_refused() {
        let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let fetcher = GuardedFetcher::new().unwrap();
        for url in [
            format!("https://localhost:{port}/c"),
            format!("https://[::1]:{port}/c"),
            format!("http://localhost:{port}/c"),
            "https://169.254.169.254/c".to_owned(),
            "https://10.0.0.1/c".to_owned(),
            "https://[fd00::1]/c".to_owned(),
        ] {
            let url = Url::parse(&url).unwrap();
            assert!(fetcher.fetch(&url).await.is_err(), "{url}");
        }
        let dialled = tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
        assert!(dialled.is_err(), "nothing was dialled");
    }
}
