//! Brings a source's pixels to the canvas matrix and range at ingest (#310).
//!
//! Every tile is labelled with the canvas colour, because direct routes, routed
//! layouts and previews read tiles as canvas pixels. So the pixels have to be
//! canvas pixels. See `docs/architecture/source-colour.md`.

use multiview_compositor::matrix::{rgb_to_yuv, yuv_to_rgb};
use multiview_core::color::{
    ColorInfo, ColorPrimaries, ColorRange, MatrixCoefficients, TransferCharacteristic,
};

/// Fraction bits of the fixed-point coefficients.
const SHIFT: u32 = 16;
const HALF: i32 = 1 << (SHIFT - 1);

/// An NV12 conversion between two matrices and ranges, in fixed point.
///
/// Both ends agree on grey, so chroma never depends on luma.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SourceColour {
    luma: [i32; 3],
    luma_from: i32,
    luma_to: i32,
    cb: [i32; 2],
    cr: [i32; 2],
}

/// `(black, luma span, chroma span)` in 8-bit code values.
fn levels(range: ColorRange) -> (i32, f64, f64) {
    match range {
        ColorRange::Full => (0, 255.0, 255.0),
        _ => (16, 219.0, 224.0),
    }
}

/// HDR and wide gamut need tone mapping (ADR-C005), not only another matrix.
fn is_wide(color: ColorInfo) -> bool {
    matches!(
        color.transfer,
        TransferCharacteristic::Pq | TransferCharacteristic::Hlg | TransferCharacteristic::Bt2020
    ) || color.primaries == ColorPrimaries::Bt2020
        || color.matrix == MatrixCoefficients::Bt2020Ncl
}

impl SourceColour {
    /// How to bring pixels of colour `from` to `canvas`. `None` when they need
    /// no change, or one this conversion cannot make: those stay as they are.
    ///
    /// `from` has its missing axes filled in ([`ColorInfo::resolve_defaults`]).
    pub(crate) fn between(from: ColorInfo, canvas: ColorInfo) -> Option<Self> {
        if (from.matrix, from.range) == (canvas.matrix, canvas.range)
            || is_wide(from)
            || is_wide(canvas)
        {
            return None;
        }
        // What one unit of a source component adds to each canvas component.
        let of = |y, cb, cr| -> Option<[f64; 3]> {
            let [r, g, b] = yuv_to_rgb(y, cb, cr, from.matrix).ok()?;
            Some(rgb_to_yuv(r, g, b, canvas.matrix).ok()?.map(f64::from))
        };
        let (by_luma, by_blue, by_red) =
            (of(1.0, 0.0, 0.0)?, of(0.0, 1.0, 0.0)?, of(0.0, 0.0, 1.0)?);
        let (black_in, luma_in, chroma_in) = levels(from.range);
        let (black_out, luma_out, chroma_out) = levels(canvas.range);
        Some(Self {
            luma: [
                fixed(by_luma[0] * luma_out / luma_in),
                fixed(by_blue[0] * luma_out / chroma_in),
                fixed(by_red[0] * luma_out / chroma_in),
            ],
            luma_from: black_in,
            luma_to: black_out,
            cb: [by_blue[1], by_red[1]].map(|k| fixed(k * chroma_out / chroma_in)),
            cr: [by_blue[2], by_red[2]].map(|k| fixed(k * chroma_out / chroma_in)),
        })
    }

    /// Convert tightly packed NV12 planes of `width` pixels (even, as NV12
    /// always is) in place.
    pub(crate) fn apply(&self, width: usize, luma: &mut [u8], chroma: &mut [u8]) {
        if width == 0 {
            return;
        }
        // What chroma adds to each pixel of a row, rounding included: plain
        // slices of one length, which the compiler turns into SIMD.
        let mut tint = vec![0_i32; width];
        let base = HALF + (self.luma_to << SHIFT) - self.luma[0] * self.luma_from;
        for (rows, pairs) in luma
            .chunks_mut(width.saturating_mul(2))
            .zip(chroma.chunks_mut(width))
        {
            for (tint, pair) in tint.chunks_exact_mut(2).zip(pairs.chunks_exact(2)) {
                if let (&[blue, red], [left, right]) = (pair, tint) {
                    *left = base + self.luma[1] * centred(blue) + self.luma[2] * centred(red);
                    *right = *left;
                }
            }
            for row in rows.chunks_mut(width) {
                for (sample, tint) in row.iter_mut().zip(&tint) {
                    *sample = clamp(self.luma[0] * i32::from(*sample) + tint);
                }
            }
            let base = HALF + (128 << SHIFT);
            for pair in pairs.chunks_exact_mut(2) {
                if let [blue, red] = pair {
                    let (u, v) = (centred(*blue), centred(*red));
                    *blue = clamp(base + self.cb[0] * u + self.cb[1] * v);
                    *red = clamp(base + self.cr[0] * u + self.cr[1] * v);
                }
            }
        }
    }
}

fn centred(chroma: u8) -> i32 {
    i32::from(chroma) - 128
}

/// A fixed-point level as a code value.
#[allow(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
// reason: clamped to 0..=255 first; `as` keeps the loops free of branches.
fn clamp(level: i32) -> u8 {
    (level >> SHIFT).clamp(0, 255) as u8
}

/// A coefficient (well within ±4) in fixed point.
#[allow(clippy::as_conversions, clippy::cast_possible_truncation)]
// reason: a rounded, bounded coefficient; `as` is the only f64 -> i32 conversion.
fn fixed(value: f64) -> i32 {
    (value.clamp(-4.0, 4.0) * f64::from(1 << SHIFT)).round() as i32
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    use multiview_compositor::pipeline::{
        canvas_linear_to_output_yuv, tile_yuv_to_canvas_linear, CanvasColor,
    };

    fn canvas() -> ColorInfo {
        CanvasColor::default().output_tag()
    }

    fn source(matrix: MatrixCoefficients, range: ColorRange) -> ColorInfo {
        ColorInfo {
            matrix,
            range,
            ..canvas()
        }
    }

    fn converted(from: ColorInfo, [y, cb, cr]: [u8; 3]) -> [u8; 3] {
        let (mut luma, mut chroma) = (vec![y; 16], [cb, cr].repeat(4));
        SourceColour::between(from, canvas())
            .unwrap()
            .apply(4, &mut luma, &mut chroma);
        assert!(luma.iter().all(|v| *v == luma[0]));
        assert!(chroma.chunks(2).all(|pair| pair == &chroma[..2]));
        [luma[0], chroma[0], chroma[1]]
    }

    /// One red (192, 32, 32) as the test encoder wrote it in each colour.
    #[test]
    fn the_same_red_arrives_the_same_from_every_source_colour() {
        let reference = [72_i32, 111, 197];
        for (from, pixels) in [
            (
                source(MatrixCoefficients::Bt601, ColorRange::Limited),
                [85, 104, 198],
            ),
            (
                source(MatrixCoefficients::Bt601, ColorRange::Full),
                [80, 101, 208],
            ),
            (
                source(MatrixCoefficients::Bt709, ColorRange::Full),
                [66, 110, 208],
            ),
        ] {
            let got = converted(from, pixels);
            for (got, want) in got.into_iter().zip(reference) {
                assert!((i32::from(got) - want).abs() <= 2, "{from:?}: {got} {want}");
            }
        }
    }

    /// The compositor's own colour path is the reference, over the colour cube.
    #[test]
    fn it_agrees_with_the_compositor() {
        for matrix in [MatrixCoefficients::Bt601, MatrixCoefficients::Bt709] {
            for range in [ColorRange::Limited, ColorRange::Full] {
                let from = source(matrix, range);
                if from == canvas() {
                    continue;
                }
                for y in (40..220).step_by(20) {
                    for cb in (88..=168).step_by(20) {
                        for cr in (88..=168).step_by(20) {
                            let lin =
                                tile_yuv_to_canvas_linear(y, cb, cr, from, CanvasColor::default());
                            let lin = lin.unwrap();
                            // Outside the canvas gamut the two clip differently.
                            if lin.iter().any(|v| !(0.001..=0.999).contains(v)) {
                                continue;
                            }
                            let want =
                                canvas_linear_to_output_yuv(lin, CanvasColor::default()).unwrap();
                            let got = converted(from, [y, cb, cr]);
                            for (got, want) in got.into_iter().zip(want) {
                                assert!(got.abs_diff(want) <= 1, "{from:?} {y},{cb},{cr}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn grey_keeps_its_level_and_stays_grey() {
        let sd = source(MatrixCoefficients::Bt601, ColorRange::Limited);
        for y in [16, 60, 126, 235] {
            assert_eq!(converted(sd, [y, 128, 128]), [y, 128, 128]);
        }
        let full = source(MatrixCoefficients::Bt709, ColorRange::Full);
        assert_eq!(converted(full, [0, 128, 128]), [16, 128, 128]);
        assert_eq!(converted(full, [255, 128, 128]), [235, 128, 128]);
    }

    #[test]
    fn canvas_pixels_and_hdr_are_left_alone() {
        assert_eq!(SourceColour::between(canvas(), canvas()), None);
        // The same matrix and range with SD primaries is not converted.
        let sd_primaries = ColorInfo {
            primaries: ColorPrimaries::Bt601_625,
            ..canvas()
        };
        assert_eq!(SourceColour::between(sd_primaries, canvas()), None);
        for transfer in [TransferCharacteristic::Pq, TransferCharacteristic::Hlg] {
            let hdr = ColorInfo {
                transfer,
                ..source(MatrixCoefficients::Bt2020Ncl, ColorRange::Limited)
            };
            assert_eq!(SourceColour::between(hdr, canvas()), None);
        }
        // RGB has no matrix to convert from; nothing is guessed.
        let rgb = source(MatrixCoefficients::Rgb, ColorRange::Full);
        assert_eq!(SourceColour::between(rgb, canvas()), None);
    }

    /// The ends of the range, against the same formula in floating point.
    #[test]
    fn extreme_samples_clamp_and_never_wrap() {
        use multiview_compositor::range::{
            compress_chroma, compress_luma, expand_chroma, expand_luma,
        };
        let from = source(MatrixCoefficients::Bt601, ColorRange::Full);
        for y in [0, 255] {
            for cb in [0, 255] {
                for cr in [0, 255] {
                    let chroma = [cb, cr].map(|sample| expand_chroma(sample, from.range));
                    let rgb = yuv_to_rgb(
                        expand_luma(y, from.range),
                        chroma[0],
                        chroma[1],
                        from.matrix,
                    )
                    .unwrap();
                    let out = rgb_to_yuv(rgb[0], rgb[1], rgb[2], canvas().matrix).unwrap();
                    let range = canvas().range;
                    let want = [
                        compress_luma(out[0], range),
                        compress_chroma(out[1], range),
                        compress_chroma(out[2], range),
                    ];
                    let got = converted(from, [y, cb, cr]);
                    for (got, want) in got.into_iter().zip(want) {
                        assert!(got.abs_diff(want) <= 1, "{y},{cb},{cr}: {got} {want}");
                    }
                }
            }
        }
    }
}
