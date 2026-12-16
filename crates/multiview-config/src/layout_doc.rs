//! The stored **named-layout document** — the `{ canvas, layout, cells }` body
//! the control plane's layouts repository holds and the `WebUI` layout editor
//! saves (ADR-W019).
//!
//! This is the typed, solvable view of one stored layout: the same `layout` +
//! `cells` schema a full [`crate::MultiviewConfig`] carries, with a **minimal
//! canvas** ([`LayoutCanvas`]: `width`/`height`/`fps` only). The editor saves
//! exactly that minimal canvas; the seeded working-layout body carries the full
//! authored [`crate::Canvas`] — both deserialize here (unknown canvas fields
//! such as `pixel_format`/`background`/`color` are ignored: they are pinned at
//! session start and cannot change on a live apply, ADR-R004).
//!
//! The control plane parses + solves a stored body **at the apply-layout route**
//! (off the engine hot path) via [`LayoutDocument::solve_named`]; the engine's
//! frame-boundary drain then only swaps the already-solved
//! [`multiview_core::layout::Layout`] (invariants #1/#10).

use multiview_core::layout::Layout as CoreLayout;
use serde::{Deserialize, Serialize};

use crate::error::ConfigError;
use crate::failover::FailoverSlate;
use crate::schema::{Cell, Fps, Layout};
use crate::{grid, MultiviewConfig};

/// The minimal canvas a stored layout body must declare: geometry + cadence.
///
/// `width`/`height`/`fps` are exactly the axes that are **pinned** for the life
/// of an output session (ADR-R004) — they are required so a live apply can be
/// classified (Class-1 iff they match the running canvas). Other authored
/// canvas fields (`pixel_format`, `background`, `color`) are accepted and
/// ignored: they cannot change on a live apply either, and the editor never
/// writes them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct LayoutCanvas {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Output cadence as an exact rational (parsed from a `"num/den"` string —
    /// never a float, invariant #3).
    pub fps: Fps,
}

impl LayoutCanvas {
    /// Build a pinned-canvas value (the type is `#[non_exhaustive]`, so
    /// downstream crates construct it here — e.g. the control plane capturing
    /// the running session's canvas snapshot at seed time, ADR-W019).
    #[must_use]
    pub const fn new(width: u32, height: u32, fps: Fps) -> Self {
        Self { width, height, fps }
    }
}

// NOTE (ADR-W019 MINOR-3): `LayoutCanvas`'s derived `PartialEq` is already a
// same-signal comparison BY VALUE — `Fps` delegates to
// [`multiview_core::time::Rational`]'s `PartialEq`, which cross-multiplies in
// `i128` — so a non-reduced `50/2` equals `25/1` and the Class-1 gate never
// falsely refuses an equivalent cadence (pinned by the
// `cadence_equality_is_by_value` test below).

/// The serde default for an omitted `layout` strategy: absolute placement
/// (per-cell `rect`), the only kind the `WebUI` editor writes.
fn default_strategy() -> Layout {
    Layout::Absolute
}

/// One stored named-layout document: `{ canvas, layout, cells }`.
///
/// Deserializes both the seeded working-layout body (full authored canvas, any
/// layout strategy) and the `WebUI` editor's minimal absolute body. Solve it with
/// [`LayoutDocument::solve_named`]; read the parallel per-cell extras the
/// engine drive needs with [`LayoutDocument::cell_ids`] /
/// [`LayoutDocument::cell_slates`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct LayoutDocument {
    /// The canvas the layout was authored for (pinned axes only).
    pub canvas: LayoutCanvas,
    /// The placement strategy (grid / absolute / preset). Defaults to absolute
    /// when omitted (the editor's shape always writes it; defensive default).
    #[serde(default = "default_strategy")]
    pub layout: Layout,
    /// Cells (tiles) and their source bindings, in declaration order.
    #[serde(default)]
    pub cells: Vec<Cell>,
    /// The audio an output carries when it routes this layout and its audio
    /// follows the video (ADR-0108 §5.1). Absent = the program mix.
    #[serde(default, skip_serializing_if = "LayoutAudio::is_program")]
    pub audio: LayoutAudio,
    /// Which multiview overlay layers the layout's aux canvas bakes when an
    /// output routes it. Absent = [`LayoutOverlays::default`] (Program's set).
    #[serde(default, skip_serializing_if = "LayoutOverlays::is_default")]
    pub overlays: LayoutOverlays,
    /// Sampling for even-aligned opaque routed cells only. Program keeps its
    /// reference compositor. Omission retains legacy nearest-neighbour pixels.
    #[serde(default, skip_serializing_if = "RoutedSampling::is_reference")]
    pub routed_sampling: RoutedSampling,
    /// Prior clean canvases fed into empty cells, only on routed outputs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routed_feedback: Vec<CleanTap>,
}

/// A delayed self-edge in the routed layout graph, before overlays.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CleanTap {
    /// Stable destination cell id in this instance.
    pub cell: String,
    /// Positive delay in presentation ticks of the pinned canvas.
    pub ticks: std::num::NonZeroU16,
}

/// Detached NV12 history payload per routing worker, including writer spares.
pub const MAX_HISTORY_BYTES: usize = 256 * 1024 * 1024;

/// One clean writer shared by all the delayed reads in this instance.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FeedbackPlan {
    /// Declaration indices, not draw-order indices.
    pub targets: std::collections::BTreeMap<usize, (String, std::num::NonZeroU16)>,
    /// Peak payload with one spare for the writer.
    pub bytes: usize,
}

impl FeedbackPlan {
    /// Shared address for discovery and the renderer's clean writer.
    #[must_use]
    pub fn writer(layout: &str) -> multiview_core::fabric::Bus {
        use multiview_core::fabric::{Bus, Plane, Producer, Tap};
        let mut bus = Bus::local(
            Producer::Layout {
                id: layout.to_owned(),
            },
            Plane::Video,
        );
        bus.tap = Tap::Derived {
            key: "clean".into(),
        };
        bus
    }

    /// Length framing keeps punctuation in either stable id unambiguous.
    #[must_use]
    pub fn reader(
        layout: &str,
        cell: &str,
        ticks: std::num::NonZeroU16,
    ) -> multiview_core::fabric::Bus {
        use multiview_core::fabric::{Bus, Plane, Producer};
        Bus::local(
            Producer::Delay {
                id: format!("{}:{layout}{cell}", layout.len()),
                ticks,
            },
            Plane::Video,
        )
    }

    /// Compile only against a validated cell index. `resolve` returns `None`
    /// for missing or occupied destinations. No picture allocated on admission.
    #[must_use]
    pub fn compile<'a>(
        cells: impl IntoIterator<Item = (&'a str, u16)>,
        mut resolve: impl FnMut(&str) -> Option<usize>,
        w: u32,
        h: u32,
        budget: usize,
    ) -> Option<Self> {
        let mut targets = std::collections::BTreeMap::new();
        let mut longest = 0;
        for (id, delay) in cells {
            let index = resolve(id)?;
            let depth = std::num::NonZeroU16::new(delay)?;
            if targets.insert(index, (id.to_owned(), depth)).is_some() {
                return None;
            }
            longest = longest.max(delay);
        }
        if longest == 0 || w == 0 || h == 0 || (w | h) & 1 != 0 {
            return None;
        }
        let pixels = usize::try_from(w)
            .ok()?
            .checked_mul(usize::try_from(h).ok()?)?;
        let bytes = pixels
            .checked_add(pixels / 2)?
            .checked_mul(usize::from(longest) + 1)?;
        (bytes <= budget.min(MAX_HISTORY_BYTES)).then_some(Self { targets, bytes })
    }
}

/// Integer aux layout sampling policy, independent of demand for other feeds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutedSampling {
    /// Match the legacy integer reference path.
    #[default]
    Reference,
    /// Same box filter as a fitted source output for aligned, resized cells.
    Box,
}

impl RoutedSampling {
    #[allow(clippy::trivially_copy_pass_by_ref)] // serde skip_serializing_if borrows the field
    fn is_reference(&self) -> bool {
        *self == Self::Reference
    }
}

/// Which multiview overlay layers a layout's aux canvas bakes (stored in the
/// layout body as `overlays`). A partial object fills the omitted layers from
/// the default; an unknown key is rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools)] // independent on/off layer switches
pub struct LayoutOverlays {
    /// Per-cell source-name label chip.
    pub labels: bool,
    /// Per-cell audio meter bars (+ scale).
    pub meters: bool,
    /// Per-cell state chip (LIVE/STALE/NO SIGNAL/IDLE…) and content-fault
    /// badge (BLACK/FROZEN/NO AUDIO).
    pub flags: bool,
    /// Per-cell tally border (red = on Program, green = Preview).
    pub tally: bool,
    /// Clock layers (digital clock, reference badge, analog faces).
    pub clock: bool,
    /// Per-tile safe-area guides.
    pub safe_area: bool,
}

impl LayoutOverlays {
    /// Every layer off: a clean layout (no bake at all).
    #[must_use]
    pub const fn none() -> Self {
        Self {
            labels: false,
            meters: false,
            flags: false,
            tally: false,
            clock: false,
            safe_area: false,
        }
    }

    /// Whether this is the default layer set (serde skip predicate).
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Whether at least one layer is on.
    #[must_use]
    pub const fn any(&self) -> bool {
        self.labels || self.meters || self.flags || self.tally || self.clock || self.safe_area
    }
}

impl Default for LayoutOverlays {
    /// All layers on except `safe_area` (matches Program's defaults).
    fn default() -> Self {
        Self {
            labels: true,
            meters: true,
            flags: true,
            tally: true,
            clock: true,
            safe_area: false,
        }
    }
}

/// A stored layout's `audio` attribute (ADR-0108 §5.1): what `follow`
/// resolves to on an output routed to the layout. Externally tagged like
/// [`crate::AudioFeed`]: `"program"`, `"none"`, or `{ "source": "<id>" }`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum LayoutAudio {
    /// The program mix (the default: routing a layout changes no one's audio).
    #[default]
    Program,
    /// Silence.
    None,
    /// The own audio of one source a cell of this layout binds.
    Source(String),
}

impl LayoutAudio {
    /// Whether this is the default `program` (serde skip predicate).
    #[must_use]
    pub fn is_program(&self) -> bool {
        *self == Self::Program
    }
}

impl LayoutDocument {
    /// Resolve explicit feedback edges; empty cells have neither a managed
    /// nor an inline binding. Duplicate cell ids are checked by `binding_index`.
    /// # Errors
    /// Reject ambiguous, occupied, missing or unbudgeted destinations.
    pub fn feedback_plan(&self) -> Result<Option<FeedbackPlan>, ConfigError> {
        if self.routed_feedback.is_empty() {
            return Ok(None);
        }
        let mut vacant = std::collections::HashMap::new();
        for (i, c) in self.cells.iter().enumerate() {
            let s = &c.source;
            if s.input_id.is_none()
                && s.kind.is_none()
                && s.name.is_none()
                && s.url.is_none()
                && s.fallback.is_none()
            {
                vacant.insert(c.id.as_str(), i);
            }
        }
        FeedbackPlan::compile(self.routed_feedback.iter().map(|tap|(tap.cell.as_str(),tap.ticks.get())),|id|vacant.get(id).copied(),self.canvas.width,self.canvas.height,MAX_HISTORY_BYTES)
            .map(Some).ok_or_else(|| ConfigError::Validation("routed_feedback requires distinct empty cells and an even canvas with at most 256 MiB of clean history including one spare".into()))
    }

    /// Parse a stored layout body (the repository's opaque JSON document).
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::JsonParse`] naming the offending path when the
    /// body is not a `{ canvas, layout, cells }` document.
    pub fn from_body(body: &serde_json::Value) -> Result<Self, ConfigError> {
        serde_json::from_value(body.clone()).map_err(|e| ConfigError::JsonParse(e.to_string()))
    }

    /// Index the cell taps before placement without solving or allocating a
    /// canvas. An existing cell with no named input (including an inline
    /// source) is distinct from an unknown cell. Never pick a duplicate by
    /// iteration order, or let Follow escape the set of named sources.
    ///
    /// # Errors
    /// [`ConfigError::Validation`] for ambiguous IDs or unbound layout audio.
    pub fn binding_index(
        &self,
    ) -> Result<std::collections::HashMap<&str, Option<&str>>, ConfigError> {
        self.validate_audio()?;
        let mut index = std::collections::HashMap::with_capacity(self.cells.len());
        for cell in &self.cells {
            if cell.id.is_empty() {
                return Err(ConfigError::Validation(
                    "a stored-layout cell has an empty id".to_owned(),
                ));
            }
            if index
                .insert(cell.id.as_str(), cell.source.input_id.as_deref())
                .is_some()
            {
                return Err(ConfigError::Validation(format!(
                    "duplicate cell id {:?} in stored layout",
                    cell.id
                )));
            }
        }
        self.feedback_plan()?;
        Ok(index)
    }

    /// Solve this document into a validated [`CoreLayout`] named `name` (the
    /// stored layout id, so the active layout is attributable).
    ///
    /// Grid cells are placed by solving the CSS grid at the document's canvas
    /// size; absolute cells use their declared `rect`. On top of the structural
    /// solve this enforces what the engine drive needs from a *stored* layout:
    /// unique, non-empty cell ids (the O(1) re-point address space) and the core
    /// geometry invariants ([`CoreLayout::validate`] — rects in the unit square,
    /// usable cadence, opacity in range).
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Grid`] for an unsolvable grid, or
    /// [`ConfigError::Validation`] for a duplicate/empty cell id, a cell without
    /// a placement, an unknown grid area, or invalid solved geometry.
    pub fn solve_named(&self, name: &str) -> Result<CoreLayout, ConfigError> {
        self.binding_index()?;

        let grid_rects = match self.layout.as_grid_layout()? {
            Some(grid) => Some(grid::solve(&grid, self.canvas.width, self.canvas.height)?),
            None => None,
        };

        let mut cells = Vec::with_capacity(self.cells.len());
        for cell in &self.cells {
            cells.push(MultiviewConfig::solve_cell(cell, grid_rects.as_deref())?);
        }

        let cadence = self.canvas.fps.rational();
        let solved = CoreLayout {
            name: name.to_owned(),
            canvas: multiview_core::layout::Canvas {
                width: self.canvas.width,
                height: self.canvas.height,
                fps_num: cadence.num,
                fps_den: cadence.den,
            },
            cells,
        };
        solved.validate().map_err(|e| match e {
            multiview_core::Error::Config(msg) => ConfigError::Validation(msg),
            other => ConfigError::Validation(other.to_string()),
        })?;
        Ok(solved)
    }

    /// `audio = { source = "x" }` must name a source one of this layout's
    /// cells binds (ADR-0108 §5.1): the layout's audio is one of its pictures.
    ///
    /// # Errors
    ///
    /// [`ConfigError::Validation`] for a source no cell binds.
    pub fn validate_audio(&self) -> Result<(), ConfigError> {
        if let LayoutAudio::Source(id) = &self.audio {
            let bound = self
                .cells
                .iter()
                .any(|c| c.source.input_id.as_deref() == Some(id.as_str()));
            if !bound {
                return Err(ConfigError::Validation(format!(
                    "the layout's audio source {id:?} is not bound by any of its cells"
                )));
            }
        }
        Ok(())
    }

    /// The cell ids in declaration order — exactly `solve_named`'s cell order —
    /// the parallel id list the engine drive's `set_cell_ids` consumes for O(1)
    /// re-point addressing.
    #[must_use]
    pub fn cell_ids(&self) -> Vec<Option<String>> {
        self.cells.iter().map(|c| Some(c.id.clone())).collect()
    }

    /// The per-cell `on_loss` failover-slate policy in declaration order
    /// (parallel to [`LayoutDocument::cell_ids`]).
    #[must_use]
    pub fn cell_slates(&self) -> Vec<FailoverSlate> {
        self.cells.iter().map(|c| c.on_loss).collect()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    /// The minimal absolute body the `WebUI` editor saves.
    fn editor_body() -> serde_json::Value {
        serde_json::json!({
            "schema_version": 1,
            "canvas": { "width": 320, "height": 240, "fps": "25/1" },
            "layout": { "kind": "absolute" },
            "cells": [
                {
                    "id": "full",
                    "label": "Full",
                    "rect": { "x": 0.0, "y": 0.0, "w": 1.0, "h": 1.0 },
                    "z": 0,
                    "rotation": 0,
                    "source": { "input_id": "in_a" }
                }
            ]
        })
    }

    #[test]
    fn cell_taps_are_stable_across_reorder_and_reject_ambiguous_owners() {
        let mut doc = LayoutDocument::from_body(&editor_body()).unwrap();
        let mut other = doc.cells.first().unwrap().clone();
        other.id = "spare".into();
        other.source.input_id = None;
        doc.cells.push(other);
        for _ in 0..2 {
            doc.cells.reverse();
            let index = doc.binding_index().unwrap();
            assert_eq!(index.get("full"), Some(&Some("in_a")));
            assert_eq!(index.get("spare"), Some(&None));
            assert_eq!(index.get("absent"), None);
        }
        doc.audio = LayoutAudio::Source("not-on-wall".into());
        assert!(doc.binding_index().is_err());
        doc.audio = LayoutAudio::None;
        doc.cells.last_mut().unwrap().id = "full".into();
        assert!(doc.binding_index().is_err());
    }

    #[test]
    fn editor_minimal_body_parses_and_solves() {
        let doc = LayoutDocument::from_body(&editor_body()).expect("editor body parses");
        let solved = doc.solve_named("wall-a").expect("editor body solves");
        assert_eq!(solved.name, "wall-a");
        assert_eq!(solved.canvas.width, 320);
        assert_eq!(solved.canvas.fps_num, 25);
        assert_eq!(solved.cells.len(), 1);
        assert_eq!(
            solved.cells.first().unwrap().source.as_deref(),
            Some("in_a")
        );
        assert_eq!(doc.cell_ids(), vec![Some("full".to_owned())]);
        assert_eq!(doc.cell_slates(), vec![FailoverSlate::Bars]);
    }

    #[test]
    fn seeded_grid_body_parses_and_solves() {
        // The seeded working-layout shape: full authored canvas + grid strategy.
        let body = serde_json::json!({
            "canvas": {
                "width": 640, "height": 480, "fps": "30000/1001",
                "pixel_format": "nv12", "background": "#101014",
                "color": { "profile": "sdr-bt709-limited" }
            },
            "layout": {
                "kind": "grid",
                "columns": ["1fr", "1fr"], "rows": ["1fr"], "areas": ["a b"]
            },
            "cells": [
                { "id": "l", "area": "a", "source": { "input_id": "x" } },
                { "id": "r", "area": "b", "on_loss": { "slate": "black" }, "source": {} }
            ]
        });
        let doc = LayoutDocument::from_body(&body).expect("seeded body parses");
        let solved = doc.solve_named("schema_v1").expect("grid solves");
        assert_eq!(solved.cells.len(), 2);
        let left = solved.cells.first().unwrap();
        assert!((left.w - 0.5).abs() < 1e-6, "grid splits the row in half");
        assert_eq!(
            doc.cell_slates(),
            vec![FailoverSlate::Bars, FailoverSlate::Black]
        );
    }

    #[test]
    fn duplicate_cell_ids_are_rejected() {
        let mut body = editor_body();
        let cell = body["cells"][0].clone();
        body["cells"].as_array_mut().unwrap().push(cell);
        let doc = LayoutDocument::from_body(&body).expect("parses");
        let err = doc.solve_named("dup").expect_err("duplicate ids must fail");
        assert!(err.to_string().contains("duplicate cell id"));
    }

    #[test]
    fn unknown_grid_area_is_rejected() {
        let body = serde_json::json!({
            "canvas": { "width": 320, "height": 240, "fps": "25/1" },
            "layout": { "kind": "grid", "columns": ["1fr"], "rows": ["1fr"], "areas": ["a"] },
            "cells": [ { "id": "x", "area": "nope", "source": {} } ]
        });
        let doc = LayoutDocument::from_body(&body).expect("parses");
        assert!(doc.solve_named("bad").is_err(), "unknown area must fail");
    }

    #[test]
    fn cadence_equality_is_by_value() {
        // ADR-W019 MINOR-3: a non-reduced cadence is the SAME pinned signal.
        let a = LayoutCanvas::new(320, 240, "25/1".parse().expect("fps"));
        let b = LayoutCanvas::new(320, 240, "50/2".parse().expect("fps"));
        let c = LayoutCanvas::new(320, 240, "30000/1001".parse().expect("fps"));
        assert_eq!(a, b, "50/2 == 25/1 by value (cross-multiplied)");
        assert_ne!(a, c, "30000/1001 is a genuinely different cadence");
    }

    #[test]
    fn unparseable_body_is_an_error() {
        let body = serde_json::json!({ "canvas": { "width": "wide" }, "cells": [] });
        assert!(LayoutDocument::from_body(&body).is_err());
    }

    #[test]
    fn the_layout_audio_attribute_defaults_to_program_and_names_a_bound_source() {
        let doc = LayoutDocument::from_body(&editor_body()).unwrap();
        assert_eq!(doc.audio, LayoutAudio::Program);
        // The default never serializes, so stored bodies do not change.
        assert!(serde_json::to_value(&doc).unwrap().get("audio").is_none());

        let mut body = editor_body();
        body["audio"] = serde_json::json!("none");
        let doc = LayoutDocument::from_body(&body).unwrap();
        assert_eq!(doc.audio, LayoutAudio::None);
        doc.solve_named("l").unwrap();

        body["audio"] = serde_json::json!({ "source": "in_a" });
        let doc = LayoutDocument::from_body(&body).unwrap();
        assert_eq!(doc.audio, LayoutAudio::Source("in_a".to_owned()));
        doc.solve_named("l").unwrap();

        // A source no cell binds is refused at solve (and so at apply/route).
        body["audio"] = serde_json::json!({ "source": "elsewhere" });
        let doc = LayoutDocument::from_body(&body).unwrap();
        let err = doc.solve_named("l").unwrap_err();
        assert!(err.to_string().contains("not bound"), "{err}");

        body["audio"] = serde_json::json!("follow");
        assert!(LayoutDocument::from_body(&body).is_err());
    }

    #[test]
    fn routed_feedback_requires_empty_named_cells_positive_ticks_and_bounded_history() {
        let mut body = editor_body();
        let mut spare = body["cells"][0].clone();
        spare["id"] = serde_json::json!("echo");
        spare["source"] = serde_json::json!({});
        body["cells"].as_array_mut().unwrap().push(spare);
        let valid = |body: &serde_json::Value| {
            LayoutDocument::from_body(body)
                .and_then(|d| d.solve_named("wall"))
                .is_ok()
        };
        for bad in [
            serde_json::json!([{"cell":"echo","ticks":0}]),
            serde_json::json!([{"cell":"echo","ticks":65535}]),
            serde_json::json!([{"cell":"full","ticks":1}]),
            serde_json::json!([{"cell":"unknown","ticks":1}]),
            serde_json::json!([{"cell":"echo","ticks":1},{"cell":"echo","ticks":2}]),
        ] {
            body["routed_feedback"] = bad;
            assert!(!valid(&body), "{body}");
        }
        body["routed_feedback"] = serde_json::json!([{"cell":"echo","ticks":3}]);
        assert!(valid(&body));
        body["cells"][1]["source"] = serde_json::json!({"url":"inline"});
        assert!(!valid(&body));
    }

    #[test]
    fn routed_sampling_is_explicit_and_preserves_legacy_documents() {
        let mut body = editor_body();
        let roundtrip = |body: &serde_json::Value| {
            serde_json::to_value(LayoutDocument::from_body(body).unwrap()).unwrap()
        };
        assert!(roundtrip(&body).get("routed_sampling").is_none());
        body["routed_sampling"] = serde_json::json!("box");
        assert_eq!(roundtrip(&body)["routed_sampling"], "box");
        body["routed_sampling"] = serde_json::json!("unknown");
        assert!(LayoutDocument::from_body(&body).is_err());
    }

    #[test]
    fn absent_overlays_default_to_programs_layer_set_and_never_serialize() {
        let doc = LayoutDocument::from_body(&editor_body()).unwrap();
        assert_eq!(doc.overlays, LayoutOverlays::default());
        assert!(doc.overlays.labels && doc.overlays.meters && doc.overlays.flags);
        assert!(doc.overlays.tally && doc.overlays.clock && !doc.overlays.safe_area);
        assert!(serde_json::to_value(&doc)
            .unwrap()
            .get("overlays")
            .is_none());
    }

    #[test]
    fn partial_overlays_object_fills_defaults() {
        let mut body = editor_body();
        body["overlays"] = serde_json::json!({ "meters": false, "safe_area": true });
        let doc = LayoutDocument::from_body(&body).unwrap();
        let want = LayoutOverlays {
            meters: false,
            safe_area: true,
            ..LayoutOverlays::default()
        };
        assert_eq!(doc.overlays, want);
    }

    #[test]
    fn unknown_overlay_key_is_rejected() {
        let mut body = editor_body();
        body["overlays"] = serde_json::json!({ "lables": false });
        assert!(LayoutDocument::from_body(&body).is_err());
    }

    #[test]
    fn non_default_overlays_round_trip_and_none_disables_every_layer() {
        let mut body = editor_body();
        body["overlays"] = serde_json::json!({ "clock": false });
        let doc = LayoutDocument::from_body(&body).unwrap();
        let json = serde_json::to_value(&doc).unwrap();
        assert_eq!(json["overlays"]["clock"], serde_json::json!(false));
        let back = LayoutDocument::from_body(&json).unwrap();
        assert_eq!(back.overlays, doc.overlays);

        assert!(!LayoutOverlays::none().any());
        assert!(LayoutOverlays::default().any());
    }
}
