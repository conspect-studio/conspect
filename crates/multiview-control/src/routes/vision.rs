//! Optional, source-authorised, single-flight vision worker. Never called by the engine.
use crate::{
    auth::{Action, Principal},
    problem::Problem,
    state::AppState,
};
use axum::{
    extract::{Path, State},
    http::{header, HeaderMap},
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Clone, Copy, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub(crate) enum VisionOp {
    Inspect,
    Fast,
    MonitorStart,
    MonitorStop,
    MonitorStatus,
    MonitorSave,
    Save,
    Search,
    Get,
    Clear,
    Segment,
}

#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
// These independent flags belong to the stable wire schema, not runtime state.
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct VisionRequest {
    op: VisionOp,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    fields: bool,
    /// Skip text recognition for manual inspection only. Watch always includes OCR.
    #[serde(default)]
    skip_ocr: bool,
    language: Option<String>,
    #[serde(default)]
    save: bool,
    #[serde(default)]
    token: String,
    #[serde(default)]
    query: String,
    #[serde(default)]
    semantic: bool,
    id: Option<i64>,
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    #[serde(default)]
    epoch: String,
    #[serde(default)]
    first_pts_ns: String,
    #[serde(default)]
    end_pts_ns: String,
    profile: Option<String>,
    phrase: Option<String>,
    pts_ns: Option<String>,
}

impl VisionRequest {
    fn valid(&self) -> bool {
        (!self.skip_ocr || (matches!(self.op, VisionOp::Inspect) && !self.save && !self.fields))
            && self
                .language
                .as_deref()
                .is_none_or(|l| matches!(l, "en" | "de" | "fr" | "es" | "it" | "nl" | "pl"))
            && self.labels.len() <= 8
            && self
                .labels
                .iter()
                .all(|s| !s.trim().is_empty() && s.len() <= 48 && !s.chars().any(char::is_control))
            && self.query.len() <= 512
            && self.token.len() <= 128
            && self.epoch.len() <= 128
            && self.first_pts_ns.len() <= 20
            && self.end_pts_ns.len() <= 20
            && self
                .phrase
                .as_ref()
                .is_none_or(|p| p.chars().count() <= 256 && !p.chars().any(char::is_control))
            && (self.pts_ns.is_none() || matches!(self.op, VisionOp::MonitorSave))
            && (!matches!(
                self.op,
                VisionOp::MonitorSave
                    | VisionOp::MonitorStatus
                    | VisionOp::MonitorStart
                    | VisionOp::MonitorStop
                    | VisionOp::Fast
            ) || (self.token.is_empty()
                && !self.save
                && self.query.is_empty()
                && self.labels.is_empty()
                && !self.fields))
            && self.profile.as_deref().is_none_or(|p| {
                matches!(
                    p,
                    "live" | "news" | "sport" | "people" | "compliance" | "describe"
                )
            })
            && match self.op {
                VisionOp::Fast => self.profile.is_some() && !self.save,
                VisionOp::MonitorStart => {
                    self.profile.as_deref().is_some_and(|p| {
                        matches!(p, "live" | "news" | "sport" | "people" | "compliance")
                    }) && !self.save
                }
                VisionOp::MonitorStop | VisionOp::MonitorStatus => {
                    self.profile.is_none() && self.phrase.is_none()
                }
                VisionOp::MonitorSave => {
                    self.profile.is_none()
                        && self.phrase.is_none()
                        && !self.epoch.is_empty()
                        && self
                            .pts_ns
                            .as_ref()
                            .is_some_and(|v| v.len() <= 20 && v.parse::<i64>().is_ok())
                }
                _ => self.profile.is_none() && self.phrase.is_none(),
            }
            && !matches!((self.start_ms,self.end_ms),(Some(a),Some(b)) if a>b)
            && match self.op {
                VisionOp::Get => self.id.is_some_and(|v| v > 0),
                VisionOp::Save => !self.token.is_empty(),
                VisionOp::Segment => {
                    !self.epoch.is_empty()
                        && matches!((self.first_pts_ns.parse::<i64>(), self.end_pts_ns.parse::<i64>()),(Ok(a),Ok(b)) if a<b)
                }
                _ => true,
            }
    }
}

pub(crate) struct Broker {
    socket: PathBuf,
    fast_socket: PathBuf,
    caption_socket: PathBuf,
    run: uuid::Uuid,
    admission: Arc<tokio::sync::Semaphore>,
    fast_admission: Arc<tokio::sync::Semaphore>,
    caption_admission: Arc<tokio::sync::Semaphore>,
    monitors: Arc<Mutex<HashMap<String, MonitorEntry>>>,
    monitor_slots: Arc<tokio::sync::Semaphore>,
}

#[derive(Clone)]
struct MonitorEntry {
    owner: String,
    version: crate::concurrency::Version,
    profile: String,
    phrase: Option<String>,
    latest: Option<Value>,
    dropped: u64,
    generation: String,
    stop: tokio::sync::watch::Sender<bool>,
}

impl Drop for Broker {
    fn drop(&mut self) {
        if let Ok(mut entries) = self.monitors.lock() {
            for (_, entry) in entries.drain() {
                entry.stop.send_replace(true);
            }
        }
    }
}

impl Broker {
    pub(crate) fn configured() -> Option<Arc<Self>> {
        Self::at(PathBuf::from(std::env::var_os("CONSPECT_VISION_SOCKET")?))
    }
    pub(crate) fn at(socket: PathBuf) -> Option<Arc<Self>> {
        (cfg!(unix) && socket.is_absolute()).then(|| {
            let fast_socket = socket.with_file_name("fast.sock");
            let caption_socket = socket.with_file_name("caption.sock");
            Arc::new(Self {
                socket,
                fast_socket,
                caption_socket,
                run: uuid::Uuid::new_v4(),
                admission: Arc::new(tokio::sync::Semaphore::new(1)),
                fast_admission: Arc::new(tokio::sync::Semaphore::new(1)),
                caption_admission: Arc::new(tokio::sync::Semaphore::new(1)),
                monitors: Arc::new(Mutex::new(HashMap::new())),
                monitor_slots: Arc::new(tokio::sync::Semaphore::new(8)),
            })
        })
    }
}

fn unavailable() -> Problem {
    Problem::new(503, "vision-unavailable", "Local vision worker unavailable")
}

/// Inspect a frame, save an observation, search, get, delete metadata or map
/// an ISO segment. Never accepts client-supplied pixels or model predictions.
#[cfg_attr(feature="openapi",utoipa::path(post,path="/api/v1/vision/{id}",tag="vision",params(("id"=String,Path,description="Source ID")),request_body=VisionRequest,responses(
    (status=200,description="JSON includes the inspected JPEG as base64. With Accept: application/vnd.conspect.inspection.v1, inspect streams two u32 big-endian length-prefixed records: exact JPEG then UTF-8 JSON metadata or a terminal status object",body=Object),
    (status=400,description="Invalid options"),(status=403,description="Not authorised"),
    (status=404,description="Unknown observation"),(status=409,description="No new picture or expired handle"),
    (status=429,description="Worker busy"),(status=503,description="Local inference not available"))))]
#[allow(clippy::too_many_lines)]
pub(crate) async fn request(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(options): Json<VisionRequest>,
) -> Response {
    use VisionOp::{
        Clear, Fast, Get, Inspect, MonitorSave, MonitorStart, MonitorStatus, MonitorStop, Save,
        Search, Segment,
    };
    let permission = match options.op {
        Inspect | Fast | Save | MonitorStart | MonitorStop | MonitorSave | MonitorStatus => {
            Action::Write
        }
        Search | Get | Segment => Action::Read,
        Clear => Action::Administer,
    };
    if let Err(error) = principal
        .role
        .require(permission)
        .and_then(|()| crate::auth::authorize_object(&principal, &id))
    {
        return error.into_response();
    }
    if !options.valid() || id.len() > 256 {
        return Problem::new(400, "vision-invalid", "Invalid vision options").into_response();
    }
    let Some(broker) = state.vision.clone() else {
        return unavailable().into_response();
    };
    if matches!(options.op, MonitorStart | MonitorStop | MonitorStatus) {
        return monitor_request(state, &broker, &principal, &id, options).await;
    }
    if matches!(options.op, MonitorSave) {
        return monitor_save(state, &broker, &principal, &id, options).await;
    }
    let lane = match options.op {
        Fast if options.profile.as_deref() == Some("describe") => &broker.caption_admission,
        Fast => &broker.fast_admission,
        _ => &broker.admission,
    };
    let Ok(permit) = Arc::clone(lane).try_acquire_owned() else {
        return Problem::new(429, "vision-busy", "Vision is busy; try again").into_response();
    };
    let admission = Arc::new(permit);
    let (payload, image) = if matches!(options.op, Inspect | Fast) {
        let Some((jpeg, pts, generation)) = capture(&state, &id, &admission).await else {
            return Problem::new(409, "vision-no-frame", "No fresh picture; try again")
                .into_response();
        };
        if jpeg.is_empty() {
            return unavailable().into_response();
        }
        if jpeg.len() > 4 * 1024 * 1024 {
            return Problem::new(
                413,
                "vision-frame-large",
                "Frame exceeds the analysis limit",
            )
            .into_response();
        }
        let epoch = generation.map_or_else(
            || format!("producer:{}", broker.run),
            |g| format!("source:{}:{g}", broker.run),
        );
        let utc_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        (
            json!({"source":id,"actor":principal.key_id,"options":options,"epoch":epoch,"pts_ns":pts.to_string(),"utc_ms":utc_ms}),
            jpeg,
        )
    } else {
        (
            json!({"source":id,"actor":principal.key_id,"options":options}),
            Vec::new(),
        )
    };
    // Once submitted, a disconnected client must not release the worker slot
    // or lose the mutation audit while the native worker is still active.
    let audit = Arc::clone(&state.audit);
    let clock = Arc::clone(&state.ack_clock);
    // Negotiate explicitly: older clients always receive the original JSON.
    let progressive =
        !image.is_empty() && headers.get(header::ACCEPT).is_some_and(|v| v == INSPECTION);
    let image = bytes::Bytes::from(image);
    let picture = progressive.then(|| image.clone());
    let task = tokio::spawn(async move {
        let _permit = admission;
        let socket = match options.op {
            Fast if options.profile.as_deref() == Some("describe") => &broker.caption_socket,
            Fast => &broker.fast_socket,
            _ => &broker.socket,
        };
        let result = run_worker_at(socket, &id, payload, image, progressive).await?;
        let change = match options.op {
            VisionOp::Clear => Some(crate::audit::AuditAction::Delete),
            VisionOp::Save => Some(crate::audit::AuditAction::Create),
            VisionOp::Inspect if options.save => Some(crate::audit::AuditAction::Create),
            _ => None,
        };
        if let Some(action) = change {
            audit.record(&principal.key_id, action, "vision", &id, clock(), None);
        }
        Ok::<_, Problem>(result)
    });
    if let Some(picture) = picture {
        return stream_inspection(picture, task);
    }
    let reply = match task.await {
        Ok(Ok(reply)) => reply,
        Ok(Err(error)) => return error.into_response(),
        Err(_) => return unavailable().into_response(),
    };
    ([("cache-control", "no-store")], Json(reply)).into_response()
}

#[allow(clippy::too_many_lines, clippy::unused_async)]
async fn monitor_request(
    state: AppState,
    broker: &Arc<Broker>,
    principal: &Principal,
    id: &str,
    options: VisionRequest,
) -> Response {
    match options.op {
        VisionOp::MonitorStart => {
            let Ok(source_record) = state.sources.get(id) else {
                return Problem::new(404, "vision-source-missing", "Source not found")
                    .into_response();
            };
            let Ok(slot) = Arc::clone(&broker.monitor_slots).try_acquire_owned() else {
                return Problem::new(429, "vision-busy", "Monitor capacity reached")
                    .into_response();
            };
            let Ok(mut monitors) = broker.monitors.lock() else {
                return unavailable().into_response();
            };
            if let Some(existing) = monitors.get(id) {
                if principal.key_id == existing.owner || principal.role == crate::auth::Role::Admin
                {
                    return ([ ("cache-control", "no-store") ], Json(json!({"source":id,"active":true,"profile":existing.profile,"phrase":existing.phrase}))).into_response();
                }
                return Problem::new(409, "vision-monitor-active", "Source already monitored")
                    .into_response();
            }
            let profile = options.profile.clone().unwrap_or_default();
            let phrase = options.phrase.clone();
            let generation = uuid::Uuid::new_v4().to_string();
            let initial = json!({"source":id,"active":true,"profile":profile,"phrase":phrase});
            let (stop, receiver) = tokio::sync::watch::channel(false);
            monitors.insert(
                id.to_owned(),
                MonitorEntry {
                    owner: principal.key_id.clone(),
                    version: source_record.version,
                    profile: profile.clone(),
                    phrase: phrase.clone(),
                    latest: Some(initial),
                    dropped: 0,
                    generation: generation.clone(),
                    stop,
                },
            );
            drop(monitors);
            let run = broker.run;
            let shared = Arc::clone(&broker.monitors);
            let fast_socket = broker.fast_socket.clone();
            let source = id.to_owned();
            let owner = principal.key_id.clone();
            let keys = Arc::clone(&state.api_keys);
            let sources = Arc::clone(&state.sources);
            let preview = Arc::clone(&state.preview);
            let admission = Arc::clone(&broker.fast_admission);
            let lease = state
                .source_demand
                .as_ref()
                .and_then(|d| d.preview_lease(&source, "vision-monitor"));
            tokio::spawn(async move {
                let _slot = slot;
                monitor_loop(
                    source,
                    owner,
                    source_record.version,
                    profile,
                    phrase,
                    receiver,
                    shared,
                    fast_socket,
                    keys,
                    sources,
                    preview,
                    admission,
                    lease,
                    generation,
                    run,
                )
                .await;
            });
            (
                [("cache-control", "no-store")],
                Json(json!({"source":id,"active":true,"profile":options.profile})),
            )
                .into_response()
        }
        VisionOp::MonitorStop | VisionOp::MonitorStatus => {
            let Ok(mut monitors) = broker.monitors.lock() else {
                return unavailable().into_response();
            };
            let Some(entry) = monitors.get(id) else {
                return (
                    [("cache-control", "no-store")],
                    Json(json!({"source":id,"active":false})),
                )
                    .into_response();
            };
            if matches!(options.op, VisionOp::MonitorStop)
                && principal.key_id != entry.owner
                && principal.role != crate::auth::Role::Admin
            {
                return Problem::new(403, "forbidden", "Not authorised").into_response();
            }
            if !principal.role.can(Action::Write) {
                return Problem::new(403, "forbidden", "Not authorised").into_response();
            }
            if matches!(options.op, VisionOp::MonitorStop) {
                entry.stop.send_replace(true);
                monitors.remove(id);
                return (
                    [("cache-control", "no-store")],
                    Json(json!({"source":id,"active":false})),
                )
                    .into_response();
            }
            let snapshot = entry.clone();
            drop(monitors);
            let entry = snapshot;
            if !state
                .sources
                .get(id)
                .is_ok_and(|record| record.version == entry.version)
            {
                return Problem::new(409, "vision-expired", "Source changed").into_response();
            }
            let mut result = entry.latest.unwrap_or_else(
                || json!({"source":id,"active":true,"profile":entry.profile,"phrase":entry.phrase}),
            );
            if let Some(obj) = result.as_object_mut() {
                obj.insert("active".into(), json!(true));
                let mut diagnostics = obj
                    .get("diagnostics")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                diagnostics.insert("dropped".into(), json!(entry.dropped));
                obj.insert("diagnostics".into(), Value::Object(diagnostics));
            }
            ([("cache-control", "no-store")], Json(result)).into_response()
        }
        _ => unavailable().into_response(),
    }
}

async fn monitor_save(
    state: AppState,
    broker: &Broker,
    principal: &Principal,
    id: &str,
    options: VisionRequest,
) -> Response {
    let (profile, latest, version) = {
        let Ok(monitors) = broker.monitors.lock() else {
            return unavailable().into_response();
        };
        let Some(entry) = monitors.get(id) else {
            return Problem::new(409, "vision-expired", "No monitor result").into_response();
        };
        if !principal.role.can(Action::Write)
            || crate::auth::authorize_object(principal, id).is_err()
        {
            return Problem::new(403, "forbidden", "Not authorised").into_response();
        }
        let Some(latest) = entry.latest.as_ref().and_then(|v| v.get("latest")).cloned() else {
            return Problem::new(409, "vision-expired", "No monitor result").into_response();
        };
        if latest.get("epoch").and_then(Value::as_str) != Some(&options.epoch)
            || latest.get("pts_ns").and_then(Value::as_str) != options.pts_ns.as_deref()
        {
            return Problem::new(409, "vision-expired", "Monitor result is stale").into_response();
        }
        (entry.profile.clone(), latest, entry.version)
    };
    if !state
        .sources
        .get(id)
        .is_ok_and(|record| record.version == version)
    {
        return Problem::new(404, "vision-source-missing", "Source not found").into_response();
    }
    let Ok(permit) = Arc::clone(&broker.admission).try_acquire_owned() else {
        return Problem::new(429, "vision-busy", "Vision is busy; try again").into_response();
    };
    let payload = json!({"source":id,"actor":principal.key_id,"epoch":options.epoch,"pts_ns":options.pts_ns,"utc_ms":latest.get("utc_ms"),"options":{"op":"save_fast","profile":profile,"latest":latest}});
    let socket = broker.socket.clone();
    let audit = Arc::clone(&state.audit);
    let clock = Arc::clone(&state.ack_clock);
    let actor = principal.key_id.clone();
    let source = id.to_owned();
    let source_id = source;
    let result = tokio::spawn(async move {
        let _permit = permit;
        let result = tokio::time::timeout(Duration::from_secs(10), exchange(&socket, &payload, &[])).await;
        if matches!(result, Ok(Ok(ref reply)) if reply.get("source").and_then(Value::as_str) == Some(&source_id) && reply.get("id").is_some()) {
            audit.record(&actor, crate::audit::AuditAction::Create, "vision", &source_id, clock(), None);
        }
        result
    })
    .await;
    match result {
        Ok(Ok(Ok(reply)))
            if reply.get("source").and_then(Value::as_str) == Some(id)
                && reply.get("id").is_some() =>
        {
            (
                [("cache-control", "no-store")],
                Json(json!({"source":id,"id":reply.get("id").cloned().unwrap_or(Value::Null)})),
            )
                .into_response()
        }
        _ => unavailable().into_response(),
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn monitor_loop(
    source: String,
    owner: String,
    version: crate::concurrency::Version,
    profile: String,
    phrase: Option<String>,
    mut stop: tokio::sync::watch::Receiver<bool>,
    monitors: Arc<Mutex<HashMap<String, MonitorEntry>>>,
    socket: PathBuf,
    keys: Arc<crate::auth::ApiKeyStore>,
    sources: Arc<dyn crate::resource_store::ResourceRepository>,
    preview: crate::preview::SharedPreview,
    admission: Arc<tokio::sync::Semaphore>,
    _lease: Option<Box<dyn crate::source_demand::SourceDemandLease>>,
    generation: String,
    run: uuid::Uuid,
) {
    use base64::Engine as _;
    let mut last_pts: Option<(String, i64)> = None;
    let mut timer = tokio::time::interval(Duration::from_millis(500));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut failures = 0u8;
    loop {
        tokio::select! { _ = stop.changed() => if *stop.borrow() { break }, _ = timer.tick() => {} }
        if !matches!(keys.principal_for_key(&owner), Some(p) if p.role.can(Action::Write) && crate::auth::authorize_object(&p, &source).is_ok())
            || !sources
                .get(&source)
                .is_ok_and(|record| record.version == version)
        {
            break;
        }
        let Ok(Ok(permit)) = tokio::time::timeout(
            Duration::from_millis(400),
            Arc::clone(&admission).acquire_owned(),
        )
        .await
        else {
            increment_dropped(&monitors, &source, &generation);
            continue;
        };
        if *stop.borrow() {
            drop(permit);
            break;
        }
        let permit_guard = permit;
        let p = Arc::clone(&preview);
        let s = source.clone();
        let sample_permit = Arc::new(permit_guard);
        let worker_permit = Arc::clone(&sample_permit);
        let capture = tokio::task::spawn_blocking(move || {
            let _permit = worker_permit;
            p.vision_picture(&s)
        });
        let sample = tokio::select! {
            _ = stop.changed() => break,
            capture = tokio::time::timeout(Duration::from_secs(2), capture) => capture.ok().and_then(Result::ok).flatten(),
        };
        let Some((jpeg, pts, epoch)) = sample else {
            drop(sample_permit);
            increment_dropped(&monitors, &source, &generation);
            continue;
        };
        if jpeg.is_empty() || jpeg.len() > 4 * 1024 * 1024 {
            drop(sample_permit);
            increment_dropped(&monitors, &source, &generation);
            continue;
        }
        let epoch = epoch.map_or_else(
            || format!("producer:{run}"),
            |e| format!("source:{run}:{e}"),
        );
        if last_pts
            .as_ref()
            .is_some_and(|(previous_epoch, previous_pts)| {
                previous_epoch == &epoch && pts <= *previous_pts
            })
        {
            drop(sample_permit);
            increment_dropped(&monitors, &source, &generation);
            continue;
        }
        let utc_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let payload = json!({"source":source,"actor":owner,"options":{"op":"fast","profile":profile,"phrase":phrase,"monitor":true,"generation":generation},"pts_ns":pts.to_string(),"epoch":epoch,"utc_ms":utc_ms});
        last_pts = Some((epoch, pts));
        let reply =
            tokio::time::timeout(Duration::from_secs(3), exchange(&socket, &payload, &jpeg)).await;
        drop(sample_permit);
        if *stop.borrow() {
            break;
        }
        match reply {
            Ok(Ok(result)) if result.get("source").and_then(Value::as_str) == Some(&source) => {
                failures = 0;
                let jpeg = base64::engine::general_purpose::STANDARD.encode(jpeg);
                let Some(latest) = result
                    .get("latest")
                    .filter(|latest| {
                        ["epoch", "pts_ns", "utc_ms"]
                            .iter()
                            .all(|key| latest.get(key) == payload.get(key))
                    })
                    .cloned()
                else {
                    increment_dropped(&monitors, &source, &generation);
                    continue;
                };
                let public = json!({"source":source,"active":true,"profile":profile,"phrase":phrase,"latest":latest,"jpeg":jpeg,"diagnostics":result.get("diagnostics").cloned().unwrap_or_else(||json!({}))});
                if let Ok(mut map) = monitors.lock() {
                    if let Some(entry) = map.get_mut(&source) {
                        if entry.generation == generation {
                            entry.latest = Some(public);
                        }
                    }
                }
            }
            _ => {
                failures = failures.saturating_add(1);
                increment_dropped(&monitors, &source, &generation);
                if failures >= 5 {
                    break;
                }
                tokio::select! {
                    _ = stop.changed() => break,
                    () = tokio::time::sleep(Duration::from_millis(u64::from(failures) * 500)) => {}
                }
            }
        }
    }
    if let Ok(mut map) = monitors.lock() {
        if map
            .get(&source)
            .is_some_and(|e| e.owner == owner && e.generation == generation)
        {
            map.remove(&source);
        }
    }
}

fn increment_dropped(
    monitors: &Mutex<HashMap<String, MonitorEntry>>,
    source: &str,
    generation: &str,
) {
    if let Ok(mut map) = monitors.lock() {
        if let Some(entry) = map.get_mut(source).filter(|e| e.generation == generation) {
            entry.dropped = entry.dropped.saturating_add(1);
        }
    }
}

const INSPECTION: &str = "application/vnd.conspect.inspection.v1";

// Two big-endian u32 length-prefixed records. Only the inference task holds
// admission. A slow body consumer cannot stall inference, audit or the next job.
fn stream_inspection(
    picture: bytes::Bytes,
    task: tokio::task::JoinHandle<Result<Value, Problem>>,
) -> Response {
    use bytes::Bytes;
    let body = async_stream::stream! {
        let size = u32::try_from(picture.len()).unwrap_or_default(); // capture caps JPEGs at 4 MiB
        yield Ok::<_,std::convert::Infallible>(Bytes::copy_from_slice(&size.to_be_bytes()));
        yield Ok(picture);
        // HTTP headers are committed. Worker errors are terminal status records,
        // not successful predictions. No internal error text crosses this boundary.
        let value = match task.await {
            Ok(Ok(reply)) => reply,
            Ok(Err(problem)) => json!({"status":problem.status}),
            Err(_) => json!({"status":503}),
        };
        let metadata = serde_json::to_vec(&value).ok().filter(|v| v.len() <= 2 * 1024 * 1024)
            .unwrap_or_else(|| br#"{"status":503}"#.to_vec());
        let size = u32::try_from(metadata.len()).unwrap_or_default();
        yield Ok(Bytes::copy_from_slice(&size.to_be_bytes()));
        yield Ok(Bytes::from(metadata));
    };
    (
        [
            ("content-type", INSPECTION),
            ("cache-control", "no-store"),
            ("x-accel-buffering", "no"),
            ("vary", "Accept"),
        ],
        axum::body::Body::from_stream(body),
    )
        .into_response()
}

async fn capture(
    state: &AppState,
    id: &str,
    admission: &Arc<tokio::sync::OwnedSemaphorePermit>,
) -> Option<(Vec<u8>, i64, Option<u64>)> {
    let demand = state.source_demand.as_ref();
    let lease = demand.and_then(|d| d.preview_lease(id, "vision"));
    // Allow an idle input to start, without a recurring background lease.
    for delay in [0, 150, 350, 750, 1250, 2000] {
        if delay != 0 {
            if lease.is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        let provider = Arc::clone(&state.preview);
        let source = id.to_owned();
        let guard = Arc::clone(admission);
        if let Some(sample) = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            provider.vision_picture(&source)
        })
        .await
        .ok()?
        {
            return Some(sample);
        }
    }
    None
}

async fn run_worker_at(
    socket: &std::path::Path,
    id: &str,
    payload: Value,
    image: bytes::Bytes,
    progressive: bool,
) -> Result<Value, Problem> {
    use base64::Engine as _;
    let Ok(Ok(mut reply)) =
        tokio::time::timeout(Duration::from_secs(47), exchange(socket, &payload, &image)).await
    else {
        return Err(unavailable());
    };
    if let Some(code) = reply.get("error").and_then(Value::as_str) {
        return Err(match code {
            "missing" => Problem::new(404, "vision-missing", "Observation not found"),
            "expired" => Problem::new(409, "vision-expired", "Inspect a fresh frame before saving"),
            "invalid" => Problem::new(400, "vision-invalid", "Invalid analysis request"),
            "narrow" => Problem::new(413, "vision-window", "Choose a shorter segment"),
            "busy" => Problem::new(429, "vision-busy", "Vision is busy"),
            _ => unavailable(),
        });
    }
    if reply.get("source").and_then(Value::as_str) != Some(id) {
        return Err(unavailable());
    }
    if !progressive && !image.is_empty() {
        let Some(object) = reply.as_object_mut() else {
            return Err(unavailable());
        };
        object.insert(
            "jpeg".into(),
            Value::String(base64::engine::general_purpose::STANDARD.encode(image)),
        );
    }
    Ok(reply)
}

#[cfg(unix)]
async fn exchange(path: &std::path::Path, payload: &Value, jpeg: &[u8]) -> std::io::Result<Value> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut socket = tokio::net::UnixStream::connect(path).await?;
    let metadata = serde_json::to_vec(payload)?;
    let size = |n| u32::try_from(n).map_err(|_| std::io::ErrorKind::InvalidData);
    let metadata_limit =
        if payload.pointer("/options/op").and_then(Value::as_str) == Some("save_fast") {
            128 * 1024
        } else {
            16 * 1024
        };
    if metadata.len() > metadata_limit {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    socket.write_u32(size(metadata.len())?).await?;
    socket.write_u32(size(jpeg.len())?).await?;
    socket.write_all(&metadata).await?;
    socket.write_all(jpeg).await?;
    let bytes = socket.read_u32().await?;
    if bytes > 2 * 1024 * 1024 {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut reply = vec![0; usize::try_from(bytes).map_err(|_| std::io::ErrorKind::InvalidData)?];
    socket.read_exact(&mut reply).await?;
    Ok(serde_json::from_slice(&reply)?)
}

#[cfg(not(unix))]
async fn exchange(_: &std::path::Path, _: &Value, _: &[u8]) -> std::io::Result<Value> {
    Err(std::io::ErrorKind::Unsupported.into())
}
