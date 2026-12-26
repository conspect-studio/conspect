//! `/api/v1/cast/config` and `/api/v1/cast/streams` (ADR-0111, design §3):
//! cast stream tokens for the browser Cast sender.
//!
//! Order of checks on create, so nothing leaks and nothing is burned: role
//! (Write) → the chosen output on both axes and the feed end, exactly as
//! `POST /routing/output/take` authorizes them (a principal that cannot read
//! what an already-streaming output shows never gets a token for it) → the
//! per-principal creation limit → existence and engine state → claim.
//! Streams belong to the creating key id: another principal's stream is a
//! `404` (not `403`) unless the caller is Admin. The token appears only in
//! `path` of the create answer and of the owner's `GET`.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use multiview_config::VideoFeed;
use serde::{Deserialize, Serialize};

use crate::auth::{Action, Principal, Role};
use crate::cast_streams::ladder::{ReceiverProbe, Transport};
use crate::cast_streams::{CastFetches, ReceiverFetch, ReceiverReport, StreamView};
use crate::error::{ControlError, ControlResult};
use crate::output_routing::RoutedFeed;
use crate::problem::Problem;
use crate::state::AppState;

/// The custom-namespace the receiver and senders talk on.
pub const CAST_NAMESPACE: &str = "urn:x-cast:studio.conspect.cast";
/// Where the receiver app is served.
pub const RECEIVER_PATH: &str = "/cast/receiver/";

/// A cast output as `GET /cast/config` lists it.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CastOutputDoc {
    /// The output's API id.
    pub id: String,
    /// What it shows now: `{"bus":"program"}`, `{"source":"cam1"}`,
    /// `{"layout":"NewsOne"}`; absent when the engine has not said.
    #[cfg_attr(feature = "openapi", schema(value_type = Option<Object>))]
    pub feed: Option<VideoFeed>,
    /// A cast stream is active on it.
    pub active: bool,
    /// A receiver can start now (master + 5 video segments).
    pub ready: bool,
    /// Cast streams on it.
    pub streams: usize,
    /// Why it cannot be used, when it cannot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// `GET /api/v1/cast/config`.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CastConfigDoc {
    /// The registered custom receiver app id (8 upper-case hex characters);
    /// `null` = none registered (use Google's Default Media Receiver).
    pub receiver_app_id: Option<String>,
    /// `[cast] android_tv`: the web sender sets `androidReceiverCompatible`, so a
    /// cast to an Android TV with the Conspect app installed launches it
    /// (ADR-0114 slice 6).
    pub android_tv: bool,
    /// Where the receiver app is served (`/cast/receiver/`).
    pub receiver_path: String,
    /// The custom message namespace.
    pub namespace: String,
    /// The cast outputs this principal may use.
    pub outputs: Vec<CastOutputDoc>,
    /// The last fetch of the receiver app (no IP), `null` = never.
    pub receiver_last_fetch: Option<ReceiverFetch>,
}

/// `POST /api/v1/cast/streams` body.
#[derive(Debug, Clone, Default, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct CreateCastStream {
    /// What to show, as `POST /routing/output/take` takes it:
    /// `{"bus":"program"|"preview"|"clean"}`, `{"source":"<id>"}` or
    /// `{"layout":"<id>"}`. Absent (and no `output`) = Program.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<Object>))]
    pub feed: Option<VideoFeed>,
    /// A cast output's API id, used as it is (what it shows now).
    #[serde(default)]
    pub output: Option<String>,
}

/// One cast stream.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CastStreamDoc {
    /// The stream id (not a secret).
    pub id: String,
    /// The cast output's API id.
    pub output: String,
    /// The feed the stream was created for.
    #[cfg_attr(feature = "openapi", schema(value_type = Object))]
    pub feed: VideoFeed,
    /// `/cast/<token>/master.m3u8`, relative to this origin. Only in the
    /// create answer and the owner's `GET`; never in a list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// `application/vnd.apple.mpegurl`.
    pub content_type: String,
    /// `fmp4`.
    pub hls_segment_format: String,
    /// `fmp4`.
    pub hls_video_segment_format: String,
    /// A receiver can start now.
    pub ready: bool,
    /// Video segments published (Google's Default Media Receiver starts
    /// slowly on a young playlist: wait for 8).
    pub segments: u64,
    /// Coded packets the cast output's sink did not receive since the run
    /// started (each loss publishes an `EXT-X-DISCONTINUITY`). A rising
    /// figure while a receiver plays explains its rebuffering.
    pub dropped_packets: u64,
    /// When the token expires unless a playlist is fetched (Unix ms).
    pub expires_unix_ms: u64,
    /// Media fetch counters (no token, no IP).
    pub fetches: CastFetches,
    /// The receiver's last report, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_report: Option<ReceiverReport>,
    /// The receiver's last capability probe (`POST /cast/<token>/ladder`,
    /// ADR-0114): device claims, shown as received. Owner and Admin only,
    /// like the rest of this document.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receiver: Option<ReceiverProbe>,
    /// The rung the receiver plays and how it fares (ADR-0114).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport: Option<Transport>,
}

pub(crate) fn cast_problem(status: u16, reason: &str, detail: impl Into<String>) -> Response {
    Problem::new(status, reason, "Cast refused")
        .with_detail(detail)
        .into_response()
}

fn unavailable(detail: impl Into<String>) -> Response {
    cast_problem(409, "cast-unavailable", detail)
}

fn may_see(principal: &Principal, owner: &str) -> bool {
    principal.role == Role::Admin || principal.key_id == owner
}

fn api_id(state: &AppState, config_id: &str) -> Option<String> {
    crate::routes::routing::api_id_of(state, config_id)
}

/// The doc of a stream view (`path` only when `token` is given).
pub(crate) fn stream_doc(state: &AppState, view: StreamView, token: Option<&str>) -> CastStreamDoc {
    let status = state.cast_engine.as_ref().and_then(|engine| {
        engine
            .outputs()
            .into_iter()
            .find(|o| o.id == view.config_id)
    });
    CastStreamDoc {
        id: view.id,
        output: view.output,
        feed: view.feed.video_feed(),
        path: token.map(|t| format!("/cast/{t}/master.m3u8")),
        content_type: "application/vnd.apple.mpegurl".to_owned(),
        hls_segment_format: "fmp4".to_owned(),
        hls_video_segment_format: "fmp4".to_owned(),
        ready: status.as_ref().is_some_and(|s| s.active && s.ready),
        segments: status.as_ref().map_or(0, |s| s.video_segments),
        dropped_packets: status.as_ref().map_or(0, |s| s.dropped_packets),
        expires_unix_ms: view.expires_unix_ms,
        fetches: view.fetches,
        last_report: view.last_report,
        receiver: view.probe,
        transport: view.transport,
    }
}

/// `GET /api/v1/cast/config` — the receiver app id, namespace and the cast
/// outputs this principal may use (role: read; filtered per output on both
/// axes).
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        get,
        path = "/api/v1/cast/config",
        tag = "cast",
        responses(
            (status = 200, description = "The cast configuration.", body = CastConfigDoc),
            (status = 401, description = "Missing or invalid credentials.", body = crate::problem::Problem),
        ),
    )
)]
pub(crate) async fn get_cast_config(
    State(state): State<AppState>,
    principal: Principal,
) -> ControlResult<Json<CastConfigDoc>> {
    principal.role.require(Action::Read)?;
    crate::cast_streams::lifecycle::sweep_now(&state);
    let slots = state.cast_streams.slots();
    let mut outputs = Vec::new();
    for status in state
        .cast_engine
        .as_ref()
        .map(|e| e.outputs())
        .unwrap_or_default()
    {
        let Some(id) = api_id(&state, &status.id) else {
            continue;
        };
        if crate::routes::output_routing::authorize_output_end(&principal, &id).is_err() {
            continue;
        }
        let feed =
            crate::cast_streams::lifecycle::live_feed(&state, &status.id).map(|f| f.video_feed());
        let streams = slots
            .iter()
            .find(|s| s.config_id == status.id)
            .map_or(0, |s| s.streams);
        outputs.push(CastOutputDoc {
            id,
            feed,
            active: status.active,
            ready: status.ready,
            streams,
            last_error: status.last_error,
        });
    }
    Ok(Json(CastConfigDoc {
        receiver_app_id: state.cast_streams.receiver_app_id(),
        android_tv: state.cast_streams.android_tv(),
        receiver_path: RECEIVER_PATH.to_owned(),
        namespace: CAST_NAMESPACE.to_owned(),
        outputs,
        receiver_last_fetch: state.cast_streams.receiver_last_fetch(),
    }))
}

/// A stream id unknown to (or hidden from) this principal: the same 404.
fn not_found(id: &str) -> ControlError {
    ControlError::NotFound {
        kind: "cast stream",
        id: id.to_owned(),
    }
}

/// `GET /api/v1/cast/streams` — the caller's own streams (Admin: all);
/// never carries `path`.
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        get,
        path = "/api/v1/cast/streams",
        tag = "cast",
        responses(
            (status = 200, description = "The caller's cast streams (an Admin sees all), without tokens.", body = [CastStreamDoc]),
            (status = 401, description = "Missing or invalid credentials.", body = crate::problem::Problem),
        ),
    )
)]
pub(crate) async fn list_cast_streams(
    State(state): State<AppState>,
    principal: Principal,
) -> ControlResult<Json<Vec<CastStreamDoc>>> {
    principal.role.require(Action::Read)?;
    crate::cast_streams::lifecycle::sweep_now(&state);
    Ok(Json(
        state
            .cast_streams
            .list()
            .into_iter()
            .filter(|v| may_see(&principal, &v.owner))
            .map(|v| stream_doc(&state, v, None))
            .collect(),
    ))
}

/// `GET /api/v1/cast/streams/{id}` — one stream with its readiness and the
/// receiver's last report; `path` only for the owner.
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        get,
        path = "/api/v1/cast/streams/{id}",
        tag = "cast",
        params(("id" = String, Path, description = "Cast stream id")),
        responses(
            (status = 200, description = "The stream (`path` only for its owner).", body = CastStreamDoc),
            (status = 401, description = "Missing or invalid credentials.", body = crate::problem::Problem),
            (status = 404, description = "No such stream, it expired, or it is another principal's; `cast-stream-revoked` (owner or Admin only) when the server revoked its token because its output was taken to a feed the owner may not read, or the owner can no longer be resolved (`detail` says which).", body = crate::problem::Problem),
        ),
    )
)]
pub(crate) async fn get_cast_stream(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
) -> ControlResult<Response> {
    principal.role.require(Action::Read)?;
    crate::cast_streams::lifecycle::sweep_now(&state);
    let Some((view, token)) = state.cast_streams.get(&id) else {
        // A stream the server revoked tells its owner (or an Admin) why.
        if let Some((owner, reason)) = state.cast_streams.revoked(&id) {
            if may_see(&principal, &owner) {
                return Ok(cast_problem(404, "cast-stream-revoked", reason));
            }
        }
        return Err(not_found(&id));
    };
    if !may_see(&principal, &view.owner) {
        return Err(not_found(&id));
    }
    let owner = view.owner == principal.key_id;
    Ok(Json(stream_doc(&state, view, owner.then_some(token.as_str()))).into_response())
}

/// `DELETE /api/v1/cast/streams/{id}` — revoke the token at once (owner or
/// Admin; role: write).
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        delete,
        path = "/api/v1/cast/streams/{id}",
        tag = "cast",
        params(("id" = String, Path, description = "Cast stream id")),
        responses(
            (status = 204, description = "Revoked: the next media request with its token is 404."),
            (status = 401, description = "Missing or invalid credentials.", body = crate::problem::Problem),
            (status = 403, description = "The role cannot write.", body = crate::problem::Problem),
            (status = 404, description = "No such stream, it expired, or it is another principal's.", body = crate::problem::Problem),
        ),
    )
)]
pub(crate) async fn delete_cast_stream(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
) -> ControlResult<Response> {
    principal.role.require(Action::Write)?;
    crate::cast_streams::lifecycle::sweep_now(&state);
    let visible = state
        .cast_streams
        .get(&id)
        .is_some_and(|(view, _)| may_see(&principal, &view.owner));
    if !visible {
        return Err(not_found(&id));
    }
    let Some(view) = state.cast_streams.remove(&id) else {
        return Err(not_found(&id));
    };
    state.audit(
        &principal.key_id,
        crate::audit::AuditAction::Delete,
        "cast_stream",
        &view.id,
        Some(serde_json::json!({ "output": view.output })),
    );
    crate::cast_streams::lifecycle::sweep_now(&state);
    // A server-side cast session that played this stream ends with it.
    crate::routes::cast_sessions::reap_streamless_sessions(&state);
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// A usable cast output: (status, API id).
type Candidate = (crate::cast_engine::CastOutputStatus, String);

/// The cast outputs of the run this principal may use (both axes), in
/// configured order.
fn candidates(state: &AppState, principal: &Principal) -> Vec<Candidate> {
    let outputs = state
        .cast_engine
        .as_ref()
        .map(|e| e.outputs())
        .unwrap_or_default();
    outputs
        .into_iter()
        .filter_map(|status| {
            let id = api_id(state, &status.id)?;
            crate::routes::output_routing::authorize_output_end(principal, &id)
                .is_ok()
                .then_some((status, id))
        })
        .collect()
}

/// Where a new stream goes.
enum Choice {
    /// The output already shows the feed: no take.
    Shows(Candidate),
    /// A free output that must be taken to the feed.
    Take(Candidate),
}

/// The DNS-SD model is only a resolution hint, never a dial target or an
/// authorization. Match a visible, unexpired endpoint including its port.
/// Both Hub models top out at 720p (developers.google.com/cast/docs/media).
pub(super) fn requires_720p_ceiling(
    state: &AppState,
    principal: &Principal,
    address: &str,
) -> bool {
    use crate::devices::discovery::DiscoveryDriverKind;
    let Some((host, port)) = crate::devices::cast::media::split_authority(address) else {
        return false;
    };
    let Ok(ip) = host.parse::<std::net::IpAddr>() else {
        return false;
    };
    let endpoint = std::net::SocketAddr::new(ip, port);
    crate::routes::discovery::visible_discovery_rows(principal, state.discovery.snapshot())
        .iter()
        .any(|row| {
            row.driver_kind == DiscoveryDriverKind::Cast
                && row
                    .endpoints
                    .iter()
                    .any(|e| e.address.parse().ok() == Some(endpoint))
                && model_requires_720p(row)
        })
}

/// Whether the row advertises a model that plays at most 1280 × 720.
pub(super) fn model_requires_720p(row: &crate::devices::discovery::DiscoveredService) -> bool {
    row.txt.iter().any(|t| {
        t.key.eq_ignore_ascii_case("md")
            && [
                "Google Nest Hub",
                "Google Nest Hub Max",
                "Nest Hub",
                "Nest Hub Max",
                "Google Home Hub",
            ]
            .iter()
            .any(|model| t.value.trim().eq_ignore_ascii_case(model))
    })
}

/// A picture size, `(width, height)`.
type Size = (u32, u32);

/// A feed whose size is not known: larger than any output, so the largest
/// output wins. It is never guessed low.
const UNKNOWN_SIZE: Size = (16 << 16, 9 << 16);

/// The feed's own picture size: a layout's canvas, a source's probed size
/// (its largest video), else the running canvas. A side of zero means "not
/// known"; so does a probe in which any video has no size yet.
fn feed_size(
    state: &AppState,
    feed: &RoutedFeed,
    layout: Option<&crate::output_routing::LayoutBody>,
) -> Size {
    let known = |(w, h): &Size| *w > 0 && *h > 0;
    let probed = || {
        let RoutedFeed::Source(id) = feed else {
            return None;
        };
        let latest = state.engine.state.latest()?;
        let streams = crate::routes::inputs::inventory_from_snapshot(&latest.to_json(), id).ok()?;
        let sizes: Vec<Size> = streams
            .video()
            .filter_map(|v| v.detail.video_geometry())
            .collect();
        let largest = sizes.iter().max_by_key(|size| area(**size)).copied();
        largest.filter(|_| sizes.iter().all(known))
    };
    layout
        .map(|body| (body.0.layout.canvas.width, body.0.layout.canvas.height))
        .filter(known)
        .or_else(probed)
        .or_else(|| {
            let canvas = state.running_canvas.as_ref();
            canvas.map(|c| (c.width, c.height)).filter(known)
        })
        .unwrap_or(UNKNOWN_SIZE)
}

fn area((width, height): Size) -> u64 {
    u64::from(width) * u64::from(height)
}

/// Compare two output sizes for a feed that is fitted into them whole: the
/// better one is `Less`. By the scale of the picture: not enlarged and as
/// large as possible, else enlarged as little as possible. At one scale the
/// smaller output is better (the rest would be bars).
fn compare_sizes(a: Size, b: Size, feed: Size) -> std::cmp::Ordering {
    // min(W / w, H / h) as a fraction. Outputs are far below 2^16 a side.
    let scale = |(width, height): Size| {
        let (w, h) = (u64::from(feed.0), u64::from(feed.1));
        let (width, height) = (u64::from(width), u64::from(height));
        if width * h <= height * w {
            (width, w)
        } else {
            (height, h)
        }
    };
    let (sa, sb) = (scale(a), scale(b));
    let enlarges = |(num, den): (u64, u64)| num > den;
    let by_scale = (sa.0 * sb.1).cmp(&(sb.0 * sa.1));
    enlarges(sa)
        .cmp(&enlarges(sb))
        .then(if enlarges(sa) {
            by_scale
        } else {
            by_scale.reverse()
        })
        .then(area(a).cmp(&area(b)))
}

/// What the refusals of one start rule out for its next choice.
#[derive(Default)]
struct RuledOut {
    /// Outputs (config ids) already tried.
    tried: Vec<String>,
    /// Sizes for which no take can get an encoder.
    sizes: Vec<Size>,
    /// No take at all: only an output that shows the feed.
    takes: bool,
}

/// The output choice of design §3, from the state now, and the best size. The
/// size comes first, from the display's limit and the feed's own size only:
/// casts that already play have no part in it. Inside one size: an output that
/// shows the feed and has streams, a free one that shows it, a free one to
/// take. Another size is chosen when no output of the best size can be used;
/// with none at all the answer is `cast-capacity`.
fn choose(
    state: &AppState,
    principal: &Principal,
    feed: &RoutedFeed,
    feed_size: Size,
    limit_to_720p: bool,
    ruled_out: &RuledOut,
) -> Result<(Choice, Size), Box<Response>> {
    let mut usable: Vec<Candidate> = candidates(state, principal)
        .into_iter()
        .filter(|(s, _)| s.last_error.is_none())
        .collect();
    if usable.is_empty() {
        return Err(Box::new(unavailable(
            "No cast output can be used: add an output with kind = \"cast\" (or check that the engine is running)",
        )));
    }
    let all = usable.clone();
    if limit_to_720p {
        usable.retain(|(s, _)| (1..=1280).contains(&s.width) && (1..=720).contains(&s.height));
    }
    let size = |c: &Candidate| (c.0.width, c.0.height);
    usable
        .sort_by(|a, b| compare_sizes(size(a), size(b), feed_size).then(a.0.width.cmp(&b.0.width)));
    let Some(best) = usable.first().map(size) else {
        return Err(Box::new(unavailable(
            "This display requires a Cast output at 1280x720 or below",
        )));
    };
    let slots = state.cast_streams.slots();
    let free = |s: &crate::cast_engine::CastOutputStatus| {
        slots
            .iter()
            .all(|slot| slot.config_id != s.id || slot.streams == 0)
    };
    // How an output can be used now, if at all: the lower, the better.
    let used = |c: &Candidate| {
        let s = &c.0;
        if ruled_out.tried.contains(&s.id) {
            return None;
        }
        let shows = crate::cast_streams::lifecycle::live_feed(state, &s.id).as_ref() == Some(feed);
        let casts = slots
            .iter()
            .any(|slot| slot.config_id == s.id && slot.streams > 0 && slot.feed == *feed);
        match (shows, free(s)) {
            (true, false) if casts => Some(0_u8),
            (true, true) => Some(1),
            (false, true) if !ruled_out.takes && !ruled_out.sizes.contains(&size(c)) => Some(2),
            _ => None,
        }
    };
    let mut chosen: Option<(u8, Candidate)> = None;
    for candidate in usable {
        // Sorted by size: a worse size never replaces a better one.
        if chosen
            .as_ref()
            .is_some_and(|(_, c)| size(c) != size(&candidate))
        {
            break;
        }
        if let Some(way) = used(&candidate) {
            if chosen.as_ref().is_none_or(|(best, _)| way < *best) {
                chosen = Some((way, candidate));
            }
        }
    }
    if let Some((way, candidate)) = chosen {
        let choice = if way < 2 {
            Choice::Shows(candidate)
        } else {
            Choice::Take(candidate)
        };
        return Ok((choice, best));
    }
    // A free output that this display cannot play is not "in use".
    Err(Box::new(cast_problem(
        409,
        "cast-capacity",
        if all.iter().any(|(s, _)| free(s)) {
            "This display plays 1280x720 at most, and every cast output of that size is in use: \
             stop the cast on it or add another 1280x720 cast output"
        } else {
            "Every cast output is in use: add a cast output or stop a cast"
        },
    )))
}

/// What a refusal says about the other outputs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Next {
    /// Final: no output may be used.
    Stop,
    /// Only this output is the problem.
    Any,
    /// Another take at this size needs the same encoder.
    OtherSize,
    /// Only the take is the problem: an output that shows the feed needs none.
    ShowsOnly,
}

/// The reason a response carries, as the client reads it (`cast-capacity`).
fn refusal_reason(response: &Response) -> &str {
    response
        .extensions()
        .get::<crate::problem::ProblemType>()
        .map_or("unknown", |kind| kind.0.trim_start_matches("/problems/"))
}

/// The class of every reason `POST /cast/streams` documents.
fn after_refusal(reason: &str) -> Next {
    match reason {
        // A missing or lost grant, or a feed that does not exist.
        "forbidden"
        | "not-found"
        | "unknown-feed"
        | "layout-not-admissible"
        | "validation"
        | "too-many-requests" => Next::Stop,
        // This output's own error, claim, feed or kind.
        "cast-unavailable" | "cast-capacity" | "cast-feed-changed" | "output-kind-unroutable" => {
            Next::Any
        }
        // The encoder of this size.
        "cast-no-encoder"
        | "refused-capacity"
        | "refused-encoder-not-ready"
        | "refused-format-mismatch" => Next::OtherSize,
        // `switcher-required`, `clean-unavailable-with-dsk`, `aux-capacity`,
        // `routing-unavailable`, `refused-feed-not-fresh`, `refused-unroutable`,
        // `superseded` and `engine-busy`; and whatever a take may answer later.
        _ => Next::ShowsOnly,
    }
}

/// Open the stream on the best output that can be used. After a refusal it
/// chooses again from the state at that moment. The first refusal is the
/// answer when no output can be used.
async fn open_best(
    state: &AppState,
    principal: &Principal,
    origin: crate::cast_streams::AuthOrigin,
    feed: RoutedFeed,
    layout: Option<crate::output_routing::LayoutBody>,
    start: &mut Start<'_>,
) -> ControlResult<Result<Minted, Response>> {
    use crate::cast_streams::lifecycle::{LAST_TAKE_GRACE, TAKE_WAIT};
    let started = std::time::Instant::now();
    // A second take must fit in the time one start may use.
    let budget = (start.feed_wait + LAST_TAKE_GRACE).max(TAKE_WAIT * 2);
    let feed_size = feed_size(state, &feed, layout.as_ref());
    let mut ruled_out = RuledOut::default();
    let mut refused: Option<Response> = None;
    loop {
        ruled_out.takes |= started.elapsed() + TAKE_WAIT > budget;
        // Nothing is awaited from here to the claim: a take is only sent to an
        // output that is free now.
        let limit = start.limit_to_720p;
        let (choice, wanted) = match choose(state, principal, &feed, feed_size, limit, &ruled_out) {
            Ok(found) => found,
            Err(none) => return Ok(Err(refused.unwrap_or(*none))),
        };
        let (Choice::Shows((status, output)) | Choice::Take((status, output))) = &choice;
        let (id, output) = (status.id.clone(), output.clone());
        let given = (status.width, status.height);
        start.output.get_or_insert_with(|| output.clone());
        let opened = open_stream(
            state,
            principal,
            origin,
            choice,
            feed.clone(),
            layout.clone(),
            start.feed_wait.saturating_sub(started.elapsed()),
        )
        .await?;
        let response = match opened {
            Ok(minted) => {
                if given != wanted {
                    let reason = refused.as_ref().map_or("busy", refusal_reason);
                    tracing::info!(
                        output = %output,
                        feed = %feed.bus_name(),
                        wanted = %format_args!("{}x{}", wanted.0, wanted.1),
                        given = %format_args!("{}x{}", given.0, given.1),
                        reason,
                        "cast: not the best size"
                    );
                }
                return Ok(Ok(minted));
            }
            Err(response) => response,
        };
        match after_refusal(refusal_reason(&response)) {
            Next::Stop => return Ok(Err(response)),
            Next::Any => {}
            Next::OtherSize => ruled_out.sizes.push(given),
            Next::ShowsOnly => ruled_out.takes = true,
        }
        ruled_out.tried.push(id);
        refused.get_or_insert(response);
    }
}

/// The take-time admission of a cast take (the take route's plan gate, with
/// an encoder refusal named `cast-no-encoder`).
fn cast_plan_gate(
    state: &AppState,
    principal: &Principal,
    config_id: &str,
    feed: &RoutedFeed,
) -> Option<Response> {
    use crate::output_routing::PlanRefusal;
    use crate::routes::output_routing::{
        aux_capacity_text, capacity_text, refusal_problem, routing_unavailable, unroutable_kind,
        CLEAN_UNAVAILABLE_WITH_DSK, CLEAN_WITH_DSK_TEXT,
    };
    let Some(control) = state.output_routing.as_ref() else {
        return Some(routing_unavailable());
    };
    match control.routing.plan(config_id, feed) {
        Err(PlanRefusal::SwitcherRequired) => Some(refusal_problem(
            409,
            "switcher-required",
            "Preview and Clean need a switcher (M/E) in this run".to_owned(),
        )),
        // ADR-0113 K2a: a cast of Clean is refused while a DSK is defined,
        // exactly as the take route refuses it.
        Err(PlanRefusal::CleanUnavailableWithDsk) => Some(refusal_problem(
            409,
            CLEAN_UNAVAILABLE_WITH_DSK,
            CLEAN_WITH_DSK_TEXT.to_owned(),
        )),
        Err(PlanRefusal::OutputKindUnroutable) => Some(unroutable_kind()),
        Err(PlanRefusal::AuxCapacity { active, max }) => Some(refusal_problem(
            409,
            "aux-capacity",
            aux_capacity_text(principal, active, max),
        )),
        Ok(cost) if !cost.fits() => Some(cast_problem(
            409,
            "cast-no-encoder",
            capacity_text(principal),
        )),
        Err(PlanRefusal::AudioUnsupported) | Ok(_) => None,
    }
}

/// The feed a request resolves to, authorized: `(feed, layout read)`.
async fn authorized_feed(
    state: &AppState,
    principal: &Principal,
    feed: &VideoFeed,
) -> ControlResult<Option<crate::routes::output_routing::LayoutRead>> {
    let layout =
        crate::routes::output_routing::read_feed_layout(state, principal, Some(feed)).await?;
    crate::routes::output_routing::authorize_video_feed(principal, feed, layout.as_ref())?;
    // Never re-resolve an older live owner as a new cast selection. Keep
    // cell minting closed until activation can pin the observed binding.
    if matches!(feed, VideoFeed::Cell(_)) {
        return Err(ControlError::Forbidden(
            "unsupported cast feed kind".to_owned(),
        ));
    }
    Ok(layout)
}

/// `POST /api/v1/cast/streams` — mint a cast stream token (role: write; no
/// `Idempotency-Key`). `output` uses that cast output as it is (the caller
/// must be authorized for the output on both axes AND for the feed it
/// shows); `feed` picks the best size for the feed (never enlarged when that
/// can be avoided), then an output already showing it, else takes a free one
/// to it (operation `cast:<uuid>`, never persisted); neither = Program.
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        post,
        path = "/api/v1/cast/streams",
        tag = "cast",
        request_body = CreateCastStream,
        responses(
            (status = 201, description = "Created; `path` carries the token (shown only here and in the owner's GET).", body = CastStreamDoc),
            (status = 401, description = "Missing or invalid credentials.", body = crate::problem::Problem),
            (status = 403, description = "The role cannot write, or the caller may not read the output (object AND output axis) or the feed (a layout: its whole source closure), or a feed the output was taken to while the stream was being created.", body = crate::problem::Problem),
            (status = 404, description = "Unknown output.", body = crate::problem::Problem),
            (status = 409, description = "`cast-unavailable` (no usable cast output, the engine is not running, or the output's own error), `cast-capacity` (every cast output in use, or 32 streams / 8 for this caller), `cast-no-encoder` (no free encoder session for the take), `cast-feed-changed` (the output's feed kept changing while the stream was being created: retry), or a routing refusal of the take passed through (`switcher-required`, `aux-capacity`, `output-kind-unroutable`, `routing-unavailable`, `refused-*`; `refused-feed-not-fresh`: the feed had no picture for about 10 s).", body = crate::problem::Problem),
            (status = 422, description = "`unknown-feed` / `layout-not-admissible`, or a malformed body.", body = crate::problem::Problem),
            (status = 429, description = "Over 4 creations in a burst, then 1/s, per principal; see Retry-After.", body = crate::problem::Problem),
            (status = 503, description = "`engine-busy`: the take could not be enqueued or did not settle in time (at most 12 s).", body = crate::problem::Problem),
        ),
    )
)]
pub(crate) async fn create_cast_stream(
    State(state): State<AppState>,
    crate::routes::Authenticated(principal, origin): crate::routes::Authenticated,
    body: Option<Json<CreateCastStream>>,
) -> ControlResult<Response> {
    principal.role.require(Action::Write)?;
    let req = body.map(|Json(b)| b).unwrap_or_default();
    Ok(
        match mint_stream(
            &state,
            &principal,
            origin,
            &req,
            false,
            None,
            state.cast_streams.feed_wait(),
        )
        .await?
        {
            Ok(minted) => {
                let doc = stream_doc(&state, minted.view, Some(&minted.token));
                (StatusCode::CREATED, Json(doc)).into_response()
            }
            Err(refused) => refused,
        },
    )
}

/// A stream just created: its view and its token (secret).
pub(crate) struct Minted {
    /// The stream (no token).
    pub view: StreamView,
    /// The plaintext token (for the owner, or the session that owns it).
    pub token: String,
}

/// Create a cast stream for `principal` exactly as `POST /cast/streams`
/// does (authorization of both ends, limiter, feed choice, take, activate,
/// audit). `display` is where the stream will play, when known; `feed_wait`
/// is how long to wait for a feed without a picture. `Ok(Err(response))` is a
/// refusal to answer as it is; the owner of the stream is `principal`,
/// authenticated by `origin` (ABUSE-3). Every refusal is logged once.
pub(crate) async fn mint_stream(
    state: &AppState,
    principal: &Principal,
    origin: crate::cast_streams::AuthOrigin,
    req: &CreateCastStream,
    limit_to_720p: bool,
    display: Option<Display<'_>>,
    feed_wait: std::time::Duration,
) -> ControlResult<Result<Minted, Response>> {
    let started = std::time::Instant::now();
    let mut start = Start {
        limit_to_720p,
        display,
        feed_wait,
        output: None,
        feed: None,
    };
    let refused = match mint(state, principal, origin, req, &mut start).await {
        Ok(Ok(minted)) => return Ok(Ok(minted)),
        Ok(Err(response)) => response,
        Err(error) => error.into_response(),
    };
    let outcome = refusal_reason(&refused);
    tracing::warn!(
        output = start.output.as_deref().unwrap_or("-"),
        feed = start.feed.as_deref().unwrap_or("-"),
        outcome,
        waited_ms = started.elapsed().as_millis(),
        "cast: start refused"
    );
    Ok(Err(refused))
}

/// One stream creation: how to choose and wait, and what it resolved so far
/// (only names the server knows, for the log: never the request's text).
struct Start<'a> {
    limit_to_720p: bool,
    display: Option<Display<'a>>,
    feed_wait: std::time::Duration,
    output: Option<String>,
    feed: Option<String>,
}

/// [`mint_stream`] without the log.
async fn mint(
    state: &AppState,
    principal: &Principal,
    origin: crate::cast_streams::AuthOrigin,
    req: &CreateCastStream,
    start: &mut Start<'_>,
) -> ControlResult<Result<Minted, Response>> {
    let state = state.clone();
    let principal = principal.clone();
    crate::cast_streams::lifecycle::sweep_now(&state);
    // Authorization of both ends before any existence answer (as the take).
    let chosen_output = match &req.output {
        Some(output) => {
            crate::routes::output_routing::authorize_output_end(&principal, output)?;
            Some(output.clone())
        }
        None => None,
    };
    let wanted = match (&req.feed, &chosen_output) {
        (Some(feed), _) => Some(feed.clone()),
        (None, None) => Some(VideoFeed::PROGRAM),
        (None, Some(_)) => None,
    };
    let layout = match &wanted {
        Some(feed) => authorized_feed(&state, &principal, feed).await?,
        None => None,
    };
    if let Err(retry) = state.cast_streams.admit_create(&principal.key_id) {
        return Ok(Err(crate::routes::output_routing::too_many(retry)));
    }
    if state.cast_engine.is_none() {
        return Ok(Err(unavailable("The engine is not running a cast output")));
    }
    let (choice, feed, layout_body) = if let Some(output) = chosen_output {
        match by_output(&state, &principal, &output, wanted.as_ref(), layout, start).await? {
            Ok(found) => found,
            Err(response) => return Ok(Err(response)),
        }
    } else {
        {
            let feed = wanted.unwrap_or(VideoFeed::PROGRAM);
            let (routed, body) = match crate::routes::output_routing::resolve_feed(
                &state,
                &principal,
                &feed,
                layout.as_ref(),
            )? {
                Ok(found) => found,
                Err((status, kind, detail)) => {
                    return Ok(Err(crate::routes::output_routing::refusal_problem(
                        status, kind, detail,
                    )))
                }
            };
            start.feed = Some(routed.bus_name());
            make_room(&state, &principal, start.display).await;
            return open_best(&state, &principal, origin, routed, body, start).await;
        }
    };
    open_stream(
        &state,
        &principal,
        origin,
        choice,
        feed,
        layout_body,
        start.feed_wait,
    )
    .await
}

/// Where a new stream will play: `(receiver id, address)`.
pub(crate) type Display<'a> = (Option<&'a str>, &'a str);

/// An ended session on this display gives its output up before one is chosen,
/// but only to a request that is authorized, admitted and names a real feed.
async fn make_room(state: &AppState, principal: &Principal, display: Option<Display<'_>>) {
    if let Some(display) = display {
        crate::routes::cast_sessions::clear_ended(state, principal, display, None).await;
    }
}

type Opened = (
    Choice,
    RoutedFeed,
    Option<crate::output_routing::LayoutBody>,
);

/// The `output` form: that cast output, showing `wanted` (taken to it when
/// free) or, without a feed, what it shows now (authorized like a feed).
async fn by_output(
    state: &AppState,
    principal: &Principal,
    output: &str,
    wanted: Option<&VideoFeed>,
    layout: Option<crate::routes::output_routing::LayoutRead>,
    start: &mut Start<'_>,
) -> ControlResult<Result<Opened, Response>> {
    let Some(candidate) = candidates(state, principal)
        .into_iter()
        .find(|(_, id)| id == output)
    else {
        return Err(ControlError::NotFound {
            kind: "cast output",
            id: output.to_owned(),
        });
    };
    start.output = Some(candidate.1.clone());
    if let Some(error) = &candidate.0.last_error {
        return Ok(Err(unavailable(error.clone())));
    }
    let shows = crate::cast_streams::lifecycle::live_feed(state, &candidate.0.id);
    let (feed, layout) = if let Some(feed) = wanted {
        (feed.clone(), layout)
    } else {
        {
            let Some(current) = shows.clone() else {
                return Ok(Err(unavailable(
                    "The cast output has not reported what it shows yet; try again",
                )));
            };
            let feed = current.video_feed();
            let layout = authorized_feed(state, principal, &feed).await?;
            (feed, layout)
        }
    };
    let (routed, body) = match crate::routes::output_routing::resolve_feed(
        state,
        principal,
        &feed,
        layout.as_ref(),
    )? {
        Ok(found) => found,
        Err((status, kind, detail)) => {
            return Ok(Err(crate::routes::output_routing::refusal_problem(
                status, kind, detail,
            )))
        }
    };
    start.feed = Some(routed.bus_name());
    make_room(state, principal, start.display).await;
    if shows.as_ref() == Some(&routed) {
        return Ok(Ok((Choice::Shows(candidate), routed, body)));
    }
    let busy = state
        .cast_streams
        .slots()
        .iter()
        .any(|s| s.config_id == candidate.0.id && s.streams > 0);
    if busy {
        return Ok(Err(cast_problem(
            409,
            "cast-capacity",
            "This cast output is casting another feed: choose another cast output or stop that cast",
        )));
    }
    Ok(Ok((Choice::Take(candidate), routed, body)))
}

fn engine_refused(error: &crate::cast_engine::CastEngineError) -> Response {
    unavailable(error.to_string())
}

/// ABUSE-1: arm the token at the output's authorization generation, for
/// everything the output may carry now; a feed change that raced this
/// creation re-checks, and an owner who may not read it gets no token
/// (`403`; `409 cast-feed-changed` when the output kept changing). On a
/// refusal the claim is undone.
fn arm_or_release(
    state: &AppState,
    claim: &crate::cast_streams::Claim,
    config_id: &str,
    take: bool,
) -> Option<Response> {
    let forbidden = crate::cast_streams::reauth::arm_stream(state, &claim.id, config_id).err()?;
    if take {
        state.cast_streams.remove(&claim.id);
    } else {
        state.cast_streams.release_claim(&claim.id, claim.first);
    }
    crate::cast_streams::lifecycle::sweep_now(state);
    Some(if forbidden {
        ControlError::Forbidden(
            "The cast output was taken to a feed this caller may not read".to_owned(),
        )
        .into_response()
    } else {
        cast_problem(
            409,
            "cast-feed-changed",
            "The cast output's feed changed while the stream was being created; try again",
        )
    })
}

/// The problem of a take the engine refused.
fn take_refused(feed: &RoutedFeed, outcome: &str) -> Response {
    let detail = if outcome == crate::cast_streams::lifecycle::FEED_NOT_FRESH {
        let what = match feed {
            RoutedFeed::Source(_) => "source",
            RoutedFeed::Layout(_) => "layout",
            _ => "feed",
        };
        format!("The {what} has no picture: check it, or try again in a few seconds")
    } else {
        format!("The engine refused the take onto the cast output ({outcome})")
    };
    cast_problem(409, &outcome.replace(':', "-"), detail)
}

/// The answer to a take that did not get the feed on the output.
fn take_problem(
    feed: &RoutedFeed,
    result: crate::cast_streams::lifecycle::TakeResult,
) -> Option<Response> {
    use crate::cast_streams::lifecycle::TakeResult;
    match result {
        TakeResult::Applied | TakeResult::AlreadyShown => None,
        TakeResult::Refused(outcome) => Some(take_refused(feed, &outcome)),
        TakeResult::Forbidden => Some(
            ControlError::Forbidden(
                "not authorized for this feed or cast output any more".to_owned(),
            )
            .into_response(),
        ),
        TakeResult::TimedOut => Some(ControlError::EngineBusy.into_response()),
        TakeResult::NotEnqueued(crate::output_routing::TakeSubmitError::Busy) => {
            Some(ControlError::EngineBusy.into_response())
        }
        TakeResult::NotEnqueued(crate::output_routing::TakeSubmitError::Unroutable) => {
            Some(crate::routes::output_routing::unroutable_kind())
        }
    }
}

/// A claim whose take is in flight. Dropped before it is settled (the request
/// was cancelled or its client went away), it ends the claim like a refused
/// take does.
struct TakingClaim<'a> {
    state: &'a AppState,
    id: &'a str,
    settled: bool,
}

impl TakingClaim<'_> {
    /// A take that may still land: let the output linger and be taken back
    /// to Program like any ended cast.
    fn end(&self) {
        self.state.cast_streams.remove(self.id);
        crate::cast_streams::lifecycle::sweep_now(self.state);
    }
}

impl Drop for TakingClaim<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.end();
        }
    }
}

/// Claim, prepare the output (take + activate) and answer `201`.
async fn open_stream(
    state: &AppState,
    principal: &Principal,
    origin: crate::cast_streams::AuthOrigin,
    choice: Choice,
    feed: RoutedFeed,
    layout: Option<crate::output_routing::LayoutBody>,
    feed_wait: std::time::Duration,
) -> ControlResult<Result<Minted, Response>> {
    use crate::cast_streams::lifecycle::{take_when_fresh, TakeResult};
    use crate::cast_streams::ClaimError;
    let (take, (status, output)) = match choice {
        Choice::Shows(c) => (false, c),
        Choice::Take(c) => (true, c),
    };
    if take {
        if let Some(refused) = cast_plan_gate(state, principal, &status.id, &feed) {
            return Ok(Err(refused));
        }
    }
    let claim = match state
        .cast_streams
        .claim(&principal.key_id, &output, &status.id, &feed, take)
    {
        Ok(claim) => claim,
        Err(ClaimError::Capacity | ClaimError::PrincipalCapacity | ClaimError::Taken) => {
            return Ok(Err(cast_problem(
                409,
                "cast-capacity",
                "Too many casts: stop a cast and try again",
            )))
        }
    };
    state
        .cast_streams
        .bind_principal(&claim.id, principal.clone(), origin);
    let engine = state.cast_engine.clone();
    let Some(engine) = engine else {
        state.cast_streams.release_claim(&claim.id, claim.first);
        return Ok(Err(unavailable("The engine is not running a cast output")));
    };
    if take {
        let mut taking = TakingClaim {
            state,
            id: &claim.id,
            settled: false,
        };
        let key = &principal.key_id;
        let result =
            take_when_fresh(state, &claim.id, &status.id, &feed, layout, key, feed_wait).await;
        taking.settled = true;
        // Anything enqueued may have moved (or still move) the output.
        let enqueued = !matches!(result, TakeResult::NotEnqueued(_));
        let landed = result == TakeResult::Applied;
        let refused = take_problem(&feed, result);
        if let Some(response) = refused {
            if enqueued {
                taking.end();
            } else {
                state.cast_streams.release_claim(&claim.id, claim.first);
                crate::cast_streams::lifecycle::sweep_now(state);
            }
            return Ok(Err(response));
        }
        if landed {
            state.cast_streams.mark_moved(&status.id, &feed, true);
        }
    }
    // Pre-roll only when no take was needed: the buffered packets are the
    // picture the receiver asked for.
    if let Err(error) = engine.activate(&status.id, !take) {
        if take {
            // Moved already: linger, then back to Program.
            state.cast_streams.remove(&claim.id);
        } else {
            state.cast_streams.release_claim(&claim.id, claim.first);
        }
        crate::cast_streams::lifecycle::sweep_now(state);
        return Ok(Err(engine_refused(&error)));
    }
    if let Some(refused) = arm_or_release(state, &claim, &status.id, take) {
        return Ok(Err(refused));
    }
    state.audit(
        &principal.key_id,
        crate::audit::AuditAction::Create,
        "cast_stream",
        &claim.id,
        Some(serde_json::json!({
            "output": output,
            "feed": feed.bus_name(),
            "take": take,
        })),
    );
    let Some((view, token)) = state.cast_streams.get(&claim.id) else {
        return Ok(Err(unavailable("The cast stream ended before it started")));
    };
    Ok(Ok(Minted { view, token }))
}

#[cfg(test)]
mod tests {
    use super::{compare_sizes, Size, UNKNOWN_SIZE};

    /// The picture is fitted whole: the scale decides, then the smaller frame.
    #[test]
    fn the_best_size_is_the_largest_that_does_not_enlarge() {
        const HD: Size = (1280, 720);
        const FULL: Size = (1920, 1080);
        const TALL: Size = (1920, 1200);
        for (feed, order) in [
            (FULL, [FULL, TALL, HD]),
            // Shown 1:1 with bars at the sides, not enlarged; the taller
            // output would enlarge it.
            ((1440, 1080), [FULL, HD, TALL]),
            (HD, [HD, FULL, TALL]),
            ((720, 576), [HD, FULL, TALL]),
            ((3840, 2160), [FULL, TALL, HD]),
            (UNKNOWN_SIZE, [FULL, TALL, HD]),
        ] {
            let mut sizes = [HD, TALL, FULL];
            sizes.sort_by(|a, b| compare_sizes(*a, *b, feed));
            assert_eq!(sizes, order, "{feed:?}");
        }
    }
}
