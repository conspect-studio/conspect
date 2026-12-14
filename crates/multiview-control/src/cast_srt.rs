//! The `SRT` rung of a cast stream (ADR-0114 slice 6, decision 5.7): the
//! control-plane half. A browser cannot open an SRT socket, so this rung is
//! only for the Android TV Cast Connect app (`clients/androidtv`).
//!
//! What lives here (pure, no libsrt, testable everywhere):
//!
//! * the **one-time selector** (16 OS-random bytes, 22 base64url characters,
//!   30 s, consumed by the first authenticated connection, at most one
//!   unconsumed per token);
//! * the **passphrase** `base64url(HKDF-SHA256(salt = "conspect-cast-srt-v2",
//!   ikm = token bytes, info = "passphrase" || selector, L = 32))`, the same
//!   value the app derives from the token it holds and the selector it was
//!   given;
//! * the **pre-authentication budgets** (per source: one IPv4 address or one
//!   IPv6 /64; for the whole listener), and no per-selector or per-token
//!   failure count, so a flood of wrong-passphrase handshakes can neither
//!   evict nor lock out a valid receiver;
//! * the [`CastSrt`] seam the engine implements (the listener, the per-output
//!   feed, bounded per-attachment queues: `multiview-cli::cast_srt`).
//!
//! Every method is synchronous and bounded and never waits on the data plane
//! (invariants #1 and #10): the listen callback reads this bounded table and
//! nothing else.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::cast_streams::identity::CastAttachment;

/// Characters of a selector (16 bytes, base64url, no padding).
pub const SELECTOR_CHARS: usize = 22;
/// How long an issued selector may be used (`expires_in_ms` of the answer).
pub const SELECTOR_TTL: Duration = Duration::from_secs(30);
/// Pending (issued, unconsumed) selectors, and live connections, at most:
/// the cast SRT connection cap (decision 5.9).
pub const MAX_SRT_CONNECTIONS: usize = 16;
/// Per-source budget: burst.
pub const SOURCE_BURST: f64 = 32.0;
/// Per-source budget: handshakes refilled per second.
pub const SOURCE_REFILL_PER_S: f64 = 4.0;
/// Sources the budget table tracks (least recently seen evicted).
pub const MAX_SOURCES: usize = 1024;
/// Listener-wide budget: burst.
pub const LISTENER_BURST: f64 = 128.0;
/// Listener-wide budget: handshakes refilled per second.
pub const LISTENER_REFILL_PER_S: f64 = 32.0;
/// The window of the connect-failure count (decision 4.6): one hour.
const FAILURE_WINDOW: Duration = Duration::from_secs(3600);
/// Failures remembered at most (the oldest are forgotten first). A token may
/// make one ladder call a second, so this is over an hour of one device
/// failing without pause; past it the count reads as this ceiling.
pub const MAX_FAILURES: usize = 4096;
/// The HKDF salt (ADR-0114 decision 5.7).
pub const HKDF_SALT: &[u8] = b"conspect-cast-srt-v2";
/// SRT key length in bytes (AES-256).
pub const KEY_LEN: u32 = 32;

/// The passphrase of the attachment the selector `selector` names for the
/// 43-character `token` (`None`: the token does not decode to 32 bytes).
#[must_use]
pub fn derive_passphrase(token: &str, selector: &str) -> Option<String> {
    let ikm = URL_SAFE_NO_PAD.decode(token).ok()?;
    if ikm.len() != 32 {
        return None;
    }
    let hmac = |key: &[u8], msg: &[u8]| -> Option<[u8; 32]> {
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key).ok()?;
        mac.update(msg);
        Some(mac.finalize().into_bytes().into())
    };
    let prk = hmac(HKDF_SALT, &ikm)?;
    let mut info = Vec::with_capacity(11 + selector.len());
    info.extend_from_slice(b"passphrase");
    info.extend_from_slice(selector.as_bytes());
    info.push(1);
    Some(URL_SAFE_NO_PAD.encode(hmac(&prk, &info)?))
}

/// The stream id the app sends: `#!::r=cast/<selector>,m=request`.
#[must_use]
pub fn stream_id_of(selector: &str) -> String {
    format!("#!::r=cast/{selector},m=request")
}

/// The selector in `stream_id`, only when it has exactly the issued shape.
#[must_use]
pub fn selector_of(stream_id: &str) -> Option<&str> {
    let selector = stream_id
        .strip_prefix("#!::r=cast/")?
        .strip_suffix(",m=request")?;
    (selector.len() == SELECTOR_CHARS
        && selector
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then_some(selector)
}

/// The most audio streams (program mix plus discrete tracks) one SRT
/// attachment carries. An output whose audio set is larger is not offered
/// `srt` (the ladder walks on to HLS), never silently truncated.
pub const MAX_SRT_AUDIO: usize = 8;

/// One audio stream of the SRT program, in PMT order (the first is the
/// default). The names travel here, not in the TS: MPEG-TS has no per-stream
/// title, only the ISO-639 language descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrtTrack {
    /// The menu label (the slot's name).
    pub name: String,
    /// ISO-639-2 language the PMT carries for this stream, if any.
    pub language: Option<String>,
}

/// What the ladder answer carries for the rung (decision 3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrtOffer {
    /// The audio streams of the program in PMT order (empty: an old engine
    /// layout with one anonymous audio stream).
    pub tracks: Vec<SrtTrack>,
    /// The configured public host, if any (else the request's `Host`).
    pub host: Option<String>,
    /// The listener's UDP port.
    pub port: u16,
    /// The SRT receive latency, milliseconds.
    pub latency_ms: u32,
    /// The one-time selector (not a secret: SRT sends it in clear).
    pub sid: String,
    /// Milliseconds the selector stays valid.
    pub expires_in_ms: u64,
}

/// Registers an authenticated connection's attachment with its token's stream
/// (make-before-break, token live and armed at the issuing generation, labels
/// unchanged). Built by the route that issued the selector; run once by the
/// listener after libsrt completed the key exchange. `false`: refuse (the
/// listener closes the connection and no media is sent).
pub type Registrar = Arc<dyn Fn(&Arc<CastAttachment>) -> bool + Send + Sync>;

/// The engine's cast SRT rung.
pub trait CastSrt: Send + Sync {
    /// Whether the listener runs and has room for one more attachment of
    /// output `config_id` (the ladder offers `srt` only then).
    fn available(&self, config_id: &str) -> bool;

    /// Issue a fresh selector for `attachment` (a new, unfenced attachment of
    /// the token whose 43-character text is `token`, armed at `generation`).
    /// A selector the token still held is replaced and its attachment
    /// fenced. `None`: no room or the token is malformed.
    fn issue(
        &self,
        config_id: &str,
        token: &str,
        attachment: Arc<CastAttachment>,
        register: Registrar,
    ) -> Option<SrtOffer>;

    /// SRT connect attempts on output `config_id` that failed in the last
    /// hour (decision 4.6). One attempt is one issued selector; see
    /// [`Selectors::connect_failures`].
    fn connect_failures(&self, config_id: &str) -> u64 {
        let _ = config_id;
        0
    }
}

/// No cast SRT listener in this build or run: never available.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoCastSrt;

impl CastSrt for NoCastSrt {
    fn available(&self, _: &str) -> bool {
        false
    }
    fn issue(&self, _: &str, _: &str, _: Arc<CastAttachment>, _: Registrar) -> Option<SrtOffer> {
        None
    }
}

/// A shared [`CastSrt`].
pub type SharedCastSrt = Arc<dyn CastSrt>;

/// One issued, unconsumed selector. `Debug` prints nothing sensitive.
struct Pending {
    selector: String,
    passphrase: String,
    stream_id: String,
    config_id: String,
    register: Registrar,
    issued: Instant,
    attachment: Arc<CastAttachment>,
}

impl std::fmt::Debug for Pending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Pending(..)")
    }
}

/// What an authenticated connection attaches to.
pub struct Redeemed {
    /// The attachment, still unregistered with the token's stream.
    pub attachment: Arc<CastAttachment>,
    /// The stream's output.
    pub config_id: String,
    /// Registers the attachment with its token's stream.
    pub register: Registrar,
}

/// The pending-selector table (at most [`MAX_SRT_CONNECTIONS`]).
#[derive(Debug)]
pub struct Selectors {
    pending: Mutex<Vec<Pending>>,
    /// `(when, output)` of each failed connect attempt, as recorded. Its
    /// lock is only ever taken alone or under `pending`, and never by the
    /// listen callback.
    failures: Mutex<VecDeque<(Instant, String)>>,
    ttl: Duration,
}

impl Default for Selectors {
    fn default() -> Self {
        Self::new(SELECTOR_TTL)
    }
}

impl Selectors {
    /// A table whose selectors live `ttl`.
    #[must_use]
    pub fn new(ttl: Duration) -> Self {
        Self {
            pending: Mutex::new(Vec::new()),
            failures: Mutex::new(VecDeque::new()),
            ttl,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Pending>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Drop what can no longer connect. A selector that expired unused is a
    /// failed attempt; one whose attachment the engine fenced was fenced
    /// before it was sent (no usable host) and is not.
    fn sweep(&self, list: &mut Vec<Pending>, now: Instant) {
        list.retain(|p| {
            if p.attachment.is_fenced() {
                return false;
            }
            let live = now.saturating_duration_since(p.issued) < self.ttl;
            if !live {
                p.attachment.fence();
                // Dated when it expired, not when it was swept.
                self.record_failure_at(&p.config_id, p.issued + self.ttl);
            }
            live
        });
    }

    /// Count one failed connect attempt on `config_id`. The listener calls
    /// this when it refuses a redeemed (authenticated) connection.
    pub fn record_failure(&self, config_id: &str) {
        self.record_failure_at(config_id, Instant::now());
    }

    fn record_failure_at(&self, config_id: &str, at: Instant) {
        let mut failures = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        if failures.len() >= MAX_FAILURES {
            failures.pop_front();
        }
        failures.push_back((at, config_id.to_owned()));
    }

    /// Connect attempts on `config_id` that failed in the last hour (decision
    /// 4.6). Each issued selector is one attempt and counts at most once: when
    /// a newer selector of its token replaces it, when it expires unused, or
    /// when the engine refuses the authenticated connection. So a blocked UDP
    /// port, a handshake timeout and a wrong passphrase all count, and an
    /// attempt that attaches does not. An attempt still pending counts only
    /// once it is replaced or expires.
    #[must_use]
    pub fn connect_failures(&self, config_id: &str) -> u64 {
        self.connect_failures_at(config_id, Instant::now())
    }

    fn connect_failures_at(&self, config_id: &str, now: Instant) -> u64 {
        self.sweep(&mut self.lock(), now);
        let failures = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        let count = failures
            .iter()
            .filter(|(at, id)| {
                id == config_id && now.saturating_duration_since(*at) < FAILURE_WINDOW
            })
            .count();
        u64::try_from(count).unwrap_or(u64::MAX)
    }

    /// Unconsumed selectors now.
    #[must_use]
    pub fn len(&self) -> usize {
        let mut list = self.lock();
        self.sweep(&mut list, Instant::now());
        list.len()
    }

    /// Whether no selector is pending.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Issue a selector. Replaces (and fences) the token's own unconsumed one.
    /// `room` is the live-connection count the listener holds: pending plus
    /// live never exceed the cap. Returns the selector.
    pub fn issue(
        &self,
        token: &str,
        stream_id: &str,
        config_id: &str,
        register: Registrar,
        attachment: Arc<CastAttachment>,
        live_connections: usize,
    ) -> Option<String> {
        let mut raw = [0u8; 16];
        crate::cast_streams::token::random_bytes(&mut raw);
        let selector = URL_SAFE_NO_PAD.encode(raw);
        let passphrase = derive_passphrase(token, &selector)?;
        let mut list = self.lock();
        self.sweep(&mut list, Instant::now());
        // A token has at most one unconsumed selector: a new call replaces it,
        // and the replaced attempt never connected.
        list.retain(|p| {
            let same = p.stream_id == stream_id;
            if same {
                p.attachment.fence();
                self.record_failure(&p.config_id);
            }
            !same
        });
        if list.len().saturating_add(live_connections) >= MAX_SRT_CONNECTIONS {
            return None;
        }
        list.push(Pending {
            selector: selector.clone(),
            passphrase,
            stream_id: stream_id.to_owned(),
            config_id: config_id.to_owned(),
            register,
            issued: Instant::now(),
            attachment,
        });
        Some(selector)
    }

    /// The listen callback's lookup: the passphrase for `selector` while it is
    /// pending, unexpired and its attachment unfenced. Compares against EVERY
    /// entry in constant time (the work does not depend on which entry or
    /// whether any matches) and never writes to an entry.
    #[must_use]
    pub fn passphrase_for(&self, selector: &str) -> Option<String> {
        let list = self.lock();
        let now = Instant::now();
        let mut found: Option<&Pending> = None;
        for p in list.iter() {
            let eq: bool = p.selector.as_bytes().ct_eq(selector.as_bytes()).into();
            let live =
                now.saturating_duration_since(p.issued) < self.ttl && !p.attachment.is_fenced();
            if eq && live {
                found = Some(p);
            }
        }
        found.map(|p| p.passphrase.clone())
    }

    /// Consume `selector` after an authenticated accept: removed whether or
    /// not it is still usable, so a second use gets nothing. A caller that
    /// then refuses the connection calls [`Self::record_failure`].
    #[must_use]
    pub fn redeem(&self, selector: &str) -> Option<Redeemed> {
        let mut list = self.lock();
        let at = list.iter().position(|p| p.selector == selector)?;
        let p = list.swap_remove(at);
        let live = Instant::now().saturating_duration_since(p.issued) < self.ttl
            && !p.attachment.is_fenced();
        if !live {
            if !p.attachment.is_fenced() {
                self.record_failure(&p.config_id);
            }
            p.attachment.fence();
            return None;
        }
        Some(Redeemed {
            attachment: p.attachment,
            config_id: p.config_id,
            register: p.register,
        })
    }
}

/// A token bucket.
#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: f64,
    at: Instant,
}

impl Bucket {
    fn take(&mut self, burst: f64, refill: f64, now: Instant) -> bool {
        let dt = now.saturating_duration_since(self.at).as_secs_f64();
        self.tokens = (self.tokens + dt * refill).min(burst);
        self.at = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// The pre-authentication budgets of the listen callback.
#[derive(Debug)]
pub struct Budgets {
    inner: Mutex<BudgetState>,
}

#[derive(Debug)]
struct BudgetState {
    listener: Bucket,
    sources: HashMap<[u8; 9], Bucket>,
    order: VecDeque<[u8; 9]>,
}

/// The budget key of `peer`: an IPv4 address, or an IPv6 /64.
fn source_key(peer: Option<SocketAddr>) -> [u8; 9] {
    let mut key = [0u8; 9];
    match peer.map(|p| p.ip()) {
        Some(IpAddr::V4(v4)) => {
            key[0] = 4;
            key[1..5].copy_from_slice(&v4.octets());
        }
        Some(IpAddr::V6(v6)) => {
            // A v4-mapped peer is the IPv4 host it names (same budget on
            // either socket family).
            if let Some(v4) = v6.to_ipv4_mapped() {
                key[0] = 4;
                key[1..5].copy_from_slice(&v4.octets());
            } else {
                key[0] = 6;
                key[1..9].copy_from_slice(v6.octets().get(..8).unwrap_or(&[0; 8]));
            }
        }
        None => key = [0xff; 9],
    }
    key
}

impl Default for Budgets {
    fn default() -> Self {
        Self::new()
    }
}

impl Budgets {
    /// Full budgets.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(BudgetState {
                listener: Bucket {
                    tokens: LISTENER_BURST,
                    at: Instant::now(),
                },
                sources: HashMap::new(),
                order: VecDeque::new(),
            }),
        }
    }

    /// Spend one handshake of `peer`'s budget and the listener's. `false`:
    /// over budget (refuse; nothing else is touched). Order: source first, so
    /// a hostile source cannot spend the listener's budget beyond its own.
    #[must_use]
    pub fn allow(&self, peer: Option<SocketAddr>) -> bool {
        self.allow_at(peer, Instant::now())
    }

    fn allow_at(&self, peer: Option<SocketAddr>, now: Instant) -> bool {
        let mut state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let key = source_key(peer);
        if state.sources.contains_key(&key) {
            state.order.retain(|k| *k != key);
        } else {
            if state.sources.len() >= MAX_SOURCES {
                if let Some(oldest) = state.order.pop_front() {
                    state.sources.remove(&oldest);
                }
            }
            state.sources.insert(
                key,
                Bucket {
                    tokens: SOURCE_BURST,
                    at: now,
                },
            );
        }
        state.order.push_back(key);
        let source_ok = state
            .sources
            .get_mut(&key)
            .is_some_and(|b| b.take(SOURCE_BURST, SOURCE_REFILL_PER_S, now));
        if !source_ok {
            return false;
        }
        state
            .listener
            .take(LISTENER_BURST, LISTENER_REFILL_PER_S, now)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::cast_streams::identity::{Clearance, OutputLabels};

    fn token() -> String {
        URL_SAFE_NO_PAD.encode((0..32u8).collect::<Vec<_>>())
    }

    fn reg() -> Registrar {
        Arc::new(|_| true)
    }

    fn attachment(stream: &str) -> Arc<CastAttachment> {
        Arc::new(CastAttachment::new(
            stream,
            "cast-1",
            "srt",
            Arc::new(OutputLabels::new()),
            Clearance::default(),
        ))
    }

    /// The vector of `clients/androidtv` `CastTvTest`: the engine and the app
    /// derive the same passphrase (ADR-0114 decision 5.7).
    #[test]
    fn passphrase_matches_the_android_app_vector() {
        let sid = URL_SAFE_NO_PAD.encode((0..16u8).map(|i| 0xA0 + i).collect::<Vec<_>>());
        let expected: String = [
            "KZcr", "BXFf", "j5_Q", "lzZb", "SlH3", "JSXC", "1pU-", "qOvy", "He3h", "Jtbq", "6bw",
        ]
        .concat();
        assert_eq!(derive_passphrase(&token(), &sid).unwrap(), expected);
        assert_eq!(expected.len(), 43);
        assert!(derive_passphrase("short", &sid).is_none());
        assert!(derive_passphrase(&"!".repeat(43), &sid).is_none());
        // A different selector or token gives an unrelated passphrase.
        assert_ne!(derive_passphrase(&token(), "x").unwrap(), expected);
    }

    #[test]
    fn stream_id_round_trips_and_is_strict() {
        let s = "A".repeat(22);
        assert_eq!(selector_of(&stream_id_of(&s)), Some(s.as_str()));
        for bad in [
            "",
            "#!::r=cast/,m=request",
            "#!::r=cast/short,m=request",
            "#!::r=live/AAAAAAAAAAAAAAAAAAAAAA,m=request",
            "#!::r=cast/AAAAAAAAAAAAAAAAAAAAAA,m=publish",
            "#!::r=cast/AAAAAAAAAAAAAAAAAAAAA!,m=request",
            "#!::r=cast/AAAAAAAAAAAAAAAAAAAAAAA,m=request",
        ] {
            assert_eq!(selector_of(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_selector_is_one_time_unrelated_and_replaced_per_token() {
        let t = Selectors::default();
        let a1 = attachment("s1");
        let s1 = t
            .issue(&token(), "s1", "cast-1", reg(), a1.clone(), 0)
            .unwrap();
        assert_eq!(s1.len(), SELECTOR_CHARS);
        assert!(t.passphrase_for(&s1).is_some());
        // Unknown selectors get nothing, and nothing is derived for them.
        assert!(t.passphrase_for("AAAAAAAAAAAAAAAAAAAAAA").is_none());
        // A new call for the same token replaces the old one and fences it.
        let a2 = attachment("s1");
        let s2 = t
            .issue(&token(), "s1", "cast-1", reg(), a2.clone(), 0)
            .unwrap();
        assert_ne!(s1, s2);
        assert!(a1.is_fenced() && !a2.is_fenced());
        assert!(t.passphrase_for(&s1).is_none());
        // First use consumes; second use gets nothing.
        let got = t.redeem(&s2).unwrap();
        assert_eq!(got.config_id.as_str(), "cast-1");
        assert!((got.register)(&got.attachment));
        assert!(t.redeem(&s2).is_none());
        assert!(t.passphrase_for(&s2).is_none());
        // Selectors of one token share no structure.
        let (p1, p2) = (
            derive_passphrase(&token(), &s1).unwrap(),
            derive_passphrase(&token(), &s2).unwrap(),
        );
        assert_ne!(p1, p2);
        // No common 8-character window, and neither equals the passphrase.
        assert!(!(0..=s1.len() - 8).any(|i| s2.contains(&s1[i..i + 8])));
        assert!(s1 != p1[..22] && s2 != p2[..22]);
    }

    /// Decision 4.6 counts attempts, not the receiver's give-ups.
    #[test]
    fn every_failed_attempt_counts_once_and_a_success_does_not() {
        let t = Selectors::default();
        let issue = |stream: &str, output: &str| {
            let a = attachment(stream);
            let s = t
                .issue(&token(), stream, output, reg(), a.clone(), 0)
                .unwrap();
            (s, a)
        };
        // A pending attempt has not failed yet.
        issue("s1", "cast-1");
        assert_eq!(t.connect_failures("cast-1"), 0);
        // Fail, then succeed: one failure.
        let (ok, _) = issue("s1", "cast-1");
        assert!(t.redeem(&ok).is_some());
        assert_eq!(t.connect_failures("cast-1"), 1);
        // Three attempts that never connect: three failures, the last one
        // when its selector expires.
        let t0 = Instant::now();
        for _ in 0..3 {
            issue("s2", "cast-2");
        }
        assert_eq!(t.connect_failures("cast-2"), 2);
        let expired = t0 + SELECTOR_TTL + Duration::from_secs(1);
        assert_eq!(t.connect_failures_at("cast-2", expired), 3);
        assert_eq!(t.connect_failures_at("cast-2", expired), 3, "once each");
        assert_eq!(t.connect_failures("cast-1"), 1, "per output");
        // An authenticated connection the engine refuses counts too.
        t.record_failure("cast-1");
        assert_eq!(t.connect_failures("cast-1"), 2);
        // A selector the engine fenced before sending it does not.
        let (_, a) = issue("s3", "cast-3");
        a.fence();
        assert_eq!(t.connect_failures_at("cast-3", expired), 0);
        // The window is one hour, and the memory is bounded.
        let later = t0 + FAILURE_WINDOW + SELECTOR_TTL + Duration::from_secs(1);
        assert_eq!(t.connect_failures_at("cast-2", later), 0);
        for _ in 0..=MAX_FAILURES {
            t.record_failure("cast-4");
        }
        assert_eq!(
            t.connect_failures("cast-4"),
            u64::try_from(MAX_FAILURES).unwrap()
        );
    }

    #[test]
    fn expiry_fenced_attachment_and_the_cap() {
        let t = Selectors::new(Duration::from_millis(30));
        let a = attachment("s1");
        let s = t
            .issue(&token(), "s1", "cast-1", reg(), a.clone(), 0)
            .unwrap();
        std::thread::sleep(Duration::from_millis(60));
        assert!(t.passphrase_for(&s).is_none(), "expired");
        assert!(t.redeem(&s).is_none());
        assert!(a.is_fenced());
        // A fenced (revoked) attachment's selector is useless at once.
        let t = Selectors::default();
        let b = attachment("s2");
        let s = t
            .issue(&token(), "s2", "cast-1", reg(), b.clone(), 0)
            .unwrap();
        b.fence();
        assert!(t.passphrase_for(&s).is_none());
        assert!(t.redeem(&s).is_none());
        // Pending plus live connections never exceed 16.
        let t = Selectors::default();
        for i in 0..MAX_SRT_CONNECTIONS - 4 {
            let id = format!("s{i}");
            assert!(t
                .issue(&token(), &id, "c", reg(), attachment(&id), 4)
                .is_some());
        }
        assert!(t
            .issue(&token(), "over", "c", reg(), attachment("over"), 4)
            .is_none());
        // Replacing an existing token's selector still works at the cap.
        assert!(t
            .issue(&token(), "s0", "c", reg(), attachment("s0"), 4)
            .is_some());
    }

    /// Decision 5.7 budgets: a source over its budget is refused; another
    /// source is not; the listener budget bounds the sum; an evicted source
    /// starts full; and nothing is counted per selector or per token.
    #[test]
    fn budgets_are_per_source_and_per_listener() {
        let b = Budgets::new();
        let now = Instant::now();
        let hostile: SocketAddr = "[2001:db8:1:2::9]:5000".parse().unwrap();
        let same_64: SocketAddr = "[2001:db8:1:2:ffff::1]:6000".parse().unwrap();
        let other: SocketAddr = "198.51.100.7:5000".parse().unwrap();
        let mut allowed = 0;
        for _ in 0..1000 {
            if b.allow_at(Some(hostile), now) {
                allowed += 1;
            }
        }
        assert_eq!(allowed, 32, "burst 32 per source");
        assert!(!b.allow_at(Some(same_64), now), "same /64 is one source");
        assert!(b.allow_at(Some(other), now), "another source is untouched");
        // Refill: 4 per second.
        let later = now + Duration::from_secs(1);
        let n = (0..10).filter(|_| b.allow_at(Some(hostile), later)).count();
        assert_eq!(n, 4);
        // Family tags: an IPv6 /64 never collides with an IPv4 host, and a
        // v4-mapped peer shares its IPv4 host's budget.
        let v4: SocketAddr = "4.0.0.0:1".parse().unwrap();
        let v6_lookalike: SocketAddr = "[400::]:1".parse().unwrap();
        assert_ne!(source_key(Some(v4)), source_key(Some(v6_lookalike)));
        let mapped: SocketAddr = "[::ffff:198.51.100.7]:1".parse().unwrap();
        assert_eq!(source_key(Some(mapped)), source_key(Some(other)));
        let a: SocketAddr = "[2001:db8:1:2::1]:1".parse().unwrap();
        let b: SocketAddr = "[2001:db8:1:3::1]:1".parse().unwrap();
        assert_ne!(source_key(Some(a)), source_key(Some(b)), "different /64s");
        // The listener budget bounds many sources.
        let b = Budgets::new();
        let ok = (0..400u32)
            .filter(|i| {
                let ip = std::net::Ipv4Addr::from(0x0a00_0000 + i);
                b.allow_at(Some(SocketAddr::from((ip, 1))), now)
            })
            .count();
        assert_eq!(ok, 128, "listener burst");
        // The table is bounded.
        let b = Budgets::new();
        for i in 0..(u32::try_from(MAX_SOURCES).unwrap() + 50) {
            let ip = std::net::Ipv4Addr::from(0x0b00_0000 + i);
            let _ = b.allow_at(
                Some(SocketAddr::from((ip, 1))),
                now + Duration::from_secs(u64::from(i)),
            );
        }
        assert!(b.inner.lock().unwrap().sources.len() <= MAX_SOURCES);
    }
}
