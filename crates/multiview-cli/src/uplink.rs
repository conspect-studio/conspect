//! The engine uplink client (Android connect, conspect#1070 step 4).
//!
//! Off by default. When configured, the engine keeps one WebSocket to the Conspect
//! backend's per-engine hub (`GET {api}/devices/{id}/link`), authenticated with the
//! device proof-of-possession it already holds for licensing (ADR-0042), and:
//!
//! - re-authenticates in band every [`REAUTH_EVERY`] (ADR-0070);
//! - reports its capabilities as the first frame of every connection, which makes the
//!   backend treat this socket as grant-aware and answer with the revoke sync;
//! - applies each `grant-revoke` page to the [`AccountGrants`] store (ending sessions and
//!   persisting the revokes), acknowledges it only after that succeeded, and marks the
//!   sync complete on the `final` page, which opens redeeming again.
//!
//! Isolation (invariant #10): this is a control-plane task. It never touches the data
//! plane; every wait is on the network with a timeout; a failure only reconnects with a
//! bounded, jittered backoff. A backend that never answers leaves running sessions alone
//! and delays new ones for at most [`multiview_control::account_grant::SYNC_WAIT`].

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use multiview_control::account_grant::{AccountGrants, EndReason, Revoke};
use multiview_licence::heartbeat::DeviceSigner;
use serde::Serialize;
use serde_json::Value;

/// How often the engine re-presents its device proof on the open socket.
pub const REAUTH_EVERY: Duration = Duration::from_secs(4 * 60);
/// The longest wait between reconnect attempts.
pub const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// The first reconnect wait.
pub const BACKOFF_MIN: Duration = Duration::from_secs(1);
/// A connection that stayed up this long resets the backoff.
const STABLE_AFTER: Duration = Duration::from_secs(60);
/// Timeout for the challenge fetch and the WebSocket handshake.
const DIAL_TIMEOUT: Duration = Duration::from_secs(15);
/// The longest frame the client accepts (a revoke page is at most 200 ids).
pub const MAX_FRAME: usize = 64 * 1024;
/// At most this many grant ids per acknowledgement (contract §5.1).
const MAX_ACK: usize = 200;

/// One publishable object the engine offers (contract: capabilities frame).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PublishObject {
    /// The source id (a `webrtc` source).
    pub id: String,
    /// `camera` and/or `mic`.
    pub kinds: Vec<String>,
}

/// One programme return the engine offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReturnOutput {
    /// The output id.
    pub id: String,
    /// The source ids the return leaves out (mix-minus).
    pub excludes: Vec<String>,
}

/// The `capabilities` frame body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    /// Objects an app may publish to.
    pub publish_objects: Vec<PublishObject>,
    /// Returns an app may hear.
    pub return_outputs: Vec<ReturnOutput>,
    /// The public origin apps reach this engine at, if any.
    pub public_base_url: Option<String>,
    /// `MoQ` playback is served.
    pub moq: bool,
    /// WebRTC (WHIP/WHEP) is served.
    pub webrtc: bool,
    /// The grant key ids this engine trusts.
    pub grant_key_ids: Vec<String>,
}

impl Capabilities {
    /// The JSON frame.
    #[must_use]
    pub fn frame(&self) -> String {
        let mut v = serde_json::to_value(self).unwrap_or(Value::Null);
        if let Value::Object(map) = &mut v {
            map.insert("type".to_owned(), Value::String("capabilities".to_owned()));
        }
        v.to_string()
    }
}

/// What the configured engine offers, from its config document.
#[must_use]
pub fn capabilities_from_config(
    config: &multiview_config::MultiviewConfig,
    public_base_url: Option<String>,
    moq: bool,
    webrtc: bool,
    grant_key_ids: Vec<String>,
) -> Capabilities {
    let publish_objects = config
        .sources
        .iter()
        .filter_map(|s| match &s.kind {
            multiview_config::SourceKind::Webrtc { audio, .. } => Some(PublishObject {
                id: s.id.clone(),
                kinds: if *audio {
                    vec!["camera".to_owned(), "mic".to_owned()]
                } else {
                    vec!["camera".to_owned()]
                },
            }),
            _ => None,
        })
        .take(64)
        .collect();
    let return_outputs = config
        .outputs
        .iter()
        .filter_map(|o| {
            let set = o.audio()?.exclusion_set()?;
            Some(ReturnOutput {
                id: o.id(),
                excludes: set,
            })
        })
        .take(64)
        .collect();
    Capabilities {
        publish_objects,
        return_outputs,
        public_base_url,
        moq,
        webrtc,
        grant_key_ids,
    }
}

/// The return-excludes lookup the grant store uses: output id → the sources it
/// leaves out (`None` for an output that is not a return).
#[must_use]
pub fn return_excludes_from_config(
    config: &multiview_config::MultiviewConfig,
) -> multiview_control::account_grant::ReturnExcludes {
    let map: std::collections::HashMap<String, Vec<String>> = config
        .outputs
        .iter()
        .filter_map(|o| Some((o.id(), o.audio()?.exclusion_set()?)))
        .collect();
    Arc::new(move |id: &str| map.get(id).cloned())
}

/// What one inbound frame asks the socket loop to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// Nothing to send.
    None,
    /// Send this text frame.
    Send(String),
}

/// Apply one inbound frame to the grant store.
///
/// A `grant-revoke` page ends and persists its revokes, then answers with the
/// acknowledgement (chunked at 200 ids). When the store cannot persist, nothing is
/// acknowledged: the backend resends. A `final` page completes the sync. Every other
/// frame (commands, unknown types) is ignored here.
#[must_use]
pub fn handle_frame(grants: &AccountGrants, text: &str, now: SystemTime) -> Vec<Reply> {
    if text.len() > MAX_FRAME {
        return Vec::new();
    }
    let Ok(frame) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    if frame.get("type").and_then(Value::as_str) != Some("grant-revoke") {
        return Vec::new();
    }
    let Some(ids) = frame.get("grantIds").and_then(Value::as_array) else {
        return Vec::new();
    };
    let reasons = frame.get("reasons").and_then(Value::as_object);
    let revokes: Vec<Revoke> = ids
        .iter()
        .filter_map(Value::as_str)
        .filter(|id| !id.is_empty() && id.len() <= 128)
        .take(MAX_ACK * 2)
        .map(|id| Revoke {
            grant_id: id.to_owned(),
            reason: reasons
                .and_then(|r| r.get(id))
                .and_then(Value::as_str)
                .map_or(EndReason::Ended, EndReason::from_backend),
        })
        .collect();
    let outcome = match grants.revoke_grants(&revokes, now) {
        Ok(outcome) => outcome,
        Err(err) => {
            tracing::warn!(%err, "account grant revokes not persisted; not acknowledged (the backend resends)");
            return Vec::new();
        }
    };
    // Acknowledge only what is stored (review finding 3): an id the bounded
    // memory refused stays owed and the backend resends it.
    let mut out: Vec<Reply> = outcome
        .stored
        .chunks(MAX_ACK)
        .map(|chunk| {
            Reply::Send(
                serde_json::json!({ "type": "grant-revoke-ack", "grantIds": chunk }).to_string(),
            )
        })
        .collect();
    let all_stored = outcome.stored.len() == revokes.len();
    if !all_stored {
        tracing::warn!(
            refused = revokes.len() - outcome.stored.len(),
            "account grant revoke memory full; those revokes stay unacknowledged until it frees"
        );
    }
    if all_stored && frame.get("final").and_then(Value::as_bool) == Some(true) {
        grants.revoke_sync_complete(now);
    }
    if out.is_empty() {
        out.push(Reply::None);
    }
    out
}

/// Exponential backoff with full jitter, capped at [`BACKOFF_MAX`].
#[must_use]
pub fn backoff(attempt: u32, jitter: f64) -> Duration {
    let base = BACKOFF_MIN.saturating_mul(1u32 << attempt.min(6));
    let cap = base.min(BACKOFF_MAX);
    let j = jitter.clamp(0.0, 1.0);
    // Full jitter in [cap/2, cap]: never a zero wait (a hot reconnect loop).
    cap.mul_f64(0.5 + j / 2.0)
}

/// The uplink settings.
#[derive(Clone)]
pub struct UplinkSettings {
    /// The API base, e.g. `https://api.conspect.studio/v0` (no trailing slash).
    pub api_base: String,
    /// The organisation id.
    pub org_id: String,
    /// This engine's machine id (the backend device id).
    pub device_id: String,
    /// The licensing binding id (the PoP `instance_id`).
    pub binding_id: String,
}

impl std::fmt::Debug for UplinkSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UplinkSettings")
            .field("api_base", &self.api_base)
            .field("org_id", &self.org_id)
            .field("device_id", &self.device_id)
            .finish_non_exhaustive()
    }
}

impl UplinkSettings {
    /// The challenge URL.
    #[must_use]
    pub fn challenge_url(&self) -> String {
        format!(
            "{}/devices/{}/link/challenge?orgId={}",
            self.api_base,
            enc(&self.device_id),
            enc(&self.org_id)
        )
    }

    /// The link URL (https form, which the proof's `htu` covers) for `nonce`.
    #[must_use]
    pub fn link_url(&self, nonce: &str) -> String {
        format!(
            "{}/devices/{}/link?orgId={}&nonce={}",
            self.api_base,
            enc(&self.device_id),
            enc(&self.org_id),
            enc(nonce)
        )
    }

    /// The `htu` of an in-band re-authentication (ADR-0070).
    #[must_use]
    pub fn reauth_htu(&self) -> String {
        format!("conspect:device-reauth:{}", self.device_id)
    }
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// How the uplink reaches the API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// `https://` (the WebSocket is `wss://`): the only production transport.
    Tls,
    /// `http://` to a loopback host only (tests, local development).
    PlainLoopback,
}

/// The transport an API base allows (review finding 4): the device proof and
/// the revoke sync never travel in plaintext over a network. `https://` is
/// always allowed; `http://` only to `localhost`, `127.0.0.0/8` or `[::1]`.
///
/// # Errors
/// Any other scheme or a plaintext non-loopback host.
pub fn api_transport(api_base: &str) -> Result<Transport, String> {
    let url = url::Url::parse(api_base).map_err(|_| "the API base is not a URL".to_owned())?;
    match url.scheme() {
        "https" => Ok(Transport::Tls),
        "http" => {
            let loopback = match url.host() {
                Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                None => false,
            };
            if loopback {
                Ok(Transport::PlainLoopback)
            } else {
                Err("the API base must be https:// (plain http only to a loopback host)".to_owned())
            }
        }
        _ => Err("the API base must be https://".to_owned()),
    }
}

fn ws_url(https: &str) -> String {
    if let Some(rest) = https.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = https.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        https.to_owned()
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// A fetched challenge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Challenge {
    /// The single-use nonce the proof binds.
    pub nonce: String,
    /// The backend's clock (its HTTP `Date`), when sent (decision D3).
    pub server_date: Option<SystemTime>,
}

/// The network seam: fetch a challenge nonce.
pub trait Challenger: Send + Sync {
    /// GET the challenge URL and return its `nonce` and the backend's `Date`.
    ///
    /// # Errors
    /// A transport or decoding failure (a short text, no secrets).
    fn challenge(
        &self,
        url: String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Challenge, String>> + Send + '_>>;
}

/// Record the backend's clock against the engine's (decision D3): the skew is
/// shown to the operator and warned beyond 30 s. No `Date`: nothing changes.
pub fn note_challenge_time(grants: &AccountGrants, server_date: Option<SystemTime>) {
    if let Some(server) = server_date {
        grants.note_backend_time(server, SystemTime::now());
    }
}

/// The production challenger: an async rustls client (never a blocking client,
/// whose internal runtime cannot live inside the engine's).
pub struct HttpChallenger {
    client: reqwest::Client,
}

impl HttpChallenger {
    /// Build it. A [`Transport::Tls`] client refuses any `http://` URL
    /// (`https_only`, as the licensing transport does).
    ///
    /// # Errors
    /// The TLS client could not be built.
    pub fn new(transport: Transport) -> Result<Self, String> {
        reqwest::Client::builder()
            .https_only(transport == Transport::Tls)
            .timeout(DIAL_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map(|client| Self { client })
            .map_err(|e| e.to_string())
    }
}

/// The nonce of a challenge body, bounded.
fn nonce_of(body: &[u8]) -> Result<String, String> {
    if body.len() > 4096 {
        return Err("challenge body too large".to_owned());
    }
    let v: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    v.get("nonce")
        .and_then(Value::as_str)
        .filter(|n| !n.is_empty() && n.len() <= 256)
        .map(str::to_owned)
        .ok_or_else(|| "challenge without nonce".to_owned())
}

impl Challenger for HttpChallenger {
    fn challenge(
        &self,
        url: String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Challenge, String>> + Send + '_>>
    {
        Box::pin(async move {
            let res = self
                .client
                .get(&url)
                .send()
                .await
                .map_err(|e| e.without_url().to_string())?;
            if !res.status().is_success() {
                return Err(format!("challenge status {}", res.status().as_u16()));
            }
            let server_date = res
                .headers()
                .get(reqwest::header::DATE)
                .and_then(|v| v.to_str().ok())
                .and_then(multiview_control::account_grant::parse_http_date);
            let body = res.bytes().await.map_err(|e| e.without_url().to_string())?;
            Ok(Challenge {
                nonce: nonce_of(&body)?,
                server_date,
            })
        })
    }
}

/// Everything the uplink loop needs.
pub struct Uplink {
    /// Settings.
    pub settings: UplinkSettings,
    /// The device key (the same one licensing binds).
    pub signer: Arc<dyn DeviceSigner>,
    /// The grant store the sync applies to.
    pub grants: Arc<AccountGrants>,
    /// The capabilities to report (recomputed per connection).
    pub capabilities: Arc<dyn Fn() -> Capabilities + Send + Sync>,
    /// The challenge fetcher.
    pub challenger: Arc<dyn Challenger>,
}

impl Uplink {
    fn proof(
        &self,
        target: multiview_licence::device_pop::DeviceLinkTarget<'_>,
        nonce: &str,
    ) -> Result<String, String> {
        multiview_licence::device_pop::device_link_pop_header(
            self.signer.as_ref(),
            target,
            &self.settings.binding_id,
            nonce,
            unix_now(),
        )
        .map_err(|e| format!("{e:?}"))
    }

    /// Run until `shutdown` resolves: connect, serve, back off, reconnect.
    pub async fn run(self, mut shutdown: tokio::sync::watch::Receiver<bool>) {
        let mut attempt: u32 = 0;
        loop {
            if *shutdown.borrow() {
                return;
            }
            let started = tokio::time::Instant::now();
            match self.connect_once(&mut shutdown).await {
                Ok(()) => return,
                Err(err) => {
                    tracing::warn!(%err, "engine uplink disconnected; reconnecting");
                }
            }
            if started.elapsed() >= STABLE_AFTER {
                attempt = 0;
            }
            let wait = backoff(attempt, jitter());
            attempt = attempt.saturating_add(1);
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                _ = shutdown.changed() => return,
            }
        }
    }

    /// One connection: dial, report, serve until it drops (`Err`) or shutdown (`Ok`).
    async fn connect_once(
        &self,
        shutdown: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Result<(), String> {
        use futures_util::{SinkExt as _, StreamExt as _};
        use tokio_tungstenite::tungstenite::{client::IntoClientRequest as _, Message};

        let Challenge { nonce, server_date } = tokio::time::timeout(
            DIAL_TIMEOUT,
            self.challenger.challenge(self.settings.challenge_url()),
        )
        .await
        .map_err(|_| "challenge timed out".to_owned())??;
        note_challenge_time(&self.grants, server_date);
        let https = self.settings.link_url(&nonce);
        // Never send the proof in plaintext over a network (finding 4).
        api_transport(&https)?;
        let pop = self.proof(
            multiview_licence::device_pop::DeviceLinkTarget::Link { url: &https },
            &nonce,
        )?;
        let mut request = ws_url(&https)
            .into_client_request()
            .map_err(|e| e.to_string())?;
        request.headers_mut().insert(
            "Conspect-Device-PoP",
            pop.parse()
                .map_err(|_| "proof is not a header value".to_owned())?,
        );
        let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(MAX_FRAME))
            .max_frame_size(Some(MAX_FRAME));
        let (socket, _) = tokio::time::timeout(
            DIAL_TIMEOUT,
            tokio_tungstenite::connect_async_tls_with_config(
                request,
                Some(config),
                false,
                Some(tokio_tungstenite::Connector::Rustls(tls_config()?)),
            ),
        )
        .await
        .map_err(|_| "handshake timed out".to_owned())?
        .map_err(|e| e.to_string())?;
        // Connected: new sessions wait for this connection's final revoke page.
        self.grants.uplink_connecting();
        let (mut tx, mut rx) = socket.split();
        tx.send(Message::text((self.capabilities)().frame()))
            .await
            .map_err(|e| e.to_string())?;
        tracing::info!("engine uplink connected; capabilities reported");
        let mut reauth = tokio::time::interval(REAUTH_EVERY);
        reauth.tick().await;
        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    let _ = tx.send(Message::Close(None)).await;
                    return Ok(());
                }
                _ = reauth.tick() => {
                    let frame = self.reauth_frame().await?;
                    tx.send(Message::text(frame)).await.map_err(|e| e.to_string())?;
                }
                msg = rx.next() => {
                    let msg = match msg {
                        Some(Ok(m)) => m,
                        Some(Err(e)) => return Err(e.to_string()),
                        None => return Err("closed".to_owned()),
                    };
                    match msg {
                        Message::Text(text) => {
                            for reply in handle_frame(&self.grants, text.as_str(), SystemTime::now()) {
                                if let Reply::Send(out) = reply {
                                    tx.send(Message::text(out)).await.map_err(|e| e.to_string())?;
                                }
                            }
                        }
                        Message::Close(_) => return Err("closed by the backend".to_owned()),
                        _ => {}
                    }
                }
            }
        }
    }

    async fn reauth_frame(&self) -> Result<String, String> {
        let Challenge { nonce, server_date } = tokio::time::timeout(
            DIAL_TIMEOUT,
            self.challenger.challenge(self.settings.challenge_url()),
        )
        .await
        .map_err(|_| "reauth challenge timed out".to_owned())??;
        // Re-measured every REAUTH_EVERY, so a drifting clock shows up.
        note_challenge_time(&self.grants, server_date);
        let pop = self.proof(
            multiview_licence::device_pop::DeviceLinkTarget::Reauth {
                device_id: &self.settings.device_id,
            },
            &nonce,
        )?;
        Ok(serde_json::json!({ "type": "reauth", "pop": pop, "nonce": nonce }).to_string())
    }
}

/// TLS for the uplink: an explicit aws-lc-rs provider and the webpki roots.
fn tls_config() -> Result<Arc<rustls::ClientConfig>, String> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

fn jitter() -> f64 {
    let mut b = [0u8; 2];
    if getrandom::fill(&mut b).is_err() {
        return 0.5;
    }
    f64::from(u16::from_le_bytes(b)) / f64::from(u16::MAX)
}

/// Env: trusted grant keys, `kid:base64url-raw-ed25519[,…]`. Unset → account
/// grants stay disabled (every redeem answers 503) and no uplink runs.
pub const GRANT_KEYS_ENV: &str = "MULTIVIEW_ACCOUNT_GRANT_KEYS";
/// Env: the expected grant issuer (default the production API origin).
pub const GRANT_ISSUER_ENV: &str = "MULTIVIEW_ACCOUNT_GRANT_ISSUER";
/// Env: the public origin apps reach this engine at (reported to the backend).
pub const PUBLIC_BASE_URL_ENV: &str = "MULTIVIEW_PUBLIC_BASE_URL";
/// Env: `1` runs the uplink (off by default).
pub const UPLINK_ENV: &str = "MULTIVIEW_UPLINK";
/// How often expired grace sessions are swept.
/// The advisory lock file in the licence directory (decision D4).
const LOCK_FILE: &str = "account-sessions.lock";

const SWEEP_EVERY: Duration = Duration::from_secs(60);
/// The persisted session store's file name in the lease directory.
const STORE_FILE: &str = "account-sessions.json";

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Uplink-only organisation id (decision D2); falls back to the licensing one.
pub const UPLINK_ORG_ENV: &str = "MULTIVIEW_UPLINK_ORG";
/// Uplink-only API base; falls back to the licensing one.
pub const UPLINK_API_ENV: &str = "MULTIVIEW_UPLINK_API";
/// Uplink-only binding id; falls back to the licensing one.
pub const UPLINK_BINDING_ENV: &str = "MULTIVIEW_UPLINK_BINDING_ID";

fn first_of(get: &dyn Fn(&str) -> Option<String>, keys: &[&str]) -> Option<String> {
    keys.iter().filter_map(|k| get(k)).find(|v| !v.is_empty())
}

/// The engine id grants are issued to: the licensing machine id (the device
/// key's identity), read on its own (decision D2: not through the licensing
/// loop's settings, which need its root key and token).
pub fn engine_id_from(get: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    first_of(get, &[crate::licence::HeartbeatSettings::MACHINE_ENV])
}

/// The uplink's settings (decision D2): each uplink variable wins and falls
/// back to its licensing twin, so every existing configuration reads as
/// before, and an engine can run the uplink without the licensing loop (no
/// root key or API token needed). `None` when any is missing.
pub fn uplink_settings_from(get: &dyn Fn(&str) -> Option<String>) -> Option<UplinkSettings> {
    use crate::licence::HeartbeatSettings as L;
    Some(UplinkSettings {
        api_base: first_of(get, &[UPLINK_API_ENV, L::API_ENV])?
            .trim_end_matches('/')
            .to_owned(),
        org_id: first_of(get, &[UPLINK_ORG_ENV, L::ORG_ENV])?,
        device_id: engine_id_from(get)?,
        binding_id: first_of(get, &[UPLINK_BINDING_ENV, L::BINDING_ENV])?,
    })
}

/// An advisory, non-blocking exclusive lock on the licence directory's
/// account-session state (decision D4): two engine processes sharing one
/// directory would overwrite each other's session store and both answer for
/// the same engine. Released when dropped (or the process ends).
#[derive(Debug)]
pub struct DirLock(#[allow(dead_code)] std::fs::File);

impl DirLock {
    /// Take the lock in `dir` (`account-sessions.lock`, created `0600`).
    ///
    /// # Errors
    /// Another process holds it, or the lock file cannot be opened.
    pub fn acquire(dir: &std::path::Path) -> Result<Self, String> {
        use std::os::unix::fs::OpenOptionsExt as _;
        let path = dir.join(LOCK_FILE);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive).map_err(
            |e| {
                format!(
                    "another engine process holds {} (two engines on one licence \
                     directory?): {e}",
                    path.display()
                )
            },
        )?;
        Ok(Self(file))
    }
}

/// The handles the server keeps alive; dropping it stops the uplink and the sweep.
pub struct Running {
    tasks: Vec<tokio::task::JoinHandle<()>>,
    stop: tokio::sync::watch::Sender<bool>,
    _lock: DirLock,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        for t in &self.tasks {
            t.abort();
        }
    }
}

/// Lock the licence directory and open the session store in it; `None` (with
/// a warning) leaves account grants off.
fn open_store(
    trust: multiview_control::account_grant::GrantTrust,
    lease_dir: &std::path::Path,
) -> Option<(DirLock, Arc<AccountGrants>)> {
    // Decision D4: a second engine on the same licence directory is detected
    // and leaves account grants off (the first keeps serving), loudly.
    let lock = match std::fs::create_dir_all(lease_dir)
        .map_err(|e| e.to_string())
        .and_then(|()| DirLock::acquire(lease_dir))
    {
        Ok(lock) => lock,
        Err(err) => {
            tracing::warn!(%err, "account grants OFF: the licence directory is not ours alone");
            return None;
        }
    };
    match AccountGrants::persistent(trust, lease_dir.join(STORE_FILE)) {
        Ok(g) => Some((lock, Arc::new(g))),
        Err(err) => {
            tracing::warn!(%err, "account grants OFF: the session store cannot be read");
            None
        }
    }
}

/// Install account grants into `state` from the environment and start the
/// uplink and the grace sweep. Everything is off unless [`GRANT_KEYS_ENV`] is
/// set; the uplink runs only with [`UPLINK_ENV`]`=1` and complete licensing
/// settings (org, API, machine id, binding id). A misconfiguration is logged and
/// leaves grants disabled: the engine never fails to start because of it.
#[must_use]
pub fn install(
    state: multiview_control::AppState,
    config: &multiview_config::MultiviewConfig,
) -> (multiview_control::AppState, Option<Running>) {
    let Some(spec) = env(GRANT_KEYS_ENV) else {
        return (state, None);
    };
    let get = |k: &str| std::env::var(k).ok();
    let Some(engine_id) = engine_id_from(&get) else {
        tracing::warn!(
            "account grants OFF: {GRANT_KEYS_ENV} is set but the machine id is not configured"
        );
        return (state, None);
    };
    let keys = match multiview_control::account_grant::GrantTrust::parse_keys(&spec) {
        Ok(k) => k,
        Err(err) => {
            tracing::warn!(%err, "account grants OFF: {GRANT_KEYS_ENV} is malformed");
            return (state, None);
        }
    };
    let mut kids: Vec<String> = keys.keys().cloned().collect();
    kids.sort();
    let trust = multiview_control::account_grant::GrantTrust {
        issuer: env(GRANT_ISSUER_ENV)
            .unwrap_or_else(|| multiview_control::account_grant::DEFAULT_ISSUER.to_owned()),
        engine_id: engine_id.clone(),
        keys,
    };
    let lease_dir = crate::licence::lease_dir_from_env();
    let Some((lock, grants)) = open_store(trust, &lease_dir) else {
        return (state, None);
    };
    grants.set_return_excludes(return_excludes_from_config(config));
    let state = state.with_account_grants(Arc::clone(&grants));
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    let mut tasks = Vec::new();
    // The redial-grace sweep: control plane only, a cheap lock per minute.
    let sweep = Arc::clone(&grants);
    tasks.push(tokio::spawn(async move {
        let mut every = tokio::time::interval(SWEEP_EVERY);
        loop {
            every.tick().await;
            let _ = sweep.sweep(SystemTime::now());
        }
    }));
    let uplink_on = env(UPLINK_ENV).as_deref() == Some("1");
    let complete = uplink_settings_from(&get);
    match (uplink_on, complete) {
        (false, _) => {
            tracing::warn!(
                "account grants ON without the uplink ({UPLINK_ENV} is not 1): \
                 new sessions wait {}s per start for a revoke sync that never comes, \
                 and revokes reach this engine only by an operator",
                multiview_control::account_grant::SYNC_WAIT.as_secs()
            );
        }
        (true, None) => {
            tracing::warn!(
                "engine uplink OFF: org, API, machine or binding id is not configured (MULTIVIEW_UPLINK_* or the licensing variables)"
            );
        }
        (true, Some(us)) => match (
            crate::licence::load_device_signer(&lease_dir.to_string_lossy()),
            api_transport(&us.api_base).and_then(HttpChallenger::new),
        ) {
            (Ok(signer), Ok(challenger)) => {
                let public = env(PUBLIC_BASE_URL_ENV);
                let moq = cfg!(feature = "moq-output");
                let webrtc = cfg!(feature = "webrtc-native");
                let caps = capabilities_from_config(config, public, moq, webrtc, kids);
                let uplink = Uplink {
                    settings: us,
                    signer,
                    grants,
                    capabilities: Arc::new(move || caps.clone()),
                    challenger: Arc::new(challenger),
                };
                tasks.push(tokio::spawn(uplink.run(stop_rx)));
            }
            (Err(err), _) => {
                tracing::warn!(%err, "engine uplink OFF: the device key cannot be loaded");
            }
            (_, Err(err)) => {
                tracing::warn!(%err, "engine uplink OFF: the API base is not allowed or the HTTP client cannot be built");
            }
        },
    }
    (
        state,
        Some(Running {
            tasks,
            stop,
            _lock: lock,
        }),
    )
}

#[cfg(test)]
#[path = "uplink_tests.rs"]
mod tests;
