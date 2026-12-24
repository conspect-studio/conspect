//! Per-source tally for contributors (#1070): is MY source on programme, on
//! preview, or not used, and is it heard?
//!
//! The state is **derived from what the engine composites and mixes**, never
//! from operator labels or external tally buses: the M/E's engine tally
//! (`SwitcherSnapshot::tally`: PGM, the incoming picture while it is drawn,
//! keyer fill/key on air), the sources the programme canvas composited this
//! tick (`EngineTick::sources`, the layout's cell-bound sources), each routed
//! output's on-air feed (`RoutingLive`), and the audio routing document.
//!
//! Rules (design note `docs/architecture/source-tally.md`):
//!
//! * **On programme** — the source's picture is part of what some output
//!   delivers right now: programme `main` (M/E program tally, or a cell of the
//!   programme canvas when no M/E is declared), or any routed output whose
//!   on-air feed is that source, a cell bound to it, or a stored layout with a
//!   cell bound to it. `programmes` names each: `main`, `output:<id>`.
//! * **On preview** — not on programme, and on the M/E's PVW tally (the PVW
//!   source, or a keyer going on with the next take), or the pending target of
//!   a routed output's take.
//! * **Not used** — otherwise.
//! * **Unknown** — the engine readback is missing or older than
//!   [`STALE_AFTER`], or the source is not on this run, or its signal is lost
//!   (`NoSignal` / `Reconnecting`: the picture shown is a slate, not the
//!   contributor). Never a stale "on programme".
//! * **Audible** (a flag, meaningful unless unknown) — the source's sound is in
//!   programme `main`'s mix: with an M/E, it is the PGM (or incoming) source and
//!   its route contributes to the programme bus; without, its route contributes
//!   (`include_in_program_bus && !mute`). A routed output carrying `src:<id>`
//!   audio also counts. Heard but not seen is `not_used` + `audible`.
//!
//! Everything here is pure and runs on the control plane: the sampler reads
//! wait-free latest-state slots and never touches the output clock.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use multiview_core::traits::SourceState;
use serde::{Deserialize, Serialize};

/// A readback older than this is not trusted: the tally reads `unknown`.
pub const STALE_AFTER: Duration = Duration::from_secs(2);

/// The programme name of the one engine programme.
pub const MAIN: &str = "main";

/// A contributor's tally state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum SourceTallyState {
    /// Its picture is on a programme or routed output now.
    OnProgramme,
    /// On a preview bus or the pending target of a take.
    OnPreview,
    /// Neither.
    NotUsed,
    /// The engine readback is missing or stale, or the source is lost.
    Unknown,
}

/// One source's tally, as the stream delivers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SourceTally {
    /// The source id (echoed so a client can assert it).
    pub source_id: String,
    /// The state.
    pub state: SourceTallyState,
    /// Heard in programme `main`'s mix (or a routed output's own audio);
    /// meaningless when `state` is `unknown` (always `false` then).
    pub audible: bool,
    /// The programmes / outputs carrying its picture (`main`, `output:<id>`),
    /// names only; empty unless `on_programme`.
    pub programmes: Vec<String>,
}

impl SourceTally {
    /// The unknown tally of `source_id`.
    #[must_use]
    pub fn unknown(source_id: &str) -> Self {
        Self {
            source_id: source_id.to_owned(),
            state: SourceTallyState::Unknown,
            audible: false,
            programmes: Vec::new(),
        }
    }
}

/// The M/E's engine tally, resolved to source ids (no redaction: the
/// contributor read path is per source).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MeTally {
    /// Sources contributing to the PGM picture (PGM, drawn incoming, keyers).
    pub program: BTreeSet<String>,
    /// Sources on PVW and keyers going on next.
    pub preview: BTreeSet<String>,
    /// The PGM source (background), whose audio the programme carries.
    pub program_source: String,
    /// The incoming source while an AUTO is in flight (its audio ramps in).
    pub incoming: Option<String>,
}

/// One routed output's on-air picture and audio, resolved to source ids.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoutedOutput {
    /// Sources whose pictures the output's on-air feed shows (empty: the
    /// feed is programme `main`, clean or preview — derived elsewhere).
    pub showing: BTreeSet<String>,
    /// Sources the pending take would show.
    pub pending: BTreeSet<String>,
    /// The source whose audio the output carries directly (`src:<id>`).
    pub audio_source: Option<String>,
    /// The output carries programme `main`.
    pub on_program: bool,
}

/// Everything the derivation reads, sampled off the clock.
#[derive(Debug, Clone, Default)]
pub struct TallyInputs {
    /// When the engine readback was last observed advancing (`None`: never).
    pub engine_seen: Option<Instant>,
    /// The programme canvas's sources and their lifecycle this tick.
    pub canvas: HashMap<String, SourceState>,
    /// The M/E tally, when an M/E runs.
    pub me: Option<MeTally>,
    /// Routed outputs by config id.
    pub outputs: BTreeMap<String, RoutedOutput>,
    /// Source ids whose route contributes to the programme bus.
    pub program_audio: BTreeSet<String>,
    /// Every source id of this run.
    pub known: BTreeSet<String>,
}

/// Derive `source_id`'s tally at `now`.
#[must_use]
pub fn derive(inputs: &TallyInputs, source_id: &str, now: Instant) -> SourceTally {
    let fresh = inputs
        .engine_seen
        .is_some_and(|seen| now.saturating_duration_since(seen) <= STALE_AFTER);
    if !fresh || !inputs.known.contains(source_id) {
        return SourceTally::unknown(source_id);
    }
    if matches!(
        inputs.canvas.get(source_id),
        Some(SourceState::NoSignal | SourceState::Reconnecting)
    ) {
        return SourceTally::unknown(source_id);
    }
    let mut programmes = Vec::new();
    let on_main = match &inputs.me {
        Some(me) => me.program.contains(source_id),
        None => inputs.canvas.contains_key(source_id),
    };
    if on_main {
        programmes.push(MAIN.to_owned());
    }
    for (id, output) in &inputs.outputs {
        if output.showing.contains(source_id) {
            programmes.push(format!("output:{id}"));
        }
    }
    let on_preview = inputs
        .me
        .as_ref()
        .is_some_and(|me| me.preview.contains(source_id))
        || inputs
            .outputs
            .values()
            .any(|o| o.pending.contains(source_id));
    let state = if !programmes.is_empty() {
        SourceTallyState::OnProgramme
    } else if on_preview {
        SourceTallyState::OnPreview
    } else {
        SourceTallyState::NotUsed
    };
    let routed = inputs.program_audio.contains(source_id);
    let in_mix = match &inputs.me {
        Some(me) => {
            routed && (me.program_source == source_id || me.incoming.as_deref() == Some(source_id))
        }
        None => routed,
    };
    let direct = inputs
        .outputs
        .values()
        .any(|o| o.audio_source.as_deref() == Some(source_id));
    SourceTally {
        source_id: source_id.to_owned(),
        state,
        audible: in_mix || direct,
        programmes,
    }
}

/// The latest tally of every known source, published by the sampler and read
/// by streams: wait-free for readers, replaced only on change.
#[derive(Debug)]
pub struct SourceTallyBoard {
    tx: tokio::sync::watch::Sender<Arc<BTreeMap<String, SourceTally>>>,
}

impl Default for SourceTallyBoard {
    fn default() -> Self {
        Self::new()
    }
}

impl SourceTallyBoard {
    /// An empty board (every source reads `unknown`).
    #[must_use]
    pub fn new() -> Self {
        let (tx, _) = tokio::sync::watch::channel(Arc::new(BTreeMap::new()));
        Self { tx }
    }

    /// Publish `inputs` at `now`; notifies subscribers only when a tally
    /// changed. Returns the sources whose tally changed.
    #[must_use = "the changed tallies; ignore with `let _` when only publishing"]
    pub fn publish(&self, inputs: &TallyInputs, now: Instant) -> Vec<SourceTally> {
        let next: BTreeMap<String, SourceTally> = inputs
            .known
            .iter()
            .map(|id| (id.clone(), derive(inputs, id, now)))
            .collect();
        let mut changed = Vec::new();
        self.tx.send_if_modified(|current| {
            for (id, tally) in &next {
                if current.get(id) != Some(tally) {
                    changed.push(tally.clone());
                }
            }
            for id in current.keys() {
                if !next.contains_key(id) {
                    changed.push(SourceTally::unknown(id));
                }
            }
            if changed.is_empty() {
                false
            } else {
                *current = Arc::new(next);
                true
            }
        });
        changed
    }

    /// `source_id`'s current tally (`unknown` when not on the board).
    #[must_use]
    pub fn get(&self, source_id: &str) -> SourceTally {
        self.tx
            .borrow()
            .get(source_id)
            .cloned()
            .unwrap_or_else(|| SourceTally::unknown(source_id))
    }

    /// A change subscription.
    #[must_use]
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<Arc<BTreeMap<String, SourceTally>>> {
        self.tx.subscribe()
    }
}

/// Resolve the M/E's engine tally roles to source ids (keyer roles through
/// the published keyer definitions).
#[must_use]
pub fn me_tally(
    snapshot: &multiview_engine::switcher_control::SwitcherSnapshot,
    defs: Option<&multiview_engine::keyer::KeyerDefinitions>,
) -> MeTally {
    use multiview_engine::keyer::{TallyRole, TallySet};
    let resolve = |set: &TallySet| -> BTreeSet<String> {
        set.roles()
            .filter_map(|role| match role {
                TallyRole::Program => Some(snapshot.program.as_str().to_owned()),
                TallyRole::Preview => Some(snapshot.preview.as_str().to_owned()),
                TallyRole::Fill(k) | TallyRole::Key(k) => defs
                    .and_then(|d| d.defs.get(usize::from(k)))
                    .and_then(Option::as_ref)
                    .and_then(|d| match role {
                        TallyRole::Fill(_) => Some(d.fill_id.to_string()),
                        _ => d.key_id.as_deref().map(str::to_owned),
                    }),
            })
            .collect()
    };
    let program = resolve(&snapshot.tally.program);
    // The incoming source is on the programme tally only while drawn; its
    // audio ramps in over the same flight (ADR-0104 §4).
    let incoming = (snapshot.in_flight && program.contains(snapshot.preview.as_str()))
        .then(|| snapshot.preview.as_str().to_owned());
    MeTally {
        program,
        preview: resolve(&snapshot.tally.preview),
        program_source: snapshot.program.as_str().to_owned(),
        incoming,
    }
}

/// The sources a routed feed shows. `Program`, `Clean` and `Preview` show
/// what programme `main` / the M/E show, so they add nothing per source;
/// `Preview` marks the M/E preview as on air for that output.
fn feed_sources(
    feed: &crate::output_routing::RoutedFeed,
    layout: Option<&crate::output_routing::LayoutBody>,
    me: Option<&MeTally>,
) -> (BTreeSet<String>, bool) {
    use crate::output_routing::RoutedFeed;
    match feed {
        RoutedFeed::Program | RoutedFeed::Clean => (BTreeSet::new(), true),
        RoutedFeed::Preview => (me.map(|m| m.preview.clone()).unwrap_or_default(), false),
        RoutedFeed::Source(id) => ([id.clone()].into(), false),
        RoutedFeed::Cell(binding) => ([binding.input.clone()].into(), false),
        RoutedFeed::Layout(_) => (
            layout
                .map(|l| {
                    l.0.layout
                        .cells
                        .iter()
                        .filter_map(|c| c.source.clone())
                        .collect()
                })
                .unwrap_or_default(),
            false,
        ),
    }
}

/// Resolve each routed output's live and pending feeds and its audio.
#[must_use]
pub fn routed_outputs(
    live: &crate::output_routing::RoutingLive,
    me: Option<&MeTally>,
) -> BTreeMap<String, RoutedOutput> {
    live.outputs
        .iter()
        .map(|(id, o)| {
            let (showing, on_program) = o
                .current_feed()
                .map(|f| feed_sources(&f, o.cells.layout.as_ref(), me))
                .unwrap_or_default();
            let pending = o
                .pending_feed()
                .map(|f| feed_sources(&f, o.cells.pending_layout.as_ref(), me).0)
                .unwrap_or_default();
            let audio_source = o
                .audio
                .as_deref()
                .and_then(|a| a.strip_prefix("src:"))
                .map(str::to_owned);
            (
                id.clone(),
                RoutedOutput {
                    showing,
                    pending,
                    audio_source,
                    on_program,
                },
            )
        })
        .collect()
}

/// The sampler's period: well inside [`STALE_AFTER`], cheap (a few map
/// reads), and off the output clock.
pub const SAMPLE_EVERY: Duration = Duration::from_millis(200);

/// Sample the engine's published state into `board` every [`SAMPLE_EVERY`],
/// for ever. Reads only wait-free latest-state slots and stores; never awaits
/// the engine (invariant #10). The engine is "seen" while its tick advances.
pub async fn run_sampler(state: crate::state::AppState, board: Arc<SourceTallyBoard>) {
    let mut interval = tokio::time::interval(SAMPLE_EVERY);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_tick: Option<u64> = None;
    let mut seen: Option<Instant> = None;
    loop {
        interval.tick().await;
        let now = Instant::now();
        let inputs = sample(&state, &mut last_tick, &mut seen, now);
        let _changed = board.publish(&inputs, now);
    }
}

/// One sample of `state` (see [`run_sampler`]).
#[must_use]
pub fn sample(
    state: &crate::state::AppState,
    last_tick: &mut Option<u64>,
    seen: &mut Option<Instant>,
    now: Instant,
) -> TallyInputs {
    let latest = state.engine.state.latest();
    let tick = latest.as_ref().and_then(|s| s.tick());
    if let Some(t) = tick {
        if *last_tick != Some(t.tick) {
            *last_tick = Some(t.tick);
            *seen = Some(now);
        }
    }
    let canvas = tick.map(|t| t.sources.as_ref().clone()).unwrap_or_default();
    let me = state.switcher.as_ref().and_then(|control| {
        let snapshot = control.snapshot()?;
        Some(me_tally(&snapshot, control.keyer_definitions().as_deref()))
    });
    let outputs = state
        .output_routing
        .as_ref()
        .and_then(|control| control.routing.snapshot())
        .map(|live| routed_outputs(&live, me.as_ref()))
        .unwrap_or_default();
    let program_audio = state
        .audio_routing
        .snapshot()
        .0
        .map(|routing| {
            routing
                .routes
                .iter()
                .filter(|r| r.contributes_to_program())
                .map(|r| r.input_id.clone())
                .collect()
        })
        .unwrap_or_default();
    let known = crate::routes::sources::accepted_sources_system(state)
        .into_iter()
        .map(|source| source.id)
        .collect();
    TallyInputs {
        engine_seen: *seen,
        canvas,
        me,
        outputs,
        program_audio,
        known,
    }
}

/// Why a contributor session may not read a source's tally.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContributorReject {
    /// Not a contributor session (or revoked): 401.
    Unauthorized,
    /// A session for another object (or a play session): 403.
    Forbidden,
    /// The session ended: the stream sends `ended` and closes (410 at open).
    Ended,
    /// The authority cannot decide now: 503.
    Unavailable,
}

/// The contributor-session check (#1070): may the holder of `token` read the
/// tally of `source_id`, i.e. is its session's object exactly that source?
/// Implemented by the account-grant store (`AccountGrants::authorize_publish`);
/// absent, only control-plane principals may read.
pub trait ContributorAuthority: Send + Sync {
    /// `Ok` only when `token` is a live session for exactly `source_id`.
    ///
    /// # Errors
    /// The [`ContributorReject`] for any other case.
    fn authorize(&self, token: &str, source_id: &str) -> Result<(), ContributorReject>;
}

/// How often the stream re-checks its credential and sends a heartbeat.
pub const HEARTBEAT_EVERY: Duration = Duration::from_secs(1);
/// How often a contributor session is re-authorized on an open stream.
pub const REAUTH_EVERY: Duration = Duration::from_secs(5);
/// The reconnect delay the stream advertises (`retry:`), in milliseconds.
pub const RETRY_MS: u64 = 2_000;

/// The credential an open stream re-checks.
#[derive(Clone)]
enum Holder {
    Contributor(Arc<dyn ContributorAuthority>, String),
    Principal,
}

fn reject_response(reject: ContributorReject) -> axum::response::Response {
    use axum::response::IntoResponse;
    let (status, slug, title) = match reject {
        ContributorReject::Unauthorized => (401, "unauthorized", "Missing or invalid credentials"),
        ContributorReject::Forbidden => (403, "forbidden", "Not this session's source"),
        ContributorReject::Ended => (410, "session-ended", "The contributor session ended"),
        ContributorReject::Unavailable => {
            (503, "unavailable", "The session authority is unavailable")
        }
    };
    crate::problem::Problem::new(status, slug, title).into_response()
}

/// The raw `Authorization: Bearer` token, if any.
fn bearer(headers: &axum::http::HeaderMap) -> Option<&str> {
    headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
}

/// Authorize a tally read of `source_id`: a contributor session for exactly
/// that source, or a control-plane principal with Read on its object.
fn authorize_read(
    state: &crate::state::AppState,
    parts: &axum::http::request::Parts,
    source_id: &str,
) -> Result<Holder, axum::response::Response> {
    use axum::response::IntoResponse;
    if let (Some(authority), Some(token)) =
        (state.contributor_authority.as_ref(), bearer(&parts.headers))
    {
        match authority.authorize(token, source_id) {
            Ok(()) => return Ok(Holder::Contributor(Arc::clone(authority), token.to_owned())),
            // Not a live contributor credential: try the control-plane path,
            // and answer 401 if that fails too.
            Err(ContributorReject::Unauthorized) => {}
            Err(other) => return Err(reject_response(other)),
        }
    }
    let principal =
        crate::routes::authenticate_principal(parts, state).map_err(IntoResponse::into_response)?;
    principal
        .role
        .require(crate::auth::Action::Read)
        .map_err(IntoResponse::into_response)?;
    crate::auth::authorize_object(&principal, source_id).map_err(IntoResponse::into_response)?;
    Ok(Holder::Principal)
}

/// One SSE frame of `tally`, with `id:` = the board sequence.
fn tally_frame(tally: &SourceTally, seq: u64) -> axum::response::sse::Event {
    axum::response::sse::Event::default()
        .event("tally")
        .id(seq.to_string())
        .data(serde_json::to_string(tally).unwrap_or_default())
}

/// `GET /api/v1/sources/{id}/tally`: a server-sent-event stream of the
/// source's tally. On connect (with or without `Last-Event-ID`) a `tally`
/// snapshot; then a `tally` event on every change, a `: hb` comment every
/// second, and `unknown` whenever the readback goes stale. A contributor
/// session is re-checked every [`REAUTH_EVERY`]: when it ends the stream sends
/// `ended {reason}` and closes; when it is revoked it closes (the next
/// connect gets 401).
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        get,
        path = "/api/v1/sources/{id}/tally",
        tag = "sources",
        params(("id" = String, Path, description = "Source id.")),
        responses(
            (status = 200, description = "Server-sent events: `tally` (a SourceTally; snapshot on connect, then on change), `: hb` every second, `ended {reason}` when the contributor session ends.", body = SourceTally, content_type = "text/event-stream"),
            (status = 401, description = "Missing, invalid or revoked credentials.", body = crate::problem::Problem),
            (status = 403, description = "Not this session's source, or not authorized to read it.", body = crate::problem::Problem),
            (status = 410, description = "The contributor session ended.", body = crate::problem::Problem),
            (status = 503, description = "The session authority is unavailable.", body = crate::problem::Problem),
        ),
    )
)]
pub(crate) async fn stream_tally(
    axum::extract::State(state): axum::extract::State<crate::state::AppState>,
    axum::extract::Path(source_id): axum::extract::Path<String>,
    request: axum::extract::Request,
) -> axum::response::Response {
    use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
    use axum::response::IntoResponse;
    let (parts, _) = request.into_parts();
    let holder = match authorize_read(&state, &parts, &source_id) {
        Ok(holder) => holder,
        Err(response) => return response,
    };
    let board = Arc::clone(&state.source_tally);
    let stream = async_stream::stream! {
        let mut rx = board.subscribe();
        let mut seq: u64 = 1;
        let mut last = board.get(&source_id);
        yield Ok::<_, std::convert::Infallible>(
            tally_frame(&last, seq).retry(Duration::from_millis(RETRY_MS)),
        );
        let mut beat = tokio::time::interval(HEARTBEAT_EVERY);
        beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        beat.tick().await;
        let mut last_auth = Instant::now();
        loop {
            let changed = tokio::select! {
                _ = beat.tick() => false,
                res = rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                    true
                }
            };
            if let Holder::Contributor(authority, token) = &holder {
                if last_auth.elapsed() >= REAUTH_EVERY {
                    last_auth = Instant::now();
                    match authority.authorize(token, &source_id) {
                        Ok(()) | Err(ContributorReject::Unavailable) => {}
                        Err(reason) => {
                            let reason = match reason {
                                ContributorReject::Ended => "session_ended",
                                ContributorReject::Forbidden => "forbidden",
                                _ => "revoked",
                            };
                            yield Ok(SseEvent::default()
                                .event("ended")
                                .data(serde_json::json!({ "reason": reason }).to_string()));
                            break;
                        }
                    }
                }
            }
            let now = board.get(&source_id);
            if changed && now != last {
                seq += 1;
                yield Ok(tally_frame(&now, seq));
                last = now;
            } else if !changed {
                yield Ok(SseEvent::default().comment("hb"));
            }
        }
    };
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn set(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|s| (*s).to_owned()).collect()
    }

    /// A live run with an M/E: cam1 on PGM, cam2 on PVW, phone routed to the
    /// programme bus, every source live.
    fn me_run(now: Instant) -> TallyInputs {
        TallyInputs {
            engine_seen: Some(now),
            canvas: [("cam1".to_owned(), SourceState::Live)].into(),
            me: Some(MeTally {
                program: set(&["cam1"]),
                preview: set(&["cam2"]),
                program_source: "cam1".into(),
                incoming: None,
            }),
            outputs: BTreeMap::new(),
            program_audio: set(&["cam1", "cam2", "phone"]),
            known: set(&["cam1", "cam2", "phone", "gfx"]),
        }
    }

    fn state(inputs: &TallyInputs, id: &str, now: Instant) -> (SourceTallyState, bool) {
        let t = derive(inputs, id, now);
        (t.state, t.audible)
    }

    #[test]
    fn a_take_moves_programme_and_preview_and_the_audio_follows() {
        let now = Instant::now();
        let mut run = me_run(now);
        assert_eq!(
            state(&run, "cam1", now),
            (SourceTallyState::OnProgramme, true)
        );
        assert_eq!(
            state(&run, "cam2", now),
            (SourceTallyState::OnPreview, false)
        );
        assert_eq!(derive(&run, "cam1", now).programmes, vec!["main"]);
        // CUT: PVW and PGM swap.
        let me = run.me.as_mut().unwrap();
        me.program = set(&["cam2"]);
        me.preview = set(&["cam1"]);
        me.program_source = "cam2".into();
        assert_eq!(
            state(&run, "cam2", now),
            (SourceTallyState::OnProgramme, true)
        );
        assert_eq!(
            state(&run, "cam1", now),
            (SourceTallyState::OnPreview, false)
        );
    }

    #[test]
    fn during_a_transition_both_pictures_and_both_sounds_are_on_programme() {
        let now = Instant::now();
        let mut run = me_run(now);
        let me = run.me.as_mut().unwrap();
        // The engine adds the incoming source to the programme tally only once
        // it is drawn (MIX p > 0, a DIP past its switch point).
        me.program = set(&["cam1", "cam2"]);
        me.preview = set(&["cam2"]);
        me.incoming = Some("cam2".into());
        assert_eq!(
            state(&run, "cam1", now),
            (SourceTallyState::OnProgramme, true)
        );
        assert_eq!(
            state(&run, "cam2", now),
            (SourceTallyState::OnProgramme, true)
        );
    }

    #[test]
    fn a_keyer_fill_on_air_is_on_programme_but_not_heard() {
        let now = Instant::now();
        let mut run = me_run(now);
        run.me.as_mut().unwrap().program.insert("gfx".into());
        assert_eq!(
            state(&run, "gfx", now),
            (SourceTallyState::OnProgramme, false)
        );
    }

    #[test]
    fn heard_but_not_seen_is_not_used_and_audible_without_an_m_e() {
        let now = Instant::now();
        let mut run = me_run(now);
        run.me = None;
        // No M/E: the programme is the canvas; phone mixes but has no cell.
        assert_eq!(state(&run, "phone", now), (SourceTallyState::NotUsed, true));
        assert_eq!(
            state(&run, "cam1", now),
            (SourceTallyState::OnProgramme, true)
        );
        // A muted route is silent.
        run.program_audio.remove("phone");
        assert_eq!(
            state(&run, "phone", now),
            (SourceTallyState::NotUsed, false)
        );
    }

    #[test]
    fn with_an_m_e_only_the_programme_source_is_heard() {
        let now = Instant::now();
        let run = me_run(now);
        // phone is routed, but the M/E's programme audio follows PGM.
        assert_eq!(
            state(&run, "phone", now),
            (SourceTallyState::NotUsed, false)
        );
    }

    #[test]
    fn a_routed_output_carrying_the_source_puts_it_on_programme() {
        let now = Instant::now();
        let mut run = me_run(now);
        run.outputs.insert(
            "return_phone".into(),
            RoutedOutput {
                showing: set(&["phone"]),
                audio_source: Some("phone".into()),
                ..RoutedOutput::default()
            },
        );
        let t = derive(&run, "phone", now);
        assert_eq!(t.state, SourceTallyState::OnProgramme);
        assert!(t.audible);
        assert_eq!(t.programmes, vec!["output:return_phone"]);
        // A pending take to it is a preview.
        run.outputs.get_mut("return_phone").unwrap().showing.clear();
        run.outputs.get_mut("return_phone").unwrap().pending = set(&["phone"]);
        assert_eq!(
            derive(&run, "phone", now).state,
            SourceTallyState::OnPreview
        );
    }

    #[test]
    fn a_stale_or_missing_readback_is_unknown_never_a_stale_on_programme() {
        let now = Instant::now();
        let mut run = me_run(now);
        let later = now + STALE_AFTER + Duration::from_millis(1);
        assert_eq!(derive(&run, "cam1", later), SourceTally::unknown("cam1"));
        assert_eq!(
            derive(&run, "cam1", now + STALE_AFTER).state,
            SourceTallyState::OnProgramme,
            "fresh up to the bound"
        );
        run.engine_seen = None;
        assert_eq!(derive(&run, "cam1", now).state, SourceTallyState::Unknown);
    }

    #[test]
    fn a_lost_source_is_unknown_and_a_stale_frame_is_still_shown() {
        let now = Instant::now();
        let mut run = me_run(now);
        for lost in [SourceState::NoSignal, SourceState::Reconnecting] {
            run.canvas.insert("cam1".into(), lost);
            let t = derive(&run, "cam1", now);
            assert_eq!(t.state, SourceTallyState::Unknown, "{lost:?}");
            assert!(!t.audible && t.programmes.is_empty());
        }
        // Stale: the compositor holds the contributor's last-good frame on air.
        run.canvas.insert("cam1".into(), SourceState::Stale);
        assert_eq!(
            derive(&run, "cam1", now).state,
            SourceTallyState::OnProgramme
        );
    }

    #[test]
    fn a_source_not_on_this_run_is_unknown() {
        let now = Instant::now();
        assert_eq!(
            derive(&me_run(now), "elsewhere", now).state,
            SourceTallyState::Unknown
        );
    }

    /// The sampler reads the real control-plane state: the published engine
    /// tick (sources composited this tick), the accepted sources and the audio
    /// routing document. Without an M/E a composited cell is on programme;
    /// a tick that stops advancing goes unknown after [`STALE_AFTER`].
    #[test]
    fn the_sampler_derives_from_the_published_engine_tick_and_goes_stale() {
        use crate::resource_store::ResourceInput;
        let (tx, _rx) = crate::command_bus(4);
        let (keys, _) = crate::auth::provision_admin_keys(Some("fixture".into()));
        let state = crate::state::AppState::new(
            Arc::new(multiview_engine::EnginePublisher::new(64)),
            tx,
            Arc::new(crate::InMemoryRepository::new()),
            Arc::new(keys),
        );
        for id in ["cam1", "phone"] {
            state
                .sources
                .create(
                    id,
                    ResourceInput {
                        name: id.into(),
                        body: serde_json::json!({ "id": id, "kind": "test" }),
                    },
                )
                .unwrap();
        }
        let routing: multiview_config::AudioRouting = toml::from_str(
            "sample_rate_hz = 48000\n[[routes]]\ninput_id = \"phone\"\n\
             channels = { kind = \"stereo\" }\ninclude_in_program_bus = true\n",
        )
        .unwrap();
        let version = state.audio_routing.version();
        state.audio_routing.replace_if(version, routing).unwrap();
        let publish = |tick: u64| {
            let projection: crate::state::EngineProjection =
                Arc::new(|_: &crate::state::EngineTick| serde_json::Value::Null);
            state
                .engine
                .publish_state(crate::state::EngineStateSnapshot::new(
                    crate::state::EngineTick {
                        tick,
                        pts_ns: 0,
                        width: 64,
                        height: 64,
                        sources: Arc::new([("cam1".to_owned(), SourceState::Live)].into()),
                    },
                    &projection,
                ));
        };
        let (mut last, mut seen) = (None, None);
        let t0 = Instant::now();
        let none = sample(&state, &mut last, &mut seen, t0);
        assert_eq!(derive(&none, "cam1", t0).state, SourceTallyState::Unknown);
        publish(1);
        let run = sample(&state, &mut last, &mut seen, t0);
        assert_eq!(run.known, set(&["cam1", "phone"]));
        assert_eq!(
            state_of(&run, "cam1", t0),
            (SourceTallyState::OnProgramme, false)
        );
        assert_eq!(
            state_of(&run, "phone", t0),
            (SourceTallyState::NotUsed, true)
        );
        // The same tick sampled later: the engine has not been seen since t0.
        let later = t0 + STALE_AFTER + Duration::from_millis(1);
        let stuck = sample(&state, &mut last, &mut seen, later);
        assert_eq!(
            derive(&stuck, "cam1", later).state,
            SourceTallyState::Unknown
        );
        publish(2);
        let moved = sample(&state, &mut last, &mut seen, later);
        assert_eq!(
            derive(&moved, "cam1", later).state,
            SourceTallyState::OnProgramme
        );
    }

    fn state_of(inputs: &TallyInputs, id: &str, now: Instant) -> (SourceTallyState, bool) {
        state(inputs, id, now)
    }

    #[test]
    fn the_board_notifies_only_on_change_and_drops_to_unknown_when_removed() {
        let now = Instant::now();
        let board = SourceTallyBoard::new();
        assert_eq!(board.get("cam1").state, SourceTallyState::Unknown);
        let mut rx = board.subscribe();
        let run = me_run(now);
        assert_eq!(board.publish(&run, now).len(), 4);
        assert!(rx.has_changed().unwrap());
        rx.borrow_and_update();
        assert!(
            board.publish(&run, now).is_empty(),
            "same inputs: no change"
        );
        assert!(!rx.has_changed().unwrap());
        assert_eq!(board.get("cam1").state, SourceTallyState::OnProgramme);
        let mut gone = run.clone();
        gone.known.remove("cam1");
        let changed = board.publish(&gone, now);
        assert_eq!(changed, vec![SourceTally::unknown("cam1")]);
        assert_eq!(board.get("cam1").state, SourceTallyState::Unknown);
    }
}
