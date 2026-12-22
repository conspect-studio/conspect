//! The Cast **session actor** (DEV-D2, ADR-M011): the supervised
//! control-plane task that owns one CASTV2 conversation with a Cast device
//! and drives the DEV-A3 [`DeviceLifecycle`] from it.
//!
//! ## Lifecycle (ADR-M011 / managed-devices §5.1)
//!
//! On spawn the actor **establishes**: connect (TLS via the seam) → virtual
//! `CONNECT` to the platform receiver → `LAUNCH` the Default Media Receiver
//! (`CC1AD845`) → `CONNECT` to the launched app's transport → `LOAD` the
//! device-reachable HLS rendition (`streamType: LIVE`, explicit
//! `hlsVideoSegmentFormat`). Established, it heartbeats: **PING every 10 s,
//! the session is dead after 20 s without inbound traffic** (a PONG is the
//! guaranteed generator; any inbound frame proves channel liveness), then
//! **reconnects on a 5 s cadence**. A reconnect with a previously
//! established session **asks first** (`GET_STATUS`): when our receiver
//! session survived the blip the actor re-`CONNECT`s to its transport and
//! resumes supervising — playback is untouched; only when the session is
//! gone with nothing else running does it re-`LAUNCH` + re-`LOAD`. A media
//! `IDLE` status, a rejected `LOAD` (`LOAD_FAILED` / `LOAD_CANCELLED` /
//! media-namespace `INVALID_REQUEST`), or a **vanished media session** (an
//! empty post-LOAD `MEDIA_STATUS`) **re-`LOAD`s after the reload delay**
//! (delayed so an instantly-failing rendition cannot drive a LOAD storm).
//!
//! A reconnect re-dials the authority the actor was built with. A session
//! **bound to a receiver id** ([`ReceiverBinding`]) asks its resolver for the
//! receiver's current address instead, before every reconnect, and dials
//! nothing while the receiver is absent or ambiguous. Saved devices and
//! address-only sessions are not bound: a moved one rides UNREACHABLE.
//!
//! ## Preemption is surfaced, never fought
//!
//! The CASTV2 protocol has no sender authentication: any LAN client can take
//! the device. Preemption is keyed on **session identity**, never the app
//! id: our receiver `sessionId` gone while another sender's app runs (a
//! foreign app, or a *new session of the same* Default Media Receiver — the
//! pychromecast/Home-Assistant pattern), or our `mediaSessionId` replaced by
//! an active foreign media session, marks the session preempted. The actor
//! publishes `device.error` ("preempted…"), drives `DEGRADED`, and stops
//! supervising the media — it never re-`LAUNCH`es over the other sender
//! (ADR-M011); later reconnects re-establish the management channel only.
//! Our app gone with **nothing** else running (at most the receiver's idle
//! screen) is *not* a preemption — the app idled out or crashed, and the
//! actor re-establishes (re-`LAUNCH` + re-`LOAD`). The operator resolves a
//! real preemption by stopping/restarting the session (or re-adopting the
//! device).
//!
//! ## A one-shot session ends
//!
//! An ad-hoc session that is not maintained redials after 5, 10, 20, 40, then
//! 60 s, and gives up (`unreachable`) after a total time without a healthy
//! channel. Then, after its last failed `LOAD` and after a preemption, it
//! closes the control socket and only waits for its removal. Saved devices and
//! maintained sessions supervise on.
//!
//! ## Isolation (invariant #10)
//!
//! Pure control plane: the actor publishes through the [`DeviceBroadcaster`]
//! (drop-oldest broadcast + latest-wins registry) and never touches the
//! engine; its control channel is the same bounded non-blocking `mpsc` every
//! poller uses. A hung device can at worst stall its own task. The media
//! path is untouched — the device fetches an HLS rendition that is already
//! being served (encode-once preserved; invariant #1 trivially safe).

use std::collections::VecDeque;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use multiview_events::{DeviceCapabilities, DeviceState, DeviceStatus, SyncCapability};
use thiserror::Error;
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::media::CastMediaTarget;
use super::protocol::{
    self, CastAppId, CastFrame, InboundMessage, MediaStatusEntry, PlayerState, DEFAULT_LOAD_TITLE,
    PLATFORM_RECEIVER_ID,
};
use crate::devices::broadcaster::DeviceBroadcaster;
use crate::devices::state_machine::{DeviceLifecycle, LifecycleEvent};
use crate::devices::zowietek::poller::{PollerControl, PollerHandle, PollerStep};

/// The bounded control-channel depth (mirrors the zowietek poller: a handful
/// of in-flight operator commands is ample; beyond it `try_send` sheds).
const CONTROL_CHANNEL_DEPTH: usize = 16;

/// A transport-level failure on the cast channel seam (connect refused, a
/// dropped socket, a write failure). The session actor maps every one onto
/// the supervised-reconnect path — never a panic, never a crash.
#[derive(Debug, Error)]
#[error("cast channel error: {message}")]
pub struct CastChannelError {
    /// A human-readable description.
    pub message: String,
}

impl CastChannelError {
    /// Build an error from any displayable cause.
    #[must_use]
    pub fn new(message: impl std::fmt::Display) -> Self {
        Self {
            message: message.to_string(),
        }
    }
}

/// One open CASTV2 conversation (TLS + framing established): the seam that
/// keeps every line of driver logic socket-free testable. The real
/// implementation ([`TlsCastChannel`](super::net::TlsCastChannel)) lives
/// behind the off-by-default `cast` feature; [`ScriptedChannel`] satisfies it
/// for tests.
pub trait CastChannel: Send {
    /// Send one frame to the device.
    fn send(
        &mut self,
        frame: CastFrame,
    ) -> impl Future<Output = Result<(), CastChannelError>> + Send;
    /// Receive the next frame from the device (pends until one arrives; an
    /// `Err` means the channel is dead).
    fn recv(&mut self) -> impl Future<Output = Result<CastFrame, CastChannelError>> + Send;
}

/// Opens [`CastChannel`]s to a device authority (`host[:port]`). The real
/// implementation ([`TlsCastConnector`](super::net::TlsCastConnector)) is
/// feature-gated; [`ScriptedConnector`] scripts connects for tests.
pub trait CastConnector: Send + Sync {
    /// The channel type this connector opens.
    type Channel: CastChannel + Send + 'static;
    /// Open a channel to `authority` (e.g. `[2001:db8::20]:8009`).
    fn connect(
        &self,
        authority: &str,
    ) -> impl Future<Output = Result<Self::Channel, CastChannelError>> + Send;
}

/// A shared connector handle: the factory holds one connector for every
/// device it spawns; each actor dials through the same `Arc`.
impl<C: CastConnector> CastConnector for Arc<C> {
    type Channel = C::Channel;

    fn connect(
        &self,
        authority: &str,
    ) -> impl Future<Output = Result<Self::Channel, CastChannelError>> + Send {
        C::connect(self, authority)
    }
}

/// Invoked at the moment the receiver **accepts** this actor's `LOAD` — the
/// first `MEDIA_STATUS` attributing an active media session to us (DEV-D3.1).
///
/// Fired once per LOAD adoption (a supervised re-LOAD that is accepted again
/// re-fires it; the consumer decides idempotence — the session store's
/// started-at stamp is first-write-wins). The closure runs on the actor task:
/// it must be cheap and non-blocking (the cast wiring's stamp is one bounded
/// `Mutex`-guarded map write — pure control plane, invariant #10).
pub type LoadAcceptedHook = Arc<dyn Fn() + Send + Sync>;

/// Observes every published player state: `(mode, idle_reason)` where `mode`
/// is the conflated status token (`connecting`, `loading`, `playing`,
/// `buffering`, `paused`, `idle`, `load-failed`, `no-media`, `preempted`,
/// `unreachable`, …)
/// and `idle_reason` the receiver's last `idleReason` / LOAD error reason
/// while not playing. Runs on the actor task: cheap and non-blocking.
pub type PlayerStateHook = Arc<dyn Fn(&str, Option<&str>) + Send + Sync>;

/// Observes every maintained-mode retry decision: `(failure, delay_secs,
/// reason)` where `failure` is the consecutive failure count (reset by
/// healthy playback), `delay_secs` the real delay until the next attempt
/// (bounded exponential [`MAINTENANCE_BACKOFF_SECS`]) and `reason` one of
/// `network` (connect/channel failure), `receiver` (our app stopped or
/// refused the LAUNCH), `busy` (another sender holds the device),
/// `connecting` (the receiver answered nothing in time while establishing)
/// or `playing` (the heartbeat of a playing session expired). Runs on the
/// actor task: cheap and non-blocking.
pub type MaintenanceHook = Arc<dyn Fn(u32, u64, &str) + Send + Sync>;

/// Where one resolved receiver answers now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiverEndpoint {
    /// The preferred authority (IPv6 first).
    pub address: String,
    /// An IPv4 authority of the **same** advertisement, dialled only when the
    /// preferred one refuses the connection.
    pub fallback: Option<String>,
}

/// Finds a receiver by its stable identity on the network **now**. `None`
/// when it is absent, ambiguous or no longer visible to the session's owner.
pub type ReceiverResolver = Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn Future<Output = Option<ReceiverEndpoint>> + Send>>
        + Send
        + Sync,
>;

/// Binds a session to a receiver identity instead of an address.
#[derive(Clone)]
pub struct ReceiverBinding {
    /// Where the receiver was when the session started.
    pub endpoint: ReceiverEndpoint,
    /// Runs before **every** reconnect: an address can belong to another
    /// display by then, so the previous one is never dialled again unproven.
    pub resolver: ReceiverResolver,
}

impl std::fmt::Debug for ReceiverBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReceiverBinding")
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

impl PartialEq for ReceiverBinding {
    fn eq(&self, other: &Self) -> bool {
        self.endpoint == other.endpoint && Arc::ptr_eq(&self.resolver, &other.resolver)
    }
}

impl Eq for ReceiverBinding {}

/// Observes the authority an identity-bound session connected to. Runs on the
/// actor task: cheap and non-blocking.
pub type AddressHook = Arc<dyn Fn(&str) + Send + Sync>;

/// An identity-bound actor's dial state.
struct BoundReceiver {
    /// The start endpoint, consumed by the first dial.
    first: Option<ReceiverEndpoint>,
    resolver: ReceiverResolver,
    connected: AddressHook,
}

/// Fired once when a one-shot session gives up: it holds no connection any
/// more and never opens one by itself again.
pub type EndedHook = Arc<dyn Fn() + Send + Sync>;

pub(crate) fn media_fingerprint(url: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(url.as_bytes()).into()
}

/// The maintained-mode retry ladder (seconds); the last step repeats forever.
pub const MAINTENANCE_BACKOFF_SECS: [u64; 5] = [5, 10, 20, 40, 60];

/// How long our receiver page may start or change its picture without an
/// active media status. It offers `MoQ`, WebRTC and HLS in turn, each with its
/// own deadline; a `LOAD` in that time would end the attempt it waits for.
const RECEIVER_START: Duration = Duration::from_secs(30);

/// How long a stop may ask whether our app still runs without another
/// sender's media: inside the grace a stopping actor gets.
const RELEASE_CHECK: Duration = Duration::from_millis(1500);

/// How long a one-shot session looks for a display that never showed it: the
/// failure is recorded before its unused stream expires (90 s).
const START_LIMIT: Duration = Duration::from_secs(60);

/// How long a one-shot session that was up may be without a healthy channel.
/// The display can keep playing meanwhile.
const LOST_LIMIT: Duration = Duration::from_secs(600);

/// A channel up this long is healthy even without playback.
const HEALTHY_AFTER: Duration = Duration::from_secs(30);

/// Longest receiver-supplied reason kept (characters).
const MAX_REASON_CHARS: usize = 64;

/// Session-actor timing (the ADR-M011 numbers as defaults).
///
/// A plain record (not `#[non_exhaustive]`) so tests can build it directly,
/// mirroring [`PollerConfig`](crate::devices::PollerConfig).
#[derive(Debug, Clone, Copy)]
pub struct CastSessionConfig {
    /// The sender heartbeat cadence (PING every 10 s).
    pub ping_interval: Duration,
    /// The session is dead after this long without inbound traffic (20 s; a
    /// PONG is the guaranteed inbound generator).
    pub pong_timeout: Duration,
    /// The supervised-reconnect cadence after a dead/refused channel (5 s).
    pub reconnect_delay: Duration,
    /// How long after a media IDLE / rejected LOAD / vanished media session
    /// the supervisor re-LOADs (bounds an instantly-failing rendition to one
    /// LOAD per delay — never a storm).
    pub reload_delay: Duration,
    /// How long the establishment waits for the LAUNCH (and a reconnect for
    /// its `GET_STATUS` answer) before the attempt is declared unreachable.
    pub launch_timeout: Duration,
    /// The receiver app the session launches and recognises in
    /// `RECEIVER_STATUS` (Google's Default Media Receiver `CC1AD845` unless
    /// a registered custom receiver is configured).
    pub app_id: CastAppId,
}

impl Default for CastSessionConfig {
    fn default() -> Self {
        Self {
            ping_interval: Duration::from_secs(10),
            pong_timeout: Duration::from_secs(20),
            reconnect_delay: Duration::from_secs(5),
            reload_delay: Duration::from_secs(5),
            launch_timeout: Duration::from_secs(10),
            app_id: CastAppId::DEFAULT_MEDIA_RECEIVER,
        }
    }
}

impl CastSessionConfig {
    /// Test timings: millisecond reconnect/launch/reload cadences so
    /// real-time tests never sleep long, with a **generous liveness window**
    /// (the pong timeout) so an established scripted session idling on a
    /// silent channel — the scripts rarely answer PINGs — is not declared
    /// dead mid-test. Heartbeat-expiry behaviour has its own paused-clock
    /// tests over the real ADR-M011 numbers ([`Default`]).
    #[must_use]
    pub fn test_fast() -> Self {
        Self {
            ping_interval: Duration::from_millis(10),
            pong_timeout: Duration::from_secs(60),
            reconnect_delay: Duration::from_millis(5),
            reload_delay: Duration::from_millis(5),
            launch_timeout: Duration::from_millis(10),
            app_id: CastAppId::DEFAULT_MEDIA_RECEIVER,
        }
    }
}

/// The fixed probed capability flags a Cast endpoint maps onto (ADR-M008
/// §2.3): a decode-and-display media target with **no sync surface at all**
/// (Tier D — never a synchronized-canvas participant, ADR-M010/M011).
const CAST_CAPABILITIES: DeviceCapabilities = DeviceCapabilities {
    encode: false,
    decode: true,
    display: true,
    sync: SyncCapability::None,
    audio: true,
    reboot: false,
    firmware_update: false,
};

/// The launched receiver app this session drives (from `RECEIVER_STATUS`).
#[derive(Debug, Clone)]
struct LaunchedApp {
    /// The receiver-side session id (what a STOP names).
    session_id: String,
    /// The transport id media-namespace messages address.
    transport_id: String,
}

/// The outcome of the reconnect's GET_STATUS-first triage
/// ([`CastSessionActor::reconnect_triage`]).
enum ReconnectTriage<Ch> {
    /// The attempt resolved in the triage: our session survived (ONLINE),
    /// another sender took the device (preempted, DEGRADED), or the channel
    /// died (UNREACHABLE).
    Resolved(PollerStep),
    /// Our session is gone with nothing else running: the caller
    /// re-establishes (LAUNCH + LOAD) on the still-open channel.
    ReEstablish(Ch),
}

/// The supervised session actor for one Cast device / ad-hoc session.
///
/// Construct with [`CastSessionActor::new`]; drive it step-by-step (the unit
/// the tests exercise: [`connect_step`](Self::connect_step) /
/// [`pump_step`](Self::pump_step)) or run it to completion with
/// [`spawn`](Self::spawn), which returns the same transport-erased
/// [`PollerHandle`] every device actor uses (DEV-A4 registry machinery).
pub struct CastSessionActor<C: CastConnector> {
    /// The id this actor publishes under: a device id (saved cast device) or
    /// an ephemeral `cast-session-…` id.
    device_id: String,
    connector: C,
    /// The device authority dialled on (re)connect (`host[:port]`).
    authority: String,
    /// Set when the session is bound to a receiver identity.
    receiver: Option<BoundReceiver>,
    /// Set for an ad-hoc session, not a saved device: it ends instead of
    /// supervising for ever (unless maintained), and says so here.
    one_shot: Option<EndedHook>,
    /// Pauses since the last healthy channel: each is longer than the last.
    redials: u32,
    /// Since when there is no healthy channel, and how long that may last.
    lost_since: Option<Instant>,
    patience: Duration,
    media: CastMediaTarget,
    broadcaster: DeviceBroadcaster,
    lifecycle: DeviceLifecycle,
    config: CastSessionConfig,
    /// The open channel, when up.
    channel: Option<C::Channel>,
    /// The receiver app session we established and believe is ours. Kept
    /// across channel death: the reconnect's `GET_STATUS` check compares its
    /// `session_id` against what actually runs to decide survived / gone /
    /// preempted.
    app: Option<LaunchedApp>,
    handoff: Option<String>,
    /// The page session we launched and then lost control of (preempted): a
    /// stop closes it only when it provably shows nothing of another sender.
    left: Option<LaunchedApp>,
    receiver_ladder: bool,
    join_guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Our media session within the app, once adopted from the first active
    /// `MEDIA_STATUS` after a LOAD (`None` = a LOAD answer is awaited).
    /// Statuses for other media sessions are never attributed to us.
    media_session_id: Option<i64>,
    /// Monotonic request-id counter (CASTV2 request correlation).
    request_id: u32,
    /// The last inbound traffic (heartbeat liveness; PONGs and every other
    /// inbound frame refresh it).
    last_inbound: Instant,
    /// A pending re-LOAD deadline (IDLE / rejected LOAD / vanished media
    /// session), when scheduled.
    reload_due: Option<Instant>,
    /// When a receiver that is starting or changing its picture counts as
    /// lost.
    start_due: Option<Instant>,
    /// The media `GET_STATUS` that asks what an unidentified session plays.
    identity_probe: Option<u32>,
    /// Consecutive failed loads for this one-shot session, across reconnects.
    load_failures: u8,
    /// Another sender took the device: supervise the channel only, never the
    /// media (no re-LAUNCH/re-LOAD), until the operator restarts the session.
    preempted: bool,
    /// The last published player-state mode token (conflated status field).
    mode: &'static str,
    /// Fired when the receiver accepts our LOAD (the started-at stamp's
    /// trigger); [`None`] when nothing consumes the moment.
    load_accepted: Option<LoadAcceptedHook>,
    /// Fired on every published status with the player state.
    player_state: Option<PlayerStateHook>,
    /// The receiver's last idle / LOAD-error reason (bounded).
    idle_reason: Option<String>,
    /// The LOAD's `customData.title`.
    title: String,
    /// Opt-in maintained mode: never-give-up supervision with a bounded
    /// exponential backoff, `GET_STATUS` before every LAUNCH, and no
    /// hands-off terminal preemption state.
    maintenance: Option<MaintenanceHook>,
    /// Consecutive failures since the last healthy playback.
    failures: u32,
    prior_media: Option<[u8; 32]>,
    /// Why the next retry is happening (consumed by the retry pause).
    retry_reason: Option<&'static str>,
}

impl<C: CastConnector + 'static> CastSessionActor<C> {
    /// Build a session actor publishing under `device_id`, dialling
    /// `authority` through `connector`, `LOAD`ing `media`.
    #[must_use]
    pub fn new(
        device_id: &str,
        connector: C,
        authority: &str,
        media: CastMediaTarget,
        broadcaster: DeviceBroadcaster,
        config: CastSessionConfig,
    ) -> Self {
        Self {
            device_id: device_id.to_owned(),
            connector,
            authority: authority.to_owned(),
            receiver: None,
            one_shot: None,
            redials: 0,
            lost_since: None,
            patience: START_LIMIT,
            media,
            broadcaster,
            lifecycle: DeviceLifecycle::new(),
            config,
            channel: None,
            app: None,
            handoff: None,
            left: None,
            receiver_ladder: false,
            join_guard: None,
            media_session_id: None,
            request_id: 0,
            last_inbound: Instant::now(),
            reload_due: None,
            start_due: None,
            identity_probe: None,
            load_failures: 0,
            preempted: false,
            mode: "connecting",
            load_accepted: None,
            player_state: None,
            idle_reason: None,
            title: DEFAULT_LOAD_TITLE.to_owned(),
            maintenance: None,
            failures: 0,
            prior_media: None,
            retry_reason: None,
        }
    }

    /// Bind the session to a receiver identity: the first dial uses
    /// `binding.endpoint`, every later one asks the resolver again.
    /// `connected` observes the authority in use.
    #[must_use]
    pub fn with_receiver(mut self, binding: ReceiverBinding, connected: AddressHook) -> Self {
        self.receiver = Some(BoundReceiver {
            first: Some(binding.endpoint),
            resolver: binding.resolver,
            connected,
        });
        self
    }

    /// An ad-hoc session: bounded redials, and an end instead of endless
    /// supervision. `ended` observes that end.
    #[must_use]
    pub fn with_one_shot(mut self, ended: EndedHook) -> Self {
        self.one_shot = Some(ended);
        self
    }

    fn is_one_shot(&self) -> bool {
        self.one_shot.is_some() && self.maintenance.is_none()
    }

    /// Playback, or a channel that stays up, clears the redial budget.
    fn note_healthy(&mut self) {
        self.redials = 0;
        self.lost_since = None;
        self.patience = LOST_LIMIT;
    }

    /// When a one-shot session without a healthy channel gives up.
    fn give_up_at(&self) -> Option<Instant> {
        self.lost_since
            .filter(|_| self.is_one_shot())
            .map(|since| since + self.patience)
    }

    /// A one-shot session is over: its last `LOAD` failed, or another sender
    /// has the display.
    fn is_over(&self) -> bool {
        self.is_one_shot() && (self.preempted || self.load_failures > 3)
    }

    /// End a one-shot session: stop the app only while it is ours, leave the
    /// published state and reason as they are, and give the socket back.
    async fn end(&mut self) {
        let id = self.next_request_id();
        let app = self.app.take();
        if let Some(mut channel) = self.channel.take() {
            let farewell = async {
                if let Some(app) = app {
                    let _ = channel
                        .send(protocol::stop_frame(id, &app.session_id))
                        .await;
                }
                let _ = channel
                    .send(protocol::close_frame(PLATFORM_RECEIVER_ID))
                    .await;
            };
            // Best effort: a display that takes no bytes is not waited for.
            let _ = tokio::time::timeout(RELEASE_CHECK, farewell).await;
        }
        self.media_session_id = None;
        self.reload_due = None;
        self.start_due = None;
        self.identity_probe = None;
        tracing::info!(device = %self.device_id, mode = self.mode, "cast session ended");
        if let Some(ended) = &self.one_shot {
            ended();
        }
    }

    /// Without a connection, wait for the stop that removes the session.
    async fn wait_for_stop(&mut self, control: &mut mpsc::Receiver<PollerControl>) {
        while let Some(command) = control.recv().await {
            if !self.handle_control(command).await {
                return;
            }
        }
    }

    /// Open the management channel: the configured authority, or for a bound
    /// session wherever its receiver is now.
    async fn dial(&mut self) -> Result<C::Channel, CastChannelError> {
        let Some(receiver) = self.receiver.as_mut() else {
            return self.connector.connect(&self.authority).await;
        };
        let endpoint = if let Some(first) = receiver.first.take() {
            first
        } else {
            (receiver.resolver)()
                .await
                .ok_or_else(|| CastChannelError::new("the receiver identity did not resolve"))?
        };
        let (channel, address) = match self.connector.connect(&endpoint.address).await {
            Ok(channel) => (channel, endpoint.address),
            Err(err) => {
                let Some(fallback) = endpoint.fallback else {
                    return Err(err);
                };
                tracing::debug!(device = %self.device_id, error = %err, "cast IPv6 connect refused; trying IPv4");
                (self.connector.connect(&fallback).await?, fallback)
            }
        };
        (receiver.connected)(&address);
        self.authority = address;
        Ok(channel)
    }

    /// Opt in to maintained mode: the actor keeps retrying forever on the
    /// bounded 5/10/20/40/60 s ladder (reset by healthy playback), asks
    /// `GET_STATUS` before every LAUNCH (including the first), never
    /// launches over or stops any active app (rechecking until free), and
    /// treats loss or preemption as a retry trigger. `hook` observes each
    /// decision as `(failure, delay_secs, reason)`.
    #[must_use]
    pub fn with_maintenance(mut self, hook: MaintenanceHook) -> Self {
        self.maintenance = Some(hook);
        self
    }

    /// A previous assignment proves ownership only by an exact prior media match.
    #[must_use]
    pub fn with_prior_media(mut self, prior: Option<[u8; 32]>) -> Self {
        self.prior_media = prior;
        self
    }

    /// Continue the same backoff when a short-lived media grant expires.
    #[must_use]
    pub(crate) fn with_prior_failures(mut self, count: u32) -> Self {
        self.failures = count;
        self
    }

    /// The pause before the next attempt: the legacy flat cadence, or in
    /// maintained mode the next ladder step (reported through the hook).
    fn retry_delay(&mut self) -> Duration {
        let Some(hook) = self.maintenance.clone() else {
            // Normally 5, 10, 20, 40, 60 s. A saved device keeps the flat
            // cadence, and a transfer has its own 25 s bound.
            let grows = (self.is_one_shot() || self.receiver.is_some()) && self.handoff.is_none();
            self.redials = self.redials.saturating_add(1);
            let step = if grows {
                self.redials.saturating_sub(1).min(4)
            } else {
                0
            };
            return self
                .config
                .reconnect_delay
                .saturating_mul(1 << step)
                .min(Duration::from_secs(60).max(self.config.reconnect_delay));
        };
        self.failures = self.failures.saturating_add(1);
        let idx = usize::try_from(self.failures - 1)
            .unwrap_or(usize::MAX)
            .min(MAINTENANCE_BACKOFF_SECS.len() - 1);
        let secs = MAINTENANCE_BACKOFF_SECS.get(idx).copied().unwrap_or(60);
        let reason = self.retry_reason.take().unwrap_or("network");
        hook(self.failures, secs, reason);
        Duration::from_secs(secs)
    }

    /// Keep maintained recovery independent. A one-shot session gets three
    /// retries (normally 5, 10, 20 seconds), not an indefinite LOAD loop.
    fn schedule_reload(&mut self) {
        self.start_due = None;
        self.identity_probe = None;
        let delay = if self.maintenance.is_some() {
            self.retry_reason = Some("receiver");
            self.retry_delay()
        } else if !self.receiver_ladder && !self.is_one_shot() {
            // Saved display assignments are persistent, not one-shot streams.
            self.config.reload_delay
        } else {
            self.load_failures = self.load_failures.saturating_add(1);
            if self.load_failures > 3 {
                self.mode = "load-failed";
                self.note_reason(Some("Playback failed repeatedly; stop and start again"));
                return;
            }
            self.config
                .reload_delay
                .saturating_mul(1 << (self.load_failures - 1))
                .min(Duration::from_secs(60))
        };
        self.reload_due = Some(Instant::now() + delay);
    }

    /// Maintained mode: another sender holds the device. Never launch,
    /// never stop; drop the channel and recheck on the backoff.
    fn note_busy(&mut self) -> PollerStep {
        self.app = None;
        self.media_session_id = None;
        self.reload_due = None;
        self.preempted = false;
        self.channel = None;
        self.retry_reason = Some("busy");
        self.mode = "busy";
        let _ = self.drive(LifecycleEvent::ProbeOk);
        self.drive(LifecycleEvent::DeviceFault)
    }

    /// Maintained pre-LAUNCH check: `GET_STATUS`, and any active app (even
    /// our own app id under another session) means busy. `Some(step)` ends
    /// the attempt.
    async fn maintained_gate(&mut self, channel: &mut C::Channel) -> Option<PollerStep> {
        let id = self.next_request_id();
        if channel.send(protocol::get_status_frame(id)).await.is_err() {
            return Some(self.channel_died());
        }
        let status = match self.pump_for_receiver_status(channel).await {
            Ok(status) => status,
            Err(step) => return Some(step),
        };
        if let [app] = status.applications.as_slice() {
            if self.prior_media.is_some()
                && !app.is_idle_screen
                && app.app_id == self.config.app_id.as_str()
                && !app.transport_id.is_empty()
                && !app.session_id.is_empty()
            {
                // Only a read-only media probe follows. A shared app ID is not proof.
                self.app = Some(LaunchedApp {
                    session_id: app.session_id.clone(),
                    transport_id: app.transport_id.clone(),
                });
                return None;
            }
        }
        if status.applications.iter().any(|a| !a.is_idle_screen) {
            return Some(self.note_busy());
        }
        None
    }

    /// Attach the [`PlayerStateHook`] fired on every published status.
    #[must_use]
    pub fn with_player_state_hook(mut self, hook: PlayerStateHook) -> Self {
        self.player_state = Some(hook);
        self
    }

    /// Enable CAF media-id rotation only for an engine-minted, per-session
    /// stream grant. A shared rendition URL cannot prove continuity.
    #[must_use]
    pub fn with_receiver_ladder(mut self) -> Self {
        self.receiver_ladder = true;
        self
    }

    /// Join an existing sender session. Never launch or send a token to an
    /// unverified target, including after a failed attempt.
    #[must_use]
    pub fn with_handoff(mut self, session: &str) -> Self {
        self.handoff = Some(session.to_owned());
        self
    }

    pub(crate) fn with_join_guard(mut self, guard: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        self.join_guard = Some(guard);
        self
    }

    /// Set the LOAD's `customData.title` (the operator-facing name).
    #[must_use]
    pub fn with_title(mut self, title: &str) -> Self {
        title
            .chars()
            .take(120)
            .collect::<String>()
            .clone_into(&mut self.title);
        self
    }

    /// Remember a receiver-supplied reason (bounded; `None` clears it).
    fn note_reason(&mut self, reason: Option<&str>) {
        self.idle_reason = reason.map(|r| r.chars().take(MAX_REASON_CHARS).collect());
    }

    /// Attach the [`LoadAcceptedHook`] fired when the receiver accepts this
    /// actor's `LOAD` (the ephemeral session's started-at stamp, DEV-D3.1).
    #[must_use]
    pub fn with_load_accepted_hook(mut self, hook: LoadAcceptedHook) -> Self {
        self.load_accepted = Some(hook);
        self
    }

    /// The id this actor publishes under.
    #[must_use]
    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// The current lifecycle state.
    #[must_use]
    pub fn state(&self) -> DeviceState {
        self.lifecycle.state()
    }

    /// The latest conflated `device.status` snapshot published for this
    /// session (read back from the broadcaster's latest-wins registry).
    #[must_use]
    pub fn published_status(&self) -> Option<DeviceStatus> {
        self.broadcaster.registry().snapshot(&self.device_id)
    }

    fn expected_status(&self, frame: &CastFrame) -> bool {
        self.maintenance.is_none()
            || (frame.source == PLATFORM_RECEIVER_ID
                && serde_json::from_str::<serde_json::Value>(&frame.payload).is_ok_and(|message| {
                    message.get("requestId").and_then(serde_json::Value::as_u64)
                        == Some(self.request_id.into())
                }))
    }

    /// The next CASTV2 request id (wrapping; correlation only).
    fn next_request_id(&mut self) -> u32 {
        self.request_id = self.request_id.wrapping_add(1);
        self.request_id
    }

    /// Drive the lifecycle by `event` and publish the conflated status (the
    /// published state is always the transition table's output, carrying the
    /// current player-state `mode` and the fixed Cast capability flags).
    fn drive(&mut self, event: LifecycleEvent) -> PollerStep {
        self.lifecycle.apply(event);
        self.publish_status();
        step_for(self.lifecycle.state())
    }

    /// Publish the current lifecycle state + mode as the conflated
    /// `device.status` (latest-wins; ring-excluded per ADR-RT007).
    fn publish_status(&self) {
        let mut status = DeviceStatus::new(&self.device_id, self.lifecycle.state());
        status.mode = Some(self.mode.to_owned());
        status.capabilities = Some(CAST_CAPABILITIES);
        let _seq = self.broadcaster.publish_status(status);
        if let Some(hook) = self.player_state.as_ref() {
            hook(self.mode, self.idle_reason.as_deref());
        }
    }

    /// Tear the channel down and ride the lifecycle to UNREACHABLE (the
    /// supervised-reconnect path). The session identity (`app`,
    /// `media_session_id`) is kept: the reconnect's `GET_STATUS` check
    /// decides whether the receiver session survived the blip.
    fn channel_died(&mut self) -> PollerStep {
        self.retry_reason.get_or_insert("network");
        self.channel = None;
        self.reload_due = None;
        self.drive(LifecycleEvent::Unreachable)
    }

    /// Mark the session preempted: another sender's app or media session
    /// replaced ours. Surfaces the `device.error`, drops our claimed
    /// identity, and cancels any pending re-LOAD — from here the actor
    /// supervises the management channel only (ADR-M011: never fight).
    fn note_preempted(&mut self) {
        let ours = self.runs_our_page();
        self.preempted = true;
        let app = self.app.take();
        if ours {
            self.left = app;
        }
        self.media_session_id = None;
        self.reload_due = None;
        self.start_due = None;
        self.identity_probe = None;
        self.mode = "preempted";
        let _seq = self.broadcaster.error(
            &self.device_id,
            "cast session preempted by another sender; restart the session to reclaim the device",
        );
    }

    /// One full establishment attempt: connect → CONNECT → LAUNCH `CC1AD845`
    /// → (pump until `RECEIVER_STATUS` carries the app) → CONNECT to the app
    /// transport → LOAD the rendition. Returns the driven step:
    /// [`PollerStep::Online`] on success, [`PollerStep::Unreachable`] when
    /// the device cannot be reached (or the LAUNCH timed out), and
    /// [`PollerStep::Degraded`] on a LAUNCH refusal (a device fault).
    ///
    /// A **reconnect** (a previously-established session is remembered) asks
    /// first: `GET_STATUS` → our session still running ⇒ re-CONNECT to its
    /// transport only (no re-LAUNCH/re-LOAD — playback untouched); nothing
    /// (or only the idle screen) running ⇒ re-establish; another sender's
    /// app/session running ⇒ preempted (hands-off, DEGRADED).
    ///
    /// While **preempted**, the attempt re-establishes the management
    /// channel only (CONNECT, heartbeat) and stays DEGRADED — it never
    /// re-LAUNCHes over the other sender's session (ADR-M011).
    pub async fn connect_step(&mut self) -> PollerStep {
        self.start_due = None;
        self.identity_probe = None;
        let mut channel = match self.dial().await {
            Ok(channel) => channel,
            Err(err) => {
                tracing::debug!(
                    device = %self.device_id,
                    error = %err,
                    "cast connect refused; supervised reconnect continues"
                );
                return self.channel_died();
            }
        };
        self.last_inbound = Instant::now();
        if let Err(err) = channel
            .send(protocol::connect_frame(PLATFORM_RECEIVER_ID))
            .await
        {
            tracing::debug!(device = %self.device_id, error = %err, "cast CONNECT failed");
            return self.channel_died();
        }
        if self.preempted {
            // Hands-off: management channel up, media left to the other
            // sender. Reconnect (channel up) then DeviceFault (still not our
            // media) — the published end state is DEGRADED.
            self.channel = Some(channel);
            let _ = self.drive(LifecycleEvent::Reconnect);
            return self.drive(LifecycleEvent::DeviceFault);
        }

        if self.handoff.is_some() {
            return self.join_sender(channel).await;
        }

        // Reconnecting with a previously-established receiver session: ask
        // the receiver what actually runs before touching anything. A 20 s
        // blip on a healthy receiver must not restart playback, and a
        // preemption that happened during the blip must not be stomped.
        if let Some(prior) = self.app.clone() {
            match self.reconnect_triage(channel, &prior).await {
                ReconnectTriage::Resolved(step) => return step,
                ReconnectTriage::ReEstablish(open) => channel = open,
            }
        } else if self.maintenance.is_some() {
            if let Some(step) = self.maintained_gate(&mut channel).await {
                return step;
            }
            if let Some(prior) = self.app.take() {
                return self.verify_media(channel, prior).await;
            }
        }

        let launch_id = self.next_request_id();
        if let Err(err) = channel
            .send(protocol::launch_frame(
                launch_id,
                self.config.app_id.as_str(),
            ))
            .await
        {
            tracing::debug!(device = %self.device_id, error = %err, "cast LAUNCH send failed");
            return self.channel_died();
        }

        // Pump until the receiver reports our app (or the launch times out /
        // is refused), answering heartbeats meanwhile.
        let app = match self.pump_for_app(&mut channel).await {
            Ok(app) => app,
            Err(step) => return step,
        };

        // CONNECT to the app's transport, then LOAD the rendition on it.
        if channel
            .send(protocol::connect_frame(&app.transport_id))
            .await
            .is_err()
        {
            return self.channel_died();
        }
        let load_id = self.next_request_id();
        if channel
            .send(protocol::load_frame_titled(
                load_id,
                &app.transport_id,
                &self.media,
                &self.title,
            ))
            .await
            .is_err()
        {
            return self.channel_died();
        }
        self.app = Some(app);
        self.channel = Some(channel);
        self.reload_due = None;
        // The LOAD's media session is adopted from its first active
        // MEDIA_STATUS; until then no media is attributed to us.
        self.media_session_id = None;
        self.mode = "loading";
        // ProbeOk converges every reachable source state onto ONLINE
        // (ADOPTING/DEGRADED directly; UNREACHABLE via its ProbeOk edge).
        self.drive(LifecycleEvent::ProbeOk)
    }

    /// The launch-establishment pump: receive frames (answering heartbeats)
    /// until a `RECEIVER_STATUS` reports the Default Media Receiver running,
    /// bounded by the launch timeout. `Err` carries the driven step the
    /// failed establishment attempt resolves to (the channel/lifecycle are
    /// already torn down/driven for the supervised reconnect).
    async fn pump_for_app(&mut self, channel: &mut C::Channel) -> Result<LaunchedApp, PollerStep> {
        let deadline = Instant::now() + self.config.launch_timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let frame = match tokio::time::timeout(remaining, channel.recv()).await {
                Ok(Ok(frame)) => frame,
                Ok(Err(err)) => {
                    tracing::debug!(device = %self.device_id, error = %err, "cast channel dropped during LAUNCH");
                    return Err(self.channel_died());
                }
                Err(_elapsed) => {
                    tracing::debug!(device = %self.device_id, "cast LAUNCH timed out");
                    self.retry_reason.get_or_insert("connecting");
                    return Err(self.channel_died());
                }
            };
            self.last_inbound = Instant::now();
            match protocol::decode(&frame) {
                InboundMessage::Ping => {
                    if channel.send(protocol::pong_frame()).await.is_err() {
                        return Err(self.channel_died());
                    }
                }
                InboundMessage::ReceiverStatus(status) => {
                    if !self.expected_status(&frame) {
                        if status
                            .applications
                            .iter()
                            .any(|a| !a.is_idle_screen && a.app_id != self.config.app_id.as_str())
                        {
                            return Err(self.note_busy());
                        }
                        continue;
                    }
                    if let Some(app) = status
                        .applications
                        .iter()
                        .find(|a| a.app_id == self.config.app_id.as_str())
                    {
                        return Ok(LaunchedApp {
                            session_id: app.session_id.clone(),
                            transport_id: app.transport_id.clone(),
                        });
                    }
                    // A status without our app while launching is normal
                    // (the platform broadcasts status); keep waiting.
                }
                InboundMessage::LaunchError { reason } => {
                    tracing::warn!(
                        device = %self.device_id,
                        reason = reason.as_deref().unwrap_or("unspecified"),
                        "cast LAUNCH refused; retrying on the reconnect cadence"
                    );
                    // A refusal is a device fault on a PROVEN-reachable device
                    // (it answered the LAUNCH): drive ProbeOk then DeviceFault
                    // — the lifecycle table has no direct ADOPTING→DEGRADED
                    // edge, exactly the two-event drive the preemption path
                    // uses. The channel is dropped so the supervised 5 s
                    // reconnect re-LAUNCHes.
                    self.channel = None;
                    self.app = None;
                    self.retry_reason = Some("receiver");
                    let _ = self.drive(LifecycleEvent::ProbeOk);
                    return Err(self.drive(LifecycleEvent::DeviceFault));
                }
                InboundMessage::CloseConnection => {
                    return Err(self.channel_died());
                }
                // Pong / MediaStatus / LoadError / Unknown (and anything a
                // future decoder adds — `InboundMessage` is
                // `#[non_exhaustive]`) refresh the liveness stamp above and
                // are otherwise irrelevant while launching (no LOAD of ours
                // is outstanding yet).
                _ => {}
            }
        }
    }

    /// The reconnect's GET_STATUS-first triage on a freshly-opened
    /// `channel`, given the `prior` session we remembered across the blip:
    /// our session still running ⇒ re-CONNECT to its transport and resume
    /// (no re-LAUNCH/re-LOAD); another sender's app running ⇒ preempted
    /// (channel kept, hands-off, DEGRADED); nothing but the idle screen ⇒
    /// the caller re-establishes on the returned channel.
    async fn reconnect_triage(
        &mut self,
        mut channel: C::Channel,
        prior: &LaunchedApp,
    ) -> ReconnectTriage<C::Channel> {
        let status_id = self.next_request_id();
        if let Err(err) = channel.send(protocol::get_status_frame(status_id)).await {
            tracing::debug!(device = %self.device_id, error = %err, "cast GET_STATUS send failed");
            return ReconnectTriage::Resolved(self.channel_died());
        }
        let status = match self.pump_for_receiver_status(&mut channel).await {
            Ok(status) => status,
            Err(step) => return ReconnectTriage::Resolved(step),
        };
        if let Some(ours) = status
            .applications
            .iter()
            .find(|a| a.session_id == prior.session_id)
        {
            if self.maintenance.is_some() {
                if ours.app_id != self.config.app_id.as_str()
                    || ours.transport_id != prior.transport_id
                {
                    return ReconnectTriage::Resolved(self.note_busy());
                }
                // The receiver app can survive a foreign media takeover. Do not
                // resume control merely because its platform session survived.
                self.app = None;
                self.media_session_id = None;
                let step = self.verify_media(channel, prior.clone()).await;
                if self.channel.is_none() && self.retry_reason != Some("busy") {
                    self.app = Some(prior.clone());
                }
                return ReconnectTriage::Resolved(step);
            }
            // Our receiver session survived the blip: re-CONNECT to its
            // transport and resume supervising — no re-LAUNCH, no re-LOAD,
            // playback untouched.
            if channel
                .send(protocol::connect_frame(&ours.transport_id))
                .await
                .is_err()
            {
                return ReconnectTriage::Resolved(self.channel_died());
            }
            self.app = Some(LaunchedApp {
                session_id: ours.session_id.clone(),
                transport_id: ours.transport_id.clone(),
            });
            self.channel = Some(channel);
            self.reload_due = None;
            let step = self.drive(LifecycleEvent::ProbeOk);
            if self.runs_our_page()
                && (self.media_session_id.is_none()
                    || !matches!(self.mode, "playing" | "buffering" | "paused"))
            {
                // Lost while it started: its deadline went with the channel,
                // and it can be playing by now. Ask, and wait with a bound.
                if self.query_media().await.is_none() {
                    return ReconnectTriage::Resolved(self.channel_died());
                }
                return ReconnectTriage::Resolved(self.await_start());
            }
            return ReconnectTriage::Resolved(step);
        }
        if self.maintenance.is_some() && status.applications.iter().any(|a| !a.is_idle_screen) {
            return ReconnectTriage::Resolved(self.note_busy());
        }
        if status.applications.iter().any(|a| !a.is_idle_screen) {
            // Our session is gone and another sender's app runs (the idle
            // screen does not count): preempted during the blip — keep the
            // management channel, stay hands-off.
            self.channel = Some(channel);
            self.note_preempted();
            let _ = self.drive(LifecycleEvent::Reconnect);
            return ReconnectTriage::Resolved(self.drive(LifecycleEvent::DeviceFault));
        }
        // Our session is gone and nothing (or only the idle screen) runs:
        // the app idled out or crashed — the caller re-establishes.
        self.app = None;
        self.media_session_id = None;
        self.retry_reason = None;
        ReconnectTriage::ReEstablish(channel)
    }

    async fn join_sender(&mut self, mut channel: C::Channel) -> PollerStep {
        let request = self.next_request_id();
        if channel
            .send(protocol::get_status_frame(request))
            .await
            .is_err()
        {
            return self.channel_died();
        }
        let status = match self.pump_for_receiver_status(&mut channel).await {
            Ok(status) => status,
            Err(step) => return step,
        };
        let Some(app) = status.applications.into_iter().find(|a| {
            a.app_id == self.config.app_id.as_str()
                && Some(&a.session_id) == self.handoff.as_ref()
                && !a.transport_id.is_empty()
                && !a.is_idle_screen
        }) else {
            return self.channel_died();
        };
        self.verify_media(
            channel,
            LaunchedApp {
                session_id: app.session_id,
                transport_id: app.transport_id,
            },
        )
        .await
    }

    fn matches_previous(&self, body: &serde_json::Value, entry: &MediaStatusEntry) -> bool {
        self.maintenance.is_some()
            && self.prior_media.is_some()
            && entry.media_session_id.is_some()
            && body
                .get("status")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|a| a.len() == 1)
            && body
                .pointer("/status/0/mediaSessionId")
                .and_then(serde_json::Value::as_i64)
                == entry.media_session_id
            && body
                .pointer("/status/0/media/contentId")
                .and_then(serde_json::Value::as_str)
                .map(media_fingerprint)
                == self.prior_media
    }

    async fn verify_media(&mut self, mut channel: C::Channel, app: LaunchedApp) -> PollerStep {
        let request = self.next_request_id();
        let mut query = protocol::get_status_frame(request);
        protocol::NS_MEDIA.clone_into(&mut query.namespace);
        query.destination.clone_from(&app.transport_id);
        if channel
            .send(protocol::connect_frame(&app.transport_id))
            .await
            .is_err()
            || channel.send(query).await.is_err()
        {
            return self.channel_died();
        }
        let deadline = Instant::now() + self.config.launch_timeout;
        loop {
            let Ok(Ok(frame)) = tokio::time::timeout_at(deadline, channel.recv()).await else {
                return self.channel_died();
            };
            match protocol::decode(&frame) {
                InboundMessage::Ping => {
                    if channel.send(protocol::pong_frame()).await.is_err() {
                        return self.channel_died();
                    }
                }
                InboundMessage::MediaStatus(entries) if frame.source == app.transport_id => {
                    let Ok(body) = serde_json::from_str::<serde_json::Value>(&frame.payload) else {
                        return self.channel_died();
                    };
                    if body.get("requestId").and_then(serde_json::Value::as_u64)
                        != Some(u64::from(request))
                    {
                        continue;
                    }
                    let [entry] = entries.as_slice() else {
                        return if self.maintenance.is_some() {
                            self.note_busy()
                        } else {
                            self.channel_died()
                        };
                    };
                    if self.matches_previous(&body, entry) {
                        self.prior_media = None;
                        self.app = Some(app);
                        self.channel = Some(channel);
                        self.reload().await;
                        if self.channel.is_none() {
                            return PollerStep::Unreachable;
                        }
                        self.mode = "loading";
                        return self.drive(LifecycleEvent::ProbeOk);
                    }
                    if entry.media_session_id.is_none()
                        || entry.player_state == PlayerState::Idle
                        || body
                            .pointer("/status/0/mediaSessionId")
                            .and_then(serde_json::Value::as_i64)
                            != entry.media_session_id
                        || body
                            .pointer("/status/0/media/contentId")
                            .and_then(serde_json::Value::as_str)
                            != Some(self.media.url.as_str())
                    {
                        return if self.maintenance.is_some() {
                            self.note_busy()
                        } else {
                            self.channel_died()
                        };
                    }
                    if self.join_guard.as_ref().is_some_and(|accept| !accept()) {
                        return self.channel_died();
                    }
                    self.app = Some(LaunchedApp {
                        session_id: app.session_id,
                        transport_id: app.transport_id,
                    });
                    self.channel = Some(channel);
                    self.handoff = None;
                    self.last_inbound = Instant::now();
                    let _ = self.drive(LifecycleEvent::ProbeOk);
                    return self.handle_media_status(&entries);
                }
                InboundMessage::CloseConnection => return self.channel_died(),
                _ => {}
            }
        }
    }

    /// The reconnect `GET_STATUS` pump: receive frames (answering
    /// heartbeats) until the first `RECEIVER_STATUS` arrives, bounded by the
    /// same window as a LAUNCH answer. `Err` carries the driven step the
    /// failed attempt resolves to (the channel/lifecycle are already torn
    /// down/driven for the supervised reconnect).
    async fn pump_for_receiver_status(
        &mut self,
        channel: &mut C::Channel,
    ) -> Result<protocol::ReceiverStatusInfo, PollerStep> {
        let deadline = Instant::now() + self.config.launch_timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let frame = match tokio::time::timeout(remaining, channel.recv()).await {
                Ok(Ok(frame)) => frame,
                Ok(Err(err)) => {
                    tracing::debug!(device = %self.device_id, error = %err, "cast channel dropped during GET_STATUS");
                    return Err(self.channel_died());
                }
                Err(_elapsed) => {
                    tracing::debug!(device = %self.device_id, "cast GET_STATUS timed out");
                    self.retry_reason.get_or_insert("connecting");
                    return Err(self.channel_died());
                }
            };
            self.last_inbound = Instant::now();
            match protocol::decode(&frame) {
                InboundMessage::Ping => {
                    if channel.send(protocol::pong_frame()).await.is_err() {
                        return Err(self.channel_died());
                    }
                }
                InboundMessage::ReceiverStatus(status) if self.expected_status(&frame) => {
                    return Ok(status)
                }
                InboundMessage::CloseConnection => return Err(self.channel_died()),
                // Anything else just refreshes the liveness stamp above
                // while we wait for the status answer.
                _ => {}
            }
        }
    }

    /// Receive and handle exactly one inbound frame (the step the tests
    /// drive; the spawned loop runs the same handler). Returns the driven
    /// step — [`PollerStep::Unreachable`] when the channel died.
    pub async fn pump_step(&mut self) -> PollerStep {
        let Some(channel) = self.channel.as_mut() else {
            return step_for(self.lifecycle.state());
        };
        match channel.recv().await {
            Ok(frame) => self.handle_inbound(frame).await,
            Err(err) => {
                tracing::debug!(device = %self.device_id, error = %err, "cast channel dropped");
                self.channel_died()
            }
        }
    }

    /// Handle one decoded inbound frame.
    async fn handle_inbound(&mut self, frame: CastFrame) -> PollerStep {
        self.last_inbound = Instant::now();
        match protocol::decode(&frame) {
            InboundMessage::Ping => {
                if let Some(channel) = self.channel.as_mut() {
                    if channel.send(protocol::pong_frame()).await.is_err() {
                        return self.channel_died();
                    }
                }
            }
            InboundMessage::CloseConnection => return self.channel_died(),
            InboundMessage::ReceiverStatus(status) => {
                let Some(app) = self.app.as_ref() else {
                    // No claimed session (pre-establishment or preempted):
                    // a platform status broadcast carries nothing for us.
                    return step_for(self.lifecycle.state());
                };
                let ours_running = status
                    .applications
                    .iter()
                    .any(|a| a.session_id == app.session_id);
                if ours_running {
                    return step_for(self.lifecycle.state());
                }
                if status.applications.iter().any(|a| !a.is_idle_screen) {
                    // Our session was replaced by another sender's app — a
                    // foreign app, or a NEW session of the same Default
                    // Media Receiver: surface it, degrade, go hands-off
                    // (ADR-M011 — never fight).
                    self.note_preempted();
                    if self.maintenance.is_some() {
                        return self.note_busy();
                    }
                    return self.drive(LifecycleEvent::DeviceFault);
                }
                // Our app died (idle-kill / crash) and nothing replaced it
                // (at most the idle screen): not a preemption. Drop the dead
                // identity and the channel; the supervised reconnect
                // re-establishes (re-LAUNCH + re-LOAD).
                self.app = None;
                self.media_session_id = None;
                self.reload_due = None;
                self.mode = "relaunching";
                self.retry_reason = Some("receiver");
                self.channel = None;
                return self.drive(LifecycleEvent::DeviceFault);
            }
            InboundMessage::MediaStatus(entries) => {
                if self.preempted {
                    // The media on the device is another sender's: never
                    // attribute it to this session (a foreign PLAYING must
                    // not un-degrade a preempted session).
                } else if self.app.is_some() {
                    if self.maintenance.is_some()
                        && !self.matches_maintained_media(&frame, &entries)
                    {
                        return self.note_busy();
                    }
                    if let Some(step) = self.identify_media(&frame, &entries).await {
                        return step;
                    }
                    return self.handle_media_status(&entries);
                }
            }
            InboundMessage::LoadError { kind, reason } => {
                if self.runs_our_page() && kind == "LOAD_CANCELLED" {
                    // Our page replaced this load with its own picture (or a
                    // sender did, which the next status shows). An adopted
                    // session reports its own end.
                    if self.media_session_id.is_none() && self.may_be_starting() {
                        return self.await_start();
                    }
                } else if !self.preempted && self.app.is_some() {
                    // The receiver answered our LOAD with a rejection: the
                    // TV is blank even though the channel heartbeats.
                    // Degrade honestly and schedule the bounded re-LOAD.
                    tracing::warn!(
                        device = %self.device_id,
                        kind = %kind,
                        reason = reason.as_deref().unwrap_or("unspecified"),
                        "cast LOAD rejected"
                    );
                    self.media_session_id = None;
                    self.mode = "load-failed";
                    let reason = reason.as_deref().unwrap_or(kind.as_str()).to_owned();
                    self.note_reason(Some(&reason));
                    if self.reload_due.is_none() {
                        self.schedule_reload();
                    }
                    if self.is_over() && kind == "LOAD_CANCELLED" {
                        // Another sender's load can have cancelled ours: the
                        // app may show its media now, so it is not stopped.
                        self.app = None;
                    }
                    return self.drive(LifecycleEvent::DeviceFault);
                }
            }
            InboundMessage::LaunchError { reason } => {
                tracing::warn!(
                    device = %self.device_id,
                    reason = reason.as_deref().unwrap_or("unspecified"),
                    "cast receiver reported a launch error"
                );
                return self.drive(LifecycleEvent::DeviceFault);
            }
            // Pong / Unknown — and any kind a future decoder adds
            // (`InboundMessage` is `#[non_exhaustive]`) — only refresh the
            // liveness stamp above (a PONG is heartbeat traffic, an unknown
            // message is tolerated per the ADR-M011 drift posture).
            _ => {}
        }
        step_for(self.lifecycle.state())
    }

    /// Whether the app is the Conspect receiver playing this session's own
    /// stream: only then do its load and status patterns mean what we know.
    fn runs_our_page(&self) -> bool {
        self.receiver_ladder
            && self.config.app_id != protocol::CastAppId::DEFAULT_MEDIA_RECEIVER
            && !self.preempted
            && self.app.is_some()
    }

    /// A `LOAD` is unanswered, or a swap is under way: no failure is known.
    fn may_be_starting(&self) -> bool {
        self.start_due.is_some()
            || (self.media_session_id.is_none()
                && self.reload_due.is_none()
                && self.load_failures <= 3)
    }

    /// Give the receiver its bounded time. Repeated signals do not extend it.
    fn await_start(&mut self) -> PollerStep {
        self.start_due
            .get_or_insert_with(|| Instant::now() + RECEIVER_START);
        self.mode = "loading";
        self.publish_status();
        step_for(self.lifecycle.state())
    }

    /// Ask our app what it plays. The request id, or `None` when the channel
    /// failed.
    async fn query_media(&mut self) -> Option<u32> {
        let id = self.next_request_id();
        let mut query = protocol::get_status_frame(id);
        protocol::NS_MEDIA.clone_into(&mut query.namespace);
        query
            .destination
            .clone_from(&self.app.as_ref()?.transport_id);
        self.channel.as_mut()?.send(query).await.ok()?;
        Some(id)
    }

    /// The page session we lost control of, when a stop may still close it:
    /// it runs, and it shows our own stream or only media that ended. An answer
    /// that leaves any doubt keeps it open (the page closes itself when idle).
    async fn releasable_app(&mut self) -> Option<LaunchedApp> {
        let left = self.left.take()?;
        if self.channel.is_none() {
            // The ended session gave its socket back. The address can belong to
            // another display by now: only our own session id proves anything.
            let mut channel = self.connector.connect(&self.authority).await.ok()?;
            channel
                .send(protocol::connect_frame(PLATFORM_RECEIVER_ID))
                .await
                .ok()?;
            self.channel = Some(channel);
        }
        let id = self.next_request_id();
        self.channel
            .as_mut()?
            .send(protocol::get_status_frame(id))
            .await
            .ok()?;
        loop {
            let frame = self.answer(id).await?;
            if let InboundMessage::ReceiverStatus(status) = protocol::decode(&frame) {
                let [app] = status.applications.as_slice() else {
                    return None;
                };
                if app.session_id != left.session_id || app.transport_id != left.transport_id {
                    return None;
                }
                break;
            }
        }
        // A preempted reconnect opened only the platform's channel.
        self.channel
            .as_mut()?
            .send(protocol::connect_frame(&left.transport_id))
            .await
            .ok()?;
        self.app = Some(left);
        let asked = self.query_media().await;
        let left = self.app.take()?;
        let frame = self.answer(asked?).await?;
        let InboundMessage::MediaStatus(entries) = protocol::decode(&frame) else {
            return None;
        };
        let body: serde_json::Value = serde_json::from_str(&frame.payload).ok()?;
        // The page reports nothing, or IDLE, also while it starts another
        // sender's stream or waits to load it again after an error: only a
        // sender's own stop is an end.
        let rows = body.get("status").and_then(serde_json::Value::as_array)?;
        let released = frame.source == left.transport_id
            && !entries.is_empty()
            && rows.len() == entries.len()
            && entries.iter().all(|e| {
                let ended = e.player_state == PlayerState::Idle
                    && e.idle_reason.as_deref() == Some("CANCELLED");
                ended
                    || e.media_session_id.and_then(|id| content_of(&body, id))
                        == Some(self.media.url.as_str())
            });
        released.then_some(left)
    }

    /// The frame that answers request `id`, answering heartbeats meanwhile.
    async fn answer(&mut self, id: u32) -> Option<CastFrame> {
        let channel = self.channel.as_mut()?;
        loop {
            let frame = channel.recv().await.ok()?;
            if matches!(protocol::decode(&frame), InboundMessage::Ping) {
                channel.send(protocol::pong_frame()).await.ok()?;
                continue;
            }
            let body = serde_json::from_str::<serde_json::Value>(&frame.payload);
            if body.is_ok_and(|b| {
                b.get("requestId").and_then(serde_json::Value::as_u64) == Some(id.into())
            }) {
                return Some(frame);
            }
        }
    }

    /// The receiver used up its time: recover as from any lost media.
    fn start_expired(&mut self) {
        self.start_due = None;
        if self.identity_probe.take().is_some() {
            // Something plays, and nothing says it is ours.
            self.note_preempted();
            let _ = self.drive(LifecycleEvent::DeviceFault);
            return;
        }
        let _ = self.media_lost();
    }

    /// The media session is gone without a final IDLE: degrade and schedule
    /// the bounded re-LOAD.
    fn media_lost(&mut self) -> PollerStep {
        self.mode = "no-media";
        if self.reload_due.is_none() {
            tracing::info!(device = %self.device_id, "cast media session vanished");
            self.schedule_reload();
        }
        self.media_session_id = None;
        self.drive(LifecycleEvent::DeviceFault)
    }

    /// Our page replaces its media session when it moves between transports,
    /// sometimes beside the ended row of the old one. Follow only the same
    /// tokenized content on the current app transport, and never re-LOAD over
    /// other content. A status may omit the content: ask once before calling
    /// it another sender's. `Some` ends the handling of this status.
    async fn identify_media(
        &mut self,
        frame: &CastFrame,
        entries: &[MediaStatusEntry],
    ) -> Option<PollerStep> {
        if !self.runs_our_page() {
            return None;
        }
        if entries.iter().all(|e| e.player_state == PlayerState::Idle) {
            // Nothing plays: there is nothing left to identify.
            self.identity_probe = None;
            return None;
        }
        let next = sole_active(entries)?.media_session_id?;
        if self.media_session_id == Some(next) {
            self.identity_probe = None;
            return None;
        }
        let body: serde_json::Value = serde_json::from_str(&frame.payload).ok()?;
        let transport = self.app.as_ref()?.transport_id.clone();
        let content = content_of(&body, next);
        if content == Some(self.media.url.as_str()) && frame.source == transport {
            self.identity_probe = None;
            if self.media_session_id.is_some() {
                self.media_session_id = Some(next);
            }
            return None;
        }
        if self.maintenance.is_some() {
            // `matches_maintained_media` decided about everything else.
            return None;
        }
        if content.is_none() {
            // The first active row after our LOAD is adopted without proof.
            self.media_session_id?;
            let answered = self.identity_probe.is_some_and(|id| {
                body.get("requestId").and_then(serde_json::Value::as_u64) == Some(id.into())
            });
            if frame.source == transport && !answered {
                if self.identity_probe.is_none() {
                    let Some(id) = self.query_media().await else {
                        return Some(self.channel_died());
                    };
                    self.identity_probe = Some(id);
                    self.reload_due = None;
                    return Some(self.await_start());
                }
                return Some(step_for(self.lifecycle.state()));
            }
        }
        tracing::info!(
            device = %self.device_id,
            rows = entries.len(),
            content_reported = content.is_some(),
            on_our_transport = frame.source == transport,
            "cast media belongs to another sender"
        );
        self.note_preempted();
        Some(self.drive(LifecycleEvent::DeviceFault))
    }

    // A first active row (including after an empty status) needs positive
    // evidence of our URL. Updates may omit media for an already-owned id.
    fn matches_maintained_media(&self, frame: &CastFrame, entries: &[MediaStatusEntry]) -> bool {
        if self
            .app
            .as_ref()
            .is_none_or(|a| a.transport_id != frame.source)
        {
            return false;
        }
        if entries.iter().all(|e| e.player_state == PlayerState::Idle) {
            return true;
        }
        // The ended row of the replaced session can come first.
        let Some(entry) = sole_active(entries) else {
            return false;
        };
        let Some(id) = entry.media_session_id else {
            return false;
        };
        let Ok(body) = serde_json::from_str::<serde_json::Value>(&frame.payload) else {
            return false;
        };
        match content_of(&body, id) {
            Some(content) => content == self.media.url.as_str(),
            None => self.media_session_id == entry.media_session_id,
        }
    }

    /// Attribute a `MEDIA_STATUS` to our media session and drive the
    /// lifecycle from it. Only called established and not preempted.
    fn handle_media_status(&mut self, entries: &[MediaStatusEntry]) -> PollerStep {
        if entries.is_empty() {
            if self.runs_our_page() && self.may_be_starting() {
                return self.await_start();
            }
            return self.media_lost();
        }
        if let Some(ours) = self.media_session_id {
            if let Some(entry) = entries.iter().find(|e| e.media_session_id == Some(ours)) {
                return self.handle_player_state(entry.player_state, entry.idle_reason.as_deref());
            }
            if entries.iter().any(|e| e.player_state != PlayerState::Idle) {
                // Our media session is gone and another sender's media is
                // ACTIVE on the same app (the join-style takeover — no
                // receiver-status change at all): preempted.
                self.note_preempted();
                if self.maintenance.is_some() {
                    return self.note_busy();
                }
                return self.drive(LifecycleEvent::DeviceFault);
            }
            // Only foreign IDLE rows: a dead session's tail — ignored
            // (never a preemption signal, never attributed to us).
            return step_for(self.lifecycle.state());
        }
        // A LOAD answer is awaited: adopt the first ACTIVE row as our media
        // session (a dying session's IDLE tail is never adopted). A raced
        // foreign LOAD can be mis-adopted here; the session-identity keys
        // above re-detect that as a preemption on the next status that
        // excludes it.
        if let Some(entry) = entries.iter().find(|e| e.player_state != PlayerState::Idle) {
            self.prior_media = None;
            self.media_session_id = entry.media_session_id;
            // The receiver ACCEPTED our LOAD — an active media session is
            // attributed to us for the first time. This is the one moment a
            // cast session verifiably *started* (a REST accept or a bare LOAD
            // dispatch would lie about loads the receiver then rejects), so
            // it is what fires the started-at stamp (DEV-D3.1).
            if let Some(hook) = self.load_accepted.as_ref() {
                hook();
            }
            return self.handle_player_state(entry.player_state, entry.idle_reason.as_deref());
        }
        if let Some(entry) = entries.first() {
            // Every row IDLE while our LOAD is unanswered: ride the IDLE
            // handling (degrade + bounded re-LOAD) without adopting the
            // dead session.
            return self.handle_player_state(entry.player_state, entry.idle_reason.as_deref());
        }
        step_for(self.lifecycle.state())
    }

    /// Map a reported player state onto the lifecycle + conflated mode:
    /// PLAYING/BUFFERING/PAUSED recover (→ ONLINE); IDLE degrades and
    /// schedules the supervised re-LOAD (unless preempted).
    fn handle_player_state(&mut self, state: PlayerState, idle_reason: Option<&str>) -> PollerStep {
        // Our page is IDLE without a reason while it starts, and INTERRUPTED
        // when it swaps its own picture. ERROR and the like are failures.
        if state == PlayerState::Idle
            && self.runs_our_page()
            && self.reload_due.is_none()
            && (idle_reason == Some("INTERRUPTED")
                || (idle_reason.is_none() && self.may_be_starting()))
        {
            return self.await_start();
        }
        self.mode = state.mode_token();
        match state {
            PlayerState::Playing | PlayerState::Buffering | PlayerState::Paused => {
                self.note_reason(None);
                if state == PlayerState::Playing {
                    self.note_healthy();
                    self.failures = 0;
                    self.load_failures = 0;
                }
                // Healthy playback cancels any pending IDLE re-LOAD (the
                // media recovered on its own).
                self.reload_due = None;
                self.start_due = None;
                self.drive(LifecycleEvent::Recover)
            }
            PlayerState::Idle => {
                self.note_reason(idle_reason);
                if !self.preempted && self.reload_due.is_none() {
                    tracing::info!(
                        device = %self.device_id,
                        idle_reason = idle_reason.unwrap_or("unspecified"),
                        "cast media went IDLE"
                    );
                    self.schedule_reload();
                }
                self.drive(LifecycleEvent::DeviceFault)
            } // The match is exhaustive in this crate even though `PlayerState`
              // is `#[non_exhaustive]` (the attribute only gates downstream
              // crates): a future player state must pick its lifecycle mapping
              // here explicitly — the decoder already maps unknown wire tokens
              // to `InboundMessage::Unknown` before this point.
        }
    }

    /// Re-LOAD the rendition (the supervisor's recovery after an IDLE, a
    /// rejected LOAD, or a vanished media session).
    async fn reload(&mut self) {
        self.reload_due = None;
        self.start_due = None;
        let Some(app) = self.app.clone() else {
            return;
        };
        // The re-LOAD creates a new receiver media session; ours is adopted
        // from its first active MEDIA_STATUS.
        self.media_session_id = None;
        let load_id = self.next_request_id();
        let frame =
            protocol::load_frame_titled(load_id, &app.transport_id, &self.media, &self.title);
        if let Some(channel) = self.channel.as_mut() {
            if channel.send(frame).await.is_err() {
                let _ = self.channel_died();
            }
        }
    }

    /// Handle one operator control command. Returns `false` when the actor
    /// must exit (a [`PollerControl::StopCast`] teardown).
    async fn handle_control(&mut self, command: PollerControl) -> bool {
        match command {
            PollerControl::SetVolume { percent } => {
                let request_id = self.next_request_id();
                let frame = protocol::set_volume_frame(request_id, percent);
                if let Some(channel) = self.channel.as_mut() {
                    if channel.send(frame).await.is_err() {
                        let _ = self.channel_died();
                    }
                } else {
                    tracing::debug!(
                        device = %self.device_id,
                        "cast SET_VOLUME dropped: no channel (session reconnecting)"
                    );
                }
                true
            }
            PollerControl::StopCast => {
                // Best-effort receiver STOP (this is what clears the TV — the
                // Default Media Receiver keeps playing when a sender merely
                // disconnects), then a courtesy CLOSE, then exit.
                if self.maintenance.is_some() && self.media_session_id.is_none() {
                    return false;
                }
                if self.preempted && self.left.is_some() {
                    self.app = tokio::time::timeout(RELEASE_CHECK, self.releasable_app())
                        .await
                        .ok()
                        .flatten();
                }
                let stop_id = self.next_request_id();
                if let (Some(channel), Some(app)) = (self.channel.as_mut(), self.app.as_ref()) {
                    let _ = channel
                        .send(protocol::stop_frame(stop_id, &app.session_id))
                        .await;
                    let _ = channel
                        .send(protocol::close_frame(PLATFORM_RECEIVER_ID))
                        .await;
                }
                false
            }
            PollerControl::SetMode { ref mode, .. } => {
                tracing::debug!(
                    device = %self.device_id,
                    mode = %mode,
                    "set-mode is not a cast verb; ignored (cast devices have no work modes)"
                );
                true
            }
            PollerControl::SecretUpdated => {
                tracing::debug!(
                    device = %self.device_id,
                    "secret-updated is not a cast verb; ignored (CASTV2 has no sender auth)"
                );
                true
            } // Exhaustive in this crate (`#[non_exhaustive]` only gates
              // downstream crates): a future control verb must decide its cast
              // behaviour here explicitly.
        }
    }

    /// Spawn the actor as a supervised control-plane task, returning the
    /// transport-erased [`PollerHandle`] the DEV-A4 registry machinery
    /// manages (tombstones, replace-by-id, graceful stop).
    #[must_use]
    pub fn spawn(self) -> PollerHandle {
        let (control_tx, control_rx) = mpsc::channel(CONTROL_CHANNEL_DEPTH);
        let task = tokio::spawn(self.run(control_rx));
        PollerHandle::new(control_tx, task)
    }

    /// The supervised run loop: establish, then pump frames / heartbeat /
    /// re-LOAD / control until the handle is dropped (abort) or a
    /// [`PollerControl::StopCast`] exits it voluntarily.
    async fn run(mut self, mut control: mpsc::Receiver<PollerControl>) {
        loop {
            // (Re-)establish while the channel is down, servicing control
            // commands between attempts.
            while self.channel.is_none() {
                self.lost_since.get_or_insert_with(Instant::now);
                let _ = self.connect_step().await;
                if self.channel.is_some() {
                    break;
                }
                if self.is_over() {
                    break;
                }
                match self.reconnect_pause(&mut control).await {
                    Pause::Dial => {}
                    Pause::GiveUp => break,
                    Pause::Stopped => return,
                }
            }
            if self.channel.is_none() || self.is_over() {
                break;
            }

            // Steady state on the open channel.
            let up_since = Instant::now();
            let mut next_ping = Instant::now() + self.config.ping_interval;
            loop {
                let event = {
                    let reload_due = self.reload_due;
                    let start_due = self.start_due;
                    let Some(channel) = self.channel.as_mut() else {
                        break;
                    };
                    tokio::select! {
                        biased;
                        maybe = control.recv() => LoopEvent::Control(maybe),
                        () = tokio::time::sleep_until(next_ping) => LoopEvent::PingTick,
                        () = sleep_until_or_pend(reload_due) => LoopEvent::ReloadDue,
                        () = sleep_until_or_pend(start_due) => LoopEvent::StartDue,
                        result = channel.recv() => LoopEvent::Inbound(result),
                    }
                };
                match event {
                    LoopEvent::Control(None) => return,
                    LoopEvent::Control(Some(command)) => {
                        if !self.handle_control(command).await {
                            return;
                        }
                    }
                    LoopEvent::PingTick => {
                        if !self.heartbeat().await {
                            break;
                        }
                        next_ping = Instant::now() + self.config.ping_interval;
                        if up_since.elapsed() >= HEALTHY_AFTER {
                            self.note_healthy();
                        }
                    }
                    LoopEvent::ReloadDue => self.reload().await,
                    LoopEvent::StartDue => self.start_expired(),
                    LoopEvent::Inbound(Ok(frame)) => {
                        let _ = self.handle_inbound(frame).await;
                    }
                    LoopEvent::Inbound(Err(err)) => {
                        tracing::debug!(
                            device = %self.device_id,
                            error = %err,
                            "cast channel dropped; reconnecting"
                        );
                        let _ = self.channel_died();
                        break;
                    }
                }
                if self.channel.is_none() || self.is_over() {
                    break;
                }
            }

            // Channel down: wait the reconnect cadence (servicing control),
            // then loop back to the establishment phase.
            self.lost_since.get_or_insert_with(Instant::now);
            if self.is_over() {
                break;
            }
            match self.reconnect_pause(&mut control).await {
                Pause::Dial => {}
                Pause::GiveUp => break,
                Pause::Stopped => return,
            }
        }
        self.end().await;
        self.wait_for_stop(&mut control).await;
    }

    /// One heartbeat on the open channel. `false`: the channel is dead.
    async fn heartbeat(&mut self) -> bool {
        if self.last_inbound.elapsed() >= self.config.pong_timeout {
            // Dead: 20 s without inbound traffic (no PONG).
            tracing::info!(
                device = %self.device_id,
                "cast session heartbeat expired; reconnecting"
            );
            if self.mode == "playing" {
                self.retry_reason = Some("playing");
            }
            let _ = self.channel_died();
            return false;
        }
        if let Some(channel) = self.channel.as_mut() {
            if channel.send(protocol::ping_frame()).await.is_err() {
                let _ = self.channel_died();
                return false;
            }
        }
        true
    }

    /// Wait one reconnect cadence, servicing operator control commands
    /// meanwhile. A one-shot session can use up its time here.
    async fn reconnect_pause(&mut self, control: &mut mpsc::Receiver<PollerControl>) -> Pause {
        let next = Instant::now() + self.retry_delay();
        let give_up = self.give_up_at().filter(|at| *at <= next);
        let retry = tokio::time::sleep_until(give_up.unwrap_or(next));
        tokio::pin!(retry);
        loop {
            tokio::select! {
                biased;
                maybe = control.recv() => {
                    let Some(command) = maybe else {
                        return Pause::Stopped;
                    };
                    if !self.handle_control(command).await {
                        return Pause::Stopped;
                    }
                }
                () = &mut retry => break,
            }
        }
        if give_up.is_none() {
            return Pause::Dial;
        }
        self.mode = "unreachable";
        self.note_reason(Some(if self.patience == START_LIMIT {
            "The display did not start the cast; check it and start again"
        } else {
            "The connection to the display was lost; check it and start again"
        }));
        let _ = self.drive(LifecycleEvent::Unreachable);
        Pause::GiveUp
    }
}

/// How a reconnect pause ended.
enum Pause {
    /// Try again.
    Dial,
    /// The one-shot session used up its time.
    GiveUp,
    /// The operator stopped the session, or its handle is gone.
    Stopped,
}

/// One steady-loop wakeup.
enum LoopEvent {
    /// An operator control command (or the channel closed).
    Control(Option<PollerControl>),
    /// The heartbeat timer fired.
    PingTick,
    /// The IDLE re-LOAD deadline passed.
    ReloadDue,
    /// The receiver did not start in time.
    StartDue,
    /// An inbound frame (or the channel died).
    Inbound(Result<CastFrame, CastChannelError>),
}

/// The one row that is not IDLE, if there is exactly one.
fn sole_active(entries: &[MediaStatusEntry]) -> Option<&MediaStatusEntry> {
    let mut active = entries
        .iter()
        .filter(|e| e.player_state != PlayerState::Idle);
    let first = active.next()?;
    active.next().is_none().then_some(first)
}

/// The `contentId` a `MEDIA_STATUS` payload reports for media session `id`.
fn content_of(body: &serde_json::Value, id: i64) -> Option<&str> {
    body.get("status")?
        .as_array()?
        .iter()
        .find(|row| {
            row.get("mediaSessionId")
                .and_then(serde_json::Value::as_i64)
                == Some(id)
        })?
        .pointer("/media/contentId")?
        .as_str()
}

/// Sleep until `deadline`, or pend forever when none is scheduled.
async fn sleep_until_or_pend(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Map a lifecycle state onto the shared poller step vocabulary.
fn step_for(state: DeviceState) -> PollerStep {
    match state {
        DeviceState::Online => PollerStep::Online,
        DeviceState::Degraded => PollerStep::Degraded,
        DeviceState::AuthFailed => PollerStep::AuthFailed,
        _ => PollerStep::Unreachable,
    }
}

// ---------------------------------------------------------------------------
// The scripted seam (always compiled): socket-free channels for tests.
// ---------------------------------------------------------------------------

/// One scripted inbound event on a [`ScriptedChannel`].
#[derive(Debug, Clone)]
pub enum ScriptedInbound {
    /// Deliver this frame.
    Frame(CastFrame),
    /// Sleep this long, then continue with the next event (paused-clock
    /// tests use this to sequence inbound traffic against the actor's
    /// timers).
    Wait(Duration),
    /// Pend forever (a silent-but-open channel).
    Hang,
    /// Fail the receive (the channel dropped).
    Drop,
}

/// The log of frames an actor sent on a scripted channel, shared with the
/// test that scripted it.
pub type SentFrames = Arc<std::sync::Mutex<Vec<CastFrame>>>;

/// A scripted [`CastChannel`]: replays a fixed inbound script and logs every
/// sent frame. The whole driver logic above the seam runs against this —
/// socket-free by construction.
#[derive(Debug)]
pub struct ScriptedChannel {
    script: VecDeque<ScriptedInbound>,
    sent: SentFrames,
}

impl ScriptedChannel {
    /// Build a channel that replays `script`, returning the shared sent-log.
    #[must_use]
    pub fn new(script: Vec<ScriptedInbound>) -> (Self, SentFrames) {
        let sent: SentFrames = Arc::new(std::sync::Mutex::new(Vec::new()));
        (
            Self {
                script: script.into(),
                sent: Arc::clone(&sent),
            },
            sent,
        )
    }
}

impl CastChannel for ScriptedChannel {
    fn send(
        &mut self,
        frame: CastFrame,
    ) -> impl Future<Output = Result<(), CastChannelError>> + Send {
        match self.sent.lock() {
            Ok(mut sent) => sent.push(frame),
            // A test that panicked while holding the log lock is already
            // failing; keep the channel usable rather than cascade.
            Err(poisoned) => poisoned.into_inner().push(frame),
        }
        std::future::ready(Ok(()))
    }

    async fn recv(&mut self) -> Result<CastFrame, CastChannelError> {
        loop {
            match self.script.pop_front() {
                Some(ScriptedInbound::Frame(frame)) => return Ok(frame),
                Some(ScriptedInbound::Wait(duration)) => tokio::time::sleep(duration).await,
                Some(ScriptedInbound::Hang) | None => std::future::pending().await,
                Some(ScriptedInbound::Drop) => {
                    return Err(CastChannelError::new("scripted channel drop"));
                }
            }
        }
    }
}

/// A scripted [`CastConnector`]: each `connect` hands out the next scripted
/// channel; with none left, the connect is refused. Counts connects so tests
/// can assert the reconnect cadence.
#[derive(Debug)]
pub struct ScriptedConnector {
    channels: std::sync::Mutex<VecDeque<ScriptedChannel>>,
    connects: Arc<std::sync::atomic::AtomicUsize>,
}

impl ScriptedConnector {
    /// A connector handing out `channels` in order (then refusing).
    #[must_use]
    pub fn new(channels: Vec<ScriptedChannel>) -> Self {
        Self {
            channels: std::sync::Mutex::new(channels.into()),
            connects: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    /// A shared counter of `connect` attempts (successful or refused).
    #[must_use]
    pub fn connect_count(&self) -> Arc<std::sync::atomic::AtomicUsize> {
        Arc::clone(&self.connects)
    }
}

impl CastConnector for ScriptedConnector {
    type Channel = ScriptedChannel;

    fn connect(
        &self,
        _authority: &str,
    ) -> impl Future<Output = Result<ScriptedChannel, CastChannelError>> + Send {
        self.connects
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let next = match self.channels.lock() {
            Ok(mut channels) => channels.pop_front(),
            Err(poisoned) => poisoned.into_inner().pop_front(),
        };
        std::future::ready(next.ok_or_else(|| CastChannelError::new("scripted connect refused")))
    }
}
