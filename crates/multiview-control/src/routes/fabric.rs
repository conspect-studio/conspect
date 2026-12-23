//! Media bus discovery and independent snapshots of a layout template.
use std::collections::{BTreeMap, BTreeSet};

use axum::extract::{Path, State};
use axum::response::Response;
use axum::Json;
use multiview_config::LayoutDocument;
use multiview_core::fabric::{Bus, Graph, Plane, Producer, Tap};
use multiview_core::stream::{DataKind, StreamKind};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::{authorize_object, Action, Principal};
use crate::concurrency::IfMatch;
use crate::error::{ControlError, ControlResult};
use crate::repository::{LayoutInput, LAYOUT_KIND};
use crate::state::AppState;

struct Entry {
    formatted: Option<crate::output_routing::FormattedVideo>,
    encoded: Option<crate::output_routing::EncodedVideoWork>,
    work: Option<crate::output_routing::PictureWork>,
    label: String,
    consumers: BTreeSet<Bus>,
    selectable: bool,
}

type Inventory = BTreeMap<Bus, Entry>;

fn entry(label: String, selectable: bool) -> Entry {
    Entry {
        formatted: None,
        encoded: None,
        work: None,
        label,
        selectable,
        consumers: BTreeSet::new(),
    }
}

fn source(id: &str) -> Bus {
    Bus::local(Producer::Source { id: id.to_owned() }, Plane::Video)
}

/// Canonicalize typed crosspoints once, including stored salvos, before any
/// authorization, idempotency, plan or take logic sees the request. Never
/// silently replace a specific track, remote tap or encoded view by Auto.
pub(super) fn patch_source(plane: &str, value: Value) -> Result<Value, &'static str> {
    if value.get("producer").is_none() && value.get("node").is_none() {
        return Ok(value);
    }
    let bus: Bus = serde_json::from_value(value).map_err(|_| "invalid bus address")?;
    if let (
        "audio",
        "local",
        Plane::Audio,
        Producer::Source { id },
        Some(track),
        Tap::Derived { key },
    ) = (
        plane,
        bus.node.as_str(),
        bus.plane,
        &bus.producer,
        &bus.track,
        &bus.tap,
    ) {
        if key == "audio-route" && !track.is_empty() && !id.is_empty() {
            return Ok(json!({"source":id,"track":track}));
        }
    }
    if bus.node != "local"
        || bus.track.is_some()
        || bus.tap != Tap::Auto
        || !matches!(
            (plane, bus.plane),
            ("video", Plane::Video) | ("audio", Plane::Audio) | ("subtitle", Plane::Subtitle)
        )
    {
        return Err("unsupported patch tap or incompatible media plane");
    }
    match bus.producer {
        Producer::Source { id } => Ok(json!({"source":id})),
        // Keep the mixer address through authorization (ME + Program scope),
        // not an unscoped audio keyword. Preview is a Follow signal only.
        Producer::Mixer { id } if plane == "audio" && id == "program" => Ok(json!({"bus":id})),
        _ if plane == "audio" => Err("only source audio and Program mix are routable by address"),
        Producer::Layout { id } => Ok(json!({"layout":id})),
        Producer::Cell { layout, cell } if plane == "video" => {
            Ok(json!({"cell":{ "layout":layout, "cell":cell }}))
        }
        Producer::Mixer { id } => Ok(json!({"bus":id})),
        _ => Err("unsupported patch producer"),
    }
}

fn plane(kind: StreamKind) -> Option<Plane> {
    match kind {
        StreamKind::Video => Some(Plane::Video),
        StreamKind::Audio => Some(Plane::Audio),
        StreamKind::Subtitle => Some(Plane::Subtitle),
        StreamKind::Data(DataKind::Scte35) => Some(Plane::Event),
        StreamKind::Data(_) => Some(Plane::Metadata),
        StreamKind::Timecode(_) => Some(Plane::Timecode),
        _ => None,
    }
}

/// Searchable probe facts only. A container's default flag is not evidence of
/// which elementary stream a running decoder selected.
fn track_label(id: &str, stream: &multiview_core::stream::StreamDescriptor) -> String {
    use multiview_core::stream::StreamDetail;
    let mut parts = vec![id.to_owned(), stream.id.to_string()];
    if !stream.codec.is_empty() {
        parts.push(stream.codec.clone());
    }
    if let Some(language) = &stream.language {
        parts.push(language.to_string());
    }
    match stream.detail {
        StreamDetail::Video {
            width,
            height,
            frame_rate,
        } => {
            if width > 0 && height > 0 {
                parts.push(format!("{width} × {height}"));
            }
            if let Some(rate) = frame_rate.filter(|r| r.num > 0 && r.den > 0) {
                parts.push(format!("{}/{} fps", rate.num, rate.den));
            }
        }
        StreamDetail::Audio {
            channels,
            sample_rate,
        } => {
            if channels > 0 {
                parts.push(format!("{channels} ch"));
            }
            if sample_rate > 0 {
                parts.push(format!("{sample_rate} Hz"));
            }
        }
        _ => {}
    }
    parts.join(" / ")
}

fn source_entries(state: &AppState, principal: &Principal) -> ControlResult<Inventory> {
    let mut entries = Inventory::new();
    let latest = state.engine.state.latest();
    let snapshot = latest.as_ref().map(|latest| latest.to_json());
    for id in super::patch::configured_sources(state)? {
        if authorize_object(principal, &id).is_err() {
            continue;
        }
        let default = source(&id);
        entries.insert(default.clone(), entry(id.clone(), true));
        // A default rail is a route, not a claim that a probed track exists.
        // Subtitle planning separately warns about sources without captions.
        for (plane, label) in [(Plane::Audio, "audio"), (Plane::Subtitle, "subtitles")] {
            entries.insert(
                Bus {
                    plane,
                    ..default.clone()
                },
                entry(format!("{id} / {label}"), false),
            );
        }
        let Some(snapshot) = &snapshot else {
            continue;
        };
        let streams = match super::inputs::inventory_from_snapshot(snapshot, &id) {
            Ok(inventory) => inventory.streams,
            Err(ControlError::NotFound { .. }) => continue,
            Err(e) => return Err(e),
        };
        for stream in streams {
            let Some(plane) = plane(stream.kind) else {
                continue;
            };
            let bus = Bus {
                plane,
                track: Some(stream.id.to_string()),
                tap: Tap::Original,
                ..default.clone()
            };
            entries.insert(bus, entry(track_label(&id, &stream), false));
        }
    }
    add_discrete_routes(state, principal, &mut entries)?;
    Ok(entries)
}

/// Configured clean audio routes are not original demux streams. Keep the
/// input in the address so a remapped name cannot silently change its owner.
/// This describes configuration only, never a claim about an encoder's live
/// input (which can differ while a take or config adoption is pending).
fn add_discrete_routes(
    state: &AppState,
    principal: &Principal,
    entries: &mut Inventory,
) -> ControlResult<()> {
    let routing = match &state.boot_model {
        Some(model) => model
            .accepted()
            .map_err(ControlError::Repository)?
            .map_or_else(
                || model.adopted_config().audio,
                |desired| desired.config.audio.clone(),
            ),
        None => state.audio_routing.snapshot().0,
    };
    let Some(routing) = routing else {
        return Ok(());
    };
    for route in routing.routes {
        let Some(track) = route.target_track else {
            continue;
        };
        if authorize_object(principal, &track).is_err() {
            continue;
        }
        let input = Bus {
            plane: Plane::Audio,
            ..source(&route.input_id)
        };
        // Only an authorized, configured source gets a default audio entry.
        let Some(parent) = entries.get_mut(&input) else {
            continue;
        };
        let address = Bus {
            track: Some(track.clone()),
            tap: Tap::Derived {
                key: "audio-route".into(),
            },
            ..input
        };
        parent.consumers.insert(address.clone());
        let mut label = vec![route.input_id, track];
        label.extend(route.title);
        label.extend(route.language);
        label.push(format!("{} ch", route.channels.channel_count()));
        entries.insert(address, entry(label.join(" / "), false));
    }
    Ok(())
}

#[derive(serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub(crate) struct BusEntry {
    /// Actual shared worker input, after output sizing and before compression.
    #[serde(skip_serializing_if = "Option::is_none")]
    formatted: Option<crate::output_routing::FormattedVideo>,
    /// Run totals at the physical video offer boundary, not sink delivery.
    #[serde(skip_serializing_if = "Option::is_none")]
    encoded: Option<crate::output_routing::EncodedVideoWork>,
    /// Shared auxiliary feed totals, not additive across outputs.
    #[serde(skip_serializing_if = "Option::is_none")]
    work: Option<crate::output_routing::PictureWork>,
    address: Bus,
    label: String,
    consumers: BTreeSet<Bus>,
    /// True if this address may be used for a layout video binding.
    selectable: bool,
}

#[derive(serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub(crate) struct BusInventory {
    buses: Vec<BusEntry>,
}

/// Discover authorized addresses. `selectable` is specifically for layout video bindings.
#[cfg_attr(feature="openapi", utoipa::path(get, path="/api/v1/buses", tag="patch",
    responses(
        (status=200,description="Bus addresses, labels, visible consumers and cell compatibility",body=BusInventory),
        (status=401,description="Authentication required",body=crate::problem::Problem,content_type="application/problem+json"),
        (status=403,description="Read access required",body=crate::problem::Problem,content_type="application/problem+json")
    )))]
pub(crate) async fn inventory(
    State(state): State<AppState>,
    principal: Principal,
) -> ControlResult<Json<BusInventory>> {
    principal.role.require(Action::Read)?;
    let mut entries = source_entries(&state, &principal)?;
    let mut visible_layouts = BTreeMap::new();
    let Json(layouts) = super::list_layouts(State(state.clone()), principal.clone()).await?;
    for layout in layouts {
        let Ok(doc) = LayoutDocument::from_body(&layout.body) else {
            continue;
        };
        let Ok(bindings) = doc.binding_index() else {
            continue;
        };
        if bindings
            .values()
            .flatten()
            .any(|id| authorize_object(&principal, id).is_err())
        {
            continue;
        }
        let wall = Bus::local(
            Producer::Layout {
                id: layout.id.clone(),
            },
            Plane::Video,
        );
        entries.insert(wall.clone(), entry(layout.name.clone(), false));
        let canvas = if doc.routed_feedback.is_empty() {
            wall
        } else {
            use multiview_config::layout_doc::FeedbackPlan;
            let clean = FeedbackPlan::writer(&layout.id);
            let mut writer = entry(format!("{} / Clean", layout.name), false);
            writer.consumers.insert(wall);
            for tap in &doc.routed_feedback {
                let address = FeedbackPlan::reader(&layout.id, &tap.cell, tap.ticks);
                let mut reader = entry(
                    format!("{} / {} / −{} ticks", layout.name, tap.cell, tap.ticks),
                    false,
                );
                reader.consumers.insert(
                    multiview_config::CellFeed {
                        layout: layout.id.clone(),
                        cell: tap.cell.clone(),
                    }
                    .into_video_bus(),
                );
                writer.consumers.insert(address.clone());
                entries.insert(address, reader);
            }
            entries.insert(clean.clone(), writer);
            clean
        };
        for (cell, owner) in bindings {
            let bus = multiview_config::CellFeed {
                layout: layout.id.clone(),
                cell: cell.to_owned(),
            }
            .into_video_bus();
            if let Some(input) = owner.and_then(|id| entries.get_mut(&source(id))) {
                input.consumers.insert(bus.clone());
            }
            let mut row = entry(format!("{} / {cell}", layout.name), false);
            row.consumers.insert(canvas.clone());
            entries.insert(bus, row);
        }
        visible_layouts.insert(layout.id, doc);
    }
    add_mixer(&state, &principal, &mut entries);
    add_outputs(&state, &principal, &mut entries, &visible_layouts)?;
    let buses = entries
        .into_iter()
        .map(|(address, row)| BusEntry {
            work: row.work,
            encoded: row.encoded,
            formatted: row.formatted,
            address,
            label: row.label,
            consumers: row.consumers,
            selectable: row.selectable,
        })
        .collect();
    Ok(Json(BusInventory { buses }))
}

fn mixer(id: &str) -> Bus {
    Bus::local(Producer::Mixer { id: id.into() }, Plane::Video)
}

fn may_read_mixer(principal: &Principal) -> bool {
    use super::patch::{ME, PROGRAM};
    use multiview_events::AuthzScope;
    authorize_object(principal, ME).is_ok()
        && crate::auth::authorize_scope(principal, AuthzScope::Program(PROGRAM)).is_ok()
}

fn add_mixer(state: &AppState, principal: &Principal, entries: &mut Inventory) {
    use super::patch::ME;
    if !may_read_mixer(principal) {
        return;
    }
    let Some(handle) = state.switcher.as_ref() else {
        return;
    };
    let Some(table) = handle.inputs() else { return };
    let snapshot = handle.snapshot();
    let program = snapshot.as_ref().and_then(|s| s.program_input);
    let preview = snapshot.as_ref().and_then(|s| s.preview_input);
    for (id, label, number) in [
        ("program", "PGM", program),
        ("clean", "Clean", program),
        ("preview", "PVW", preview),
    ] {
        let address = mixer(id);
        entries.insert(address.clone(), entry(format!("{ME} / {label}"), false));
        // Never attach an impact to a newly edited table using an older tally.
        if snapshot
            .as_ref()
            .is_none_or(|s| s.inputs_version != table.version)
        {
            continue;
        }
        let Some(input) = table
            .inputs
            .iter()
            .find(|i| Some(i.number) == number)
            .and_then(|i| i.source.as_ref())
        else {
            continue;
        };
        let upstream = input.as_str().strip_prefix("layout:").map_or_else(
            || source(input.as_str()),
            |id| Bus::local(Producer::Layout { id: id.into() }, Plane::Video),
        );
        if let Some(row) = entries.get_mut(&upstream) {
            row.consumers.insert(address);
        }
    }
}

/// Use only the sampled table, not the desired fallback of GET /patch. A
/// live unbound slot is still an address, but has no upstream edge.
fn add_subtitles(
    state: &AppState,
    body: &multiview_config::Output,
    id: &str,
    entries: &mut Inventory,
) {
    let Some(slots) = body.slots().map(|s| &s.subtitle).filter(|s| !s.is_empty()) else {
        return;
    };
    let Some(live) = state
        .output_routing
        .as_ref()
        .and_then(|c| c.routing.subtitle_routes(&body.id()))
    else {
        return;
    };
    for (index, binding) in live.into_iter().take(slots.len()).enumerate() {
        let address = Bus {
            track: Some(format!("slot:{index}")),
            ..Bus::local(Producer::Output { id: id.into() }, Plane::Subtitle)
        };
        if let Some(input) = binding {
            let upstream = Bus::local(Producer::Source { id: input }, Plane::Subtitle);
            // Source entries were filtered by the caller's grants. Never
            // synthesize a missing source or copy its id into a slot label.
            if let Some(row) = entries.get_mut(&upstream) {
                row.consumers.insert(address.clone());
            }
        }
        entries.insert(address, entry(format!("{id} / subtitle {index}"), false));
    }
}

fn add_video_stages(
    entries: &mut Inventory,
    address: &Bus,
    video: &mut Entry,
    formatted: Option<&crate::output_routing::FormattedVideo>,
    encoded: Option<&crate::output_routing::EncodedVideoWork>,
) {
    // Build backwards. A passthrough bitstream has no observed encoder input.
    if let Some(sample) = encoded.filter(|s| s.windows > 0 && s.packets > 0 && s.bytes > 0) {
        let tap = Bus {
            tap: Tap::Encoded,
            ..address.clone()
        };
        let mut bitstream = entry(format!("{} / encoded video", video.label), false);
        bitstream.encoded = Some(*sample);
        video.consumers.insert(tap.clone());
        entries.insert(tap, bitstream);
    }
    if let Some(sample) = formatted.filter(|s| s.submitted > 0 && s.width > 0 && s.height > 0) {
        let tap = Bus {
            tap: Tap::Formatted,
            ..address.clone()
        };
        let mut input = entry(format!("{} / formatted video", video.label), false);
        input.formatted = Some(*sample);
        input.consumers = std::mem::take(&mut video.consumers);
        video.consumers.insert(tap.clone());
        entries.insert(tap, input);
    }
}

fn live_upstream(
    entries: &Inventory,
    route: &crate::output_routing::OutputLive,
    layouts: &BTreeMap<String, LayoutDocument>,
) -> Option<Bus> {
    use crate::output_routing::RoutedFeed;
    match route.current_feed()? {
        RoutedFeed::Source(id) => Some(source(&id)),
        RoutedFeed::Cell(binding) => {
            // The library may already show a successor. Join the live
            // output only through its exact, visible input-to-cell edge.
            let cell = (*binding.address).clone().into_video_bus();
            entries
                .get(&source(&binding.input))?
                .consumers
                .contains(&cell)
                .then_some(cell)
        }
        RoutedFeed::Layout(id) => {
            // An authorized library successor is not proof of the sources
            // still feeding the encoder. Check every cell, not just the set
            // of inputs (swapped cells give the wrong impact graph too).
            let body = &route.cells.layout.as_ref()?.0;
            let doc = layouts.get(&id)?;
            if body.id != id
                || body.revision == 0
                || body.layout.cells.len() != doc.cells.len()
                || body.cell_indices.len() != doc.cells.len()
                || body.feedback.as_deref() != doc.feedback_plan().ok()?.as_ref()
            {
                return None;
            }
            let mut seen = vec![false; doc.cells.len()];
            for cell in &doc.cells {
                let i = *body.cell_indices.get(&cell.id)?;
                if std::mem::replace(seen.get_mut(i)?, true)
                    || body.layout.cells.get(i)?.source != cell.source.input_id
                {
                    return None;
                }
            }
            Some(Bus::local(Producer::Layout { id }, Plane::Video))
        }
        feed @ (RoutedFeed::Program | RoutedFeed::Preview | RoutedFeed::Clean) => {
            Some(mixer(&feed.bus_name()))
        }
    }
}

fn add_outputs(
    state: &AppState,
    principal: &Principal,
    entries: &mut Inventory,
    layouts: &BTreeMap<String, LayoutDocument>,
) -> ControlResult<()> {
    let mut work = std::collections::HashMap::new();
    let mut track_inputs = std::collections::HashMap::new();
    let mut formatted = std::collections::HashMap::new();
    let encoded = state
        .output_routing
        .as_ref()
        .map(|c| c.routing.encoded_video())
        .unwrap_or_default();
    let live = state.output_routing.as_ref().and_then(|c| {
        c.routing.snapshot_for_fabric(
            Some(&mut work),
            Some(&mut track_inputs),
            Some(&mut formatted),
        )
    });
    let outputs = crate::boot_model::accepted_resources(state, "outputs")?
        .map_or_else(|| state.outputs.list(), Ok)?;
    for output in outputs {
        let id = output.resource.id;
        if !super::patch_output::may_patch_output(principal, &id) {
            continue;
        }
        let Ok(body) = serde_json::from_value::<multiview_config::Output>(output.resource.body)
        else {
            continue;
        };
        let address = Bus::local(Producer::Output { id: id.clone() }, Plane::Video);
        add_subtitles(state, &body, &id, entries);
        let route = live.as_ref().and_then(|l| l.outputs.get(&body.id()));
        // The carried signal can differ from both the picture and the
        // selected audio during a fade or fallback. Do not infer it from
        // desired slots or expose hidden source ids through the label.
        if let Some(signal) = route.and_then(|r| r.audio.as_deref()) {
            let audio = Bus {
                plane: Plane::Audio,
                ..address.clone()
            };
            if let Some(input) = signal.strip_prefix("src:") {
                let upstream = Bus {
                    plane: Plane::Audio,
                    ..source(input)
                };
                if let Some(row) = entries.get_mut(&upstream) {
                    row.consumers.insert(audio.clone());
                }
            } else if let Some(track) = signal.strip_prefix("track:") {
                // A hot remap may leave the old input on air. Join only on
                // the complete, authorized address, never on the name alone.
                if let Some(input) = track_inputs.get(&body.id()) {
                    let upstream = Bus {
                        plane: Plane::Audio,
                        track: Some(track.to_owned()),
                        tap: Tap::Derived {
                            key: "audio-route".into(),
                        },
                        ..source(input)
                    };
                    if let Some(row) = entries.get_mut(&upstream) {
                        row.consumers.insert(audio.clone());
                    }
                }
            } else if matches!(signal, "program" | "preview") && may_read_mixer(principal) {
                // Audio can carry the program mix even without a video switcher.
                // Do not infer its ingredients from the PGM/PVW picture tally.
                let upstream = Bus {
                    plane: Plane::Audio,
                    ..mixer(signal)
                };
                entries
                    .entry(upstream)
                    .or_insert_with(|| entry(format!("{signal} / audio"), false))
                    .consumers
                    .insert(audio.clone());
            }
            entries.insert(audio, entry(format!("{id} / audio"), false));
        }
        let upstream = route.and_then(|r| live_upstream(entries, r, layouts));
        let mut video = entry(id, false);
        if let Some(row) = upstream.and_then(|key| entries.get_mut(&key)) {
            row.consumers.insert(address.clone());
            video.work = work.get(&body.id()).copied();
            // The edge is the output's downstream stage. Its totals are for
            // the binding, not evidence that this selection has been encoded.
            add_video_stages(
                entries,
                &address,
                &mut video,
                formatted.get(&body.id()),
                encoded.get(&body.id()),
            );
        }
        entries.insert(address, video);
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub(crate) struct Instance {
    name: String,
    #[cfg_attr(feature = "openapi", schema(schema_with = bindings_schema))]
    bindings: BTreeMap<String, Option<Bus>>,
}

// utoipa's map derive cannot nest a nullable reference under additionalProperties.
#[cfg(feature = "openapi")]
fn bindings_schema() -> utoipa::openapi::schema::Schema {
    use utoipa::openapi::schema::{ObjectBuilder, OneOfBuilder, Schema, Type};
    let value: Schema = OneOfBuilder::new()
        .item(utoipa::openapi::Ref::from_schema_name("Bus"))
        .item(ObjectBuilder::new().schema_type(Type::Null))
        .into();
    ObjectBuilder::new()
        .additional_properties(Some(value))
        .into()
}

fn invalid(reason: impl Into<String>) -> ControlError {
    ControlError::Validation(reason.into())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BindingMode {
    Complete,
    Sparse,
}

fn bind(
    body: &mut Value,
    instance: &str,
    mut bindings: BTreeMap<String, Option<Bus>>,
    sources: &BTreeSet<String>,
    principal: &Principal,
    mode: BindingMode,
) -> ControlResult<()> {
    let mut graph = Graph::default();
    let wall = Bus::local(
        Producer::Layout {
            id: instance.into(),
        },
        Plane::Video,
    );
    let audio_source = body
        .pointer("/audio/source")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut remapped_audio = None;
    let cells = body
        .get_mut("cells")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| invalid("template has no cells"))?;
    for cell in cells {
        let original = cell.pointer("/source/input_id").and_then(Value::as_str);
        if let Some(original) = original {
            authorize_object(principal, original)?;
        }
        let id = cell
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("missing cell id"))?;
        let binding = bindings.remove(id);
        let target = multiview_config::CellFeed {
            layout: instance.into(),
            cell: id.into(),
        }
        .into_video_bus();
        graph
            .connect(&wall, &target)
            .map_err(|e| invalid(e.to_string()))?;
        let replacement = if let Some(Some(bus)) = binding {
            graph
                .connect(&target, &bus)
                .map_err(|e| invalid(e.to_string()))?;
            let Producer::Source { id } = &bus.producer else {
                return Err(invalid("unsupported cell producer"));
            };
            authorize_object(principal, id)?;
            if bus != source(id) || !sources.contains(id) {
                return Err(invalid("unavailable video tap"));
            }
            json!({"input_id":id})
        } else if binding.is_none() {
            if mode == BindingMode::Complete {
                return Err(invalid("supply exactly one binding for each cell"));
            }
            // Keep both the dependency and the complete source object.
            if let Some(input) = original {
                graph
                    .connect(&target, &source(input))
                    .map_err(|e| invalid(e.to_string()))?;
            }
            cell.get("source")
                .cloned()
                .ok_or_else(|| invalid("missing cell source"))?
        } else {
            json!({})
        };
        if original.is_some() && original == audio_source.as_deref() {
            // An unbound slot is silent. Never switch to Program implicitly or
            // choose between divergent replacements based on iteration order.
            let audio = replacement
                .get("input_id")
                .map_or_else(|| json!("none"), |id| json!({"source":id}));
            if remapped_audio
                .as_ref()
                .is_some_and(|previous| previous != &audio)
            {
                return Err(invalid(
                    "ambiguous audio: cells sharing the audio source need identical bindings",
                ));
            }
            remapped_audio = Some(audio);
        }
        *cell
            .get_mut("source")
            .ok_or_else(|| invalid("missing cell source"))? = replacement;
    }
    if !bindings.is_empty() {
        return Err(invalid("unknown cell"));
    }
    if audio_source.is_some() {
        *body
            .get_mut("audio")
            .ok_or_else(|| invalid("missing layout audio"))? =
            remapped_audio.ok_or_else(|| invalid("unbound template audio source"))?;
    }
    graph.order().map_err(|e| invalid(e.to_string()))?;
    LayoutDocument::from_body(body)
        .and_then(|doc| doc.solve_named(instance))
        .map_err(|e| invalid(e.to_string()))?;
    Ok(())
}

/// Snapshot the template and replace all bindings in one desired-state transaction. Never takes to air.
#[cfg_attr(feature="openapi", utoipa::path(post, path="/api/v1/layouts/{id}/instances/{instance}", tag="layouts",
    params(("id"=String,Path,description="Template"),("instance"=String,Path,description="New layout"),("If-Match"=String,Header,description="Template ETag")),
    request_body=Instance, responses(
        (status=201,description="Independent layout instance",body=crate::repository::Layout),
        (status=401,description="Authentication required",body=crate::problem::Problem,content_type="application/problem+json"),
        (status=403,description="Insufficient layout or binding access",body=crate::problem::Problem,content_type="application/problem+json"),
        (status=404,description="Template not found",body=crate::problem::Problem,content_type="application/problem+json"),
        (status=409,description="Instance already exists",body=crate::problem::Problem,content_type="application/problem+json"),
        (status=412,description="Template changed",body=crate::problem::Problem,content_type="application/problem+json"),
        (status=422,description="Invalid cell bindings",body=crate::problem::Problem,content_type="application/problem+json")
    )))]
pub(crate) async fn instantiate(
    State(state): State<AppState>,
    principal: Principal,
    Path((id, instance)): Path<(String, String)>,
    etag: IfMatch,
    Json(input): Json<Instance>,
) -> ControlResult<Response> {
    principal.role.require(Action::Read)?;
    principal.role.require(Action::Write)?;
    authorize_object(&principal, &id)?;
    authorize_object(&principal, &instance)?;
    let _mutation = state.lock_config_mutation().await;
    let template = if let Some(desired) = super::authoritative_layouts(&state)? {
        super::authoritative_layout(&desired, &id)?
    } else {
        state.repository.get_layout(&id)?
    };
    etag.require(LAYOUT_KIND, &id, template.version)?;
    let mut body = template.layout.body;
    let sources = super::patch::configured_sources(&state)?
        .into_iter()
        .collect();
    bind(
        &mut body,
        &instance,
        input.bindings,
        &sources,
        &principal,
        BindingMode::Complete,
    )?;
    super::create_layout_locked(
        &state,
        &principal,
        instance,
        LayoutInput {
            name: input.name,
            body,
        },
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub(crate) struct BindingPatch {
    /// Stable cell IDs to replace. Null clears a cell; omission preserves it.
    #[cfg_attr(feature = "openapi", schema(schema_with = bindings_schema))]
    bindings: BTreeMap<String, Option<Bus>>,
}

/// Class 1: change cell inputs together without resubmitting geometry. Routed
/// instances follow the committed edit live; this does not take an idle layout.
#[cfg_attr(feature="openapi", utoipa::path(patch, path="/api/v1/layouts/{id}/bindings", tag="layouts",
    params(("id"=String,Path,description="Layout instance"),("If-Match"=String,Header,description="Current layout ETag")),
    request_body=BindingPatch, responses(
        (status=200,description="Updated layout revision",body=crate::repository::Layout),
        (status=401,description="Authentication required",body=crate::problem::Problem,content_type="application/problem+json"),
        (status=403,description="Insufficient layout, binding or on-air access",body=crate::problem::Problem,content_type="application/problem+json"),
        (status=404,description="Layout not found",body=crate::problem::Problem,content_type="application/problem+json"),
        (status=409,description="Live frame store unavailable; no changes committed",body=crate::problem::Problem,content_type="application/problem+json"),
        (status=412,description="Layout changed",body=crate::problem::Problem,content_type="application/problem+json"),
        (status=422,description="Invalid cell bindings",body=crate::problem::Problem,content_type="application/problem+json")
    )))]
pub(crate) async fn rebind(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
    etag: IfMatch,
    Json(edit): Json<BindingPatch>,
) -> ControlResult<Response> {
    principal.role.require(Action::Read)?;
    principal.role.require(Action::Write)?;
    authorize_object(&principal, &id)?;
    let _mutation = state.lock_config_mutation().await;
    let current = if let Some(desired) = super::authoritative_layouts(&state)? {
        super::authoritative_layout(&desired, &id)?
    } else {
        state.repository.get_layout(&id)?
    };
    etag.require(LAYOUT_KIND, &id, current.version)?;
    if edit.bindings.is_empty() {
        return Err(invalid("supply at least one cell binding"));
    }
    let mut body = current.layout.body;
    let sources = super::patch::configured_sources(&state)?
        .into_iter()
        .collect();
    bind(
        &mut body,
        &id,
        edit.bindings,
        &sources,
        &principal,
        BindingMode::Sparse,
    )?;
    super::update_layout_locked(
        &state,
        &principal,
        id,
        LayoutInput {
            name: current.layout.name,
            body,
        },
    )
    .await
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn template_audio_follows_rebound_cell_without_guessing_or_bypassing_scope() {
        let principal = Principal {
            key_id: "instances".into(),
            role: crate::auth::Role::Operator,
            scoped_object_ids: Some(vec!["old".into(), "new".into(), "other".into()]),
            scoped_output_ids: None,
            scoped_discovery_domains: None,
        };
        let make = |left: Option<&str>, right: Option<&str>| {
            let mut body = json!({"canvas":{"width":320,"height":240,"fps":"25/1"},
                "layout":{"kind":"absolute"},"audio":{"source":"old"},
                "cells":[{"id":"left","rect":{"x":0,"y":0,"w":0.5,"h":1},"source":{"input_id":"old"}},
                         {"id":"right","rect":{"x":0.5,"y":0,"w":0.5,"h":1},"source":{"input_id":"old"}}]});
            bind(
                &mut body,
                "wall",
                BTreeMap::from([
                    ("left".into(), left.map(source)),
                    ("right".into(), right.map(source)),
                ]),
                &BTreeSet::from(["new".into(), "other".into(), "hidden".into()]),
                &principal,
                BindingMode::Complete,
            )?;
            Ok::<_, ControlError>(body)
        };
        let updated = make(Some("new"), Some("new")).expect("both cells now use one replacement");
        assert_eq!(updated.pointer("/audio/source"), Some(&json!("new")));
        assert_eq!(
            make(None, None).expect("silent layout").get("audio"),
            Some(&json!("none"))
        );
        assert!(make(Some("new"), Some("other")).is_err());
        assert!(make(None, Some("new")).is_err());
        assert!(make(Some("hidden"), Some("hidden")).is_err());
    }
}
