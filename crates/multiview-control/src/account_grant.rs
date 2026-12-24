//! Account grants and engine sessions (conspect#1070 step 4).
//!
//! The central backend issues a short-lived, single-use **account grant**
//! (`cgr1.` + a compact Ed25519 JWS) bound to one user, installation, engine,
//! object and operation set. The app redeems it once here
//! ([`AccountGrants::redeem`]) and receives an opaque **engine session token**
//! (`ces1.` + 256 random bits, base64url). The session token is what WHIP,
//! WHEP, the `MoQ` playback lease and the `MoQ` publish route accept from then
//! on, until the grant's session end (`sxp`) or a revoke. It never gains rights
//! and is never extended.
//!
//! Verification of a grant, in order: prefix and shape; `alg` = `EdDSA` (no
//! `none`, no HMAC); `kid` names a trusted key (several during rotation);
//! signature (`verify_strict`); `typ`; `iss`; `aud` and `eng` name this engine;
//! `exp` (redeem-by) not passed; `iat` not in the future; lifetimes bounded;
//! operations well formed; `jti` not revoked and not redeemed before (replay).
//!
//! Session tokens are kept only as their SHA-256 digest and never logged.
//! Sessions end on expiry ([`AccountGrants::sweep`], and every check refuses an
//! expired session even before the sweep runs), on revoke
//! ([`AccountGrants::revoke_grants`]), on close or on an operator's local end
//! ([`AccountGrants::end_session`]). Ending a session fires every transport
//! closer bound to it ([`AccountGrants::bind_session`]).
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
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
    /// The session existed but has ended: expiry, revoke or close (`410`).
    Ended,
    /// Account grants are not configured, or a bound was reached (`503`).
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
    /// RFC 3339 end.
    #[serde(rename = "endsAt")]
    pub ends_at: String,
}

/// Looks up the resolved mix-minus exclude list of an output (`None` when the
/// output is unknown). Supplied by the binary from the live config.
pub type ReturnExcludes = Arc<dyn Fn(&str) -> Option<Vec<String>> + Send + Sync>;

type Closer = Box<dyn FnOnce() + Send>;

struct Session {
    id: String,
    claims: GrantClaims,
    closers: Vec<(SessionTransport, Closer)>,
}

#[derive(Default)]
struct State {
    /// Session token digest → session.
    sessions: HashMap<[u8; 32], Session>,
    /// Session id → token digest.
    by_id: HashMap<String, [u8; 32]>,
    /// Redeemed grant id → forget-after (its `sxp`).
    redeemed: HashMap<String, SystemTime>,
    /// Revoked grant id → forget-after.
    revoked: HashMap<String, SystemTime>,
    /// Ended session token digest → forget-after (answers `410`, not `401`).
    ended: HashMap<[u8; 32], SystemTime>,
}

/// The account-grant verifier and engine session store.
pub struct AccountGrants {
    trust: RwLock<Option<GrantTrust>>,
    excludes: RwLock<Option<ReturnExcludes>>,
    state: Mutex<State>,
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
        }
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

    /// Install the mix-minus lookup used by the play-return self-hearing check.
    pub fn set_return_excludes(&self, lookup: ReturnExcludes) {
        *self
            .excludes
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(lookup);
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

    /// Redeem a grant once and open its engine session.
    ///
    /// # Errors
    /// See [`AccountReject`]; a second redeem of the same grant is `Forbidden`.
    pub fn redeem(
        &self,
        credential: &str,
        now: SystemTime,
    ) -> Result<OpenedSession, AccountReject> {
        let claims = self.verify(credential, now)?;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        Self::forget_old(&mut state, now);
        if state.revoked.contains_key(&claims.grant_id)
            || state.redeemed.contains_key(&claims.grant_id)
        {
            return Err(AccountReject::Forbidden);
        }
        if state.redeemed.len() >= MAX_REMEMBERED || state.sessions.len() >= MAX_SESSIONS {
            return Err(AccountReject::Unavailable);
        }
        let excludes = if claims.operations.contains(&GrantOperation::PlayReturn) {
            self.play_allowed(&state, &claims)?
        } else {
            None
        };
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
            },
        );
        Ok(opened)
    }

    fn forget_old(state: &mut State, now: SystemTime) {
        state.redeemed.retain(|_, until| *until > now);
        state.revoked.retain(|_, until| *until > now);
        state.ended.retain(|_, until| *until > now);
    }

    /// Resolve a session token for `object_id` and `op`.
    fn check(
        &self,
        token: &str,
        object_id: &str,
        op: GrantOperation,
        now: SystemTime,
    ) -> Result<GrantClaims, AccountReject> {
        if !self.enabled() {
            return Err(AccountReject::Unavailable);
        }
        if !Self::is_session_token(token) || token.len() > 128 {
            return Err(AccountReject::Unauthorized);
        }
        let ended = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let key = digest(token);
            let Some(session) = state.sessions.get(&key) else {
                if state.ended.get(&key).is_some_and(|until| *until > now) {
                    return Err(AccountReject::Ended);
                }
                return Err(AccountReject::Unauthorized);
            };
            if session.claims.session_ends_at > now {
                if session.claims.object_id != object_id || !session.claims.operations.contains(&op)
                {
                    return Err(AccountReject::Forbidden);
                }
                return Ok(session.claims.clone());
            }
            Self::take_session(&mut state, &key)
        };
        Self::fire(ended);
        Err(AccountReject::Ended)
    }

    /// **The one publish check** (WHIP and `MoQ` ingest): the session token must
    /// cover `object_id` with at least one publish operation.
    ///
    /// # Errors
    /// See [`AccountReject`].
    pub fn authorize_publish(
        &self,
        token: &str,
        object_id: &str,
        now: SystemTime,
    ) -> Result<PublishAdmission, AccountReject> {
        let claims = match self.check(token, object_id, GrantOperation::PublishCamera, now) {
            Err(AccountReject::Forbidden) => {
                self.check(token, object_id, GrantOperation::PublishMic, now)?
            }
            other => other?,
        };
        let session_id = self.session_id_of(token).ok_or(AccountReject::Ended)?;
        Ok(PublishAdmission {
            grant_id: session_id,
            installation: claims.installation.clone(),
            camera: claims.operations.contains(&GrantOperation::PublishCamera),
            mic: claims.operations.contains(&GrantOperation::PublishMic),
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
        let claims = self.check(token, output_id, GrantOperation::PlayReturn, now)?;
        let session_id = self.session_id_of(token).ok_or(AccountReject::Ended)?;
        Ok(PlayAdmission {
            session_id,
            output_id: claims.object_id,
            expires_at: claims.session_ends_at,
        })
    }

    fn session_id_of(&self, token: &str) -> Option<String> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.sessions.get(&digest(token)).map(|s| s.id.clone())
    }

    /// Bind a transport leg's closer to a session. Binding a leg of one
    /// transport closes every leg of the other (one active transport); legs
    /// of the same transport are kept up to [`MAX_CLOSERS_PER_TRANSPORT`]
    /// (make-before-break), the oldest closed beyond that. Returns `false`
    /// (and fires `closer` at once) when the session is unknown or ended.
    pub fn bind_session(
        &self,
        session_id: &str,
        transport: SessionTransport,
        closer: Closer,
    ) -> bool {
        let to_fire = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let key = state.by_id.get(session_id).copied();
            match key.and_then(|k| state.sessions.get_mut(&k)) {
                None => Err(closer),
                Some(session) => {
                    let mut fire = Vec::new();
                    let mut keep = Vec::new();
                    for (t, c) in session.closers.drain(..) {
                        if t == transport {
                            keep.push((t, c));
                        } else {
                            fire.push(c);
                        }
                    }
                    while keep.len() >= MAX_CLOSERS_PER_TRANSPORT {
                        let (_, c) = keep.remove(0);
                        fire.push(c);
                    }
                    keep.push((transport, closer));
                    session.closers = keep;
                    Ok(fire)
                }
            }
        };
        match to_fire {
            Ok(fire) => {
                Self::fire(fire);
                true
            }
            Err(closer) => {
                closer();
                false
            }
        }
    }

    fn take_session(state: &mut State, key: &[u8; 32]) -> Vec<Closer> {
        state.sessions.remove(key).map_or_else(Vec::new, |s| {
            state.by_id.remove(&s.id);
            if state.ended.len() < MAX_REMEMBERED {
                // Remember past the session end so a late call learns `410`.
                state
                    .ended
                    .insert(*key, s.claims.session_ends_at + Duration::from_secs(3600));
            }
            s.closers.into_iter().map(|(_, c)| c).collect()
        })
    }

    fn fire(closers: Vec<Closer>) {
        for closer in closers {
            closer();
        }
    }

    /// Revoke grants by id: refuse them from now on and end every session
    /// opened with them. Returns how many live sessions ended.
    pub fn revoke_grants(&self, grant_ids: &[String], now: SystemTime) -> usize {
        let (ended, count) = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            Self::forget_old(&mut state, now);
            for id in grant_ids {
                if state.revoked.len() < MAX_REMEMBERED && ids_ok(id) {
                    // Remember for the longest a grant can live.
                    state.revoked.insert(id.clone(), now + MAX_SESSION);
                }
            }
            let keys: Vec<[u8; 32]> = state
                .sessions
                .iter()
                .filter(|(_, s)| grant_ids.contains(&s.claims.grant_id))
                .map(|(k, _)| *k)
                .collect();
            let mut ended = Vec::new();
            for k in &keys {
                ended.extend(Self::take_session(&mut state, k));
            }
            (ended, keys.len())
        };
        Self::fire(ended);
        count
    }

    /// End one session (client close or operator end). Returns whether it was
    /// live.
    pub fn end_session(&self, session_id: &str) -> bool {
        let ended = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(key) = state.by_id.get(session_id).copied() else {
                return false;
            };
            Self::take_session(&mut state, &key)
        };
        Self::fire(ended);
        true
    }

    /// End a session only if `token` owns it (the app's own close).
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
        self.end_session(session_id);
        Ok(())
    }

    /// End every expired session; returns how many ended.
    pub fn sweep(&self, now: SystemTime) -> usize {
        let ended = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            Self::forget_old(&mut state, now);
            let keys: Vec<[u8; 32]> = state
                .sessions
                .iter()
                .filter(|(_, s)| s.claims.session_ends_at <= now)
                .map(|(k, _)| *k)
                .collect();
            let mut ended = Vec::new();
            for k in &keys {
                ended.push(Self::take_session(&mut state, k));
            }
            ended
        };
        let n = ended.len();
        for closers in ended {
            Self::fire(closers);
        }
        n
    }

    /// Live sessions for an operator (no secrets).
    #[must_use]
    pub fn sessions(&self) -> Vec<SessionView> {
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

#[cfg(test)]
mod tests;
