//! Optional, source-authorised, single-flight vision worker. Never called by the engine.
use crate::{
    auth::{Action, Principal},
    problem::Problem,
    state::AppState,
};
use axum::{
    extract::{Path, State},
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc, time::Duration};

#[derive(Clone, Copy, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub(crate) enum VisionOp {
    Inspect,
    Save,
    Search,
    Get,
    Clear,
    Segment,
}

#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub(crate) struct VisionRequest {
    op: VisionOp,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    fields: bool,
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
}

impl VisionRequest {
    fn valid(&self) -> bool {
        self.language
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
    run: uuid::Uuid,
    admission: Arc<tokio::sync::Semaphore>,
}

impl Broker {
    pub(crate) fn configured() -> Option<Arc<Self>> {
        Self::at(PathBuf::from(std::env::var_os("CONSPECT_VISION_SOCKET")?))
    }
    pub(crate) fn at(socket: PathBuf) -> Option<Arc<Self>> {
        (cfg!(unix) && socket.is_absolute()).then(|| {
            Arc::new(Self {
                socket,
                run: uuid::Uuid::new_v4(),
                admission: Arc::new(tokio::sync::Semaphore::new(1)),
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
    (status=200,description="Source-scoped metadata; inspect also returns the exact JPEG as base64",body=Object),
    (status=400,description="Invalid options"),(status=403,description="Not authorised"),
    (status=404,description="Unknown observation"),(status=409,description="No new picture or expired handle"),
    (status=429,description="Worker busy"),(status=503,description="Local inference not available"))))]
pub(crate) async fn request(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
    Json(options): Json<VisionRequest>,
) -> Response {
    use VisionOp::{Clear, Get, Inspect, Save, Search, Segment};
    let permission = match options.op {
        Inspect | Save => Action::Write,
        Clear => Action::Administer,
        Search | Get | Segment => Action::Read,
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
    let Some(broker) = state.vision.as_ref() else {
        return unavailable().into_response();
    };
    let Ok(permit) = Arc::clone(&broker.admission).try_acquire_owned() else {
        return Problem::new(429, "vision-busy", "Vision is busy; try again").into_response();
    };
    let admission = Arc::new(permit);
    let (payload, image) = if matches!(options.op, Inspect) {
        let Some((jpeg, pts, generation)) = capture(&state, &id, &admission).await else {
            return Problem::new(409, "vision-no-frame", "No fresh picture; try again")
                .into_response();
        };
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
    let broker = Arc::clone(broker);
    let audit = Arc::clone(&state.audit);
    let clock = Arc::clone(&state.ack_clock);
    let task = tokio::spawn(async move {
        let _permit = admission;
        let result = run_worker(&broker, &id, payload, image).await?;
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
    let reply = match task.await {
        Ok(Ok(reply)) => reply,
        Ok(Err(error)) => return error.into_response(),
        Err(_) => return unavailable().into_response(),
    };
    ([("cache-control", "no-store")], Json(reply)).into_response()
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

async fn run_worker(
    broker: &Broker,
    id: &str,
    payload: Value,
    image: Vec<u8>,
) -> Result<Value, Problem> {
    use base64::Engine as _;
    let Ok(Ok(mut reply)) = tokio::time::timeout(
        Duration::from_secs(47),
        exchange(&broker.socket, &payload, &image),
    )
    .await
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
    if !image.is_empty() {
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
