//! Opt-in local speech. Source readers never participate in the output clock.
use crate::{
    auth::{Action, Principal, Role},
    problem::Problem,
    state::AppState,
};
use axum::{
    extract::{Path, State},
    response::{IntoResponse, Response},
    Json,
};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{watch, Semaphore};

/// One immutable snapshot from the decoder; reading must not advance the mix cursor.
pub struct SpeechChunk {
    /// Signed mono at 16 kHz, oldest first.
    pub pcm: Vec<i16>,
    /// Exclusive end of this snapshot on the source clock, quantized to 62,500 ns.
    pub end_ns: u64,
}
/// Off-path provider. No audio is read before an authorized start.
pub trait SpeechAudio: Send + Sync {
    /// Return the newest contiguous suffix or None when unavailable.
    fn latest(&self, source: &str) -> Option<SpeechChunk>;
}

#[derive(Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub(crate) enum SpeechOp {
    Start,
    Stop,
    Status,
    List,
    Enroll,
    Forget,
}
#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub(crate) struct SpeechRequest {
    op: SpeechOp,
    name: Option<String>,
    /// Enrollment only. Standard base64, mono 16 kHz signed PCM16 little endian, 5–15 seconds.
    pcm: Option<String>,
    consent: Option<bool>,
}
#[derive(Serialize, Clone)]
struct Segment {
    utc_ms: u64,
    end_ns: String,
    text: String,
    speaker: String,
    score: f64,
    identified: bool,
    ms: f64,
}
#[derive(Serialize, Clone, Default)]
struct Status {
    source: String,
    active: bool,
    segments: VecDeque<Segment>,
    provider: String,
    model: String,
    names: Vec<String>,
    dropped: u64,
    error: Option<String>,
}
struct Session {
    owner: String,
    version: crate::concurrency::Version,
    stop: watch::Sender<()>,
    result: Status,
}
pub(crate) struct Broker {
    audio: Arc<dyn SpeechAudio>,
    socket: PathBuf,
    sessions: Mutex<HashMap<String, Session>>,
    inference: Semaphore,
    slots: Arc<Semaphore>,
}
fn unavailable() -> Problem {
    Problem::new(503, "speech-unavailable", "Local speech unavailable")
}
fn invalid() -> Problem {
    Problem::new(
        400,
        "speech-invalid",
        "Check speaker name, consent and audio sample",
    )
}
fn busy() -> Problem {
    Problem::new(429, "speech-busy", "Local speech capacity reached")
}
fn expired() -> Problem {
    Problem::new(409, "speech-expired", "Source or permissions changed")
}
fn output(s: Status) -> Response {
    ([("cache-control", "no-store")], Json(s)).into_response()
}
fn valid_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.trim() == s && !s.chars().any(char::is_control)
}
impl SpeechRequest {
    fn audio(&self) -> Result<Vec<u8>, Problem> {
        let named = matches!(self.op, SpeechOp::Enroll | SpeechOp::Forget);
        if named != self.name.is_some() || self.name.as_deref().is_some_and(|v| !valid_name(v)) {
            return Err(invalid());
        }
        if self.op != SpeechOp::Enroll {
            return if self.pcm.is_none() && self.consent.is_none() {
                Ok(Vec::new())
            } else {
                Err(invalid())
            };
        }
        let encoded = self
            .pcm
            .as_ref()
            .filter(|p| p.len() <= 640_000 && self.consent == Some(true))
            .ok_or_else(invalid)?;
        let pcm = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| invalid())?;
        if !(160_000..=480_000).contains(&pcm.len()) || pcm.len() % 2 != 0 {
            return Err(invalid());
        }
        Ok(pcm)
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Reply {
    error: Option<String>,
    text: String,
    speaker: String,
    score: f64,
    identified: bool,
    provider: String,
    model: String,
    ms: f64,
    names: Vec<String>,
}
impl Broker {
    pub(crate) fn new(audio: Arc<dyn SpeechAudio>, socket: PathBuf) -> Option<Arc<Self>> {
        socket.is_absolute().then(|| {
            Arc::new(Self {
                audio,
                socket,
                sessions: Mutex::default(),
                inference: Semaphore::new(1),
                slots: Arc::new(Semaphore::new(4)),
            })
        })
    }
    async fn call(&self, meta: Value, pcm: &[u8]) -> Result<Reply, Problem> {
        let _permit = tokio::time::timeout(Duration::from_millis(950), self.inference.acquire())
            .await
            .map_err(|_| busy())?
            .map_err(|_| unavailable())?;
        let result =
            tokio::time::timeout(Duration::from_secs(4), exchange(&self.socket, &meta, pcm))
                .await
                .map_err(|_| unavailable())?
                .map_err(|_| unavailable())?;
        match result.error.as_deref() {
            Some("insufficient_speech") => Err(Problem::new(
                400,
                "speech-sample",
                "Use a clear recording of one speaker",
            )),
            Some("invalid") => Err(invalid()),
            Some("busy" | "limit") => Err(busy()),
            Some("conflict") => Err(Problem::new(
                409,
                "speech-conflict",
                "Check the enrolled speaker name",
            )),
            None if result.names.len() <= 64
                && result.names.iter().all(|n| valid_name(n))
                && result.text.len() <= 4096
                && result.speaker.len() <= 64
                && result.model.len() <= 256
                && result.provider.len() <= 128
                && result.ms >= 0.0
                && (-1.0..=1.0).contains(&result.score) =>
            {
                Ok(result)
            }
            _ => Err(unavailable()),
        }
    }
    fn control(
        self: &Arc<Self>,
        state: &AppState,
        p: &Principal,
        id: &str,
        op: SpeechOp,
        version: crate::concurrency::Version,
    ) -> Result<Status, Problem> {
        let mut map = self.sessions.lock().map_err(|_| unavailable())?;
        if let Some(s) = map.get(id) {
            if s.version != version {
                map.remove(id);
                return Err(expired());
            }
            if s.owner != p.key_id && p.role != Role::Admin {
                return Err(Problem::new(
                    403,
                    "speech-owner",
                    "Only the owner or administrator may access this transcript",
                ));
            }
            if op != SpeechOp::Stop {
                return Ok(s.result.clone());
            }
            map.remove(id);
        }
        let mut result = Status {
            source: id.to_owned(),
            ..Status::default()
        };
        if op == SpeechOp::Start {
            let slot = Arc::clone(&self.slots)
                .try_acquire_owned()
                .map_err(|_| busy())?;
            let (stop, receiver) = watch::channel(());
            result.active = true;
            let owner = p.key_id.clone();
            map.insert(
                id.to_owned(),
                Session {
                    owner: owner.clone(),
                    version,
                    stop,
                    result: result.clone(),
                },
            );
            drop(map);
            let task = Monitor {
                broker: Arc::clone(self),
                source: id.to_owned(),
                owner,
                version,
                keys: Arc::clone(&state.api_keys),
                sources: Arc::clone(&state.sources),
                stop: receiver,
            };
            let lease = state
                .source_demand
                .as_ref()
                .and_then(|d| d.session_lease(id, "speech"));
            tokio::spawn(async move {
                let _slot = slot;
                let _lease = lease;
                task.run().await;
            });
        }
        Ok(result)
    }
}

/// Start or inspect a private rolling transcript, or manage consented per-source speaker profiles.
#[cfg_attr(feature="openapi",utoipa::path(post,path="/api/v1/speech/{id}",operation_id="speech_request",tag="speech",params(("id"=String,Path,description="Source ID")),request_body=SpeechRequest,responses(
(status=200,description="Current rolling transcript or speaker inventory",body=Object),(status=400,description="Invalid sample"),(status=403,description="Not authorized"),(status=404,description="Unknown source"),(status=409,description="Source changed or speaker conflict"),(status=429,description="Speech busy"),(status=503,description="Speech unavailable"))))]
pub(crate) async fn request(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    Json(opts): Json<SpeechRequest>,
) -> Result<Response, Problem> {
    use SpeechOp::{Enroll, Forget, List, Start, Status as Poll, Stop};
    let action = match opts.op {
        Enroll | Forget => Action::Administer,
        _ => Action::Write,
    };
    if let Err(e) = p
        .role
        .require(action)
        .and_then(|()| crate::auth::authorize_object(&p, &id))
    {
        return Ok(e.into_response());
    }
    if id.is_empty() || id.len() > 256 {
        return Err(invalid());
    }
    let broker = state.speech.as_ref().ok_or_else(unavailable)?;
    let record = state
        .sources
        .get(&id)
        .map_err(|_| Problem::new(404, "speech-source", "Source not found"))?;
    let pcm = opts.audio()?;
    let result = match opts.op {
        Start | Stop | Poll => broker.control(&state, &p, &id, opts.op, record.version)?,
        Enroll | Forget | List => {
            let meta = json!({"op":opts.op,"source":id,"name":opts.name});
            let reply = broker.call(meta, &pcm).await?;
            if !state
                .sources
                .get(&id)
                .is_ok_and(|r| r.version == record.version)
            {
                return Err(expired());
            }
            let mut map = broker.sessions.lock().map_err(|_| unavailable())?;
            let mut status = Status {
                source: id.clone(),
                ..Status::default()
            };
            if let Some(s) = map.get_mut(&id).filter(|s| s.version == record.version) {
                s.result.names.clone_from(&reply.names);
                if s.owner == p.key_id || p.role == Role::Admin {
                    status = s.result.clone();
                }
            }
            status.names = reply.names;
            status.provider = reply.provider;
            status.model = reply.model;
            status
        }
    };
    if !matches!(opts.op, Poll | List) {
        let audit = if matches!(opts.op, Forget | Stop) {
            crate::audit::AuditAction::Delete
        } else {
            crate::audit::AuditAction::Create
        };
        state.audit.record(
            &p.key_id,
            audit,
            if matches!(opts.op, Enroll | Forget) {
                "speaker"
            } else {
                "speech"
            },
            &id,
            (state.ack_clock)(),
            None,
        );
    }
    Ok(output(result))
}

const SAMPLE_NS: u64 = 62_500;
const WINDOW: usize = 48_000;
#[derive(Default)]
struct Buffer {
    end: Option<u64>,
    pcm: VecDeque<i16>,
}
impl Buffer {
    // Drop retained pre-start audio. Consume only the new suffix, never bridge a gap.
    fn push(&mut self, chunk: &SpeechChunk) -> Option<bool> {
        let last = self.end.replace(chunk.end_ns)?;
        if last == chunk.end_ns {
            return None;
        }
        let delta = chunk.end_ns.saturating_sub(last) / SAMPLE_NS;
        let count = usize::try_from(delta).unwrap_or(usize::MAX);
        let gap = count == 0
            || count > chunk.pcm.len()
            || self.pcm.len().saturating_add(count) > WINDOW * 2;
        if gap {
            self.pcm.clear();
        }
        if count > 0 {
            self.pcm
                .extend(chunk.pcm.iter().rev().take(count.min(WINDOW)).rev());
        }
        Some(gap)
    }
    fn take(&mut self) -> Option<(u64, Vec<u8>)> {
        if self.pcm.len() < WINDOW {
            return None;
        }
        let pcm = self
            .pcm
            .drain(..WINDOW)
            .flat_map(i16::to_le_bytes)
            .collect();
        let rest = u64::try_from(self.pcm.len()).ok()?;
        Some((self.end?.saturating_sub(rest * SAMPLE_NS), pcm))
    }
}
struct Monitor {
    broker: Arc<Broker>,
    source: String,
    owner: String,
    version: crate::concurrency::Version,
    keys: Arc<crate::auth::ApiKeyStore>,
    sources: Arc<dyn crate::resource_store::ResourceRepository>,
    stop: watch::Receiver<()>,
}
impl Monitor {
    fn valid(&self) -> bool {
        self.stop.has_changed().is_ok()
            && self.keys.principal_for_key(&self.owner).is_some_and(|p| {
                p.role.can(Action::Write) && crate::auth::authorize_object(&p, &self.source).is_ok()
            })
            && self
                .sources
                .get(&self.source)
                .is_ok_and(|r| r.version == self.version)
    }
    fn update(&self, f: impl FnOnce(&mut Status)) {
        if let Ok(mut map) = self.broker.sessions.lock() {
            if let Some(s) = map
                .get_mut(&self.source)
                .filter(|s| self.stop.same_channel(&s.stop.subscribe()))
            {
                f(&mut s.result);
            }
        }
    }
    async fn run(mut self) {
        let mut buffer = Buffer::default();
        let mut timer = tokio::time::interval(Duration::from_millis(500));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut absent = 0u32;
        loop {
            tokio::select! { _=self.stop.changed()=>break,_=timer.tick()=>{} }
            if !self.valid() {
                break;
            }
            let audio = Arc::clone(&self.broker.audio);
            let source = self.source.clone();
            let snapshot = tokio::task::spawn_blocking(move || audio.latest(&source))
                .await
                .ok()
                .flatten();
            let Some(gap) = snapshot.as_ref().and_then(|s| buffer.push(s)) else {
                absent += 1;
                if absent == 6 {
                    self.update(|s| s.error = Some("no_audio".into()));
                }
                if absent > 120 {
                    break;
                }
                continue;
            };
            absent = 0;
            if gap {
                self.update(|s| s.dropped += 1);
            }
            let Some((end_ns, pcm)) = buffer.take() else {
                continue;
            };
            if !self.valid() {
                break;
            }
            let utc_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |t| u64::try_from(t.as_millis()).unwrap_or(0));
            let result = self
                .broker
                .call(json!({"op":"transcribe","source":self.source}), &pcm)
                .await;
            if !self.valid() {
                break;
            }
            self.update(|s| {
                if let Ok(reply) = result {
                    s.provider = reply.provider;
                    s.model = reply.model;
                    s.names = reply.names;
                    s.error = None;
                    if !reply.text.trim().is_empty() {
                        if s.segments.len() >= 100 {
                            s.segments.pop_front();
                        }
                        s.segments.push_back(Segment {
                            utc_ms,
                            end_ns: end_ns.to_string(),
                            text: reply.text,
                            speaker: reply.speaker,
                            score: reply.score,
                            identified: reply.identified,
                            ms: reply.ms,
                        });
                    }
                } else {
                    s.dropped += 1;
                    s.error = Some("worker_unavailable".into());
                }
            });
        }
        if let Ok(mut map) = self.broker.sessions.lock() {
            if map
                .get(&self.source)
                .is_some_and(|s| self.stop.same_channel(&s.stop.subscribe()))
            {
                map.remove(&self.source);
            }
        }
    }
}

#[cfg(unix)]
async fn exchange(path: &std::path::Path, meta: &Value, pcm: &[u8]) -> std::io::Result<Reply> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut socket = tokio::net::UnixStream::connect(path).await?;
    let metadata = serde_json::to_vec(meta)?;
    for data in [metadata.as_slice(), pcm] {
        socket
            .write_u32(u32::try_from(data.len()).map_err(|_| std::io::ErrorKind::InvalidData)?)
            .await?;
        socket.write_all(data).await?;
    }
    let n = socket.read_u32().await?;
    if !(1..=32768).contains(&n) {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut data = vec![0; usize::try_from(n).map_err(|_| std::io::ErrorKind::InvalidData)?];
    socket.read_exact(&mut data).await?;
    Ok(serde_json::from_slice(&data)?)
}
#[cfg(not(unix))]
async fn exchange(_: &std::path::Path, _: &Value, _: &[u8]) -> std::io::Result<Reply> {
    Err(std::io::ErrorKind::Unsupported.into())
}
