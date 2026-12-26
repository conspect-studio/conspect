//! Account grants and engine sessions (conspect#1070 step 4).
//!
//! The central backend issues a short-lived, single-use **account grant**
//! (`cgr1.` + a compact Ed25519 JWS) bound to one user, installation, engine,
//! object and operation set. The app redeems it once here
//! ([`AccountGrants::redeem`]) and receives an opaque **engine session token**
//! (`ces1.` + 256 random bits, base64url). The session token is what WHIP,
//! WHEP, the `MoQ` playback lease and the `MoQ` publish route accept from then
//! on. It never gains rights.
//!
//! Verification of a grant, in order: prefix and shape; `alg` = `EdDSA` (no
//! `none`, no HMAC); `kid` names a trusted key (several during rotation);
//! signature (`verify_strict`); `typ`; `iss`; `aud` and `eng` name this engine;
//! `exp` (redeem-by) not passed; `iat` not in the future; lifetimes bounded;
//! operations well formed; `jti` not revoked and not redeemed before (replay).
//!
//! Session tokens are kept only as their SHA-256 digest and never logged.
//! Owner rule (contract draft 3): only a human decision ends a running session.
//! The grant's session end (`sxp`, the app's `endsAt`) limits only redeeming;
//! a running session and its redials continue past it. A session ends on a
//! revoke ([`AccountGrants::revoke_grants`], issued by the backend for human
//! decisions), the app's own close, an engine operator's local end
//! ([`AccountGrants::end_session`]), a takeover by a newer grant for the same
//! object, or when every transport has been away for the redial grace
//! ([`AccountGrants::sweep`]). Ending a session fires every transport closer
//! bound to it ([`AccountGrants::bind_session`]).
//!
//! **One publish check.** [`AccountGrants::authorize_publish`] is the single
//! function both WHIP and the `MoQ` publish route call for a `ces1.` bearer.
//!
//! Isolation (invariants #1 and #10): one short `Mutex`, never held across an
//! `.await` or while a closer runs; every map is bounded and refuses (fails
//! closed) rather than growing; nothing here touches an engine channel.
//! Closers are required to be non-blocking (an atomic store, a watch send, a
//! `try_send`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Prefix of a backend account grant.
pub const GRANT_PREFIX: &str = "cgr1.";
/// Prefix of an engine session token.
pub const SESSION_PREFIX: &str = "ces1.";
/// The grant JOSE `typ`.
pub const GRANT_TYP: &str = "conspect-grant+jwt";
/// The production issuer.
pub const DEFAULT_ISSUER: &str = "https://api.conspect.studio";
/// Longest accepted redeem window (`exp - iat`).
pub const MAX_REDEEM_WINDOW: Duration = Duration::from_secs(120);
/// Longest accepted session (`sxp - iat`).
pub const MAX_SESSION: Duration = Duration::from_secs(12 * 60 * 60);
/// Tolerated clock skew for `iat` in the future.
pub const IAT_SKEW: Duration = Duration::from_secs(60);
/// Live sessions at most.
pub const MAX_SESSIONS: usize = 256;
/// Remembered redeemed or revoked grant ids at most (each until its `sxp`).
pub const MAX_REMEMBERED: usize = 4096;
/// Transport closers kept per transport kind and session (make-before-break).
pub const MAX_CLOSERS_PER_TRANSPORT: usize = 2;
/// How long a session whose transports all went away stays redialable with
/// the same session token (the object stays reserved meanwhile). An operator
/// can end it sooner.
pub const REDIAL_GRACE: Duration = Duration::from_secs(60 * 60);
/// A session is shown as "authorisation not refreshed" when the backend has
/// not confirmed the revoke set for this long.
pub const REFRESH_STALE: Duration = Duration::from_secs(15 * 60);
/// After an uplink (re)connect, how long a new session waits for the backend's
/// final revoke page before it is admitted anyway. It is longer than a grant's
/// redeem window (60 s) plus clock skew, so any grant revoked while the uplink
/// was down has expired by then: past the bound the engine admits only grants
/// minted after the reconnect (the backend checks authority when it mints).
/// What is accepted: a revoke issued after the reconnect for a grant minted
/// after it is not seen until a sync lands. Running sessions are never held.
pub const SYNC_WAIT: Duration = Duration::from_secs(120);
/// How long an ended session's token keeps answering `410` (not `401`).
const ENDED_MEMORY: Duration = Duration::from_secs(24 * 60 * 60);
/// Longest accepted credential, in bytes.
const MAX_CREDENTIAL_BYTES: usize = 4096;

/// One operation a grant may carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum GrantOperation {
    /// Publish the camera (video track) of one source.
    PublishCamera,
    /// Publish the microphone (audio track) of one source.
    PublishMic,
    /// Play one return output.
    PlayReturn,
}

impl GrantOperation {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "publish_camera" => Some(Self::PublishCamera),
            "publish_mic" => Some(Self::PublishMic),
            "play_return" => Some(Self::PlayReturn),
            _ => None,
        }
    }
}

/// Why a grant or session was refused. Every variant is opaque to the caller
/// beyond its status (no oracle which check failed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountReject {
    /// No credential, or one that is not even well formed (`401`).
    Unauthorized,
    /// A credential that does not authorize this (`403`): bad signature,
    /// unknown key, wrong issuer/audience/engine, expired redeem window, wrong
    /// object or operation, replayed, revoked.
    Forbidden,
    /// The session existed but has ended, and why (`410`).
    Ended(EndReason),
    /// Account grants are not configured, a bound was reached, or the revoke
    /// sync after an uplink (re)connect has not completed (`503`).
    Unavailable,
}

/// The transport a closer belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionTransport {
    /// `MoQ` over QUIC/WebTransport.
    Moq,
    /// `WebRTC` (WHIP or WHEP).
    WebRtc,
}

/// Trusted verification keys and identity for this engine.
#[derive(Clone)]
pub struct GrantTrust {
    /// The expected `iss`.
    pub issuer: String,
    /// This engine's id (the backend machine id); `aud` must be
    /// `conspect-engine:<engine_id>` and `eng` must equal it.
    pub engine_id: String,
    /// Trusted Ed25519 keys by `kid`.
    pub keys: HashMap<String, VerifyingKey>,
}

impl std::fmt::Debug for GrantTrust {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut kids: Vec<&String> = self.keys.keys().collect();
        kids.sort();
        f.debug_struct("GrantTrust")
            .field("issuer", &self.issuer)
            .field("engine_id", &self.engine_id)
            .field("kids", &kids)
            .finish()
    }
}

impl GrantTrust {
    /// Parse `kid:base64url-raw-ed25519,kid2:...` into a key map.
    ///
    /// # Errors
    /// A malformed entry or a key that is not a valid Ed25519 point.
    pub fn parse_keys(spec: &str) -> Result<HashMap<String, VerifyingKey>, String> {
        let mut keys = HashMap::new();
        for entry in spec.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            let (kid, key) = entry
                .split_once(':')
                .ok_or_else(|| "grant key entry without kid".to_owned())?;
            let raw = URL_SAFE_NO_PAD
                .decode(key.trim())
                .map_err(|_| format!("grant key {kid} is not base64url"))?;
            let bytes: [u8; 32] = raw
                .try_into()
                .map_err(|_| format!("grant key {kid} is not 32 bytes"))?;
            let vk = VerifyingKey::from_bytes(&bytes)
                .map_err(|_| format!("grant key {kid} is not an Ed25519 point"))?;
            keys.insert(kid.trim().to_owned(), vk);
        }
        if keys.is_empty() {
            return Err("no grant keys".to_owned());
        }
        Ok(keys)
    }
}

/// The verified claims of a grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantClaims {
    /// Grant id (`jti`).
    pub grant_id: String,
    /// User (`sub`).
    pub user: String,
    /// Organisation (`org`).
    pub org: String,
    /// Installation (`ins`).
    pub installation: String,
    /// Object: a source id (publish) or an output id (play).
    pub object_id: String,
    /// Operations, deduplicated.
    pub operations: Vec<GrantOperation>,
    /// Play only: the publishing object the return must exclude, or
    /// `"programme"` when the user chose programme audio.
    pub publishing: Option<String>,
    /// Session end (`sxp`).
    pub session_ends_at: SystemTime,
}

#[derive(Deserialize)]
struct JoseHeader {
    alg: String,
    kid: String,
    typ: Option<String>,
}

#[derive(Deserialize)]
struct RawClaims {
    iss: String,
    aud: String,
    sub: String,
    org: String,
    ins: String,
    eng: String,
    obj: String,
    ops: Vec<String>,
    jti: String,
    iat: u64,
    exp: u64,
    sxp: u64,
    #[serde(default, rename = "pub")]
    publishing: Option<String>,
}

/// What a successful redeem hands the app.
#[derive(Clone, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct OpenedSession {
    /// The engine session id (non-secret).
    #[serde(rename = "sessionId")]
    pub session_id: String,
    /// The session token; shown once, never logged.
    #[serde(rename = "sessionToken")]
    pub session_token: String,
    /// The object the session covers.
    #[serde(rename = "objectId")]
    pub object_id: String,
    /// The operations the session covers.
    pub operations: Vec<GrantOperation>,
    /// RFC 3339 session end.
    #[serde(rename = "endsAt")]
    pub ends_at: String,
    /// Play only: the source ids the return excludes, when known.
    pub excludes: Option<Vec<String>>,
}

impl std::fmt::Debug for OpenedSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenedSession")
            .field("session_id", &self.session_id)
            .field("object_id", &self.object_id)
            .finish_non_exhaustive()
    }
}

/// The result of a successful publish check: the single shape WHIP and the
/// `MoQ` publish route consume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishAdmission {
    /// The engine session id; stable across redials and transports.
    pub grant_id: String,
    /// The installation (publisher identity for replacement versus `409`).
    pub installation: String,
    /// The camera (video) track may be published.
    pub camera: bool,
    /// The microphone (audio) track may be published.
    pub mic: bool,
    /// The session end; the caller cuts the session here on its own timer too.
    pub expires_at: SystemTime,
}

/// The result of a successful play check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayAdmission {
    /// The engine session id.
    pub session_id: String,
    /// The output to play.
    pub output_id: String,
    /// The session end.
    pub expires_at: SystemTime,
}

/// A live session as an operator sees it (no secret).
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SessionView {
    /// Engine session id.
    #[serde(rename = "sessionId")]
    pub session_id: String,
    /// Backend grant id.
    #[serde(rename = "grantId")]
    pub grant_id: String,
    /// User id.
    pub user: String,
    /// Installation id.
    pub installation: String,
    /// Object id.
    #[serde(rename = "objectId")]
    pub object_id: String,
    /// Operations.
    pub operations: Vec<GrantOperation>,
    /// RFC 3339 end of starting new things (not of the running session).
    #[serde(rename = "endsAt")]
    pub ends_at: String,
    /// Whether a transport leg is bound now (otherwise it is in its redial
    /// grace and its object stays reserved).
    pub connected: bool,
    /// Whether the backend has confirmed authorisation recently. `false` is
    /// shown to the operator as "authorisation not refreshed"; the session
    /// continues.
    #[serde(rename = "authorisationRefreshed")]
    pub authorisation_refreshed: bool,
}

/// Looks up the resolved mix-minus exclude list of an output (`None` when the
/// output is unknown). Supplied by the binary from the live config.
pub type ReturnExcludes = Arc<dyn Fn(&str) -> Option<Vec<String>> + Send + Sync>;

/// Why a session ended. Carried to every transport closer and answered (as a
/// `410` problem slug) to any later call with the session token. Only human
/// decisions end a running session (contract draft 3); expiry never does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EndReason {
    /// The app's own stop (its token closed the session), or the user's
    /// explicit revoke of their own grant (backend `explicit-self`; the older
    /// `explicit` reads the same).
    UserStopped,
    /// Another member (engineer or above) revoked this user's grant from the
    /// account (backend `explicit-other`).
    Revoked,
    /// An engine operator ended it locally.
    OperatorEnded,
    /// The user was removed from the organisation or lost the right to send.
    MemberRemoved,
    /// The engine was unlinked from the organisation.
    EngineUnlinked,
    /// The organisation was closed.
    OrganisationEnded,
    /// The account was deleted or erased.
    AccountEnded,
    /// A newer grant for the same object took the publish over.
    TakenOver,
    /// A play of the return was ended (never the publish) because the return
    /// no longer leaves this installation's published audio out: the mic
    /// publish started after it, or the return's mix-minus changed. The app
    /// chooses another return.
    ReturnWouldEcho,
    /// The transport stayed away longer than the redial grace.
    GraceElapsed,
    /// A leg was replaced by a newer leg of the same session (closers only;
    /// the session itself lives on).
    LegReplaced,
    /// Any other end (a revoke with an unknown reason).
    Ended,
}

impl EndReason {
    /// The problem slug (`…/problems/<slug>`) a later call is answered with.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::UserStopped => "user-stopped",
            Self::Revoked => "revoked",
            Self::OperatorEnded => "operator-ended",
            Self::MemberRemoved => "member-removed",
            Self::EngineUnlinked => "engine-unlinked",
            Self::OrganisationEnded => "organisation-ended",
            Self::AccountEnded => "account-ended",
            Self::TakenOver => "taken-over",
            Self::ReturnWouldEcho => "return-would-echo",
            Self::GraceElapsed | Self::LegReplaced | Self::Ended => "session-ended",
        }
    }

    /// Map the backend's `revoked_reason` onto an end reason.
    #[must_use]
    pub fn from_backend(reason: &str) -> Self {
        match reason {
            "explicit" | "explicit-self" => Self::UserStopped,
            "explicit-other" => Self::Revoked,
            "membership-ended" => Self::MemberRemoved,
            "engine-unbound" => Self::EngineUnlinked,
            "organisation-ended" => Self::OrganisationEnded,
            "account-ended" => Self::AccountEnded,
            _ => Self::Ended,
        }
    }
}

/// A transport closer: told why its leg ends. Must not block.
pub type Closer = Box<dyn FnOnce(EndReason) + Send>;

/// Whether a transport leg is still alive in its provider (the WebRTC
/// endpoint's live table, the `MoQ` registry). Cheap and non-blocking: called
/// by the sweep, never under the session lock.
pub type LegAlive = Arc<dyn Fn() -> bool + Send + Sync>;

struct Leg {
    transport: SessionTransport,
    /// The transport's own id (WHIP/WHEP session id, `MoQ` lease id), when known.
    key: Option<String>,
    alive: Option<LegAlive>,
    closer: Closer,
}

/// What [`AccountGrants::revoke_grants`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevokeOutcome {
    /// How many live sessions ended.
    pub ended: usize,
    /// The grant ids safe to acknowledge: remembered as revoked (or ids no
    /// grant can carry). Any other id stays owed.
    pub stored: Vec<String>,
}

/// Beyond this the engine's clock and the backend's disagree enough to matter
/// (a grant's 60 s redeem window, `iat` skew): flagged to the operator (D3).
pub const CLOCK_SKEW_WARN: Duration = Duration::from_secs(30);

/// The engine clock minus the backend's, last measured (decision D3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ClockSkew {
    /// Engine clock minus backend clock, seconds (positive: engine ahead).
    pub seconds: i64,
    /// Whether it exceeds [`CLOCK_SKEW_WARN`].
    pub warning: bool,
}

/// Parse an HTTP `Date` header (RFC 9110 IMF-fixdate). Bounded; `None` when
/// malformed.
#[must_use]
pub fn parse_http_date(value: &str) -> Option<SystemTime> {
    if value.len() > 64 {
        return None;
    }
    let t = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    u64::try_from(t.timestamp()).ok().map(from_unix)
}

/// Where the session store was restored from at start (decision D1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum StoreSource {
    /// Memory only (no store file configured).
    Memory,
    /// No file yet: a fresh engine.
    Fresh,
    /// The current file.
    Current,
    /// The current file was damaged; the last good generation (`.prev`) was
    /// restored. Sessions opened after it are unknown (`401`, a new grant).
    Previous,
    /// No generation could be read: started empty, and no grant is redeemed
    /// until the backend's full revoke sync completes (no timeout).
    Empty,
}

/// The session store's start-up state, for the operator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct StoreStatus {
    /// Where the sessions came from.
    #[serde(rename = "restoredFrom")]
    pub restored_from: StoreSource,
    /// Where a damaged file was kept, if one was found.
    #[serde(rename = "damagedCopy")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>))]
    pub damaged_copy: Option<std::path::PathBuf>,
}

/// One revoke from the backend's sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revoke {
    /// The grant id.
    pub grant_id: String,
    /// Why it was revoked.
    pub reason: EndReason,
}

struct Session {
    id: String,
    claims: GrantClaims,
    closers: Vec<Leg>,
    /// When the last leg went away (monotonic), `None` while a leg is bound.
    detached: Option<Instant>,
}

#[derive(Default)]
struct State {
    /// Session token digest → session.
    sessions: HashMap<[u8; 32], Session>,
    /// Session id → token digest.
    by_id: HashMap<String, [u8; 32]>,
    /// Redeemed grant id → forget-after (its `sxp`).
    redeemed: HashMap<String, SystemTime>,
    /// Revoked grant id → (forget-after, reason).
    revoked: HashMap<String, (SystemTime, EndReason)>,
    /// Ended session token digest → (forget-after, reason): answers `410`.
    ended: HashMap<[u8; 32], (SystemTime, EndReason)>,
    /// `Some(since)` while the revoke sync after the last uplink (re)connect
    /// has not completed (no `final` page yet): no grant is redeemed until it
    /// does or [`SYNC_WAIT`] has passed since `since` (monotonic).
    sync_pending: Option<Instant>,
    /// When the backend last confirmed this engine's revoke set (a `final`
    /// page): drives "authorisation not refreshed".
    refreshed_at: Option<SystemTime>,
    /// The restored state cannot be trusted (the store was lost): the pending
    /// sync has no [`SYNC_WAIT`] timeout, only a `final` page clears it.
    sync_strict: bool,
}

/// The account-grant verifier and engine session store.
pub struct AccountGrants {
    trust: RwLock<Option<GrantTrust>>,
    excludes: RwLock<Option<ReturnExcludes>>,
    state: Mutex<State>,
    /// Where sessions persist (`None`: memory only, tests and the disabled
    /// store). Written off the media path, never under the state lock.
    store_path: Option<std::path::PathBuf>,
    /// Serialises file writes (a later snapshot never loses to an older one).
    write_lock: Mutex<()>,
    store_status: StoreStatus,
    clock_skew: Mutex<Option<ClockSkew>>,
}

impl std::fmt::Debug for AccountGrants {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountGrants").finish_non_exhaustive()
    }
}

impl Default for AccountGrants {
    fn default() -> Self {
        Self::disabled()
    }
}

fn to_unix(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn from_unix(s: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(s)
}

fn rfc3339(t: SystemTime) -> String {
    let secs = i64::try_from(to_unix(t)).unwrap_or(i64::MAX);
    chrono::DateTime::from_timestamp(secs, 0)
        .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

fn digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

fn fresh_token() -> String {
    let mut raw = [0u8; 32];
    crate::cast_streams::token::random_bytes(&mut raw);
    format!("{SESSION_PREFIX}{}", URL_SAFE_NO_PAD.encode(raw))
}

fn ids_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= 200 && !s.chars().any(char::is_control)
}

impl AccountGrants {
    /// A store with no trust configured: every grant and session is refused
    /// `503` (the default, off).
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            trust: RwLock::new(None),
            excludes: RwLock::new(None),
            state: Mutex::new(State::default()),
            store_path: None,
            write_lock: Mutex::new(()),
            store_status: StoreStatus {
                restored_from: StoreSource::Memory,
                damaged_copy: None,
            },
            clock_skew: Mutex::new(None),
        }
    }

    /// A store trusting `trust` whose sessions persist at `path` (restored
    /// from it when it exists). Redeeming waits for the first revoke sync.
    ///
    /// A damaged file (decision D1) never stops the engine and is never
    /// overwritten: it is kept as `<path>.corrupt-<unix seconds>`, and the last
    /// good generation (`<path>.prev`, kept before each replace) is restored.
    /// When neither reads, the store starts empty and no grant is redeemed
    /// until the backend's full revoke sync completes (no [`SYNC_WAIT`]
    /// timeout). Either way [`Self::store_status`] and a `warn` say so.
    ///
    /// # Errors
    /// The file exists but cannot be read at all (permissions, I/O), or the
    /// damaged file cannot be kept aside.
    pub fn persistent(trust: GrantTrust, path: std::path::PathBuf) -> Result<Self, String> {
        let mut s = Self::new(trust);
        let now = SystemTime::now();
        let state = s.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        state.sync_pending = Some(Instant::now());
        let current = match std::fs::read_to_string(&path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.to_string()),
        };
        let mut status = StoreStatus {
            restored_from: if current.is_some() {
                StoreSource::Current
            } else {
                StoreSource::Fresh
            },
            damaged_copy: None,
        };
        if let Some(text) = current {
            if let Err(err) = store::decode_into(state, &text, now) {
                *state = State {
                    sync_pending: state.sync_pending,
                    ..State::default()
                };
                let kept = path.with_file_name(format!(
                    "{}.corrupt-{}",
                    path.file_name()
                        .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
                    to_unix(now)
                ));
                std::fs::rename(&path, &kept).map_err(|e| e.to_string())?;
                let prev = std::fs::read_to_string(store::previous(&path))
                    .ok()
                    .and_then(|text| {
                        let mut restored = State {
                            sync_pending: state.sync_pending,
                            ..State::default()
                        };
                        store::decode_into(&mut restored, &text, now)
                            .ok()
                            .map(|()| restored)
                    });
                status.restored_from = if let Some(restored) = prev {
                    *state = restored;
                    StoreSource::Previous
                } else {
                    state.sync_strict = true;
                    StoreSource::Empty
                };
                tracing::warn!(
                    %err,
                    kept = %kept.display(),
                    restored_from = ?status.restored_from,
                    "account session store was damaged; kept aside"
                );
                status.damaged_copy = Some(kept);
            }
        }
        s.store_status = status;
        s.store_path = Some(path);
        Ok(s)
    }

    /// Record the backend's time (`server`, from its HTTP `Date`) against the
    /// engine's (`local`, when the response arrived). Warns beyond
    /// [`CLOCK_SKEW_WARN`] (decision D3).
    pub fn note_backend_time(&self, server: SystemTime, local: SystemTime) {
        let secs = |t: SystemTime| i64::try_from(to_unix(t)).unwrap_or(i64::MAX);
        let seconds = secs(local).saturating_sub(secs(server));
        let warning = seconds.unsigned_abs() > CLOCK_SKEW_WARN.as_secs();
        if warning {
            tracing::warn!(
                skew_seconds = seconds,
                "the engine clock differs from the Conspect backend by more than {}s: \
                 grants may be refused (fix the time sync)",
                CLOCK_SKEW_WARN.as_secs()
            );
        }
        *self
            .clock_skew
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(ClockSkew { seconds, warning });
    }

    /// The last measured clock skew against the backend (decision D3).
    #[must_use]
    pub fn clock_skew(&self) -> Option<ClockSkew> {
        *self
            .clock_skew
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The session store's start-up state (decision D1), for the operator.
    #[must_use]
    pub fn store_status(&self) -> StoreStatus {
        self.store_status.clone()
    }

    /// Write the persistent state (no-op without a path).
    fn persist(&self) -> Result<(), String> {
        let Some(path) = self.store_path.as_deref() else {
            return Ok(());
        };
        let _serial = self
            .write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let text = {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            store::encode(&state)
        };
        store::write(path, &text)
    }

    /// A store trusting `trust`.
    #[must_use]
    pub fn new(trust: GrantTrust) -> Self {
        let s = Self::disabled();
        s.set_trust(trust);
        s
    }

    /// Replace the trusted key set (rotation). Existing sessions stay valid;
    /// new grants verify against the new set only.
    pub fn set_trust(&self, trust: GrantTrust) {
        *self.trust.write().unwrap_or_else(PoisonError::into_inner) = Some(trust);
    }

    /// Install (or replace) the mix-minus lookup used by the play-return
    /// self-hearing check, then re-check every live play against it (restored
    /// sessions included): a play whose return no longer leaves its
    /// installation's publish out ends [`EndReason::ReturnWouldEcho`].
    pub fn set_return_excludes(&self, lookup: ReturnExcludes) {
        *self
            .excludes
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(lookup);
        self.end_echoing_plays(SystemTime::now());
    }

    /// End every live play the self-hearing rule no longer admits, with
    /// [`EndReason::ReturnWouldEcho`]. Only play sessions: a publish is never
    /// ended for this. Returns how many ended.
    fn end_echoing_plays(&self, now: SystemTime) -> usize {
        let closers = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let keys: Vec<[u8; 32]> = state
                .sessions
                .iter()
                .filter(|(_, s)| {
                    s.claims.operations.contains(&GrantOperation::PlayReturn)
                        && self.play_allowed(&state, &s.claims).is_err()
                })
                .map(|(k, _)| *k)
                .collect();
            let mut closers = Vec::new();
            for k in &keys {
                closers.push(Self::take_session(
                    &mut state,
                    k,
                    EndReason::ReturnWouldEcho,
                    now,
                ));
            }
            closers
        };
        let n = closers.len();
        if n > 0 {
            tracing::info!(
                ended = n,
                "account play sessions ended: the return would carry the phone's own audio"
            );
            for c in closers {
                Self::fire(c, EndReason::ReturnWouldEcho);
            }
            let _ = self.persist();
        }
        n
    }

    /// Whether grants are configured at all.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.trust
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// Whether `bearer` is a session token (cheap prefix test; a static token
    /// or API key is never trial-verified here).
    #[must_use]
    pub fn is_session_token(bearer: &str) -> bool {
        bearer.starts_with(SESSION_PREFIX)
    }

    /// Whether `bearer` is an account grant.
    #[must_use]
    pub fn is_grant(bearer: &str) -> bool {
        bearer.starts_with(GRANT_PREFIX)
    }

    /// Verify a grant without redeeming it.
    ///
    /// # Errors
    /// See [`AccountReject`].
    pub fn verify(&self, credential: &str, now: SystemTime) -> Result<GrantClaims, AccountReject> {
        let trust = self
            .trust
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or(AccountReject::Unavailable)?;
        let jws = credential
            .strip_prefix(GRANT_PREFIX)
            .ok_or(AccountReject::Unauthorized)?;
        if credential.len() > MAX_CREDENTIAL_BYTES {
            return Err(AccountReject::Unauthorized);
        }
        let mut parts = jws.split('.');
        let (Some(h64), Some(p64), Some(s64), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(AccountReject::Unauthorized);
        };
        let header: JoseHeader = URL_SAFE_NO_PAD
            .decode(h64)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .ok_or(AccountReject::Unauthorized)?;
        let sig: [u8; 64] = URL_SAFE_NO_PAD
            .decode(s64)
            .ok()
            .and_then(|b| b.try_into().ok())
            .ok_or(AccountReject::Unauthorized)?;
        if header.alg != "EdDSA" {
            return Err(AccountReject::Forbidden);
        }
        let key = trust
            .keys
            .get(&header.kid)
            .ok_or(AccountReject::Forbidden)?;
        let signing_input = &jws[..h64.len() + 1 + p64.len()];
        key.verify_strict(signing_input.as_bytes(), &Signature::from_bytes(&sig))
            .map_err(|_| AccountReject::Forbidden)?;
        // Only signed bytes are trusted from here on.
        if header.typ.as_deref() != Some(GRANT_TYP) {
            return Err(AccountReject::Forbidden);
        }
        let raw: RawClaims = URL_SAFE_NO_PAD
            .decode(p64)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .ok_or(AccountReject::Forbidden)?;
        let now_s = to_unix(now);
        let audience = format!("conspect-engine:{}", trust.engine_id);
        let bounded = raw.exp > raw.iat
            && raw.exp - raw.iat <= MAX_REDEEM_WINDOW.as_secs()
            && raw.sxp > raw.iat
            && raw.sxp - raw.iat <= MAX_SESSION.as_secs()
            && raw.iat <= now_s + IAT_SKEW.as_secs();
        if raw.iss != trust.issuer
            || raw.aud != audience
            || raw.eng != trust.engine_id
            || !bounded
            || now_s >= raw.exp
            || now_s >= raw.sxp
        {
            return Err(AccountReject::Forbidden);
        }
        if ![&raw.sub, &raw.org, &raw.ins, &raw.obj, &raw.jti]
            .iter()
            .all(|s| ids_ok(s))
        {
            return Err(AccountReject::Forbidden);
        }
        let mut operations = Vec::new();
        for op in &raw.ops {
            let op = GrantOperation::parse(op).ok_or(AccountReject::Forbidden)?;
            if operations.contains(&op) {
                return Err(AccountReject::Forbidden);
            }
            operations.push(op);
        }
        let plays = operations.contains(&GrantOperation::PlayReturn);
        if operations.is_empty() || (plays && operations.len() != 1) {
            return Err(AccountReject::Forbidden);
        }
        if !plays && raw.publishing.is_some() {
            return Err(AccountReject::Forbidden);
        }
        Ok(GrantClaims {
            grant_id: raw.jti,
            user: raw.sub,
            org: raw.org,
            installation: raw.ins,
            object_id: raw.obj,
            operations,
            publishing: raw.publishing,
            session_ends_at: from_unix(raw.sxp),
        })
    }

    /// The self-hearing rule for a play grant: the return must exclude the
    /// object this installation publishes, unless programme audio was chosen.
    fn play_allowed(
        &self,
        state: &State,
        claims: &GrantClaims,
    ) -> Result<Option<Vec<String>>, AccountReject> {
        let lookup = self
            .excludes
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let excludes = lookup.as_ref().and_then(|f| f(&claims.object_id));
        if claims.publishing.as_deref() == Some("programme") {
            return Ok(excludes);
        }
        let mut must_exclude: Vec<&str> = state
            .sessions
            .values()
            .filter(|s| {
                s.claims.installation == claims.installation
                    && s.claims.operations.contains(&GrantOperation::PublishMic)
            })
            .map(|s| s.claims.object_id.as_str())
            .collect();
        if let Some(p) = claims.publishing.as_deref() {
            must_exclude.push(p);
        }
        if must_exclude.is_empty() {
            return Ok(excludes);
        }
        let Some(list) = excludes.as_ref() else {
            // Cannot prove the return leaves the publisher out: refuse.
            return Err(AccountReject::Forbidden);
        };
        if must_exclude.iter().all(|m| list.iter().any(|e| e == m)) {
            Ok(excludes)
        } else {
            Err(AccountReject::Forbidden)
        }
    }

    /// Redeem a grant once and open its engine session. A publish grant for an
    /// object another session publishes takes it over (that session ends
    /// [`EndReason::TakenOver`]).
    ///
    /// # Errors
    /// See [`AccountReject`]; a second redeem of the same grant is `Forbidden`;
    /// before the revoke sync after an uplink (re)connect completes, and when
    /// the session could not be persisted, `Unavailable`.
    pub fn redeem(
        &self,
        credential: &str,
        now: SystemTime,
    ) -> Result<OpenedSession, AccountReject> {
        self.redeem_at(credential, now, Instant::now())
    }

    fn redeem_at(
        &self,
        credential: &str,
        now: SystemTime,
        mono: Instant,
    ) -> Result<OpenedSession, AccountReject> {
        let claims = self.verify(credential, now)?;
        let (opened, taken) = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.sync_pending.is_some_and(|since| {
                state.sync_strict || mono.saturating_duration_since(since) < SYNC_WAIT
            }) {
                return Err(AccountReject::Unavailable);
            }
            Self::forget_old(&mut state, now);
            if state.revoked.contains_key(&claims.grant_id)
                || state.redeemed.contains_key(&claims.grant_id)
            {
                return Err(AccountReject::Forbidden);
            }
            if state.redeemed.len() >= MAX_REMEMBERED || state.sessions.len() >= MAX_SESSIONS {
                return Err(AccountReject::Unavailable);
            }
            let plays = claims.operations.contains(&GrantOperation::PlayReturn);
            let excludes = if plays {
                self.play_allowed(&state, &claims)?
            } else {
                None
            };
            let superseded: Vec<[u8; 32]> = if plays {
                Vec::new()
            } else {
                state
                    .sessions
                    .iter()
                    .filter(|(_, s)| {
                        s.claims.object_id == claims.object_id
                            && !s.claims.operations.contains(&GrantOperation::PlayReturn)
                    })
                    .map(|(k, _)| *k)
                    .collect()
            };
            let mut fired = Vec::new();
            for k in &superseded {
                fired.extend(Self::take_session(&mut state, k, EndReason::TakenOver, now));
            }
            state
                .redeemed
                .insert(claims.grant_id.clone(), claims.session_ends_at);
            let token = fresh_token();
            let id = format!("ses_{}", uuid::Uuid::new_v4().simple());
            let opened = OpenedSession {
                session_id: id.clone(),
                session_token: token.clone(),
                object_id: claims.object_id.clone(),
                operations: claims.operations.clone(),
                ends_at: rfc3339(claims.session_ends_at),
                excludes,
            };
            let key = digest(&token);
            state.by_id.insert(id.clone(), key);
            state.sessions.insert(
                key,
                Session {
                    id,
                    claims,
                    closers: Vec::new(),
                    detached: Some(Instant::now()),
                },
            );
            (opened, fired)
        };
        Self::fire(taken, EndReason::TakenOver);
        // A new mic publish closes any play of this installation whose return
        // would now carry it, before the publish leg can exist (review finding 1).
        if opened.operations.contains(&GrantOperation::PublishMic) {
            self.end_echoing_plays(now);
        }
        // A session that cannot survive a restart is not opened (redial after a
        // restart is part of the contract).
        if self.persist().is_err() {
            self.end_session_with(&opened.session_id, EndReason::Ended, now);
            return Err(AccountReject::Unavailable);
        }
        Ok(opened)
    }

    fn forget_old(state: &mut State, now: SystemTime) {
        state.redeemed.retain(|_, until| *until > now);
        state.revoked.retain(|_, (until, _)| *until > now);
        state.ended.retain(|_, (until, _)| *until > now);
    }

    /// Resolve a session token for `object_id` and `op`. A session's `endsAt`
    /// never ends it (contract draft 3): it only bounds redeeming the grant.
    fn check(
        &self,
        token: &str,
        object_id: &str,
        op: GrantOperation,
    ) -> Result<(String, GrantClaims), AccountReject> {
        if !self.enabled() {
            return Err(AccountReject::Unavailable);
        }
        if !Self::is_session_token(token) || token.len() > 128 {
            return Err(AccountReject::Unauthorized);
        }
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let key = digest(token);
        let Some(session) = state.sessions.get(&key) else {
            if let Some((_, reason)) = state.ended.get(&key) {
                return Err(AccountReject::Ended(*reason));
            }
            return Err(AccountReject::Unauthorized);
        };
        if session.claims.object_id != object_id || !session.claims.operations.contains(&op) {
            return Err(AccountReject::Forbidden);
        }
        Ok((session.id.clone(), session.claims.clone()))
    }

    /// The tally read check (#1070): `token` is a live publish session for
    /// exactly `object_id` (camera or mic). A pure read: it never ends an
    /// echoing play, binds a leg, or touches the redial grace.
    ///
    /// # Errors
    /// See [`AccountReject`]; a play session is [`AccountReject::Forbidden`].
    pub fn authorize_tally(&self, token: &str, object_id: &str) -> Result<(), AccountReject> {
        match self.check(token, object_id, GrantOperation::PublishCamera) {
            Err(AccountReject::Forbidden) => {
                self.check(token, object_id, GrantOperation::PublishMic)?;
            }
            other => {
                other?;
            }
        }
        Ok(())
    }

    /// **The one publish check** (WHIP and `MoQ` ingest): the session token must
    /// cover `object_id` with at least one publish operation. Repeatable for
    /// every redial while the session lives, also after its `endsAt`.
    ///
    /// # Errors
    /// See [`AccountReject`].
    pub fn authorize_publish(
        &self,
        token: &str,
        object_id: &str,
        now: SystemTime,
    ) -> Result<PublishAdmission, AccountReject> {
        let (session_id, claims) = match self.check(token, object_id, GrantOperation::PublishCamera)
        {
            Err(AccountReject::Forbidden) => {
                self.check(token, object_id, GrantOperation::PublishMic)?
            }
            other => other?,
        };
        let mic = claims.operations.contains(&GrantOperation::PublishMic);
        if mic {
            // Close an echoing play before the mic leg is admitted.
            self.end_echoing_plays(now);
        }
        Ok(PublishAdmission {
            grant_id: session_id,
            installation: claims.installation.clone(),
            camera: claims.operations.contains(&GrantOperation::PublishCamera),
            mic,
            expires_at: claims.session_ends_at,
        })
    }

    /// The play check (WHEP and the `MoQ` playback lease).
    ///
    /// # Errors
    /// See [`AccountReject`].
    pub fn authorize_play(
        &self,
        token: &str,
        output_id: &str,
        now: SystemTime,
    ) -> Result<PlayAdmission, AccountReject> {
        self.check(token, output_id, GrantOperation::PlayReturn)?;
        // Re-run the self-hearing rule on every play admission (review
        // finding 1); an echoing play ends here and answers its reason.
        self.end_echoing_plays(now);
        let (session_id, claims) = self.check(token, output_id, GrantOperation::PlayReturn)?;
        Ok(PlayAdmission {
            session_id,
            output_id: claims.object_id,
            expires_at: claims.session_ends_at,
        })
    }

    /// Bind a transport leg's closer to a session. Binding a leg of one
    /// transport closes every leg of the other (one active transport); legs
    /// of the same transport are kept up to [`MAX_CLOSERS_PER_TRANSPORT`]
    /// (make-before-break), the oldest closed beyond that. Replaced legs are
    /// told [`EndReason::LegReplaced`]: the session lives on. Returns `false`
    /// (and fires `closer` at once with the end reason) when the session is
    /// unknown or ended.
    pub fn bind_session(
        &self,
        session_id: &str,
        transport: SessionTransport,
        closer: Closer,
    ) -> bool {
        self.bind(
            session_id,
            Leg {
                transport,
                key: None,
                alive: None,
                closer,
            },
        )
    }

    /// [`Self::bind_session`] for a leg the transport can name (`key`: its
    /// WHIP/WHEP session id or `MoQ` lease id) and probe (`alive`). A leg whose
    /// probe reports it gone (ICE death, idle reap, lease expiry, an
    /// engine-side close) is dropped by the next [`Self::sweep`] exactly once,
    /// without firing its closer, and the redial grace starts when none is
    /// left (review finding 2).
    pub fn bind_leg(
        &self,
        session_id: &str,
        transport: SessionTransport,
        key: &str,
        alive: LegAlive,
        closer: Closer,
    ) -> bool {
        self.bind(
            session_id,
            Leg {
                transport,
                key: Some(key.to_owned()),
                alive: Some(alive),
                closer,
            },
        )
    }

    fn bind(&self, session_id: &str, leg: Leg) -> bool {
        let to_fire = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let key = state.by_id.get(session_id).copied();
            match key.and_then(|k| state.sessions.get_mut(&k)) {
                None => Err(leg.closer),
                Some(session) => {
                    let mut fire = Vec::new();
                    let mut keep = Vec::new();
                    for l in session.closers.drain(..) {
                        if l.transport == leg.transport {
                            keep.push(l);
                        } else {
                            fire.push(l.closer);
                        }
                    }
                    while keep.len() >= MAX_CLOSERS_PER_TRANSPORT {
                        fire.push(keep.remove(0).closer);
                    }
                    keep.push(leg);
                    session.closers = keep;
                    session.detached = None;
                    Ok(fire)
                }
            }
        };
        match to_fire {
            Ok(fire) => {
                Self::fire(fire, EndReason::LegReplaced);
                true
            }
            Err(closer) => {
                closer(EndReason::Ended);
                false
            }
        }
    }

    /// A transport leg of this session went away on its own (network loss,
    /// the client's DELETE of one leg). The oldest leg of `transport` is
    /// dropped without firing; when none is left the redial grace starts.
    pub fn leg_closed(&self, session_id: &str, transport: SessionTransport) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let key = state.by_id.get(session_id).copied();
        if let Some(session) = key.and_then(|k| state.sessions.get_mut(&k)) {
            if let Some(i) = session
                .closers
                .iter()
                .position(|l| l.transport == transport)
            {
                drop(session.closers.remove(i));
            }
            if session.closers.is_empty() && session.detached.is_none() {
                session.detached = Some(Instant::now());
            }
        }
    }

    /// The client closed exactly the leg the transport calls `leg_key` (its
    /// DELETE). Dropped without firing; the redial grace starts when none is
    /// left. Returns whether such a leg was bound: a second call, or one after
    /// the sweep already dropped the dead leg, is `false` (never twice).
    pub fn leg_gone(&self, session_id: &str, leg_key: &str) -> bool {
        self.drop_legs(session_id, &[leg_key.to_owned()], Instant::now()) > 0
    }

    fn drop_legs(&self, session_id: &str, leg_keys: &[String], mono: Instant) -> usize {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let key = state.by_id.get(session_id).copied();
        let Some(session) = key.and_then(|k| state.sessions.get_mut(&k)) else {
            return 0;
        };
        let before = session.closers.len();
        // Dropped, not fired: the transport is already gone.
        session
            .closers
            .retain(|l| !l.key.as_ref().is_some_and(|k| leg_keys.contains(k)));
        let dropped = before - session.closers.len();
        if dropped > 0 && session.closers.is_empty() && session.detached.is_none() {
            session.detached = Some(mono);
        }
        dropped
    }

    /// Drop every bound leg whose probe reports it gone. The probes run
    /// outside the session lock.
    fn drop_dead_legs(&self, mono: Instant) {
        let probes: Vec<(String, String, LegAlive)> = {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state
                .sessions
                .values()
                .flat_map(|s| {
                    s.closers.iter().filter_map(|l| {
                        Some((s.id.clone(), l.key.clone()?, Arc::clone(l.alive.as_ref()?)))
                    })
                })
                .collect()
        };
        let mut dead: HashMap<String, Vec<String>> = HashMap::new();
        for (session_id, leg_key, alive) in probes {
            if !alive() {
                dead.entry(session_id).or_default().push(leg_key);
            }
        }
        for (session_id, keys) in dead {
            self.drop_legs(&session_id, &keys, mono);
        }
    }

    fn take_session(
        state: &mut State,
        key: &[u8; 32],
        reason: EndReason,
        now: SystemTime,
    ) -> Vec<Closer> {
        state.sessions.remove(key).map_or_else(Vec::new, |s| {
            state.by_id.remove(&s.id);
            if state.ended.len() < MAX_REMEMBERED {
                // Remembered so a late call learns `410` and why, not `401`.
                state.ended.insert(*key, (now + ENDED_MEMORY, reason));
            }
            s.closers.into_iter().map(|l| l.closer).collect()
        })
    }

    fn fire(closers: Vec<Closer>, reason: EndReason) {
        for closer in closers {
            closer(reason);
        }
    }

    /// Apply revokes from the backend: refuse the grants from now on and end
    /// every session opened with them, each with its reason. Acknowledge to
    /// the backend only the [`RevokeOutcome::stored`] ids, and only after `Ok`
    /// (the revokes are then persisted).
    ///
    /// A revoke is **stored** when its id is remembered (refused at redeem
    /// until the grant could no longer be redeemed anyway). The memory is
    /// bounded ([`MAX_REMEMBERED`]); when it is full a new id is refused, not
    /// evicting an older one: evicting would make an acknowledged revoke
    /// redeemable again, while refusing only leaves it unacknowledged, so the
    /// backend resends it until it fits (entries age out after
    /// [`MAX_SESSION`]). A running session the revoke names is ended either
    /// way.
    ///
    /// # Errors
    /// The store file could not be written (the revokes are applied in memory
    /// but must not be acknowledged).
    pub fn revoke_grants(
        &self,
        revokes: &[Revoke],
        now: SystemTime,
    ) -> Result<RevokeOutcome, String> {
        let mut ended: Vec<(Vec<Closer>, EndReason)> = Vec::new();
        let mut stored = Vec::new();
        {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            Self::forget_old(&mut state, now);
            for r in revokes {
                if !ids_ok(&r.grant_id) {
                    // No grant with such an id verifies, so it can never be
                    // redeemed: safe to acknowledge (never resent forever).
                    stored.push(r.grant_id.clone());
                    continue;
                }
                if state.revoked.contains_key(&r.grant_id) {
                    stored.push(r.grant_id.clone());
                } else if state.revoked.len() < MAX_REMEMBERED {
                    // Remember for the longest a grant can be redeemed.
                    state
                        .revoked
                        .insert(r.grant_id.clone(), (now + MAX_SESSION, r.reason));
                    stored.push(r.grant_id.clone());
                }
                let keys: Vec<[u8; 32]> = state
                    .sessions
                    .iter()
                    .filter(|(_, s)| s.claims.grant_id == r.grant_id)
                    .map(|(k, _)| *k)
                    .collect();
                for k in &keys {
                    ended.push((Self::take_session(&mut state, k, r.reason, now), r.reason));
                }
            }
        }
        let n = ended.len();
        for (closers, reason) in ended {
            Self::fire(closers, reason);
        }
        self.persist()?;
        Ok(RevokeOutcome { ended: n, stored })
    }

    /// End one session with a reason. Returns whether it was live.
    pub fn end_session_with(&self, session_id: &str, reason: EndReason, now: SystemTime) -> bool {
        let ended = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(key) = state.by_id.get(session_id).copied() else {
                return false;
            };
            Self::take_session(&mut state, &key, reason, now)
        };
        Self::fire(ended, reason);
        let _ = self.persist();
        true
    }

    /// An engine operator ends one session. Returns whether it was live.
    pub fn end_session(&self, session_id: &str) -> bool {
        self.end_session_with(session_id, EndReason::OperatorEnded, SystemTime::now())
    }

    /// End a session only if `token` owns it (the app's own stop).
    ///
    /// # Errors
    /// [`AccountReject::Unauthorized`] when `token` is not that session's token.
    pub fn close_own(&self, token: &str, session_id: &str) -> Result<(), AccountReject> {
        let owned = {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.by_id.get(session_id) == Some(&digest(token))
        };
        if !owned {
            return Err(AccountReject::Unauthorized);
        }
        self.end_session_with(session_id, EndReason::UserStopped, SystemTime::now());
        Ok(())
    }

    /// End every session whose transports have all been away longer than
    /// [`REDIAL_GRACE`] (monotonic: a wall-clock change never ends one), and
    /// forget old ids. A session is never ended for passing its `endsAt`.
    /// Returns how many ended.
    pub fn sweep(&self, now: SystemTime) -> usize {
        self.sweep_at(now, Instant::now())
    }

    fn sweep_at(&self, now: SystemTime, mono: Instant) -> usize {
        self.drop_dead_legs(mono);
        let ended = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            Self::forget_old(&mut state, now);
            let keys: Vec<[u8; 32]> = state
                .sessions
                .iter()
                .filter(|(_, s)| {
                    s.detached
                        .is_some_and(|at| mono.saturating_duration_since(at) >= REDIAL_GRACE)
                })
                .map(|(k, _)| *k)
                .collect();
            let mut ended = Vec::new();
            for k in &keys {
                ended.push(Self::take_session(
                    &mut state,
                    k,
                    EndReason::GraceElapsed,
                    now,
                ));
            }
            ended
        };
        let n = ended.len();
        for closers in ended {
            Self::fire(closers, EndReason::GraceElapsed);
        }
        if n > 0 {
            let _ = self.persist();
        }
        n
    }

    /// The uplink is (re)connecting: no grant is redeemed until the backend's
    /// revoke sync delivers its `final` page ([`Self::revoke_sync_complete`])
    /// or [`SYNC_WAIT`] passes. Running sessions are untouched.
    pub fn uplink_connecting(&self) {
        self.uplink_connecting_at(Instant::now());
    }

    fn uplink_connecting_at(&self, mono: Instant) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sync_pending = Some(mono);
    }

    /// The backend's revoke sync delivered its `final` page (after the revokes
    /// in it were applied and persisted): redeeming opens again, and every
    /// session counts as refreshed.
    pub fn revoke_sync_complete(&self, now: SystemTime) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.sync_pending = None;
        state.sync_strict = false;
        state.refreshed_at = Some(now);
    }

    /// The backend confirmed this engine's authorisation (a successful uplink
    /// re-authentication with nothing owed): sessions count as refreshed.
    pub fn confirm_refreshed(&self, now: SystemTime) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .refreshed_at = Some(now);
    }

    /// Whether the backend has confirmed authorisation recently enough
    /// (within [`REFRESH_STALE`]). Running sessions continue either way; an
    /// engine operator is shown "authorisation not refreshed".
    #[must_use]
    pub fn authorisation_refreshed(&self, now: SystemTime) -> bool {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        // A wall clock set back before the last refresh counts as fresh (an
        // indicator only: it never ends or admits anything).
        state.refreshed_at.is_some_and(|at| {
            now.duration_since(at)
                .map_or(true, |age| age < REFRESH_STALE)
        })
    }

    /// Live sessions for an operator (no secrets).
    #[must_use]
    pub fn sessions(&self) -> Vec<SessionView> {
        let refreshed = self.authorisation_refreshed(SystemTime::now());
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut out: Vec<SessionView> = state
            .sessions
            .values()
            .map(|s| SessionView {
                session_id: s.id.clone(),
                grant_id: s.claims.grant_id.clone(),
                user: s.claims.user.clone(),
                installation: s.claims.installation.clone(),
                object_id: s.claims.object_id.clone(),
                operations: s.claims.operations.clone(),
                ends_at: rfc3339(s.claims.session_ends_at),
                connected: s.detached.is_none(),
                authorisation_refreshed: refreshed,
            })
            .collect();
        out.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        out
    }

    /// The live session count.
    #[must_use]
    pub fn session_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sessions
            .len()
    }
}

mod store;

#[cfg(test)]
mod tests;

/// The account sessions are the contributor-session authority for source
/// tally (#1070): a `ces1.` publish session reads exactly the object it
/// publishes, and an ended one is told why.
impl crate::source_tally::ContributorAuthority for AccountGrants {
    fn authorize(
        &self,
        token: &str,
        source_id: &str,
    ) -> Result<(), crate::source_tally::ContributorReject> {
        use crate::source_tally::ContributorReject;
        // Any other bearer (a control-plane key) takes the principal path.
        if !Self::is_session_token(token) {
            return Err(ContributorReject::Unauthorized);
        }
        self.authorize_tally(token, source_id)
            .map_err(|reject| match reject {
                AccountReject::Unauthorized => ContributorReject::Unauthorized,
                AccountReject::Forbidden => ContributorReject::Forbidden,
                AccountReject::Ended(reason) => ContributorReject::Ended(reason.slug()),
                AccountReject::Unavailable => ContributorReject::Unavailable,
            })
    }
}

/// The account sessions are the `MoQ` ingest's account seam, as they are
/// source tally's: a `ces1.` session leases only the object it publishes,
/// each `MoQ` leg is bound by its lease id with a liveness probe, the
/// session's end closes the leg with its own close code, and a later lease
/// with the same token is answered `410` with the exact slug.
#[cfg(feature = "moq-transport")]
impl crate::moq_publish::PublishGrants for AccountGrants {
    fn is_grant(&self, bearer: &str) -> bool {
        Self::is_session_token(bearer)
    }

    fn authorize_publish(
        &self,
        bearer: &str,
        object_id: &str,
        now: SystemTime,
    ) -> Result<crate::moq_publish::GrantAdmission, crate::moq_publish::GrantReject> {
        use crate::moq_publish::GrantReject;
        Self::authorize_publish(self, bearer, object_id, now)
            .map(|a| crate::moq_publish::GrantAdmission {
                grant_id: a.grant_id,
                installation: a.installation,
                camera: a.camera,
                mic: a.mic,
                expires_at: a.expires_at,
            })
            .map_err(|reject| match reject {
                AccountReject::Unauthorized => GrantReject::Unauthorized,
                AccountReject::Forbidden => GrantReject::Forbidden,
                AccountReject::Ended(reason) => GrantReject::Ended(reason.slug()),
                AccountReject::Unavailable => GrantReject::Unavailable,
            })
    }

    fn bind_leg(
        &self,
        grant_id: &str,
        lease_id: &str,
        alive: crate::moq_publish::LegProbe,
        closer: crate::moq_publish::SessionCloser,
    ) -> bool {
        Self::bind_leg(
            self,
            grant_id,
            SessionTransport::Moq,
            lease_id,
            alive,
            Box::new(move |reason| closer(moq_end(reason))),
        )
    }

    fn leg_gone(&self, grant_id: &str, lease_id: &str) {
        Self::leg_gone(self, grant_id, lease_id);
    }
}

/// The `MoQ` session end (and its close code) for an account end reason.
///
/// The app (`Leases.kt closeCodeFailure`) waits for a person on 409, 410,
/// 423 and 424; takes a fresh lease on 401/403/408; redials on no code.
/// Every later lease with the token answers `410` with the exact slug, so
/// only a person's decision may carry a person code. An end the engine
/// cannot name (unknown or future reason, grace elapsed) closes silently:
/// the app redials, the lease answers `410 session-ended`, and the app
/// asks for a new grant; it never stops for good on a guess.
#[cfg(feature = "moq-transport")]
const fn moq_end(reason: EndReason) -> multiview_moq::ingest::EndReason {
    use multiview_moq::ingest::EndReason as Moq;
    match reason {
        EndReason::MemberRemoved => Moq::MemberRemoved,
        EndReason::EngineUnlinked => Moq::EngineUnlinked,
        EndReason::OperatorEnded => Moq::OperatorEnded,
        EndReason::TakenOver => Moq::TakenOver,
        // A person's revoke elsewhere: 403, the next lease says why (410).
        EndReason::Revoked
        | EndReason::UserStopped
        | EndReason::OrganisationEnded
        | EndReason::AccountEnded => Moq::Revoked,
        // A newer leg of the same session (its own redial or the other
        // transport): closed silently, nothing for the app to act on.
        EndReason::LegReplaced => Moq::Superseded,
        // Not a person's decision the engine can name: silent close.
        EndReason::GraceElapsed | EndReason::Ended | EndReason::ReturnWouldEcho => Moq::Closed,
    }
}
