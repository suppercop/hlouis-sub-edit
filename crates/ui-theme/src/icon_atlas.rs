//! Lightweight 2x2-supersampled software rasterizer for crisp, cached 16 px / 200% DPI
//! duotone toolbar and visual-tool icon atlases (`0` per-frame allocations once uploaded).

use egui::{Color32, ColorImage, Vec2};
use std::f32::consts::TAU;

#[inline]
fn mix_premul(sc: u8, dc: u8, cov: f32, inv_sa: f32) -> u8 {
    let v = f32::from(sc) * cov + f32::from(dc) * inv_sa;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let b = v.round().clamp(0.0, 255.0) as u8;
    b
}

/// Normalized `16×16` icon rasterizer that writes directly into a horizontal sprite-atlas buffer.
pub struct IconAtlasBuilder {
    slot_px: usize,
    slot_count: usize,
    atlas_w: usize,
    pixels: Vec<Color32>,
}

impl IconAtlasBuilder {
    /// Creates an empty transparent atlas with `slot_count` square icons of `slot_px × slot_px`.
    #[must_use]
    pub fn new(slot_count: usize, slot_px: usize) -> Self {
        let slot_px = slot_px.clamp(16, 64);
        let slot_count = slot_count.max(1);
        let atlas_w = slot_px.saturating_mul(slot_count);
        Self {
            slot_px,
            slot_count,
            atlas_w,
            pixels: vec![Color32::TRANSPARENT; atlas_w.saturating_mul(slot_px)],
        }
    }

    /// Returns a drawing handle scoped to icon `slot` (`0..slot_count`) in `0..16` logical coords.
    pub fn slot(&mut self, slot: usize) -> IconSlot<'_> {
        let clamped = slot.min(self.slot_count - 1);
        IconSlot {
            builder: self,
            slot: clamped,
        }
    }

    /// Consumes the builder and produces an [`egui::ColorImage`] ready for `ctx.load_texture`.
    #[must_use]
    pub fn into_color_image(self) -> ColorImage {
        #[allow(clippy::cast_precision_loss)]
        let source_size = Vec2::new(self.atlas_w as f32, self.slot_px as f32);
        ColorImage {
            size: [self.atlas_w, self.slot_px],
            source_size,
            pixels: self.pixels,
        }
    }
}

/// Drawing handle for a single `16×16` logical icon inside an [`IconAtlasBuilder`].
pub struct IconSlot<'a> {
    builder: &'a mut IconAtlasBuilder,
    slot: usize,
}

impl IconSlot<'_> {
    /// Porter-Duff Source-Over in premultiplied RGBA space (matching `egui::Color32` storage).
    #[inline]
    fn blend_pixel(&mut self, px: usize, py: usize, src: Color32, coverage: f32) {
        if coverage <= 0.0 || px >= self.builder.slot_px || py >= self.builder.slot_px {
            return;
        }
        let cov = coverage.clamp(0.0, 1.0);
        let sa = (f32::from(src.a()) / 255.0) * cov;
        if sa <= 0.0 {
            return;
        }
        let idx = py * self.builder.atlas_w + self.slot * self.builder.slot_px + px;
        let dst = self.builder.pixels[idx];
        let inv_sa = 1.0 - sa;

        self.builder.pixels[idx] = Color32::from_rgba_premultiplied(
            mix_premul(src.r(), dst.r(), cov, inv_sa),
            mix_premul(src.g(), dst.g(), cov, inv_sa),
            mix_premul(src.b(), dst.b(), cov, inv_sa),
            mix_premul(src.a(), dst.a(), cov, inv_sa),
        );
    }

    fn shade_sdf_bbox(
        &mut self,
        color: Color32,
        min_x: f32,
        min_y: f32,
        max_x: f32,
        max_y: f32,
        sdf: impl Fn(f32, f32) -> f32,
    ) {
        let n = self.builder.slot_px;
        #[allow(clippy::cast_precision_loss)]
        let n_f = n as f32;
        let scale = 16.0 / n_f;
        let inv_scale = n_f / 16.0;
        let aa = scale * 0.65;
        let inv_aa = 1.0 / aa;
        let pad = aa + scale;

        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let px0 = ((min_x - pad) * inv_scale).floor().clamp(0.0, n_f) as usize;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let py0 = ((min_y - pad) * inv_scale).floor().clamp(0.0, n_f) as usize;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let px1 = ((max_x + pad) * inv_scale).ceil().clamp(0.0, n_f) as usize;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let py1 = ((max_y + pad) * inv_scale).ceil().clamp(0.0, n_f) as usize;

        for py in py0..py1 {
            #[allow(clippy::cast_precision_loss)]
            let row_f = py as f32;
            let y0 = (row_f + 0.25) * scale;
            let y1 = (row_f + 0.75) * scale;
            for px in px0..px1 {
                #[allow(clippy::cast_precision_loss)]
                let col_f = px as f32;
                let x0 = (col_f + 0.25) * scale;
                let x1 = (col_f + 0.75) * scale;

                let c0 = (0.5 - sdf(x0, y0) * inv_aa).clamp(0.0, 1.0);
                let c1 = (0.5 - sdf(x1, y0) * inv_aa).clamp(0.0, 1.0);
                let c2 = (0.5 - sdf(x0, y1) * inv_aa).clamp(0.0, 1.0);
                let c3 = (0.5 - sdf(x1, y1) * inv_aa).clamp(0.0, 1.0);
                let cov = (c0 + c1 + c2 + c3) * 0.25;
                if cov > 0.0 {
                    self.blend_pixel(px, py, color, cov);
                }
            }
        }
    }

    /// Paints a filled rounded rectangle in `0..16` icon coordinates.
    pub fn fill_rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, radius: f32, color: Color32) {
        let min_x = x0.min(x1);
        let max_x = x0.max(x1);
        let min_y = y0.min(y1);
        let max_y = y0.max(y1);
        let cx = f32::midpoint(min_x, max_x);
        let cy = f32::midpoint(min_y, max_y);
        let half_w = (max_x - min_x) * 0.5;
        let half_h = (max_y - min_y) * 0.5;
        let r = radius.clamp(0.0, half_w.min(half_h));
        let hx = (half_w - r).max(0.0);
        let hy = (half_h - r).max(0.0);
        self.shade_sdf_bbox(color, min_x, min_y, max_x, max_y, |x, y| {
            let dx = (x - cx).abs() - hx;
            let dy = (y - cy).abs() - hy;
            let out = dx.max(0.0).hypot(dy.max(0.0));
            let inside = dx.max(dy).min(0.0);
            out + inside - r
        });
    }

    /// Paints a stroked rounded rectangle in `0..16` icon coordinates.
    #[allow(clippy::too_many_arguments)]
    pub fn stroke_rect(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        radius: f32,
        width: f32,
        color: Color32,
    ) {
        let min_x = x0.min(x1);
        let max_x = x0.max(x1);
        let min_y = y0.min(y1);
        let max_y = y0.max(y1);
        let cx = f32::midpoint(min_x, max_x);
        let cy = f32::midpoint(min_y, max_y);
        let half_w = (max_x - min_x) * 0.5;
        let half_h = (max_y - min_y) * 0.5;
        let r = radius.clamp(0.0, half_w.min(half_h));
        let hx = (half_w - r).max(0.0);
        let hy = (half_h - r).max(0.0);
        let hw = width * 0.5;
        self.shade_sdf_bbox(
            color,
            min_x - hw,
            min_y - hw,
            max_x + hw,
            max_y + hw,
            |x, y| {
                let dx = (x - cx).abs() - hx;
                let dy = (y - cy).abs() - hy;
                let d = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - r;
                d.abs() - hw
            },
        );
    }

    /// Paints a filled circle in `0..16` icon coordinates.
    pub fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, color: Color32) {
        self.shade_sdf_bbox(color, cx - r, cy - r, cx + r, cy + r, |x, y| {
            (x - cx).hypot(y - cy) - r
        });
    }

    /// Paints a stroked circle in `0..16` icon coordinates.
    pub fn stroke_circle(&mut self, cx: f32, cy: f32, r: f32, width: f32, color: Color32) {
        let hw = width * 0.5;
        let outer = r + hw;
        self.shade_sdf_bbox(
            color,
            cx - outer,
            cy - outer,
            cx + outer,
            cy + outer,
            |x, y| ((x - cx).hypot(y - cy) - r).abs() - hw,
        );
    }

    /// Paints a round-capped line segment in `0..16` icon coordinates.
    pub fn line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, width: f32, color: Color32) {
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len_sq = dx * dx + dy * dy;
        let hw = width * 0.5;
        self.shade_sdf_bbox(
            color,
            x0.min(x1) - hw,
            y0.min(y1) - hw,
            x0.max(x1) + hw,
            y0.max(y1) + hw,
            |x, y| {
                let t = if len_sq > 1e-6 {
                    (((x - x0) * dx + (y - y0) * dy) / len_sq).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let px = x0 + t * dx;
                let py = y0 + t * dy;
                (x - px).hypot(y - py) - hw
            },
        );
    }

    /// Paints a filled triangle in `0..16` icon coordinates.
    pub fn fill_tri(&mut self, p0: [f32; 2], p1: [f32; 2], p2: [f32; 2], color: Color32) {
        let min_x = p0[0].min(p1[0]).min(p2[0]);
        let max_x = p0[0].max(p1[0]).max(p2[0]);
        let min_y = p0[1].min(p1[1]).min(p2[1]);
        let max_y = p0[1].max(p1[1]).max(p2[1]);
        self.shade_sdf_bbox(color, min_x, min_y, max_x, max_y, |x, y| {
            tri_sdf(x, y, p0, p1, p2)
        });
    }

    /// Paints an elliptical arc from angle `a0` to `a1` (radians) in `0..16` icon coordinates.
    #[allow(clippy::too_many_arguments)]
    pub fn arc(
        &mut self,
        cx: f32,
        cy: f32,
        rx: f32,
        ry: f32,
        a0: f32,
        a1: f32,
        width: f32,
        color: Color32,
    ) {
        const STEPS: usize = 16;
        let mut pts = [[0.0_f32; 2]; STEPS + 1];
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for (i, pt) in pts.iter_mut().enumerate() {
            #[allow(clippy::cast_precision_loss)]
            let t = (i as f32) / (STEPS as f32);
            let a = a0 + (a1 - a0) * t;
            let px = cx + a.cos() * rx;
            let py = cy + a.sin() * ry;
            *pt = [px, py];
            min_x = min_x.min(px);
            max_x = max_x.max(px);
            min_y = min_y.min(py);
            max_y = max_y.max(py);
        }
        let hw = width * 0.5;
        self.shade_sdf_bbox(
            color,
            min_x - hw,
            min_y - hw,
            max_x + hw,
            max_y + hw,
            |x, y| {
                let mut best_sq = f32::INFINITY;
                for seg in pts.windows(2) {
                    let x0 = seg[0][0];
                    let y0 = seg[0][1];
                    let dx = seg[1][0] - x0;
                    let dy = seg[1][1] - y0;
                    let len_sq = dx * dx + dy * dy;
                    let t = if len_sq > 1e-6 {
                        (((x - x0) * dx + (y - y0) * dy) / len_sq).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let rx = x - (x0 + t * dx);
                    let ry = y - (y0 + t * dy);
                    best_sq = best_sq.min(rx * rx + ry * ry);
                }
                best_sq.sqrt() - hw
            },
        );
    }

    /// Paints a closed ellipse outline in `0..16` icon coordinates.
    pub fn stroke_ellipse(
        &mut self,
        cx: f32,
        cy: f32,
        rx: f32,
        ry: f32,
        width: f32,
        color: Color32,
    ) {
        self.arc(cx, cy, rx, ry, 0.0, TAU, width, color);
    }
}

#[inline]
fn tri_sdf(px: f32, py: f32, p0: [f32; 2], p1: [f32; 2], p2: [f32; 2]) -> f32 {
    let e0 = [p1[0] - p0[0], p1[1] - p0[1]];
    let e1 = [p2[0] - p1[0], p2[1] - p1[1]];
    let e2 = [p0[0] - p2[0], p0[1] - p2[1]];
    let v0 = [px - p0[0], py - p0[1]];
    let v1 = [px - p1[0], py - p1[1]];
    let v2 = [px - p2[0], py - p2[1]];

    let proj = |vec: [f32; 2], edge: [f32; 2]| -> [f32; 2] {
        let denom = (edge[0] * edge[0] + edge[1] * edge[1]).max(1e-6);
        let frac = ((vec[0] * edge[0] + vec[1] * edge[1]) / denom).clamp(0.0, 1.0);
        [vec[0] - edge[0] * frac, vec[1] - edge[1] * frac]
    };
    let pq0 = proj(v0, e0);
    let pq1 = proj(v1, e1);
    let pq2 = proj(v2, e2);

    let winding = (e0[0] * e2[1] - e0[1] * e2[0]).signum();
    let d0 = pq0[0] * pq0[0] + pq0[1] * pq0[1];
    let d1 = pq1[0] * pq1[0] + pq1[1] * pq1[1];
    let d2 = pq2[0] * pq2[0] + pq2[1] * pq2[1];
    let c0 = winding * (v0[0] * e0[1] - v0[1] * e0[0]);
    let c1 = winding * (v1[0] * e1[1] - v1[1] * e1[0]);
    let c2 = winding * (v2[0] * e2[1] - v2[1] * e2[0]);

    let min_d = d0.min(d1).min(d2).sqrt();
    let min_c = c0.min(c1).min(c2);
    if min_c > 0.0 { -min_d } else { min_d }
}

/// Computes the UV rectangle for `slot` out of `slot_count` in a horizontal sprite atlas.
#[inline]
#[must_use]
pub fn slot_uv(slot: usize, slot_count: usize) -> egui::Rect {
    let count = slot_count.max(1);
    let clamped = slot.min(count - 1);
    #[allow(clippy::cast_precision_loss)]
    let n = count as f32;
    #[allow(clippy::cast_precision_loss)]
    let u0 = (clamped as f32) / n;
    #[allow(clippy::cast_precision_loss)]
    let u1 = ((clamped + 1) as f32) / n;
    egui::Rect::from_min_max(egui::Pos2::new(u0, 0.0), egui::Pos2::new(u1, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn premultiplied_blend_avoids_double_alpha_darkening() {
        let mut atlas = IconAtlasBuilder::new(1, 16);
        let semi_red = Color32::from_rgba_unmultiplied(255, 0, 0, 128);
        atlas.slot(0).fill_rect(2.0, 2.0, 14.0, 14.0, 0.0, semi_red);
        let img = atlas.into_color_image();
        let center = img.pixels[8 * 16 + 8];
        // Center pixel has coverage 1.0, so it must match `semi_red` (r ~ 128, a ~ 128),
        // not double-premultiplied (r ~ 64).
        assert!((i32::from(center.r()) - i32::from(semi_red.r())).abs() <= 2);
        assert!((i32::from(center.a()) - i32::from(semi_red.a())).abs() <= 2);
    }

    #[test]
    fn oversized_radius_in_fill_rect_stays_clamped_to_half_extent() {
        let mut atlas = IconAtlasBuilder::new(1, 16);
        // 4x4 rect centered at (8,8) with oversized radius 10.0 -> clamped to circle r=2.0.
        // Corner pixel (6,6) is outside the inscribed circle (dist = sqrt(2)*2 ≈ 2.83 > 2.0).
        atlas
            .slot(0)
            .fill_rect(6.0, 6.0, 10.0, 10.0, 10.0, Color32::WHITE);
        let img = atlas.into_color_image();
        assert_eq!(img.pixels[5 * 16 + 5].a(), 0);
        assert!(img.pixels[8 * 16 + 8].a() > 200);
    }

    #[test]
    fn arc_and_slot_uv_stay_within_bounds() {
        let mut atlas = IconAtlasBuilder::new(2, 16);
        let semi = Color32::from_rgba_unmultiplied(200, 200, 200, 128);
        atlas.slot(0).stroke_ellipse(8.0, 8.0, 5.0, 5.0, 1.5, semi);
        let img = atlas.into_color_image();
        // No pixel on a single-pass semi-transparent arc may exceed the source alpha.
        assert!(img.pixels.iter().all(|p| p.a() <= semi.a() + 1));

        let uv = slot_uv(99, 2);
        assert!(uv.max.x <= 1.0 + f32::EPSILON);
    }
}
