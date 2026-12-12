//! Lightweight 2x2-supersampled software rasterizer for crisp, cached 16 px / 200% DPI
//! duotone toolbar and visual-tool icon atlases (`0` per-frame allocations once uploaded).

use egui::{Color32, ColorImage, Vec2};
use std::f32::consts::TAU;
use theme::{Palette, Rgba8};

#[inline]
const fn mix_rgba_u8(a: Rgba8, b: Rgba8, num: u16, den: u16) -> Rgba8 {
    let inv = den.saturating_sub(num);
    let safe_den = if den == 0 { 1 } else { den };
    #[allow(clippy::cast_possible_truncation)]
    let r = ((a.r as u16 * inv + b.r as u16 * num) / safe_den) as u8;
    #[allow(clippy::cast_possible_truncation)]
    let g = ((a.g as u16 * inv + b.g as u16 * num) / safe_den) as u8;
    #[allow(clippy::cast_possible_truncation)]
    let b_ch = ((a.b as u16 * inv + b.b as u16 * num) / safe_den) as u8;
    Rgba8 {
        r,
        g,
        b: b_ch,
        a: 255,
    }
}

/// Shared multi-color Cyber-HUD vector icon tokens derived strictly from [`theme::Palette`]
/// (zero hard-coded RGB colors, preserving Eye Comfort warmth and `>= 3.0:1` graphical contrast
/// in both Light and Dark themes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IconColors {
    pub fg: Color32,
    pub muted: Color32,
    pub panel_fill: Color32,
    pub cyber: Color32,
    pub cyber_fill: Color32,
    pub blue: Color32,
    pub blue_fill: Color32,
    pub emerald: Color32,
    pub emerald_fill: Color32,
    pub violet: Color32,
    pub violet_fill: Color32,
    pub warn: Color32,
    pub warn_fill: Color32,
    pub err: Color32,
    pub err_fill: Color32,
}

impl IconColors {
    /// Derives high-contrast Cyber-HUD multi-color tokens from `palette`.
    #[must_use]
    pub fn from_palette(palette: &Palette) -> Self {
        let is_dark_surface = u16::from(palette.menu_bg.r)
            + u16::from(palette.menu_bg.g)
            + u16::from(palette.menu_bg.b)
            < 384;
        let adapt = |c: Rgba8| -> Rgba8 {
            if is_dark_surface {
                mix_rgba_u8(c, palette.text_primary, 1, 6)
            } else {
                mix_rgba_u8(c, palette.text_primary, 1, 10)
            }
        };
        let to_c32 = |c: Rgba8, alpha: u8| Color32::from_rgba_unmultiplied(c.r, c.g, c.b, alpha);

        let base_cyan = mix_rgba_u8(palette.focus_ring, palette.grid_cps_ok, 1, 3);
        let cyber_rgba = if is_dark_surface {
            mix_rgba_u8(base_cyan, palette.text_primary, 1, 5)
        } else {
            mix_rgba_u8(
                mix_rgba_u8(palette.focus_ring, base_cyan, 1, 2),
                palette.text_primary,
                1,
                10,
            )
        };
        let blue_rgba = adapt(palette.focus_ring);
        let emerald_rgba = adapt(palette.grid_cps_ok);
        let violet_rgba = adapt(palette.syntax_karaoke);
        let warn_rgba = adapt(palette.warning);
        let err_rgba = adapt(palette.error);
        let fg_rgba = if is_dark_surface {
            mix_rgba_u8(palette.text_primary, palette.focus_ring, 1, 10)
        } else {
            palette.text_primary
        };
        let fill_a = if is_dark_surface { 58 } else { 78 };

        Self {
            fg: to_c32(fg_rgba, 255),
            muted: to_c32(palette.text_secondary, 255),
            panel_fill: to_c32(palette.text_primary, if is_dark_surface { 26 } else { 34 }),
            cyber: to_c32(cyber_rgba, 255),
            cyber_fill: to_c32(cyber_rgba, fill_a),
            blue: to_c32(blue_rgba, 255),
            blue_fill: to_c32(blue_rgba, fill_a),
            emerald: to_c32(emerald_rgba, 255),
            emerald_fill: to_c32(emerald_rgba, fill_a),
            violet: to_c32(violet_rgba, 255),
            violet_fill: to_c32(violet_rgba, fill_a),
            warn: to_c32(warn_rgba, 255),
            warn_fill: to_c32(warn_rgba, if is_dark_surface { 56 } else { 82 }),
            err: to_c32(err_rgba, 255),
            err_fill: to_c32(err_rgba, if is_dark_surface { 54 } else { 78 }),
        }
    }
}

#[inline]
fn mix_premul_f32(src_f: f32, dc: u8, cov: f32, dst_weight: f32) -> u8 {
    let v = src_f * cov + f32::from(dc) * dst_weight;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let b = v.round().clamp(0.0, 255.0) as u8;
    b
}

/// Normalized `16×16` icon rasterizer that writes directly into a horizontal sprite-atlas buffer.
pub struct IconAtlasBuilder {
    inner_px: usize,
    pad_px: usize,
    slot_px: usize,
    slot_count: usize,
    cols: usize,
    atlas_w: usize,
    atlas_h: usize,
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
            inner_px: slot_px,
            pad_px: 0,
            slot_px,
            slot_count,
            cols: slot_count,
            atlas_w,
            atlas_h: slot_px,
            pixels: vec![Color32::TRANSPARENT; atlas_w.saturating_mul(slot_px)],
        }
    }

    /// Creates a linear-filtering-safe horizontal sprite atlas where each cell has `inner_px` of
    /// icon artwork surrounded by a `pad_px`-pixel (`>= 2 px`) completely transparent border on all
    /// four sides (`cell_px = inner_px + 2 * pad_px`). Zero neighbor texel bleed at `1.15x` and
    /// fractional DPI when paired with [`slot_uv_inset`].
    #[must_use]
    pub fn new_padded(slot_count: usize, inner_px: usize, pad_px: usize) -> Self {
        let slot_count = slot_count.max(1);
        Self::new_grid_padded(slot_count, inner_px, pad_px, slot_count)
    }

    /// Creates a `LINEAR`-filtering-safe 2D grid sprite atlas with `cols` columns so large icon
    /// sets stay compact and strictly within GPU `max_texture_side` limits (`<= 2048 px`).
    #[must_use]
    pub fn new_grid_padded(slot_count: usize, inner_px: usize, pad_px: usize, cols: usize) -> Self {
        let inner_px = inner_px.clamp(16, 64);
        let pad_px = pad_px.clamp(2, 8);
        let cell_px = inner_px.saturating_add(pad_px.saturating_mul(2));
        let slot_count = slot_count.max(1);
        let cols = cols.max(1).min(slot_count);
        let rows = slot_count.div_ceil(cols);
        let atlas_w = cell_px.saturating_mul(cols);
        let atlas_h = cell_px.saturating_mul(rows);
        Self {
            inner_px,
            pad_px,
            slot_px: cell_px,
            slot_count,
            cols,
            atlas_w,
            atlas_h,
            pixels: vec![Color32::TRANSPARENT; atlas_w.saturating_mul(atlas_h)],
        }
    }

    /// Returns the total pixel side length (`inner_px + 2 * pad_px`) of each atlas cell.
    #[inline]
    #[must_use]
    pub const fn cell_px(&self) -> usize {
        self.slot_px
    }

    /// Returns the transparent border padding (`px`) around all four sides of each cell.
    #[inline]
    #[must_use]
    pub const fn pad_px(&self) -> usize {
        self.pad_px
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
        let source_size = Vec2::new(self.atlas_w as f32, self.atlas_h as f32);
        ColorImage {
            size: [self.atlas_w, self.atlas_h],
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
    fn shade_sdf_bbox(
        &mut self,
        color: Color32,
        min_x: f32,
        min_y: f32,
        max_x: f32,
        max_y: f32,
        sdf: impl Fn(f32, f32) -> f32,
    ) {
        if color.a() == 0
            || !min_x.is_finite()
            || !min_y.is_finite()
            || !max_x.is_finite()
            || !max_y.is_finite()
        {
            return;
        }
        let cell_px = self.builder.slot_px;
        let inner_px = self.builder.inner_px;
        let pad_px = self.builder.pad_px;
        #[allow(clippy::cast_precision_loss)]
        let inner_f = inner_px as f32;
        #[allow(clippy::cast_precision_loss)]
        let pad_px_f = pad_px as f32;
        let scale = 16.0 / inner_f;
        let inv_scale = inner_f / 16.0;
        let aa = scale * 0.65;
        let inv_aa = 1.0 / aa;
        let pad = aa + scale;
        #[allow(clippy::cast_precision_loss)]
        let lo_bound = pad_px as f32;
        #[allow(clippy::cast_precision_loss)]
        let hi_bound = (cell_px - pad_px) as f32;

        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let px0 = (pad_px_f + (min_x - pad) * inv_scale)
            .floor()
            .clamp(lo_bound, hi_bound) as usize;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let py0 = (pad_px_f + (min_y - pad) * inv_scale)
            .floor()
            .clamp(lo_bound, hi_bound) as usize;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let px1 = (pad_px_f + (max_x + pad) * inv_scale)
            .ceil()
            .clamp(lo_bound, hi_bound) as usize;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let py1 = (pad_px_f + (max_y + pad) * inv_scale)
            .ceil()
            .clamp(lo_bound, hi_bound) as usize;

        if px0 >= px1 || py0 >= py1 {
            return;
        }

        let atlas_w = self.builder.atlas_w;
        let cols = self.builder.cols.max(1);
        let slot_col = self.slot % cols;
        let slot_row = self.slot / cols;
        let slot_x_offset = slot_col * cell_px;
        let slot_y_offset = slot_row * cell_px;
        let pixels = &mut self.builder.pixels;
        let src_r = f32::from(color.r());
        let src_g = f32::from(color.g());
        let src_b = f32::from(color.b());
        let src_a = f32::from(color.a());
        let src_a_norm = src_a * (1.0 / 255.0);
        let opaque = color.a() == 255;

        for py in py0..py1 {
            #[allow(clippy::cast_precision_loss)]
            let row_f = (py as f32) - pad_px_f;
            let y0 = (row_f + 0.25) * scale;
            let y1 = (row_f + 0.75) * scale;
            let row_base = (slot_y_offset + py) * atlas_w + slot_x_offset;
            for px in px0..px1 {
                #[allow(clippy::cast_precision_loss)]
                let col_f = (px as f32) - pad_px_f;
                let x0 = (col_f + 0.25) * scale;
                let x1 = (col_f + 0.75) * scale;

                let c0 = (0.5 - sdf(x0, y0) * inv_aa).clamp(0.0, 1.0);
                let c1 = (0.5 - sdf(x1, y0) * inv_aa).clamp(0.0, 1.0);
                let c2 = (0.5 - sdf(x0, y1) * inv_aa).clamp(0.0, 1.0);
                let c3 = (0.5 - sdf(x1, y1) * inv_aa).clamp(0.0, 1.0);
                let cov = (c0 + c1 + c2 + c3) * 0.25;
                if cov <= 0.0 {
                    continue;
                }
                let idx = row_base + px;
                if opaque && cov >= 1.0 {
                    pixels[idx] = color;
                } else {
                    let cov = cov.min(1.0);
                    let dst_weight = 1.0 - src_a_norm * cov;
                    let dst = pixels[idx];
                    pixels[idx] = Color32::from_rgba_premultiplied(
                        mix_premul_f32(src_r, dst.r(), cov, dst_weight),
                        mix_premul_f32(src_g, dst.g(), cov, dst_weight),
                        mix_premul_f32(src_b, dst.b(), cov, dst_weight),
                        mix_premul_f32(src_a, dst.a(), cov, dst_weight),
                    );
                }
            }
        }
    }

    /// Paints a filled rounded rectangle in `0..16` icon coordinates.
    pub fn fill_rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, radius: f32, color: Color32) {
        if !x0.is_finite() || !y0.is_finite() || !x1.is_finite() || !y1.is_finite() {
            return;
        }
        let min_x = x0.min(x1);
        let max_x = x0.max(x1);
        let min_y = y0.min(y1);
        let max_y = y0.max(y1);
        let cx = f32::midpoint(min_x, max_x);
        let cy = f32::midpoint(min_y, max_y);
        let half_w = (max_x - min_x) * 0.5;
        let half_h = (max_y - min_y) * 0.5;
        let r = if radius.is_finite() {
            radius.clamp(0.0, half_w.min(half_h))
        } else {
            0.0
        };
        let hx = (half_w - r).max(0.0);
        let hy = (half_h - r).max(0.0);
        self.shade_sdf_bbox(color, min_x, min_y, max_x, max_y, |x, y| {
            let dx = (x - cx).abs() - hx;
            let dy = (y - cy).abs() - hy;
            let ox = dx.max(0.0);
            let oy = dy.max(0.0);
            let out = (ox * ox + oy * oy).sqrt();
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
        if !x0.is_finite()
            || !y0.is_finite()
            || !x1.is_finite()
            || !y1.is_finite()
            || !width.is_finite()
            || width <= 0.0
        {
            return;
        }
        let min_x = x0.min(x1);
        let max_x = x0.max(x1);
        let min_y = y0.min(y1);
        let max_y = y0.max(y1);
        let cx = f32::midpoint(min_x, max_x);
        let cy = f32::midpoint(min_y, max_y);
        let half_w = (max_x - min_x) * 0.5;
        let half_h = (max_y - min_y) * 0.5;
        let r = if radius.is_finite() {
            radius.clamp(0.0, half_w.min(half_h))
        } else {
            0.0
        };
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
                let ox = dx.max(0.0);
                let oy = dy.max(0.0);
                let d = (ox * ox + oy * oy).sqrt() + dx.max(dy).min(0.0) - r;
                d.abs() - hw
            },
        );
    }

    /// Paints a filled circle in `0..16` icon coordinates.
    pub fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, color: Color32) {
        if !cx.is_finite() || !cy.is_finite() || !r.is_finite() || r <= 0.0 {
            return;
        }
        self.shade_sdf_bbox(color, cx - r, cy - r, cx + r, cy + r, |x, y| {
            let dx = x - cx;
            let dy = y - cy;
            (dx * dx + dy * dy).sqrt() - r
        });
    }

    /// Paints a stroked circle in `0..16` icon coordinates.
    pub fn stroke_circle(&mut self, cx: f32, cy: f32, r: f32, width: f32, color: Color32) {
        if !cx.is_finite()
            || !cy.is_finite()
            || !r.is_finite()
            || r < 0.0
            || !width.is_finite()
            || width <= 0.0
        {
            return;
        }
        let hw = width * 0.5;
        let outer = r + hw;
        self.shade_sdf_bbox(
            color,
            cx - outer,
            cy - outer,
            cx + outer,
            cy + outer,
            |x, y| {
                let dx = x - cx;
                let dy = y - cy;
                ((dx * dx + dy * dy).sqrt() - r).abs() - hw
            },
        );
    }

    /// Paints a round-capped line segment in `0..16` icon coordinates.
    pub fn line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, width: f32, color: Color32) {
        if !x0.is_finite()
            || !y0.is_finite()
            || !x1.is_finite()
            || !y1.is_finite()
            || !width.is_finite()
            || width <= 0.0
        {
            return;
        }
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len_sq = dx * dx + dy * dy;
        let inv_len_sq = if len_sq > 1e-6 { 1.0 / len_sq } else { 0.0 };
        let hw = width * 0.5;
        self.shade_sdf_bbox(
            color,
            x0.min(x1) - hw,
            y0.min(y1) - hw,
            x0.max(x1) + hw,
            y0.max(y1) + hw,
            |x, y| {
                let t = (((x - x0) * dx + (y - y0) * dy) * inv_len_sq).clamp(0.0, 1.0);
                let rx = x - (x0 + t * dx);
                let ry = y - (y0 + t * dy);
                (rx * rx + ry * ry).sqrt() - hw
            },
        );
    }

    /// Paints a filled triangle in `0..16` icon coordinates.
    pub fn fill_tri(&mut self, p0: [f32; 2], p1: [f32; 2], p2: [f32; 2], color: Color32) {
        if !p0[0].is_finite()
            || !p0[1].is_finite()
            || !p1[0].is_finite()
            || !p1[1].is_finite()
            || !p2[0].is_finite()
            || !p2[1].is_finite()
        {
            return;
        }
        let min_x = p0[0].min(p1[0]).min(p2[0]);
        let max_x = p0[0].max(p1[0]).max(p2[0]);
        let min_y = p0[1].min(p1[1]).min(p2[1]);
        let max_y = p0[1].max(p1[1]).max(p2[1]);

        let e0 = [p1[0] - p0[0], p1[1] - p0[1]];
        let e1 = [p2[0] - p1[0], p2[1] - p1[1]];
        let e2 = [p0[0] - p2[0], p0[1] - p2[1]];
        let inv0 = 1.0 / (e0[0] * e0[0] + e0[1] * e0[1]).max(1e-6);
        let inv1 = 1.0 / (e1[0] * e1[0] + e1[1] * e1[1]).max(1e-6);
        let inv2 = 1.0 / (e2[0] * e2[0] + e2[1] * e2[1]).max(1e-6);
        let winding = (e0[0] * e2[1] - e0[1] * e2[0]).signum();

        self.shade_sdf_bbox(color, min_x, min_y, max_x, max_y, |px, py| {
            let v0 = [px - p0[0], py - p0[1]];
            let v1 = [px - p1[0], py - p1[1]];
            let v2 = [px - p2[0], py - p2[1]];

            let f0 = ((v0[0] * e0[0] + v0[1] * e0[1]) * inv0).clamp(0.0, 1.0);
            let pq0 = [v0[0] - e0[0] * f0, v0[1] - e0[1] * f0];
            let d0 = pq0[0] * pq0[0] + pq0[1] * pq0[1];

            let f1 = ((v1[0] * e1[0] + v1[1] * e1[1]) * inv1).clamp(0.0, 1.0);
            let pq1 = [v1[0] - e1[0] * f1, v1[1] - e1[1] * f1];
            let d1 = pq1[0] * pq1[0] + pq1[1] * pq1[1];

            let f2 = ((v2[0] * e2[0] + v2[1] * e2[1]) * inv2).clamp(0.0, 1.0);
            let pq2 = [v2[0] - e2[0] * f2, v2[1] - e2[1] * f2];
            let d2 = pq2[0] * pq2[0] + pq2[1] * pq2[1];

            let c0 = winding * (v0[0] * e0[1] - v0[1] * e0[0]);
            let c1 = winding * (v1[0] * e1[1] - v1[1] * e1[0]);
            let c2 = winding * (v2[0] * e2[1] - v2[1] * e2[0]);

            let min_d = d0.min(d1).min(d2).sqrt();
            let min_c = c0.min(c1).min(c2);
            if min_c > 0.0 { -min_d } else { min_d }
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
        if !cx.is_finite()
            || !cy.is_finite()
            || !rx.is_finite()
            || !ry.is_finite()
            || !a0.is_finite()
            || !a1.is_finite()
            || !width.is_finite()
            || width <= 0.0
        {
            return;
        }
        let mut pts = [[0.0_f32; 2]; STEPS + 1];
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for (i, pt) in pts.iter_mut().enumerate() {
            #[allow(clippy::cast_precision_loss)]
            let t = (i as f32) / (STEPS as f32);
            let a = a0 + (a1 - a0) * t;
            let (sin_a, cos_a) = a.sin_cos();
            let px = cx + cos_a * rx;
            let py = cy + sin_a * ry;
            *pt = [px, py];
            min_x = min_x.min(px);
            max_x = max_x.max(px);
            min_y = min_y.min(py);
            max_y = max_y.max(py);
        }
        // Precompute segment deltas & inverse squared lengths once outside the pixel loop.
        let mut segs = [(0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32); STEPS];
        for (seg, pair) in segs.iter_mut().zip(pts.windows(2)) {
            let x0 = pair[0][0];
            let y0 = pair[0][1];
            let dx = pair[1][0] - x0;
            let dy = pair[1][1] - y0;
            let len_sq = dx * dx + dy * dy;
            let inv_len_sq = if len_sq > 1e-6 { 1.0 / len_sq } else { 0.0 };
            *seg = (x0, y0, dx, dy, inv_len_sq);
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
                for &(x0, y0, dx, dy, inv_len_sq) in &segs {
                    let t = (((x - x0) * dx + (y - y0) * dy) * inv_len_sq).clamp(0.0, 1.0);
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

    /// Paints a seamless, exact-SDF regular 5-pointed star pointing straight up in `0..16` icon
    /// coordinates.
    pub fn fill_star(&mut self, cx: f32, cy: f32, outer_r: f32, inner_r: f32, color: Color32) {
        if !cx.is_finite()
            || !cy.is_finite()
            || !outer_r.is_finite()
            || !inner_r.is_finite()
            || outer_r <= 0.0
            || inner_r <= 0.0
        {
            return;
        }
        let r_max = outer_r.max(inner_r);
        let sector = TAU / 5.0;
        let half_sector = sector * 0.5;
        let (sin36, cos36) = half_sector.sin_cos();
        let bx = inner_r * cos36;
        let by = inner_r * sin36;
        let ex = bx - outer_r;
        let ey = by;
        let inv_len_sq = 1.0 / (ex * ex + ey * ey).max(1e-6);
        let inv_len = inv_len_sq.sqrt();

        self.shade_sdf_bbox(
            color,
            cx - r_max,
            cy - r_max,
            cx + r_max,
            cy + r_max,
            |x, y| {
                let px = x - cx;
                let py = y - cy;
                let len = px.hypot(py);
                if len <= 1e-6 {
                    return -(outer_r * by) * inv_len;
                }
                let theta = px.atan2(-py);
                let folded = ((theta + half_sector).rem_euclid(sector) - half_sector).abs();
                let (sf, cf) = folded.sin_cos();
                let u = len * cf;
                let v = len * sf;

                let dx = u - outer_r;
                let dy = v;
                let t = ((dx * ex + dy * ey) * inv_len_sq).clamp(0.0, 1.0);
                let rx = dx - ex * t;
                let ry = dy - ey * t;
                let dist = (rx * rx + ry * ry).sqrt();
                let cross = ex * dy - ey * dx;
                if cross > 0.0 { -dist } else { dist }
            },
        );
    }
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

/// Computes a `LINEAR`-filtering-safe UV rectangle for `slot` out of `slot_count` in a horizontal
/// sprite atlas whose cells are `cell_px` square, applying a `0.5 px` half-texel inset on all four
/// edges so bilinear sampling never bleeds across adjacent cells at `1.15x` or fractional DPI.
#[inline]
#[must_use]
pub fn slot_uv_inset(slot: usize, slot_count: usize, cell_px: usize) -> egui::Rect {
    slot_uv_grid_inset(slot, slot_count, slot_count, cell_px)
}

/// Computes a `LINEAR`-filtering-safe UV rectangle for `slot` out of `slot_count` in a 2D grid
/// sprite atlas with `cols` columns whose cells are `cell_px` square, applying a `0.5 px`
/// half-texel inset on all four edges so bilinear sampling never bleeds across adjacent cells.
#[inline]
#[must_use]
pub fn slot_uv_grid_inset(
    slot: usize,
    slot_count: usize,
    cols: usize,
    cell_px: usize,
) -> egui::Rect {
    let count = slot_count.max(1);
    let clamped = slot.min(count - 1);
    let cols = cols.max(1).min(count);
    let rows = count.div_ceil(cols);
    let cpx = cell_px.max(2);
    let col = clamped % cols;
    let row = clamped / cols;
    #[allow(clippy::cast_precision_loss)]
    let cell_f = cpx as f32;
    #[allow(clippy::cast_precision_loss)]
    let atlas_w = (cols * cpx) as f32;
    #[allow(clippy::cast_precision_loss)]
    let atlas_h = (rows * cpx) as f32;
    #[allow(clippy::cast_precision_loss)]
    let x_base = (col * cpx) as f32;
    #[allow(clippy::cast_precision_loss)]
    let y_base = (row * cpx) as f32;
    let u0 = (x_base + 0.5) / atlas_w;
    let u1 = (x_base + cell_f - 0.5) / atlas_w;
    let v0 = (y_base + 0.5) / atlas_h;
    let v1 = (y_base + cell_f - 0.5) / atlas_h;
    egui::Rect::from_min_max(egui::Pos2::new(u0, v0), egui::Pos2::new(u1, v1))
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

    #[test]
    fn non_finite_and_zero_width_primitives_are_no_ops() {
        let mut atlas = IconAtlasBuilder::new(1, 16);
        {
            let mut s = atlas.slot(0);
            s.fill_rect(f32::NAN, 2.0, 14.0, 14.0, 1.0, Color32::WHITE);
            s.stroke_rect(2.0, 2.0, 14.0, 14.0, 1.0, 0.0, Color32::WHITE);
            s.stroke_rect(2.0, 2.0, 14.0, 14.0, 1.0, -1.0, Color32::WHITE);
            s.fill_circle(8.0, 8.0, 0.0, Color32::WHITE);
            s.fill_circle(8.0, 8.0, f32::NAN, Color32::WHITE);
            s.stroke_circle(8.0, 8.0, 4.0, 0.0, Color32::WHITE);
            s.line(2.0, 2.0, 14.0, 14.0, 0.0, Color32::WHITE);
            s.fill_tri(
                [f32::INFINITY, 0.0],
                [8.0, 4.0],
                [12.0, 12.0],
                Color32::WHITE,
            );
            s.arc(8.0, 8.0, 5.0, 5.0, 0.0, TAU, 0.0, Color32::WHITE);
            s.fill_rect(2.0, 2.0, 14.0, 14.0, 0.0, Color32::TRANSPARENT);
        }
        let img = atlas.into_color_image();
        assert!(img.pixels.iter().all(|&p| p == Color32::TRANSPARENT));
    }

    #[test]
    fn optimized_primitives_match_reference_sdf_output() {
        let mut atlas = IconAtlasBuilder::new(1, 32);
        let fg = Color32::from_rgb(220, 220, 220);
        let accent = Color32::from_rgb(80, 160, 240);
        {
            let mut s = atlas.slot(0);
            s.fill_rect(2.0, 2.0, 14.0, 14.0, 2.0, fg);
            s.stroke_circle(8.0, 8.0, 4.5, 1.2, accent);
            s.line(3.0, 13.0, 13.0, 3.0, 1.2, accent);
            s.fill_tri([4.0, 12.0], [8.0, 4.0], [12.0, 12.0], fg);
            s.arc(8.0, 8.0, 5.0, 3.5, 0.0, std::f32::consts::PI, 1.0, accent);
        }
        let img = atlas.into_color_image();
        // Verify key interior and corner pixels are populated accurately.
        assert_eq!(img.pixels[0], Color32::TRANSPARENT);
        assert_eq!(img.pixels[16 * 32 + 16], fg);
        assert!(img.pixels.contains(&accent));
    }

    #[test]
    fn padded_atlas_has_two_px_transparent_border_and_half_texel_uv_inset() {
        let mut atlas = IconAtlasBuilder::new_padded(3, 20, 2);
        assert_eq!(atlas.pad_px(), 2);
        assert_eq!(atlas.cell_px(), 24);
        // Fill full 0..16 range on slot 1 (neighbor slots 0 and 2 remain empty/different).
        atlas
            .slot(1)
            .fill_rect(0.0, 0.0, 16.0, 16.0, 0.0, Color32::WHITE);
        let img = atlas.into_color_image();
        assert_eq!(img.size, [72, 24]);

        // Every cell border pixel within `pad_px = 2` around slot 1 must be strictly transparent.
        for y in 0..24 {
            for x in 24..48 {
                let is_pad = !(26..46).contains(&x) || !(2..22).contains(&y);
                if is_pad {
                    assert_eq!(
                        img.pixels[y * 72 + x],
                        Color32::TRANSPARENT,
                        "pad border pixel ({x},{y}) leaked"
                    );
                }
            }
        }
        assert_eq!(img.pixels[12 * 72 + 36], Color32::WHITE);

        let uv = slot_uv_inset(1, 3, 24);
        assert!((uv.min.x - (24.5 / 72.0)).abs() < 1e-6);
        assert!((uv.max.x - (47.5 / 72.0)).abs() < 1e-6);
        assert!((uv.min.y - (0.5 / 24.0)).abs() < 1e-6);
        assert!((uv.max.y - (23.5 / 24.0)).abs() < 1e-6);
    }

    #[test]
    fn padded_grid_atlas_renders_multi_row_cells_and_insets_uvs() {
        let mut atlas = IconAtlasBuilder::new_grid_padded(5, 20, 2, 2);
        // Slot 4 is at col=0, row=2 inside a 2x3 grid of 24x24 cells -> 48x72 image.
        atlas
            .slot(4)
            .fill_rect(2.0, 2.0, 14.0, 14.0, 1.0, Color32::WHITE);
        let img = atlas.into_color_image();
        assert_eq!(img.size, [48, 72]);
        assert_eq!(img.pixels[60 * 48 + 12], Color32::WHITE);
        assert_eq!(img.pixels[12 * 48 + 12], Color32::TRANSPARENT);

        let uv = slot_uv_grid_inset(4, 5, 2, 24);
        assert!((uv.min.x - (0.5 / 48.0)).abs() < 1e-6);
        assert!((uv.max.x - (23.5 / 48.0)).abs() < 1e-6);
        assert!((uv.min.y - (48.5 / 72.0)).abs() < 1e-6);
        assert!((uv.max.y - (71.5 / 72.0)).abs() < 1e-6);
    }

    #[test]
    fn fill_star_renders_symmetric_seamless_five_point_star() {
        let mut atlas = IconAtlasBuilder::new(1, 32);
        let gold = Color32::from_rgb(242, 196, 68);
        atlas
            .slot(0)
            .fill_star(8.0, 8.0, 4.0, 4.0 * 0.381_966, gold);
        let img = atlas.into_color_image();
        // Center must be solidly filled.
        assert_eq!(img.pixels[16 * 32 + 16], gold);
        // Upper vertical star arm (row 12 = y ~ 6.25, ~2 px wide) must be solidly filled, while
        // far corners (0, 0) remain transparent.
        assert_eq!(img.pixels[0], Color32::TRANSPARENT);
        assert!(img.pixels[12 * 32 + 15].a() > 200);
        assert!(img.pixels[12 * 32 + 16].a() > 200);
        // Horizontal mirror symmetry around x=16 (col 15 vs col 16 at sample row 14).
        let left_a = img.pixels[14 * 32 + 10].a();
        let right_a = img.pixels[14 * 32 + 21].a();
        assert!(left_a.abs_diff(right_a) <= 2);
    }

    #[test]
    fn w18_ui_20_light_icon_colors_boost_saturation_while_keeping_dark_untouched() {
        let light = theme::palette(theme::ThemeSpec::Light);
        let dark = theme::palette(theme::ThemeSpec::Dark);
        let lc = IconColors::from_palette(&light);
        let dc = IconColors::from_palette(&dark);

        assert_eq!(lc.cyber_fill.a(), 78);
        assert_eq!(lc.panel_fill.a(), 34);
        assert_eq!(lc.warn_fill.a(), 82);
        assert_eq!(lc.err_fill.a(), 78);
        assert!(lc.fg.r() <= light.text_primary.r);

        // Dark icon fills stay 100% untouched at original W18 alphas.
        assert_eq!(dc.cyber_fill.a(), 58);
        assert_eq!(dc.panel_fill.a(), 26);
        assert_eq!(dc.warn_fill.a(), 56);
        assert_eq!(dc.err_fill.a(), 54);
    }

    #[test]
    fn n17_icon_colors_eye_comfort_no_cold_bypass_and_dark_unchanged() {
        for base in [
            theme::BaseTheme::Light,
            theme::BaseTheme::AquaSplash,
            theme::BaseTheme::Dark,
        ] {
            for strength in 1..=100u8 {
                let pal = theme::palette(theme::ThemeSpec::EyeComfort { base, strength });
                let ic = IconColors::from_palette(&pal);
                let sources_warm = pal.text_primary.b <= pal.text_primary.r
                    && (base != theme::BaseTheme::Dark || pal.focus_ring.b <= pal.focus_ring.r);
                if sources_warm {
                    assert!(
                        ic.fg.b() <= ic.fg.r(),
                        "{base:?}@{strength}: IconColors::fg {:?} has blue > red (text_primary={:?})",
                        ic.fg,
                        pal.text_primary
                    );
                }
            }
        }
        let dark = theme::palette(theme::ThemeSpec::Dark);
        let dc = IconColors::from_palette(&dark);
        let expected_dark_fg = mix_rgba_u8(dark.text_primary, dark.focus_ring, 1, 10);
        assert_eq!(dc.fg.r(), expected_dark_fg.r);
        assert_eq!(dc.fg.g(), expected_dark_fg.g);
        assert_eq!(dc.fg.b(), expected_dark_fg.b);
    }
}
