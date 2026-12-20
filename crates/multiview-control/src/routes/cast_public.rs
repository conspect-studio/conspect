//! The public cast surface (ADR-0111, design §3/§4), outside `/api/v1` and
//! merged into every listener's router beside `/iptv`, so the per-IP rate
//! limit and the concurrency cap apply and the SPA fallback never answers:
//!
//! * `GET|HEAD|OPTIONS /cast/{token}/{file}`: one cast output's HLS files
//!   behind a stream token. An unknown, expired or revoked token, a file
//!   name off the allow-list, or a file outside the output's directory all
//!   answer the SAME `404` (no oracle).
//! * `POST /cast/{token}/report`: the receiver's state report.
//! * `POST /cast/{token}/ladder`: the receiver's capability probe and the
//!   engine's transport offer and clock pair (ADR-0114 decision 3).
//! * `/cast/receiver/` (+ `index.html`, `probe.js`, `ladder.js`, `moq.js`, `rtc.js`, `receiver.js`,
//!   `receiver.css`): the
//!   custom Web Receiver, embedded, under a strict CSP. These static routes
//!   win over the token route.
//!
//! Media is served only for a token armed at its output's CURRENT
//! authorization generation (ABUSE-1, `cast_streams::reauth`), checked
//! before the file is resolved AND again after it is open, before any byte
//! of the response is released. Every token route admits through the ONE
//! shared check, [`crate::cast_streams::reauth::admit`] (ADR-0114 5.1).
//!
//! The token is a path segment: it is never logged by this crate (no layer
//! here records request paths), never audited and never published.

use axum::body::Body;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;

use crate::cast_streams::ladder::{parse_request, LadderRequest, MAX_LADDER_BYTES};
use crate::cast_streams::token::file_allowed;
use crate::cast_streams::{LadderError, ReportError};
use crate::state::AppState;

/// The receiver page's Content-Security-Policy (measured with the real CAF
/// SDK: 0 violations; `receiver-work/REPORT.md`).
pub const RECEIVER_CSP: &str = "default-src 'none'; script-src 'self' https://www.gstatic.com https://ajax.googleapis.com; style-src 'self' 'unsafe-inline'; img-src 'self' data:; media-src 'self' https: blob:; connect-src 'self' https: ws://localhost:8008; font-src 'self' https://fonts.gstatic.com; worker-src blob:";

const INDEX_HTML: &str = include_str!("../cast_receiver/index.html");
const RECEIVER_JS: &str = include_str!("../cast_receiver/receiver.js");
const PROBE_JS: &str = include_str!("../cast_receiver/probe.js");
const LADDER_JS: &str = include_str!("../cast_receiver/ladder.js");
const MOQ_JS: &str = include_str!("../cast_receiver/moq.js");
const MOQ_VENDOR_JS: &str = include_str!("../cast_receiver/moq-vendor.js");
const RTC_JS: &str = include_str!("../cast_receiver/rtc.js");
const RECEIVER_CSS: &str = include_str!("../cast_receiver/receiver.css");

const MEDIA_METHODS: HeaderValue = HeaderValue::from_static("GET, HEAD, OPTIONS");
const REPORT_METHODS: HeaderValue = HeaderValue::from_static("POST, OPTIONS");
const WHEP_METHODS: HeaderValue = HeaderValue::from_static("POST, DELETE, OPTIONS");
const ALLOW_HEADERS: HeaderValue = HeaderValue::from_static("Range, Content-Type, Accept-Encoding");
const EXPOSE_HEADERS: HeaderValue = HeaderValue::from_static("Content-Length, Content-Range");
const MAX_AGE: HeaderValue = HeaderValue::from_static("86400");
/// The one body of every cast `404`.
pub const NOT_FOUND_BODY: &str = "not found\n";

/// The public cast routes.
pub fn public_router() -> Router<AppState> {
    Router::new()
        .route("/cast/receiver", get(receiver_redirect))
        .route("/cast/receiver/", get(receiver_index))
        .route("/cast/receiver/index.html", get(receiver_index))
        .route("/cast/receiver/receiver.js", get(receiver_js))
        .route("/cast/receiver/probe.js", get(probe_js))
        .route("/cast/receiver/ladder.js", get(ladder_js))
        .route("/cast/receiver/moq.js", get(moq_js))
        .route("/cast/receiver/moq-vendor.js", get(moq_vendor_js))
        .route("/cast/receiver/rtc.js", get(rtc_js))
        .route("/cast/receiver/receiver.css", get(receiver_css))
        .route(
            "/cast/{token}/{file}",
            get(media)
                .options(preflight)
                .post(report)
                .delete(whep_delete),
        )
        // Anything else under `/cast/` is the same 404 (never the SPA
        // fallback's index page, never a different body).
        .route("/cast/", axum::routing::any(cast_other))
        .route("/cast/{token}", axum::routing::any(cast_other))
        .route("/cast/{token}/", axum::routing::any(cast_other))
        .route("/cast/{token}/{file}/{*rest}", axum::routing::any(cast_other))
}

async fn cast_other(headers: HeaderMap) -> Response {
    with_cors(not_found(), headers.get(header::ORIGIN))
}

fn not_found() -> Response {
    let mut response = (StatusCode::NOT_FOUND, NOT_FOUND_BODY).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn user_agent(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
}

/// The cache contract of every token route (ABUSE-2): `no-store`, so no
/// shared or private cache can answer for a token after it expired or was
/// revoked. Overrides the public-HLS tiers `serve_file` sets (playlists
/// `max-age=1`, media a year `immutable`); ordinary `/hls/` mounts keep them.
fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// The cast CORS contract on any response: reflect the Origin (any), always
/// `Vary: Origin`, expose the range headers.
fn with_cors(mut response: Response, origin: Option<&HeaderValue>) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    if let Some(origin) = origin {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
        headers.insert(header::ACCESS_CONTROL_EXPOSE_HEADERS, EXPOSE_HEADERS);
    }
    response
}

async fn preflight(
    State(state): State<AppState>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
) -> Response {
    // The shared token check (ADR-0114 5.1) on every token route, the
    // preflight included: a dead token gets the generic 404, never a 204.
    let admitted = path
        .as_ref()
        .is_ok_and(|Path((token, _))| crate::cast_streams::reauth::admit(&state, token).is_some());
    if !admitted {
        return with_cors(not_found(), headers.get(header::ORIGIN));
    }
    let file = path
        .as_ref()
        .map(|Path((_, file))| file.clone())
        .unwrap_or_default();
    let methods = match file.as_str() {
        "report" | "ladder" => REPORT_METHODS,
        "whep" => WHEP_METHODS,
        _ => MEDIA_METHODS,
    };
    let mut response = StatusCode::NO_CONTENT.into_response();
    let out = response.headers_mut();
    out.insert(header::ALLOW, methods.clone());
    if headers.contains_key(header::ORIGIN) {
        out.insert(header::ACCESS_CONTROL_ALLOW_METHODS, methods);
        out.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, ALLOW_HEADERS);
        out.insert(header::ACCESS_CONTROL_MAX_AGE, MAX_AGE);
    }
    with_cors(no_store(response), headers.get(header::ORIGIN))
}

/// The directory of the active cast output `config_id`, when `file` may be
/// served from it now: a file whose name carries a generation (segments,
/// init files, `.vtt`) only when that is the output's CURRENT generation
/// (#418 review ABUSE-HISTORY-R4: a stale file a best-effort purge left
/// behind, of a superseded activation or a failed packager, is never
/// served). Playlists carry none: they are always the current activation's.
/// A disabled output serves nothing (#418 review r7: files it could not
/// remove may be left in its directory).
fn output_dir(state: &AppState, config_id: &str, file: &str) -> Option<std::path::PathBuf> {
    let engine = state.cast_engine.as_ref()?;
    let output = engine
        .outputs()
        .into_iter()
        .find(|o| o.id == config_id && o.active && !o.disabled)?;
    current_generation_file(file, output.generation).then_some(output.dir)
}

/// Whether `file` may be served while the output's files are of
/// `generation`: a playlist always, a generation-carrying media file only
/// of that generation.
fn current_generation_file(file: &str, generation: u64) -> bool {
    let playlist = std::path::Path::new(file)
        .extension()
        .is_some_and(|e| e == "m3u8");
    playlist
        || multiview_output::hls::cast::packager_file_generation(file)
            .is_some_and(|g| g != 0 && g == generation)
}

async fn media(
    State(state): State<AppState>,
    method: Method,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
) -> Response {
    let origin = headers.get(header::ORIGIN).cloned();
    let response = no_store(serve_media(&state, method, &headers, path).await);
    with_cors(response, origin.as_ref())
}

async fn serve_media(
    state: &AppState,
    method: Method,
    headers: &HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
) -> Response {
    let Ok(Path((token, file))) = path else {
        return not_found();
    };
    // Token first (constant-time over every digest), then the file name, so
    // the work done does not depend on which one is wrong.
    // ABUSE-1: the fail-closed barrier inside the shared check. A feed the
    // engine moved the output to that its tokens were not authorized for (a
    // fallback whose outcome is not relayed yet) re-authorizes them NOW;
    // then only a token armed at the output's CURRENT generation is served.
    let admitted = crate::cast_streams::reauth::admit(state, &token);
    let (Some(admitted), true) = (admitted, file_allowed(&file)) else {
        return not_found();
    };
    let crate::cast_streams::Admitted {
        stream_id,
        config_id,
        ..
    } = admitted;
    let Some(dir) = output_dir(state, &config_id, &file) else {
        return not_found();
    };
    state.cast_streams.run_before_open().await;
    // `serve_file` returns once the file is OPEN (canonicalize + confine +
    // open + fstat awaited on the blocking pool); its body streams from that
    // open handle only. Every cast file is renamed into place whole
    // (`write_renamed` / `atomic_write`), so the bytes are fixed at open: a
    // later rename cannot change what this response sends.
    let response =
        multiview_output::hls::http::serve_file(dir, &file, method, headers.clone()).await;
    let status = response.status();
    if status == StatusCode::NOT_FOUND {
        return not_found();
    }
    // ABUSE-1, the request in flight: the authorization above was taken
    // BEFORE the awaits. A take or fallback may have revoked this owner and
    // published a feed it may not read meanwhile, so re-run the barrier and
    // re-check the token (live, armed at the output's CURRENT generation,
    // same stream on the same output) AFTER the file is open and BEFORE any
    // byte is released. On failure the open handle is dropped unread and
    // the answer is the generic 404.
    if !crate::cast_streams::reauth::admit(state, &token)
        .is_some_and(|again| again.stream_id == stream_id && again.config_id == config_id)
        || output_dir(state, &config_id, &file).is_none()
    {
        return not_found();
    }
    if status.is_success() || status == StatusCode::NOT_MODIFIED {
        let playlist = std::path::Path::new(&file)
            .extension()
            .is_some_and(|e| e == "m3u8");
        state
            .cast_streams
            .record_fetch(&stream_id, playlist, user_agent(headers));
    }
    response
}

async fn report(
    State(state): State<AppState>,
    peer: Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
    body: Body,
) -> Response {
    let origin = headers.get(header::ORIGIN).cloned();
    // Only the transport peer, never a caller-supplied forwarding header.
    let peer =
        peer.map(|axum::Extension(axum::extract::ConnectInfo(addr))| addr.ip().to_canonical());
    let response = no_store(take_report(&state, &headers, path, body, peer).await);
    with_cors(response, origin.as_ref())
}

async fn take_report(
    state: &AppState,
    headers: &HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
    body: Body,
    peer: Option<std::net::IpAddr>,
) -> Response {
    let Ok(Path((token, file))) = path else {
        return not_found();
    };
    let Some(admitted) = crate::cast_streams::reauth::admit(state, &token) else {
        return not_found();
    };
    if file == "ladder" {
        return take_ladder(state, headers, &token, body).await;
    }
    if file == "whep" {
        return take_whep(state, &token, &admitted, body).await;
    }
    if file != "report" {
        return not_found();
    }
    let limit = crate::cast_streams::MAX_REPORT_BYTES;
    let read = axum::body::to_bytes(body, limit).await;
    // The body was awaited: admit again before any answer that depends on it
    // (a revoke, an expiry or a fallback may have landed meanwhile).
    if !readmitted(state, &token, &admitted) {
        return not_found();
    }
    let Ok(bytes) = read else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let value: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(value @ serde_json::Value::Object(_)) => value,
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    match state.cast_streams.report_from(&token, value, peer) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(ReportError::TooSoon) => too_many(),
        Err(ReportError::Unknown) => not_found(),
    }
}

/// The shared check again after an `.await`: the same stream, on the same
/// output, still admitted.
fn readmitted(state: &AppState, token: &str, before: &crate::cast_streams::Admitted) -> bool {
    crate::cast_streams::reauth::admit(state, token).is_some_and(|again| {
        again.stream_id == before.stream_id && again.config_id == before.config_id
    })
}

/// Microseconds since the Unix epoch on the system wall clock.
fn unix_micros() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_micros()).unwrap_or(i64::MAX))
}

fn too_many() -> Response {
    let mut response = StatusCode::TOO_MANY_REQUESTS.into_response();
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    response
}

/// `POST /cast/<token>/ladder` (ADR-0114 decision 3), after the shared
/// token check: rate (before the body is read, so a bad call costs the
/// same), body at most 2 KiB, strict validation, then the answer. Only
/// control-plane state is touched: the registry (one short lock) and the
/// engine's epoch cell (a nanosecond read). No data-plane thread is reached.
async fn take_ladder(state: &AppState, headers: &HeaderMap, token: &str, body: Body) -> Response {
    // `t1`: when the request reached the engine (before the body is read).
    let t1 = unix_micros();
    let Some(admitted) = crate::cast_streams::reauth::admit(state, token) else {
        return not_found();
    };
    match state.cast_streams.admit_ladder(&admitted.stream_id) {
        Ok(()) => {}
        Err(LadderError::TooSoon) => return too_many(),
        Err(LadderError::Unknown) => return not_found(),
    }
    let read = axum::body::to_bytes(body, MAX_LADDER_BYTES).await;
    // The body was awaited: admit again (a revoke, an expiry or a take may
    // have landed meanwhile) BEFORE any answer that depends on the body, and
    // answer only for the same stream on the same output.
    if !readmitted(state, token, &admitted) {
        return not_found();
    }
    let again = admitted;
    let Ok(bytes) = read else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let request: LadderRequest = match parse_request(&bytes, state.cast_streams.now_ms()) {
        Ok(request) => request,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let clock = state
        .cast_engine
        .as_ref()
        .and_then(|engine| engine.clock(&again.config_id, t1.saturating_mul(1000)));
    let offered = if request.full {
        let failed = request.failed.as_ref().map(|f| f.rung.clone());
        if let Some(f) = request.failed.as_ref() {
            tracing::info!(
                stream = %again.stream_id,
                rung = %f.rung,
                stage = %f.stage,
                ms = ?f.ms,
                detail = f.detail.as_deref().unwrap_or(""),
                "cast rung failed on the receiver"
            );
        }
        Some(attach_best(
            state,
            token,
            &again,
            request.probe.as_ref(),
            failed.as_deref(),
            headers,
        ))
    } else {
        None
    };
    let (attach, then) = offered
        .as_ref()
        .map_or((None, Vec::new()), |o| (Some(o.rung), o.then.clone()));
    let notes = offered.as_ref().map_or_else(Vec::new, |o| o.notes.clone());
    let full = request.full;
    let t0 = request.t0_us;
    if state
        .cast_streams
        .record_ladder(&again.stream_id, request, attach, notes)
        .is_err()
    {
        return not_found();
    }
    let clock = clock.map(|c| {
        serde_json::json!({
            "source": "epoch",
            "epoch_generation": c.epoch_generation,
            "media_us": c.media_us,
            "wall_unix_us": c.wall_unix_us,
            "t0_unix_us": t0,
            "t1_unix_us": t1,
            "t2_unix_us": unix_micros(),
        })
    });
    let answer = if full {
        serde_json::json!({
            "v": 1,
            "clock": clock,
            "attach": offered.map(|o| o.attach),
            "then": then,
            "srt": null,
        })
    } else {
        serde_json::json!({ "v": 1, "clock": clock })
    };
    (
        [(header::CONTENT_TYPE, "application/json")],
        answer.to_string(),
    )
        .into_response()
}

/// The rung a ladder call attaches, already admitted, and the rest.
struct Offered {
    rung: &'static str,
    attach: serde_json::Value,
    then: Vec<&'static str>,
    /// Why rungs were left out (logged at info, shown in the transport report).
    notes: Vec<String>,
}

/// The rungs the running engine can serve now (decision 3, first rule):
/// HLS always; `MoQ` while a `MoQ` provider is ready and the run labels the
/// output (no labels: no gate, so no push rung).
fn served_now(state: &AppState, config_id: &str) -> Vec<&'static str> {
    let mut served = vec!["hls"];
    let labelled = crate::cast_streams::reauth::labels(state, config_id).is_some();
    if labelled && state.cast_webrtc.available(config_id) {
        served.insert(0, "webrtc");
    }
    if labelled && state.moq.available() {
        served.insert(0, "moq");
    }
    if labelled && state.cast_srt.available(config_id) {
        served.insert(0, "srt");
    }
    served
}

/// Walk the offer (decision 3, "What the engine leaves out", in order) and
/// admit the first rung that admits: a rung that cannot be admitted now (no
/// subscription left, a codec the lease refuses) is left out and the next
/// one is tried, never an error (review note R2-N4). HLS needs no admission.
fn attach_best(
    state: &AppState,
    token: &str,
    admitted: &crate::cast_streams::Admitted,
    probe: Option<&crate::cast_streams::ladder::ReceiverProbe>,
    failed: Option<&str>,
    headers: &HeaderMap,
) -> Offered {
    // A call reporting `failed` answers with the next rung: the failed one
    // is left out of this answer (the device's own memory keeps it out of
    // later ones through `skip`). HLS is the floor and is never left out.
    let mut served = served_now(state, &admitted.config_id);
    let mut notes: Vec<String> = Vec::new();
    if let Some(failed) = failed.filter(|f| *f != "hls") {
        notes.push(format!("{failed}: receiver reported it failed this call"));
    }
    served.retain(|rung| *rung == "hls" || Some(*rung) != failed);
    let (first, mut rest, why) =
        crate::cast_streams::ladder::offer_explained(&state.cast_streams.ladder(), &served, probe);
    notes.extend(why);
    let mut candidate = first;
    loop {
        if candidate == "hls" {
            log_verdict(&admitted.stream_id, "hls", &rest, &notes);
            return Offered {
                rung: "hls",
                attach: serde_json::json!({ "rung": "hls" }),
                then: rest,
                notes,
            };
        }
        if candidate == "srt" {
            if let Some(attach) = attach_srt(state, token, admitted, headers) {
                log_verdict(&admitted.stream_id, "srt", &rest, &notes);
                return Offered {
                    rung: "srt",
                    attach,
                    then: rest,
                    notes,
                };
            }
            notes.push("srt: not issued (no capacity, clearance or host)".to_owned());
        }
        if candidate == "moq" {
            if let Some(attach) = attach_moq(state, token, admitted, probe) {
                // Which codec the engine chose for this receiver (no token).
                if let Some(codec) = attach.pointer("/video/codec").and_then(|c| c.as_str()) {
                    notes.push(format!("moq: video {codec}"));
                }
                // The receiver's own answer about HEVC, so the codec choice is explained.
                if let Some(check) = probe.and_then(|p| p.caps.hevc_check.as_deref()) {
                    notes.push(format!("hevc check: {check}"));
                }
                log_verdict(&admitted.stream_id, "moq", &rest, &notes);
                return Offered {
                    rung: "moq",
                    attach,
                    then: rest,
                    notes,
                };
            }
            notes.push("moq: not admitted".to_owned());
        }
        // WebRTC is admitted by its own `POST …/whep` (the offer is the
        // receiver's), so the answer only names it (decision 3).
        if candidate == "webrtc" {
            log_verdict(&admitted.stream_id, "webrtc", &rest, &notes);
            return Offered {
                rung: "webrtc",
                attach: serde_json::json!({ "rung": "webrtc", "whep": "whep" }),
                then: rest,
                notes,
            };
        }
        candidate = if rest.is_empty() {
            "hls"
        } else {
            rest.remove(0)
        };
    }
}

/// The ladder verdict of one call at info: the rung attached, what follows
/// it and why rungs were left out. No token or URL is logged.
fn log_verdict(stream_id: &str, attach: &str, then: &[&str], notes: &[String]) {
    tracing::info!(stream = %stream_id, attach, ?then, ?notes, "cast ladder verdict");
}

/// The public host the Android app dials when `[cast.srt] host` is unset: the request's `Host` without its port (an IPv6 literal without brackets).
/// `None` when neither is a plain DNS name or IP literal.
fn srt_host(headers: &HeaderMap) -> Option<String> {
    let raw = {
        let host = headers.get(header::HOST)?.to_str().ok()?;
        let host = match host.strip_prefix('[') {
            Some(rest) => rest.split_once(']')?.0,
            None => host.rsplit_once(':').map_or(host, |(h, port)| {
                if port.bytes().all(|b| b.is_ascii_digit()) {
                    h
                } else {
                    host
                }
            }),
        };
        host.to_owned()
    };
    let ok = !raw.is_empty()
        && raw.len() <= 253
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'));
    ok.then_some(raw)
}

/// Issue the `SRT` rung (ADR-0114 slice 6, decision 5.7): a fresh attachment
/// cleared for the identities current now, a one-time selector, and a
/// registrar the listener runs ONCE after libsrt authenticated the connection
/// (the key exchange succeeded with the passphrase only this token can
/// derive): it re-runs the shared check, requires the token still armed at
/// the same generation and the same labels, and registers the attachment
/// (make-before-break; an older SRT attachment of the token is fenced only
/// then). Nothing is registered at issue time.
fn attach_srt(
    state: &AppState,
    token: &str,
    admitted: &crate::cast_streams::Admitted,
    headers: &HeaderMap,
) -> Option<serde_json::Value> {
    let (labels, clearance) =
        crate::cast_streams::reauth::clearance_now(state, &admitted.config_id)?;
    let attachment = std::sync::Arc::new(crate::cast_streams::identity::CastAttachment::new(
        &admitted.stream_id,
        &admitted.config_id,
        "srt",
        labels,
        clearance,
    ));
    let registrar: crate::cast_srt::Registrar = {
        let (state, token, generation) = (state.clone(), token.to_owned(), admitted.generation);
        std::sync::Arc::new(move |attachment| {
            let same_generation =
                crate::cast_streams::reauth::admit(&state, &token).is_some_and(|again| {
                    again.generation == generation
                        && again.stream_id == attachment.stream_id
                        && again.config_id == attachment.config_id
                });
            let same_labels =
                crate::cast_streams::reauth::clearance_now(&state, &attachment.config_id)
                    .is_some_and(|(_, now)| now == *attachment.clearance());
            if !(same_generation && same_labels) {
                return false;
            }
            if !state.cast_streams.attach(attachment, generation) {
                return false;
            }
            // The attachment is registered: from here every revoke fences it.
            // Re-check once more so a change in between is not served.
            let still = crate::cast_streams::reauth::admit(&state, &token)
                .is_some_and(|again| again.generation == generation)
                && crate::cast_streams::reauth::clearance_now(&state, &attachment.config_id)
                    .is_some_and(|(_, now)| now == *attachment.clearance());
            if !still {
                attachment.fence();
            }
            still
        })
    };
    let offer = state
        .cast_srt
        .issue(&admitted.config_id, token, attachment.clone(), registrar);
    let Some(offer) = offer else {
        attachment.fence();
        return None;
    };
    let Some(host) = offer.host.or_else(|| srt_host(headers)) else {
        attachment.fence();
        return None;
    };
    let audio: Vec<serde_json::Value> = offer
        .tracks
        .iter()
        .take(crate::cast_srt::MAX_SRT_AUDIO)
        .map(|t| serde_json::json!({ "name": t.name, "language": t.language }))
        .collect();
    Some(serde_json::json!({
        "rung": "srt",
        "audio": audio,
        "host": host,
        "port": offer.port,
        "latency_ms": offer.latency_ms,
        "sid": offer.sid,
        "expires_in_ms": offer.expires_in_ms,
    }))
}

/// Admit a `MoQ` cast lease for `admitted` (ADR-0114 slice 4): the attachment
/// is cleared for the identities current right after the shared check, the
/// lease runs with the token owner's CURRENT principal (decision 5.6), and
/// it is registered with the token in one critical section that requires
/// the token still armed at the same generation; on any failure the lease
/// is fenced and nothing is offered.
fn attach_moq(
    state: &AppState,
    token: &str,
    admitted: &crate::cast_streams::Admitted,
    probe: Option<&crate::cast_streams::ladder::ReceiverProbe>,
) -> Option<serde_json::Value> {
    let owner = crate::cast_streams::reauth::owner_of(state, &admitted.stream_id)?;
    let (labels, clearance) =
        crate::cast_streams::reauth::clearance_now(state, &admitted.config_id)?;
    // MoQ renders through MSE: the families the receiver's MSE decodes, in
    // its own order. The engine attaches the first one it serves.
    let families = probe
        .and_then(|probe| probe.caps.mse_video.as_ref())
        .map(|families| crate::cast_streams::ladder::known_families(families))
        .unwrap_or_default();
    let attachment = std::sync::Arc::new(
        crate::cast_streams::identity::CastAttachment::new(
            &admitted.stream_id,
            &admitted.config_id,
            "moq",
            labels,
            clearance,
        )
        .with_video_families(families),
    );
    let scope = crate::preview::WhepScope::Output(admitted.config_id.clone());
    let lease = state.moq.open_cast(&owner, &scope, &attachment).ok()?;
    if !state.cast_streams.attach(&attachment, admitted.generation) {
        attachment.fence();
        return None;
    }
    // PR 516 review, lens 2: the clearance is a snapshot taken after the
    // barrier. Run the barrier again now that the attachment is registered
    // (from here every revoke fences it) and require the same generation and
    // the same labels: a change in between (a requested one commits a new
    // generation; an unrequested one is engine-minted and never cleared)
    // fences it and the receiver plays HLS. The gate would refuse such a
    // window anyway; this hands out no lease for it at all.
    let same_generation = crate::cast_streams::reauth::admit(state, token)
        .is_some_and(|again| again.generation == admitted.generation);
    let same_labels = crate::cast_streams::reauth::clearance_now(state, &admitted.config_id)
        .is_some_and(|(_, now)| now == *attachment.clearance());
    if !(same_generation && same_labels) {
        attachment.fence();
        return None;
    }
    Some(serde_json::json!({
        "rung": "moq",
        "url": lease.url,
        "broadcast": lease.broadcast,
        "protocol": lease.protocol,
        "video": lease.video,
        "audio": lease.audio,
        "expires_in_ms": lease.expires_in_ms,
    }))
}

/// The SDP offer cap of `POST /cast/<token>/whep` (as `routes/whep_output.rs`).
const MAX_WHEP_OFFER_BYTES: usize = 64 * 1024;

/// `POST /cast/<token>/whep` (ADR-0114 decision 3): the WebRTC rung. The
/// shared check (done by the caller), then the per-token ladder rate (an
/// offer costs the same as a ladder call), the body (at most 64 KiB of SDP),
/// the shared check again (the body was awaited), the clearance of the
/// present state, the engine's negotiation and the registration with the
/// token at the same generation. Every failure after the token check is the
/// same `503` (the receiver steps down), never a hint about the feed.
async fn take_whep(
    state: &AppState,
    token: &str,
    admitted: &crate::cast_streams::Admitted,
    body: Body,
) -> Response {
    match state.cast_streams.admit_ladder(&admitted.stream_id) {
        Ok(()) => {}
        Err(LadderError::TooSoon) => return too_many(),
        Err(LadderError::Unknown) => return not_found(),
    }
    let read = axum::body::to_bytes(body, MAX_WHEP_OFFER_BYTES).await;
    if !readmitted(state, token, admitted) {
        return not_found();
    }
    let Ok(bytes) = read else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let Ok(offer) = std::str::from_utf8(&bytes) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let enabled = state.cast_streams.ladder().iter().any(|r| r == "webrtc");
    if !enabled || !state.cast_webrtc.available(&admitted.config_id) {
        tracing::info!(stream = %admitted.stream_id, enabled, "cast whep refused: webrtc rung not served");
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let Some((labels, clearance)) =
        crate::cast_streams::reauth::clearance_now(state, &admitted.config_id)
    else {
        tracing::info!(stream = %admitted.stream_id, "cast whep refused: no clearance for the output now");
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let attachment = std::sync::Arc::new(crate::cast_streams::identity::CastAttachment::new(
        &admitted.stream_id,
        &admitted.config_id,
        "webrtc",
        labels,
        clearance,
    ));
    let answer = match state.cast_webrtc.negotiate(
        &admitted.config_id,
        offer,
        std::sync::Arc::clone(&attachment),
    ) {
        Ok(answer) => answer,
        Err(crate::cast_webrtc::CastWhepReject::Offer) => {
            return StatusCode::BAD_REQUEST.into_response()
        }
        Err(crate::cast_webrtc::CastWhepReject::Unavailable) => {
            tracing::info!(stream = %admitted.stream_id, "cast whep refused: the engine could not negotiate");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    if !state.cast_streams.attach(&attachment, admitted.generation) {
        attachment.fence();
        return not_found();
    }
    let same_generation = crate::cast_streams::reauth::admit(state, token)
        .is_some_and(|again| again.generation == admitted.generation);
    let same_labels = crate::cast_streams::reauth::clearance_now(state, &admitted.config_id)
        .is_some_and(|(_, now)| now == *attachment.clearance());
    if !(same_generation && same_labels) {
        tracing::info!(
            stream = %admitted.stream_id,
            same_generation,
            same_labels,
            "cast whep refused: the output changed while negotiating"
        );
        attachment.fence();
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let mut response = (StatusCode::CREATED, answer.sdp).into_response();
    let h = response.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/sdp"),
    );
    if let Ok(location) = HeaderValue::from_str(&format!("whep?session={}", answer.session_id)) {
        h.insert(header::LOCATION, location);
    }
    if let Ok(id) = HeaderValue::from_str(&answer.session_id) {
        h.insert("x-session-id", id);
    }
    response
}

/// `DELETE /cast/<token>/whep` (ADR-0114 decision 3): end this token's
/// WebRTC attachments (all of them; a token has at most two). Same `404` as
/// any dead token; `204` otherwise.
async fn whep_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
) -> Response {
    let origin = headers.get(header::ORIGIN).cloned();
    let response = no_store(match path {
        Ok(Path((token, file))) if file == "whep" => {
            match crate::cast_streams::reauth::admit(&state, &token) {
                Some(admitted) => {
                    for attachment in state
                        .cast_streams
                        .attachments(&admitted.stream_id)
                        .into_iter()
                        .filter(|a| a.rung == "webrtc")
                    {
                        attachment.fence();
                    }
                    StatusCode::NO_CONTENT.into_response()
                }
                None => not_found(),
            }
        }
        _ => not_found(),
    });
    with_cors(response, origin.as_ref())
}

async fn receiver_redirect() -> Response {
    (
        StatusCode::PERMANENT_REDIRECT,
        [(
            header::LOCATION,
            HeaderValue::from_static("/cast/receiver/"),
        )],
    )
        .into_response()
}

fn receiver_file(content_type: &'static str, body: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "no-cache"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::CONTENT_SECURITY_POLICY, RECEIVER_CSP),
        ],
        body,
    )
        .into_response()
}

async fn receiver_index(State(state): State<AppState>, headers: HeaderMap) -> Response {
    state
        .cast_streams
        .record_receiver_fetch(user_agent(&headers));
    receiver_file("text/html; charset=utf-8", INDEX_HTML)
}

async fn receiver_js() -> Response {
    receiver_file("text/javascript; charset=utf-8", RECEIVER_JS)
}

async fn probe_js() -> Response {
    receiver_file("text/javascript; charset=utf-8", PROBE_JS)
}

async fn ladder_js() -> Response {
    receiver_file("text/javascript; charset=utf-8", LADDER_JS)
}

async fn moq_js() -> Response {
    receiver_file("text/javascript; charset=utf-8", MOQ_JS)
}

async fn moq_vendor_js() -> Response {
    receiver_file("text/javascript; charset=utf-8", MOQ_VENDOR_JS)
}

async fn rtc_js() -> Response {
    receiver_file("text/javascript; charset=utf-8", RTC_JS)
}

async fn receiver_css() -> Response {
    receiver_file("text/css; charset=utf-8", RECEIVER_CSS)
}
