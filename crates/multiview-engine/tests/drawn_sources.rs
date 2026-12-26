//! #1070 contributor tally: a composited frame reports the source pictures it
//! actually drew (`CompositedFrame::drawn`), on the real compositor — never a
//! binding alone. A slate, an opacity-0 cell, an incoming picture before it
//! contributes (DIP before its switch point, a WIPE at 0) and a keyer at
//! weight 0 draw nothing of their source; a dissolve's incoming picture, a
//! stinger clip and a keyer on air do, from their first contributing frame to
//! their last.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::HashMap;
use std::sync::Arc;

use multiview_compositor::blend::LinearRgba;
use multiview_compositor::key::KeyKind;
use multiview_compositor::mask::MaskShape;
use multiview_compositor::pipeline::{CanvasColor, Nv12Image};
use multiview_core::color::ColorInfo;
use multiview_core::layout::{Canvas, Cell, Layout};
use multiview_core::switcher::Rgb8;
use multiview_core::time::Rational;
use multiview_engine::keyer::{
    DrawRole, KeyerDraw, KeyerFamily, KeyerFly, KeyerParams, MAX_KEYERS,
};
use multiview_engine::{CompositorDrive, OutputClock, Tick, TransitionStyle};
use multiview_framestore::TileStore;

const W: u32 = 64;

fn solid(y: u8) -> Nv12Image {
    Nv12Image::solid(
        W,
        W,
        y,
        128,
        128,
        ColorInfo::default().resolve_defaults(W, W),
    )
    .unwrap()
}

fn tick(index: u64) -> Tick {
    let clock = OutputClock::new(Rational::new(25, 1)).unwrap();
    Tick {
        index,
        pts: clock.pts_at(index),
    }
}

fn cell(source: &str, opacity: f32) -> Cell {
    Cell {
        x: 0.,
        y: 0.,
        w: 1.,
        h: 1.,
        source: Some(source.into()),
        opacity,
        ..Cell::default()
    }
}

fn layout(cells: Vec<Cell>) -> Arc<Layout> {
    Arc::new(Layout {
        name: "program".into(),
        canvas: Canvas {
            width: W,
            height: W,
            fps_num: 25,
            fps_den: 1,
        },
        cells,
    })
}

/// Stores `ids`, each publishing a fresh frame at every tick up to 100
/// (`dark` has none: its cell shows the slate).
fn stores(ids: &[&str]) -> HashMap<String, Arc<TileStore<Nv12Image>>> {
    ids.iter()
        .map(|id| {
            let store = Arc::new(TileStore::<Nv12Image>::with_defaults(*id));
            if *id != "dark" {
                for i in 0..100 {
                    store.publish(solid(100), tick(i).pts);
                }
            }
            ((*id).to_owned(), store)
        })
        .collect()
}

fn drive(cells: Vec<Cell>) -> CompositorDrive<Nv12Image> {
    CompositorDrive::new(
        layout(cells),
        stores(&["pgm", "pvw", "hidden", "dark", "clip", "fill"]),
        solid(16),
        CanvasColor::default(),
        LinearRgba::TRANSPARENT,
    )
    .unwrap()
}

fn drawn(drive: &CompositorDrive<Nv12Image>, index: u64) -> Vec<String> {
    let mut d = drive.compose(tick(index)).unwrap().drawn.sources;
    d.sort();
    d
}

#[test]
fn a_cell_counts_only_when_its_own_picture_is_placed_with_weight() {
    let d = drive(vec![
        cell("pgm", 1.0),
        cell("hidden", 0.0),
        cell("dark", 1.0),
    ]);
    let frame = d.compose(tick(1)).unwrap();
    // Bound, and in source_states, but not drawn: opacity 0, and a slate.
    assert!(frame.source_states.contains_key("hidden"));
    assert!(frame.source_states.contains_key("dark"));
    assert_eq!(frame.drawn.sources, vec!["pgm".to_owned()]);
    // The slate is selected with a weight but is not the source's picture.
    assert_eq!(frame.drawn.missing, vec!["dark".to_owned()]);
}

#[test]
fn a_dissolve_draws_the_incoming_source_from_its_first_contributing_frame() {
    let mut d = drive(vec![cell("pgm", 1.0)]);
    d.set_mix_overlay(Some(("pvw", 0, 10, 0))).unwrap();
    // A MIX at elapsed 0 has weight 0: not yet drawn.
    assert_eq!(drawn(&d, 1), ["pgm"]);
    d.set_mix_overlay(Some(("pvw", 1, 10, 0))).unwrap();
    assert_eq!(drawn(&d, 2), ["pgm", "pvw"]);
    d.set_mix_overlay(Some(("pvw", 9, 10, 0))).unwrap();
    assert_eq!(drawn(&d, 3), ["pgm", "pvw"]);
    d.set_mix_overlay(None).unwrap();
    assert_eq!(drawn(&d, 4), ["pgm"]);
}

#[test]
fn a_dip_draws_the_incoming_source_only_past_its_switch_point() {
    let mut d = drive(vec![cell("pgm", 1.0)]);
    d.set_transition_style(TransitionStyle::Dip {
        color: Rgb8 { r: 0, g: 0, b: 0 },
        switch_point: Rational::new(1, 2),
    })
    .unwrap();
    d.set_mix_overlay(Some(("pvw", 3, 10, 0))).unwrap();
    assert_eq!(
        drawn(&d, 1),
        ["pgm"],
        "the colour, not the incoming picture"
    );
    d.set_mix_overlay(Some(("pvw", 7, 10, 0))).unwrap();
    assert_eq!(drawn(&d, 2), ["pgm", "pvw"]);
}

#[test]
fn a_wipe_draws_the_incoming_source_once_its_edge_moves() {
    let mut d = drive(vec![cell("pgm", 1.0)]);
    d.set_transition_style(TransitionStyle::Wipe {
        shape: MaskShape::Horizontal,
        origin: [0.0, 0.0],
        reverse: false,
        softness: 0.0,
        border_width: 0.0,
        border_color: None,
    })
    .unwrap();
    d.set_mix_overlay(Some(("pvw", 0, 10, 0))).unwrap();
    assert_eq!(drawn(&d, 1), ["pgm"]);
    d.set_mix_overlay(Some(("pvw", 1, 10, 0))).unwrap();
    assert_eq!(drawn(&d, 2), ["pgm", "pvw"]);
}

#[test]
fn an_incoming_source_without_a_fresh_frame_is_not_drawn() {
    let mut d = drive(vec![cell("pgm", 1.0)]);
    d.set_mix_overlay(Some(("dark", 5, 10, 0))).unwrap();
    let frame = d.compose(tick(1)).unwrap();
    assert_eq!(frame.drawn.sources, ["pgm"]);
    assert_eq!(frame.drawn.missing, ["dark"]);
}

#[test]
fn a_stinger_clip_is_drawn_while_it_has_a_fresh_frame() {
    let mut d = drive(vec![cell("pgm", 1.0)]);
    d.set_stinger_clip(Some("clip"));
    assert_eq!(drawn(&d, 1), ["clip", "pgm"]);
    d.set_stinger_clip(Some("dark"));
    let frame = d.compose(tick(2)).unwrap();
    assert_eq!(frame.drawn.sources, ["pgm"]);
    assert_eq!(frame.drawn.missing, ["dark"]);
}

fn keyer_draw(weight: f32) -> [Option<KeyerDraw>; MAX_KEYERS] {
    let mut out = [const { None }; MAX_KEYERS];
    out[1] = Some(KeyerDraw {
        keyer: 1,
        fill: Arc::new(solid(200)),
        key: None,
        rect: KeyerFly {
            x: 0,
            y: 0,
            w: W,
            h: W,
        },
        weight,
        params: KeyerParams {
            kind: KeyKind::Linear,
            invert: false,
            mask: None,
        },
        family: KeyerFamily::Dsk,
        role: DrawRole::Top,
        wipe: None,
    });
    out
}

#[test]
fn a_keyer_is_drawn_only_with_a_weight() {
    let mut d = drive(vec![cell("pgm", 1.0)]);
    d.set_keyer_draws(&mut keyer_draw(0.0));
    let frame = d.compose(tick(1)).unwrap();
    assert!(!frame.drawn.keyer(1));
    d.set_keyer_draws(&mut keyer_draw(0.01));
    let frame = d.compose(tick(2)).unwrap();
    assert!(frame.drawn.keyer(1));
    assert!(!frame.drawn.keyer(0));
}
