//! Upright, aspect-preserving placement of a contributed picture in its tile.
//!
//! A phone held upright sends a tall picture: either a tall coded size, or
//! sensor-orientation pixels plus a clockwise quarter-turn rotation (`MoQ`
//! catalog `video.rotation`). The tile shows it **upright and contained**:
//! rotated first, then fitted whole inside the tile with black
//! pillar/letterbox bars. It is never stretched and never cropped.
//!
//! [`UprightFit::place`] takes the decoded picture already scaled to
//! [`UprightFit::scaled_size`] (the pre-rotation size whose rotation is the
//! contained rectangle). It rotates the picture into a black tile-sized NV12
//! image. Pure integer arithmetic, no ffmpeg. A coded size change mid-session
//! just yields a different `scaled_size` on the next picture.

use multiview_compositor::pipeline::Nv12Image;
use multiview_config::{Anchor, OutputFitMode};
use multiview_core::color::ColorInfo;

use crate::output_fit::{fit_rects, Rect};

/// Clockwise quarter turns (0..=3) plus the tile size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UprightFit {
    /// Tile width.
    pub tile_w: u32,
    /// Tile height.
    pub tile_h: u32,
    /// Clockwise quarter turns to apply (mod 4).
    pub quarter_turns: u8,
}

impl UprightFit {
    /// A fit into a `tile_w`×`tile_h` tile rotating `quarter_turns` clockwise.
    #[must_use]
    pub const fn new(tile_w: u32, tile_h: u32, quarter_turns: u8) -> Self {
        Self {
            tile_w,
            tile_h,
            quarter_turns: quarter_turns % 4,
        }
    }

    const fn swaps(&self) -> bool {
        self.quarter_turns % 2 == 1
    }

    /// Where the upright `src_w`×`src_h` picture lands in the tile (contain,
    /// centred, even-aligned). `None` for a degenerate size.
    #[must_use]
    pub fn dest(&self, src_w: u32, src_h: u32) -> Option<Rect> {
        let (uw, uh) = if self.swaps() {
            (src_h, src_w)
        } else {
            (src_w, src_h)
        };
        fit_rects(
            uw,
            uh,
            self.tile_w,
            self.tile_h,
            OutputFitMode::Contain,
            Anchor::Center,
        )
        .map(|(_, dst)| dst)
    }

    /// The size to scale the decoded (pre-rotation) picture to, so that after
    /// rotation it exactly fills [`dest`](Self::dest).
    #[must_use]
    pub fn scaled_size(&self, src_w: u32, src_h: u32) -> Option<(u32, u32)> {
        let dst = self.dest(src_w, src_h)?;
        Some(if self.swaps() {
            (dst.h, dst.w)
        } else {
            (dst.w, dst.h)
        })
    }

    /// Whether this fit is the identity (the scaled picture is the whole tile,
    /// no rotation): the caller can publish the scaled picture as is.
    #[must_use]
    pub fn is_identity(&self, src_w: u32, src_h: u32) -> bool {
        self.quarter_turns == 0
            && self.dest(src_w, src_h) == Some(Rect::full(self.tile_w, self.tile_h))
    }

    /// Rotate `scaled` (sized [`scaled_size`](Self::scaled_size)) into a
    /// black tile at its contained position. `None` on a size mismatch.
    #[must_use]
    pub fn place(&self, scaled: &Nv12Image, color: ColorInfo) -> Option<Nv12Image> {
        let (sw, sh) = (scaled.width(), scaled.height());
        let (dw, dh) = if self.swaps() { (sh, sw) } else { (sw, sh) };
        let tw = usize::try_from(self.tile_w).ok()?;
        let th = usize::try_from(self.tile_h).ok()?;
        let (sw, sh) = (usize::try_from(sw).ok()?, usize::try_from(sh).ok()?);
        let (dw, dh) = (usize::try_from(dw).ok()?, usize::try_from(dh).ok()?);
        if dw > tw || dh > th || sw % 2 != 0 || sh % 2 != 0 {
            return None;
        }
        // Centred, even-aligned (4:2:0 chroma).
        let ox = ((tw - dw) / 2) & !1;
        let oy = ((th - dh) / 2) & !1;
        let mut y = vec![16u8; tw * th];
        let mut uv = vec![128u8; tw * th / 2];
        let src_y = scaled.y_plane();
        let src_uv = scaled.uv_plane();
        let turns = self.quarter_turns;
        // Destination (dx, dy) in the rotated picture ← source (sx, sy).
        let map = |dx: usize, dy: usize, w: usize, h: usize| -> (usize, usize) {
            match turns {
                1 => (dy, h - 1 - dx),
                2 => (w - 1 - dx, h - 1 - dy),
                3 => (w - 1 - dy, dx),
                _ => (dx, dy),
            }
        };
        for dy in 0..dh {
            let row = (oy + dy) * tw + ox;
            for dx in 0..dw {
                let (sx, sy) = map(dx, dy, sw, sh);
                *y.get_mut(row + dx)? = *src_y.get(sy * sw + sx)?;
            }
        }
        let (cw, ch, scw, sch) = (dw / 2, dh / 2, sw / 2, sh / 2);
        for dy in 0..ch {
            let row = (oy / 2 + dy) * tw + ox;
            for dx in 0..cw {
                let (sx, sy) = map(dx, dy, scw, sch);
                let s = sy * sw + sx * 2;
                *uv.get_mut(row + dx * 2)? = *src_uv.get(s)?;
                *uv.get_mut(row + dx * 2 + 1)? = *src_uv.get(s + 1)?;
            }
        }
        Nv12Image::new(self.tile_w, self.tile_h, y, uv, color).ok()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::as_conversions)]

    use super::*;

    fn tag() -> ColorInfo {
        ColorInfo::default().resolve_defaults(1920, 1080)
    }

    /// A picture whose top-left quadrant is bright (Y=235), rest dark (Y=40).
    fn marked(w: u32, h: u32) -> Nv12Image {
        let (wu, hu) = (w as usize, h as usize);
        let mut y = vec![40u8; wu * hu];
        for row in 0..hu / 2 {
            for col in 0..wu / 2 {
                y[row * wu + col] = 235;
            }
        }
        Nv12Image::new(w, h, y, vec![128; wu * hu / 2], tag()).unwrap()
    }

    fn luma(img: &Nv12Image, x: u32, y: u32) -> u8 {
        img.y_plane()[(y * img.width() + x) as usize]
    }

    #[test]
    fn a_portrait_picture_is_pillarboxed_not_stretched_or_cropped() {
        // 1080x1920 portrait into a 640x360 tile: contained 202x360, centred.
        let fit = UprightFit::new(640, 360, 0);
        let dst = fit.dest(1080, 1920).unwrap();
        assert_eq!(dst.h, 360, "full height");
        let aspect = f64::from(dst.w) / f64::from(dst.h);
        assert!(
            (aspect - 1080.0 / 1920.0).abs() < 0.02,
            "aspect kept: {aspect}"
        );
        assert!(dst.x >= 218 && dst.x <= 220, "centred: {}", dst.x);
        let (sw, sh) = fit.scaled_size(1080, 1920).unwrap();
        let out = fit.place(&marked(sw, sh), tag()).unwrap();
        assert_eq!((out.width(), out.height()), (640, 360));
        // Pillars are black, the picture is whole: its top-left corner bright,
        // bottom-right dark.
        assert_eq!(luma(&out, 10, 180), 16, "left pillar");
        assert_eq!(luma(&out, 630, 180), 16, "right pillar");
        assert_eq!(luma(&out, dst.x + 2, 2), 235, "top-left of picture kept");
        assert_eq!(luma(&out, dst.x + dst.w - 2, 358), 40, "bottom-right kept");
        assert!(!fit.is_identity(1080, 1920));
    }

    #[test]
    fn a_rotated_sensor_picture_shows_upright() {
        // Sensor-orientation landscape 1920x1080 with rotation 90 cw: upright
        // it is 1080x1920 portrait. The source's top-left lands top-RIGHT.
        let fit = UprightFit::new(640, 360, 1);
        let dst = fit.dest(1920, 1080).unwrap();
        assert_eq!(dst.h, 360);
        assert!(dst.w < dst.h, "upright is portrait");
        let (sw, sh) = fit.scaled_size(1920, 1080).unwrap();
        assert!(
            sw > sh,
            "scaled before rotation keeps the sensor orientation"
        );
        let out = fit.place(&marked(sw, sh), tag()).unwrap();
        assert_eq!(
            luma(&out, dst.x + dst.w - 2, 2),
            235,
            "top-left → top-right"
        );
        assert_eq!(luma(&out, dst.x + 2, 2), 40);
        assert_eq!(luma(&out, 5, 5), 16, "pillar");
        // 270: top-left → bottom-left; 180: → bottom-right.
        let fit = UprightFit::new(640, 360, 3);
        let out = fit.place(&marked(sw, sh), tag()).unwrap();
        assert_eq!(luma(&out, dst.x + 2, 358), 235);
        let fit = UprightFit::new(640, 360, 2);
        let (sw, sh) = fit.scaled_size(1920, 1080).unwrap();
        let dst = fit.dest(1920, 1080).unwrap();
        let out = fit.place(&marked(sw, sh), tag()).unwrap();
        assert_eq!(luma(&out, dst.x + dst.w - 2, dst.y + dst.h - 2), 235);
    }

    #[test]
    fn landscape_into_a_landscape_tile_is_the_identity() {
        let fit = UprightFit::new(640, 360, 0);
        assert!(fit.is_identity(1920, 1080));
        assert_eq!(fit.scaled_size(1280, 720), Some((640, 360)));
    }

    #[test]
    fn a_mid_session_size_change_refits() {
        let fit = UprightFit::new(640, 360, 0);
        assert_eq!(fit.scaled_size(1280, 720), Some((640, 360)));
        let (w, h) = fit.scaled_size(720, 1280).unwrap();
        assert!(w < h && h == 360);
        assert!(fit.place(&marked(640, 360), tag()).is_some());
        assert!(fit.place(&marked(w, h), tag()).is_some());
        // A picture larger than the tile is refused, never cropped.
        assert!(fit.place(&marked(642, 360), tag()).is_none());
    }
}
