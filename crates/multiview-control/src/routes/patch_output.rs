//! Output slots in the patch panel (ADR-0110, output-routing §12.4, §12.8,
//! #342 B2): the `outputs` section of `GET /api/v1/patch`, and the output
//! crosspoints of `POST /patch/plan` and `POST /patch/take`.
//!
//! A single-output request (a set over several destinations is
//! [`super::patch_set`], #308) patches the slots of ONE output: its video slot 0 (`{source}`,
//! `{bus}` or `{layout}`: a stored layout, ADR-0108 slice 3) and optionally audio slot 0 with `"follow"`, which rides the
//! video take. Other slots are fixed by config in this slice. The take goes
//! through [`super::output_routing::take_output_slot0`], the same machinery
//! as `POST /routing/output/take` (that route is the slot-0 alias).

use axum::response::Response;
use multiview_config::{AudioFeed, OutputBus, VideoFeed};
use serde_json::{json, Value};

use super::output_routing::{
    capacity_text, config_id_of, resolve_feed, routing_unavailable, take_output_slot0, SlotTake,
};
use super::patch::{
    problem, PatchCrosspoint, PatchPlan, PatchRefusal, PatchRequest, PlannedCrosspoint, SlotCost,
};
use crate::auth::Principal;
use crate::concurrency::IdempotencyKey;
use crate::error::{ControlError, ControlResult};
use crate::output_routing::PlanRefusal;
use crate::state::AppState;

/// Whether `principal` passes the output end for `output`: object AND output
/// axis, the one destination check of the patch routes, the alias and
/// `GET /routing` ([`super::output_routing::authorize_output_end`]).
pub(crate) fn may_patch_output(principal: &Principal, output: &str) -> bool {
    super::output_routing::authorize_output_end(principal, output).is_ok()
}

/// An output patch changes one or both media; omitted slots stay untouched.
pub(super) struct OutputPatch {
    pub output: String,
    pub video: Option<VideoFeed>,
    pub audio: Option<AudioFeed>,
    /// The authorized producer of a discrete track, never inferred by name.
    pub track_owner: Option<String>,
}

/// Whether any crosspoint addresses an output slot.
pub(crate) fn has_output(req: &PatchRequest) -> bool {
    req.crosspoints
        .iter()
        .any(|xp| xp.destination.output.is_some() || xp.destination.slot.is_some())
}

fn video_feed(xp: &PatchCrosspoint) -> Result<VideoFeed, Box<Response>> {
    let refuse = |detail: &str| Box::new(problem(422, "unknown-source", detail.to_owned()));
    let Value::Object(map) = &xp.source else {
        return Err(refuse(
            "an output video slot takes {\"source\": id}, {\"layout\": id} or {\"bus\": \"program\"|\"preview\"|\"clean\"}",
        ));
    };
    if map.len() != 1 {
        return Err(refuse("a crosspoint source names exactly one feed"));
    }
    if let Some(id) = map.get("source").and_then(Value::as_str) {
        return Ok(VideoFeed::Source(id.to_owned()));
    }
    // A stored layout (ADR-0108 slice 3, #306): its id is authorized by the
    // patch route's `authorize`, its whole source closure by `resolve_feed`
    // (plan, take and a replay alike).
    if let Some(id) = map.get("layout").and_then(Value::as_str) {
        return Ok(VideoFeed::Layout(id.to_owned()));
    }
    if let Some(cell) = map.get("cell") {
        return serde_json::from_value(cell.clone())
            .map(VideoFeed::Cell)
            .map_err(|_| refuse("invalid layout cell address"));
    }
    match map.get("bus").and_then(Value::as_str) {
        Some("program") => Ok(VideoFeed::Bus(OutputBus::Program)),
        Some("preview") => Ok(VideoFeed::Bus(OutputBus::Preview)),
        Some("clean") => Ok(VideoFeed::Bus(OutputBus::Clean)),
        Some(_) => Err(refuse("unknown bus; use program, preview or clean")),
        None => Err(refuse(
            "an output video slot takes {\"source\": id}, {\"layout\": id} or {\"bus\": ...}",
        )),
    }
}

fn audio_feed(value: &Value) -> Result<AudioFeed, Box<Response>> {
    if value.as_str() == Some("follow") {
        return Ok(AudioFeed::Follow);
    }
    if value == &json!({"bus":"program"}) {
        return Ok(AudioFeed::Program);
    }
    if let (Some(owner), Some(track)) = (
        value.get("source").and_then(Value::as_str),
        value.get("track").and_then(Value::as_str),
    ) {
        if !owner.is_empty()
            && !track.is_empty()
            && value.as_object().is_some_and(|fields| fields.len() == 2)
        {
            return Ok(AudioFeed::Tracks(vec![track.to_owned()]));
        }
    }
    value
        .as_object()
        .filter(|fields| fields.len() == 1)
        .and_then(|fields| fields.get("source"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(|id| AudioFeed::Source(id.to_owned()))
        .ok_or_else(|| {
            Box::new(problem(
                422,
                "slot-medium-mismatch",
                "expected follow, the program mix bus or a source audio bus",
            ))
        })
}

pub(super) fn shape(req: &PatchRequest) -> Result<OutputPatch, Box<Response>> {
    let mut output: Option<&str> = None;
    let mut video: Option<VideoFeed> = None;
    let mut audio = None;
    let mut track_owner = None;
    for xp in &req.crosspoints {
        let d = &xp.destination;
        let Some(this) = d.output.as_deref() else {
            // A mixer crosspoint beside an output one is a set (#308); here
            // (one output's members) it never is.
            return Err(Box::new(problem(
                422,
                "unknown-slot",
                "a destination is a mixer input or an output slot",
            )));
        };
        if d.mixer.is_some() || d.input.is_some() {
            return Err(Box::new(problem(
                422,
                "unknown-slot",
                "a destination is a mixer input or an output slot, not both",
            )));
        }
        if output.is_some_and(|o| o != this) {
            // Two outputs are a set (#308); one output's members never are.
            return Err(Box::new(problem(
                422,
                "unknown-slot",
                "one output's crosspoints name one output",
            )));
        }
        output = Some(this);
        let slot = d.slot.unwrap_or(0);
        match xp.plane.as_str() {
            "video" => {
                if slot != 0 {
                    return Err(Box::new(problem(
                        422,
                        "unknown-slot",
                        format!("video slot {slot} does not exist: every output has one video slot (0) in this release"),
                    )));
                }
                if video.is_some() {
                    return Err(Box::new(problem(
                        422,
                        "unknown-slot",
                        "video slot 0 appears twice in one patch",
                    )));
                }
                video = Some(video_feed(xp)?);
            }
            "audio" => {
                if slot != 0 {
                    return Err(Box::new(problem(
                        422,
                        "slot-medium-mismatch",
                        "audio slots above 0 are fixed by the output's configuration",
                    )));
                }
                if audio.is_some() {
                    return Err(Box::new(problem(
                        422,
                        "unknown-slot",
                        "audio slot 0 appears twice in one patch",
                    )));
                }
                audio = Some(audio_feed(&xp.source)?);
                if matches!(audio, Some(AudioFeed::Tracks(_))) {
                    track_owner = xp
                        .source
                        .get("source")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
            }
            "subtitle" => {
                return Err(Box::new(problem(
                    422,
                    "slot-medium-mismatch",
                    "subtitle slots arrive with subtitle routing (#345)",
                )));
            }
            other => {
                return Err(Box::new(problem(
                    422,
                    "slot-medium-mismatch",
                    format!("unknown plane {other:?}; use video, audio or subtitle"),
                )));
            }
        }
    }
    let Some(output) = output else {
        return Err(Box::new(problem(
            422,
            "unknown-slot",
            "an output patch needs a video or audio slot 0",
        )));
    };
    Ok(OutputPatch {
        output: output.to_owned(),
        video,
        audio,
        track_owner,
    })
}

fn refusal(kind: &str, detail: impl Into<String>) -> PatchRefusal {
    PatchRefusal {
        kind: kind.to_owned(),
        detail: detail.into(),
    }
}

/// Audio and aggregate cost must use the same resolved owner as video.
pub(super) struct SlotPlan {
    pub plan: PatchPlan,
    pub feed: Option<crate::output_routing::RoutedFeed>,
}

fn slot_cost(
    principal: &Principal,
    planned: &crate::output_routing::SlotPlan,
    history: Option<super::output_routing::FrameStoreCost>,
) -> (SlotCost, Option<PatchRefusal>) {
    let global = principal.is_global();
    let refusal = if !planned.cost.fits() {
        Some(refusal(
            "capacity",
            capacity_text(
                principal,
                planned.cost.sessions_in_use,
                planned.cost.sessions_max,
            ),
        ))
    } else if history.is_some_and(|h| !h.fits) {
        Some(refusal(
            "frame-store-capacity",
            super::output_routing::HISTORY_REFUSAL,
        ))
    } else {
        None
    };
    (
        SlotCost {
            history,
            new_encoders: u8::from(planned.cost.needs_encoder),
            converts: planned.converts,
            sessions_in_use: global.then_some(planned.cost.sessions_in_use),
            sessions_max: global.then_some(planned.cost.sessions_max),
            fits: refusal.is_none(),
        },
        refusal,
    )
}

/// Plan an output patch (after role, count, authorization and shape).
fn video_plan(
    state: &AppState,
    principal: &Principal,
    req: &PatchRequest,
    output: &str,
    video: &VideoFeed,
    layout: Option<&super::output_routing::LayoutRead>,
) -> ControlResult<Result<SlotPlan, Response>> {
    let Some(control) = state.output_routing.as_ref() else {
        return Ok(Err(routing_unavailable()));
    };
    let Some(config_id) = config_id_of(state, output)? else {
        return Err(ControlError::NotFound {
            kind: "output",
            id: output.to_owned(),
        });
    };
    let mut planned_path = "P1";
    let mut passthrough: Option<String> = None;
    let mut cost = None;
    let refused: Option<PatchRefusal>;
    let resolved = resolve_feed(state, principal, video, layout)?;
    let owner = resolved.as_ref().ok().map(|(feed, _)| feed.clone());
    match resolved {
        Err((_, "unknown-feed", _)) => {
            refused = Some(refusal(
                "unknown-source",
                "the feed does not exist or cannot be routed",
            ));
        }
        // `layout-not-admissible` (another canvas, unsolvable, translucent).
        Err((_, kind, detail)) => refused = Some(refusal(kind, detail)),
        Ok((feed, body)) => match control.routing.plan_slot(&config_id, &feed) {
            Ok(planned) => {
                planned_path = planned.path.as_str();
                passthrough.clone_from(&planned.passthrough);
                let history = super::output_routing::history_cost(control, body.as_ref());
                let (charge, reason) = slot_cost(principal, &planned, history);
                cost = Some(charge);
                refused = reason;
            }
            Err(PlanRefusal::SwitcherRequired) => {
                refused = Some(refusal(
                    "switcher-required",
                    "Preview and Clean need a switcher (M/E) in this run",
                ));
            }
            Err(PlanRefusal::CleanUnavailableWithDsk) => {
                refused = Some(refusal(
                    super::output_routing::CLEAN_UNAVAILABLE_WITH_DSK,
                    super::output_routing::CLEAN_WITH_DSK_TEXT,
                ));
            }
            Err(PlanRefusal::OutputKindUnroutable) => {
                refused = Some(refusal(
                    "output-kind-unroutable",
                    "This output's kind cannot switch feeds live in this release",
                ));
            }
            Err(PlanRefusal::AudioUnsupported) => {
                refused = Some(refusal(
                    "audio-unsupported",
                    "This output cannot carry a routed audio feed",
                ));
            }
            Err(PlanRefusal::AuxCapacity { active, max }) => {
                refused = Some(refusal(
                    "aux-capacity",
                    super::output_routing::aux_capacity_text(principal, active, max),
                ));
            }
        },
    }
    let mut crosspoints = Vec::with_capacity(req.crosspoints.len());
    for xp in &req.crosspoints {
        let video = xp.plane == "video";
        crosspoints.push(PlannedCrosspoint {
            cell_owner: match &owner {
                Some(crate::output_routing::RoutedFeed::Cell(binding)) if video => {
                    Some(binding.input.clone())
                }
                _ => None,
            },
            destination: xp.destination.clone(),
            path: if video { planned_path } else { "follow" },
            passthrough: if video { passthrough.clone() } else { None },
            on_air: false,
            cost: if video { cost.clone() } else { None },
            refusal: if video { refused.clone() } else { None },
            note: None,
        });
    }
    Ok(Ok(SlotPlan {
        feed: owner,
        plan: PatchPlan {
            class: "class1",
            can_take: refused.is_none(),
            crosspoints,
        },
    }))
}

pub(super) fn plan(
    state: &AppState,
    principal: &Principal,
    req: &PatchRequest,
    patch: &OutputPatch,
    layout: Option<&super::output_routing::LayoutRead>,
) -> ControlResult<Result<SlotPlan, Response>> {
    plan_slots(
        state,
        principal,
        req,
        &patch.output,
        patch.video.as_ref(),
        (patch.audio.as_ref(), patch.track_owner.as_deref()),
        layout,
    )
}

fn plan_slots(
    state: &AppState,
    principal: &Principal,
    req: &PatchRequest,
    output_id: &str,
    video: Option<&VideoFeed>,
    selection: (Option<&AudioFeed>, Option<&str>),
    layout: Option<&super::output_routing::LayoutRead>,
) -> ControlResult<Result<SlotPlan, Response>> {
    let mut result = if let Some(feed) = video {
        match video_plan(state, principal, req, output_id, feed, layout)? {
            Ok(plan) => plan,
            Err(response) => return Ok(Err(response)),
        }
    } else {
        SlotPlan {
            feed: None,
            plan: PatchPlan {
                class: "class1",
                can_take: true,
                crosspoints: req
                    .crosspoints
                    .iter()
                    .map(|xp| PlannedCrosspoint {
                        cell_owner: None,
                        destination: xp.destination.clone(),
                        path: "follow",
                        passthrough: None,
                        on_air: false,
                        cost: None,
                        refusal: None,
                        note: None,
                    })
                    .collect(),
            },
        }
    };
    let (Some(audio), owner) = selection else {
        return Ok(Ok(result));
    };
    let Some(control) = &state.output_routing else {
        return Ok(Err(routing_unavailable()));
    };
    let output = super::output_routing::output_of(state, output_id)?.ok_or_else(|| {
        ControlError::NotFound {
            kind: "output",
            id: output_id.to_owned(),
        }
    })?;
    let video = &result.feed;
    let reason =
        match super::output_routing::resolve_audio(state, principal, &output, audio, owner)? {
            Err((_, r)) => Some(refusal(&r.kind, r.detail)),
            Ok(choice) => {
                match control
                    .routing
                    .plan_audio(&output.id(), video.as_ref(), Some(&choice))
                {
                    Ok(_) => None,
                    Err(PlanRefusal::OutputKindUnroutable) => Some(refusal(
                        "output-kind-unroutable",
                        "This output cannot switch feeds live",
                    )),
                    Err(_) => Some(refusal(
                        "audio-unsupported",
                        "This output cannot carry the requested audio",
                    )),
                }
            }
        };
    result.plan.can_take &= reason.is_none();
    for (xp, row) in req.crosspoints.iter().zip(&mut result.plan.crosspoints) {
        if xp.plane == "audio" {
            if !matches!(audio, AudioFeed::Follow) {
                row.path = "audio";
            }
            row.refusal.clone_from(&reason);
        }
    }
    Ok(Ok(result))
}

/// Take an output patch through the slot-0 take machinery. `Ok(op)` is the
/// operation id to answer `202 {operation_id, status:"accepted"}` with (a
/// replay answers its own first operation).
pub(super) fn take(
    state: &AppState,
    principal: &Principal,
    idem: &IdempotencyKey,
    patch: &OutputPatch,
    layout: Option<&super::output_routing::LayoutRead>,
) -> ControlResult<Result<String, Response>> {
    if idem.0.as_deref().is_none_or(|k| k.trim().is_empty()) {
        return Err(ControlError::Validation(
            "Idempotency-Key is required".into(),
        ));
    }
    Ok(
        // Audio slot 0 `follow`, when named, rides the video take as the
        // alias's `audio: "follow"` (same engine request, same take record,
        // so the two routes replay each other); omitted, the output's audio
        // choice is kept (`None`), as the alias without `audio` (T-M1).
        match take_output_slot0(
            state,
            principal,
            idem,
            &patch.output,
            patch.video.as_ref(),
            (patch.audio.as_ref(), patch.track_owner.as_deref()),
            layout,
        )? {
            SlotTake::Accepted(op) => Ok(op),
            SlotTake::Replay(replay) => Ok(replay.operation_id.to_string()),
            SlotTake::Refused(response) => Err(response),
        },
    )
}

/// The `outputs` section of `GET /patch`: every output the caller passes the
/// output axis for, with its format, video slot 0 (from the engine readback;
/// a feed it cannot read is `{redacted:true}`) and audio slots (from config).
pub(crate) async fn outputs_view(
    state: &AppState,
    principal: &Principal,
) -> ControlResult<Vec<Value>> {
    let resources = crate::boot_model::accepted_resources(state, "outputs")?
        .map_or_else(|| state.outputs.list(), Ok)?;
    // The accepted crosspoints (#342 review M3): audio slot 0 reports the
    // output's accepted audio feed exactly as `GET /routing` projects it.
    let config: multiview_config::MultiviewConfig =
        serde_json::from_value(crate::boot_model::current_desired_config(state)?)
            .map_err(|e| ControlError::Repository(format!("desired configuration: {e}")))?;
    let feeds = config.output_feeds();
    let live = state
        .output_routing
        .as_ref()
        .and_then(|c| c.routing.snapshot());
    let redacted = json!({ "redacted": true });
    // A layout feed is readable only with Read on the layout AND every
    // source it shows (§6.3), exactly as `GET /routing` redacts it. Only the
    // layouts the live readback names for an output this caller may see are
    // read (#342 review T-I2), each once, through the bounded off-handler
    // [`super::output_routing::read_layout`] (a caller without Read on the
    // layout id costs no read: it is redacted regardless). Never a
    // synchronous whole-library list on the async handler.
    let layouts = layouts_on_air(state, principal, &resources, live.as_ref()).await?;
    let mut out = Vec::new();
    for versioned in resources {
        let api_id = versioned.resource.id;
        if !may_patch_output(principal, &api_id) {
            continue;
        }
        let Ok(body) = serde_json::from_value::<multiview_config::Output>(versioned.resource.body)
        else {
            continue;
        };
        let readback = live.as_ref().and_then(|l| l.outputs.get(&body.id()));
        let feed_view = |resolved: Option<crate::output_routing::RoutedFeed>, layout| {
            resolved
                .filter(|feed| super::routing::may_read_live(principal, &layouts, feed, layout))
                .map(|feed| feed.video_feed())
                .and_then(|feed| serde_json::to_value(feed).ok())
                .unwrap_or_else(|| redacted.clone())
        };
        // No readback (no running engine, routing unavailable or the output
        // not in this run): the live state is unknown and reported as such
        // (`source`/`path` null, `live: false`), never an invented Program
        // P1 (#342 review T-M2).
        let video_source = readback.map_or(Value::Null, |r| {
            feed_view(r.current_feed(), r.cells.layout.as_ref())
        });
        let pending = readback.and_then(|r| {
            r.pending.as_ref().map(
                |(_, held)| json!({ "source": feed_view(r.pending_feed(),r.cells.pending_layout.as_ref()), "held_ticks": held }),
            )
        });
        let path = readback
            .and(state.output_routing.as_ref())
            .and_then(|c| c.routing.current_path(&body.id()))
            .map(crate::output_routing::PlanPath::as_str);
        // #344 D2b: the output's passthrough state (its reasons never name
        // a source, so no redaction is needed beyond the output axis).
        let passthrough = readback
            .and(state.output_routing.as_ref())
            .and_then(|c| c.routing.current_passthrough(&body.id()))
            .map(|p| json!({ "state": p.state, "reason": p.reason }));
        // Slot 0 carries the accepted audio feed (default `follow`, redacted
        // per GET /routing's rule); slots i > 0 their configured track.
        let accepted_audio =
            super::routing::audio_feed_view(principal, &config, &feeds, &body.id());
        let audio: Vec<Value> = match body.slots().map(|s| s.audio.as_slice()) {
            Some(slots) if !slots.is_empty() => slots
                .iter()
                .enumerate()
                .map(|(i, slot)| {
                    let source = if i == 0 {
                        accepted_audio.clone()
                    } else {
                        json!({ "track": slot.track })
                    };
                    json!({
                        "slot": i,
                        "track": slot.track,
                        "language": slot.language,
                        "source": source,
                    })
                })
                .collect(),
            _ => vec![
                json!({ "slot": 0, "track": null, "language": null, "source": accepted_audio }),
            ],
        };
        out.push(json!({
            "output": api_id,
            "format": body.format(),
            "video": [{
                "slot": 0,
                "live": readback.is_some(),
                "source": video_source,
                "path": path,
                "passthrough": passthrough,
                "pending": pending,
                "degraded": readback.is_some_and(|r| r.degraded),
            }],
            "audio": audio,
            // Subtitle slots (#345 F2): the live route table, else config.
            "subtitle": super::patch_subtitle::output_view(state, principal, &body),
        }));
    }
    Ok(out)
}

/// The source closures of the layouts the live readback shows (on air or
/// pending) on an output `principal` may see, read once each through the
/// bounded off-handler [`super::output_routing::read_layout`] (#342 review
/// T-I2). A layout the caller cannot read is not read (it is redacted).
async fn layouts_on_air(
    state: &AppState,
    principal: &Principal,
    resources: &[crate::resource_store::VersionedResource],
    live: Option<&crate::output_routing::RoutingLive>,
) -> ControlResult<super::routing::LayoutSources> {
    let mut wanted: Vec<String> = Vec::new();
    if let Some(live) = live {
        for versioned in resources {
            if !may_patch_output(principal, &versioned.resource.id) {
                continue;
            }
            let Ok(body) =
                serde_json::from_value::<multiview_config::Output>(versioned.resource.body.clone())
            else {
                continue;
            };
            let Some(readback) = live.outputs.get(&body.id()) else {
                continue;
            };
            let buses = std::iter::once(readback.bus.as_str())
                .chain(readback.pending.as_ref().map(|(bus, _)| bus.as_str()));
            for bus in buses {
                let cell = multiview_config::CellFeed::from_bus_name(bus);
                if let Some(id) = bus
                    .strip_prefix("aux:")
                    .or_else(|| cell.as_ref().map(|c| c.layout.as_str()))
                {
                    if crate::auth::authorize_object(principal, id).is_ok()
                        && !wanted.iter().any(|w| w == id)
                    {
                        wanted.push(id.to_owned());
                    }
                }
            }
        }
    }
    let mut layouts = super::routing::LayoutSources::new();
    for id in wanted {
        let read = super::output_routing::read_layout(state, &id).await?;
        if let Some(layout) = read
            .body
            .as_ref()
            .and_then(super::routing::LayoutReadback::from_body)
        {
            layouts.insert(id, layout);
        }
    }
    Ok(layouts)
}
