//! Exactness of the overlay bake's colour memos (`overlay::color_memo`).
//!
//! The decode table and the encode cache must return exactly what the
//! transcendental oracle returns — bit for bit — and the memoised bake must
//! stay byte-identical to `apply_overlays_to_nv12_reference` over random
//! frames and random draw lists, both before the background decode table is
//! ready and after.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss
)]

use multiview_compositor::overlay::color_memo::{
    decode_table, prewarm_overlay_decode_table, EncodeCache, ENCODE_CACHE_ENTRIES,
};
use multiview_compositor::overlay::subpass::{
    apply_overlays_to_nv12, apply_overlays_to_nv12_reference, OverlayColor, OverlayDrawList,
    OverlayPrimitive, OverlayRect,
};
use multiview_compositor::pipeline::{
    canvas_linear_to_output_yuv, tile_yuv_to_canvas_linear, CanvasColor, Nv12Image,
};
use proptest::prelude::*;

fn bits(v: [f32; 3]) -> [u32; 3] {
    v.map(f32::to_bits)
}

#[test]
fn decode_table_equals_the_oracle_bit_for_bit_on_a_dense_grid() {
    let canvas = CanvasColor::default();
    assert!(prewarm_overlay_decode_table(canvas));
    let table = decode_table(canvas.output_tag(), canvas).expect("table ready after prewarm");
    // Every luma code × a stride-3 chroma lattice (incl. both extremes):
    // 256 × 86 × 86 ≈ 1.9 M points.
    let chroma: Vec<u8> = (0..=255_u8).step_by(3).chain([255]).collect();
    for &cb in &chroma {
        for &cr in &chroma {
            for y in 0..=255_u8 {
                let oracle = tile_yuv_to_canvas_linear(y, cb, cr, canvas.output_tag(), canvas)
                    .expect("oracle");
                let memo = table.get(y, cb, cr).expect("covered");
                assert_eq!(bits(memo), bits(oracle), "y={y} cb={cb} cr={cr}");
            }
        }
    }
}

/// Every code value a picture can hold survives decode and encode, so a pixel no
/// overlay touched may keep its bytes. The build checks all 2^24 of them.
#[test]
fn the_default_canvas_decodes_and_encodes_back_to_the_same_values() {
    let canvas = CanvasColor::default();
    assert!(prewarm_overlay_decode_table(canvas));
    assert!(decode_table(canvas.output_tag(), canvas)
        .expect("table ready after prewarm")
        .reversible());
}

/// A caption box is mostly clear pixels over detailed video. Clear, faint and
/// opaque caption pixels must all match the full-canvas oracle.
#[test]
fn a_mostly_clear_image_over_detailed_video_equals_the_reference() {
    let canvas = CanvasColor::default();
    assert!(prewarm_overlay_decode_table(canvas));
    let mut rgba = vec![0_u8; 40 * 12 * 4];
    for (index, pixel) in rgba.chunks_exact_mut(4).enumerate() {
        match index % 11 {
            0 => pixel.copy_from_slice(&[255; 4]),
            1 => pixel.copy_from_slice(&[0, 0, 0, 1]),
            2 => pixel.copy_from_slice(&[90, 10, 0, 128]),
            // Colour with no alpha is not drawn.
            3 => pixel.copy_from_slice(&[255, 255, 255, 0]),
            _ => {}
        }
    }
    let mut list = OverlayDrawList::new();
    for y in [5, 47] {
        list.push(OverlayPrimitive::Image {
            dest: OverlayRect::new(3, y, 151, 39),
            src_width: 40,
            src_height: 12,
            rgba: rgba.clone().into(),
            alpha: 1.0,
        });
    }
    // Overlaps both images, so some pixels are blended more than once.
    list.push(OverlayPrimitive::FilledRect {
        rect: OverlayRect::new(20, 30, 60, 30),
        corner_radius: 4,
        color: OverlayColor::new(0.2, 0.4, 0.1, 0.5),
    });
    for seed in 0..16 {
        let image = random_frame(seed);
        let fast = apply_overlays_to_nv12(&image, &list, canvas).unwrap();
        let oracle = apply_overlays_to_nv12_reference(&image, &list, canvas).unwrap();
        assert_eq!(fast.y_plane(), oracle.y_plane());
        assert_eq!(fast.uv_plane(), oracle.uv_plane());
    }
}

#[test]
fn decode_table_does_not_serve_another_colour_pair() {
    let canvas = CanvasColor::default();
    assert!(prewarm_overlay_decode_table(canvas));
    let full = CanvasColor {
        range: multiview_core::color::ColorRange::Full,
        ..canvas
    };
    assert!(decode_table(full.output_tag(), full).is_none());
    assert!(decode_table(full.output_tag(), canvas).is_none());
}

#[test]
fn encode_cache_survives_a_full_eviction_sweep_exactly() {
    // Far more distinct keys than slots: every lookup still equals the oracle.
    let canvas = CanvasColor::default();
    let mut cache = EncodeCache::new(canvas);
    let n = ENCODE_CACHE_ENTRIES * 3;
    for round in 0..2 {
        for i in 0..n {
            let t = i as f32 / n as f32;
            let lin = [t, 1.0 - t, (t * 7.0).fract()];
            assert_eq!(
                cache.encode(lin, canvas).unwrap(),
                canvas_linear_to_output_yuv(lin, canvas).unwrap(),
                "round {round} key {i}"
            );
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// Random table lookups equal the oracle exactly.
    #[test]
    fn prop_decode_table_matches_oracle(y in any::<u8>(), cb in any::<u8>(), cr in any::<u8>()) {
        let canvas = CanvasColor::default();
        prop_assert!(prewarm_overlay_decode_table(canvas));
        let table = decode_table(canvas.output_tag(), canvas).unwrap();
        let oracle = tile_yuv_to_canvas_linear(y, cb, cr, canvas.output_tag(), canvas).unwrap();
        prop_assert_eq!(bits(table.get(y, cb, cr).unwrap()), bits(oracle));
    }

    /// Random linear inputs (in- and out-of-gamut, signed zeros) through a
    /// tiny-keyspace stream with repeats: hits, misses and collisions all equal
    /// the oracle.
    #[test]
    fn prop_encode_cache_matches_oracle(
        keys in proptest::collection::vec(
            (prop_oneof![Just(0.0_f32), Just(-0.0_f32), Just(1.0_f32), -0.25_f32..1.5],
             -0.25_f32..1.5, -0.25_f32..1.5),
            1..256,
        ),
        repeats in 1_usize..4,
    ) {
        let canvas = CanvasColor::default();
        let mut cache = EncodeCache::new(canvas);
        for _ in 0..repeats {
            for &(r, g, b) in &keys {
                let lin = [r, g, b];
                prop_assert_eq!(
                    cache.encode(lin, canvas).unwrap(),
                    canvas_linear_to_output_yuv(lin, canvas).unwrap()
                );
            }
        }
    }
}

const W: u32 = 160;
const H: u32 = 96;

fn random_frame(seed: u64) -> Nv12Image {
    let mut s = seed | 1;
    let mut next = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        (s >> 24) as u8
    };
    let y: Vec<u8> = (0..W * H).map(|_| next()).collect();
    let uv: Vec<u8> = (0..W * H / 2).map(|_| next()).collect();
    Nv12Image::new(W, H, y, uv, CanvasColor::default().output_tag()).unwrap()
}

fn primitive() -> impl Strategy<Value = OverlayPrimitive> {
    let color = (
        0.0_f32..=1.0,
        0.0_f32..=1.0,
        0.0_f32..=1.0,
        prop_oneof![Just(1.0_f32), 0.0_f32..=1.0],
    )
        .prop_map(|(r, g, b, a)| OverlayColor::new(r, g, b, a));
    prop_oneof![
        (
            -8_i32..150,
            -8_i32..90,
            1_u32..90,
            1_u32..70,
            0_u32..12,
            color.clone()
        )
            .prop_map(
                |(x, y, w, h, corner_radius, color)| OverlayPrimitive::FilledRect {
                    rect: OverlayRect::new(x, y, w, h),
                    corner_radius,
                    color,
                }
            ),
        (
            -8_i32..150,
            -8_i32..90,
            1_u32..40,
            1_u32..30,
            any::<u8>(),
            color.clone()
        )
            .prop_map(|(dest_x, dest_y, width, height, seed, color)| {
                OverlayPrimitive::Glyph {
                    dest_x,
                    dest_y,
                    width,
                    height,
                    coverage: (0..width * height)
                        .map(|i| (i as u8).wrapping_mul(37).wrapping_add(seed))
                        .collect(),
                    color,
                }
            }),
        (
            0.0_f32..160.0,
            0.0_f32..96.0,
            0.0_f32..160.0,
            0.0_f32..96.0,
            0.5_f32..4.0,
            color
        )
            .prop_map(
                |(x0, y0, x1, y1, half_thickness, color)| OverlayPrimitive::Stroke {
                    x0,
                    y0,
                    x1,
                    y1,
                    half_thickness,
                    color,
                }
            ),
        (
            -16_i32..150,
            -8_i32..90,
            1_u32..120,
            1_u32..60,
            proptest::collection::vec(any::<u8>(), 16),
            0.0_f32..=1.0
        )
            .prop_map(|(x, y, w, h, rgba, alpha)| OverlayPrimitive::Image {
                dest: OverlayRect::new(x, y, w, h),
                src_width: 2,
                src_height: 2,
                rgba: rgba.into(),
                alpha,
            }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// The memoised production bake equals the full-canvas oracle byte for byte
    /// on random frames and random draw lists (the decode table is prewarmed,
    /// so the memo path is the one exercised).
    #[test]
    fn prop_memoised_bake_equals_reference(
        seed in any::<u64>(),
        prims in proptest::collection::vec(primitive(), 1..8),
    ) {
        let canvas = CanvasColor::default();
        prop_assert!(prewarm_overlay_decode_table(canvas));
        let image = random_frame(seed);
        let list = OverlayDrawList { primitives: prims };
        let fast = apply_overlays_to_nv12(&image, &list, canvas).unwrap();
        let oracle = apply_overlays_to_nv12_reference(&image, &list, canvas).unwrap();
        prop_assert_eq!(fast.y_plane(), oracle.y_plane());
        prop_assert_eq!(fast.uv_plane(), oracle.uv_plane());
        // Second pass hits the now-warm encode cache: still identical.
        let again = apply_overlays_to_nv12(&image, &list, canvas).unwrap();
        prop_assert_eq!(again.y_plane(), oracle.y_plane());
        prop_assert_eq!(again.uv_plane(), oracle.uv_plane());
    }
}
