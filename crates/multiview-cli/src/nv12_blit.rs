//! Pure-integer NV12 cell scaler shared by the monitor wall (ADR-0103), the
//! routing aux canvases (ADR-0108 §2.4) and the per-output format convert
//! (#342). Colour samples are copied, never converted: the caller guarantees
//! the source and destination share a tag.

use multiview_compositor::pipeline::Nv12Image;
use multiview_control::preview::WallCell;

use crate::output_fit::Rect;

/// Scale `src` into the rectangle `cell` of the wall planes by 2x2 box sampling
/// at nearest source positions. Pure integer arithmetic, no allocation.
pub fn blit_cell(
    src: &Nv12Image,
    wall_width: u32,
    y_plane: &mut [u8],
    uv_plane: &mut [u8],
    cell: &WallCell,
) {
    blit_region(
        src,
        Rect::new(0, 0, src.width(), src.height()),
        wall_width,
        y_plane,
        uv_plane,
        Rect::new(cell.x, cell.y, cell.w, cell.h),
    );
}

/// Scale the `crop` rectangle of `src` into the `dst` rectangle of planes
/// `dst_width` pixels wide, by 2x2 box sampling at nearest source positions
/// (the box never reaches outside `crop`). Pure integer arithmetic, no
/// allocation. `crop` and `dst` are even-aligned (4:2:0); out-of-range reads
/// and writes are skipped, never panic.
pub fn blit_region(
    src: &Nv12Image,
    crop: Rect,
    dst_width: u32,
    y_plane: &mut [u8],
    uv_plane: &mut [u8],
    dst: Rect,
) {
    // A zero-sized destination or crop draws nothing (and would divide by 0).
    if dst.w == 0 || dst.h == 0 || crop.w == 0 || crop.h == 0 {
        return;
    }
    if !half_frame(src, crop, dst_width, y_plane, uv_plane, dst) {
        blit_scalar(src, crop, dst_width, y_plane, uv_plane, dst);
    }
}

fn blit_scalar(
    src: &Nv12Image,
    crop: Rect,
    dst_width: u32,
    y_plane: &mut [u8],
    uv_plane: &mut [u8],
    dst: Rect,
) {
    let sw = src.width();
    let (sy, suv) = (src.y_plane(), src.uv_plane());
    let to = |v: u32| usize::try_from(v).unwrap_or(0);
    let (sw_u, ww) = (to(sw), to(dst_width));
    let (cx, cy, cw, ch) = (to(crop.x), to(crop.y), crop.w, crop.h);
    let last_row = cy + to(ch).saturating_sub(1);
    let last_col = cx + to(cw).saturating_sub(1);
    for row in 0..dst.h {
        let src_row = u64::from(row) * u64::from(ch) / u64::from(dst.h);
        let r0 = cy + to(u32::try_from(src_row).unwrap_or(0));
        let r1 = (r0 + 1).min(last_row);
        let dst_row = to(dst.y + row) * ww;
        for col in 0..dst.w {
            let src_col = cx
                + to(u32::try_from(u64::from(col) * u64::from(cw) / u64::from(dst.w)).unwrap_or(0));
            let c1 = (src_col + 1).min(last_col);
            let px = |r: usize, c: usize| u16::from(sy.get(r * sw_u + c).copied().unwrap_or(16));
            let sum = px(r0, src_col) + px(r0, c1) + px(r1, src_col) + px(r1, c1);
            if let Some(d) = y_plane.get_mut(dst_row + to(dst.x + col)) {
                *d = u8::try_from(sum / 4).unwrap_or(u8::MAX);
            }
        }
    }
    // Chroma: one interleaved Cb/Cr pair per 2x2 luma block.
    let (dcw, dch) = (dst.w / 2, dst.h / 2);
    let (scw, sch) = (cw / 2, ch / 2);
    let (ccx, ccy) = (cx / 2, cy / 2);
    for row in 0..dch {
        let r = ccy
            + to(
                u32::try_from(u64::from(row) * u64::from(sch) / u64::from(dch.max(1))).unwrap_or(0),
            );
        let dst_row = to(dst.y / 2 + row) * ww;
        for col in 0..dcw {
            let c = ccx
                + to(
                    u32::try_from(u64::from(col) * u64::from(scw) / u64::from(dcw.max(1)))
                        .unwrap_or(0),
                );
            let base = r * sw_u + c * 2;
            let d = dst_row + to(dst.x / 2 + col) * 2;
            for k in 0..2 {
                if let (Some(d), Some(s)) = (uv_plane.get_mut(d + k), suv.get(base + k)) {
                    *d = *s;
                }
            }
        }
    }
}

/// Exact 2:1 reduction on both axes (notably UHD → HD). Walk contiguous
/// pairs rather than dividing and clipping per pixel. Check both destinations
/// before writing: partial planes must retain the scalar edge behaviour.
fn half_frame(
    src: &Nv12Image,
    crop: Rect,
    stride: u32,
    y: &mut [u8],
    uv: &mut [u8],
    dst: Rect,
) -> bool {
    if dst.w != stride
        || dst.x != 0
        || dst.y != 0
        || dst.w % 2 != 0
        || dst.h % 2 != 0
        || crop.x != 0
        || crop.y != 0
        || crop.w != src.width()
        || crop.h != src.height()
        || dst.w.checked_mul(2) != Some(crop.w)
        || dst.h.checked_mul(2) != Some(crop.h)
    {
        return false;
    }
    let Ok(width) = usize::try_from(crop.w) else {
        return false;
    };
    let Some(pair) = width.checked_mul(2).filter(|&n| n > 0) else {
        return false;
    };
    let Ok(n) = usize::try_from(u64::from(dst.w) * u64::from(dst.h)) else {
        return false;
    };
    let (Some(y), Some(uv)) = (y.get_mut(..n), uv.get_mut(..n / 2)) else {
        return false;
    };
    for (lines, row) in src
        .y_plane()
        .chunks_exact(pair)
        .zip(y.chunks_exact_mut(width / 2))
    {
        let (top, bottom) = lines.split_at(width);
        for ((a, b), out) in top.chunks_exact(2).zip(bottom.chunks_exact(2)).zip(row) {
            if let (&[tl, tr], &[bl, br]) = (a, b) {
                let sum = u16::from(tl) + u16::from(tr) + u16::from(bl) + u16::from(br);
                *out = u8::try_from(sum / 4).unwrap_or(u8::MAX);
            }
        }
    }
    // Match the scalar nearest Cb/Cr pair, not a second box filter.
    for (lines, row) in src
        .uv_plane()
        .chunks_exact(pair)
        .zip(uv.chunks_exact_mut(width / 2))
    {
        let (top, _) = lines.split_at(width);
        for (block, out) in top.chunks_exact(4).zip(row.chunks_exact_mut(2)) {
            out.copy_from_slice(block.split_at(2).0);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use multiview_compositor::pipeline::CanvasColor;

    #[test]
    fn half_frame_matches_scalar_boxes_and_nearest_chroma_including_tails() {
        for (w, h) in [(2u32, 2u32), (6, 10), (34, 18), (128, 72), (242, 130)] {
            let n = usize::try_from(w * h).unwrap();
            let bytes = |len| {
                (0..len)
                    .map(|i: usize| u8::try_from((i * 137 + i / 7 + 255) % 256).unwrap())
                    .collect()
            };
            let src = Nv12Image::new(
                2 * w,
                2 * h,
                bytes(n * 4),
                bytes(n * 2),
                CanvasColor::default().output_tag(),
            )
            .unwrap();
            let (crop, dst) = (Rect::full(w * 2, h * 2), Rect::full(w, h));
            let (mut y, mut uv) = (vec![7; n + 5], vec![8; n / 2 + 5]);
            let (mut expected_y, mut expected_uv) = (y.clone(), uv.clone());
            blit_scalar(&src, crop, w, &mut expected_y, &mut expected_uv, dst);
            assert!(half_frame(&src, crop, w, &mut y, &mut uv, dst));
            assert_eq!(y, expected_y);
            assert_eq!(uv, expected_uv);
        }
    }

    #[test]
    fn half_frame_declines_partial_and_offset_planes_before_writing() {
        let src =
            Nv12Image::solid(16, 16, 255, 0, 255, CanvasColor::default().output_tag()).unwrap();
        let crop = Rect::full(16, 16);
        let dst = Rect::full(8, 8);
        for (from, stride, to, luma, chroma) in [
            (crop, 8, dst, 63, 32),
            (crop, 8, dst, 64, 31),
            (crop, 10, dst, 80, 40),
            (crop, 8, Rect::new(0, 2, 8, 8), 80, 40),
            (Rect::new(2, 0, 14, 16), 8, dst, 64, 32),
            (crop, 8, Rect::full(8, 6), 64, 32),
        ] {
            let (mut y, mut uv) = (vec![7; luma], vec![8; chroma]);
            assert!(!half_frame(&src, from, stride, &mut y, &mut uv, to));
            assert!(y.iter().all(|&v| v == 7) && uv.iter().all(|&v| v == 8));
        }
    }

    #[test]
    fn a_zero_sized_crop_or_destination_draws_nothing_and_never_panics() {
        let src =
            Nv12Image::solid(16, 16, 200, 90, 60, CanvasColor::default().output_tag()).unwrap();
        let (mut y, mut uv) = (vec![7u8; 16 * 16], vec![7u8; 16 * 8]);
        for (crop, dst) in [
            (Rect::new(0, 0, 16, 16), Rect::new(0, 0, 0, 8)),
            (Rect::new(0, 0, 16, 16), Rect::new(0, 0, 8, 0)),
            (Rect::new(0, 0, 0, 16), Rect::full(16, 16)),
            (Rect::new(0, 0, 16, 0), Rect::full(16, 16)),
        ] {
            blit_region(&src, crop, 16, &mut y, &mut uv, dst);
        }
        assert!(y.iter().all(|&v| v == 7) && uv.iter().all(|&v| v == 7));
    }
}
