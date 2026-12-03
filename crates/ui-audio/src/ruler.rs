//! Repeating 1-major-interval time ruler texture and cached timestamp galleys.
//!
//! Because `compute_ruler_ticks` always chooses `major_ms` as an exact multiple of `medium_ms` and
//! `minor_ms`, the tick pattern is strictly periodic with period `major_ms`. Baking a single
//! repeating tile texture and shifting UVs on horizontal scroll requires **0 CPU writes and 0 GPU
//! texture uploads** during scroll.

use super::{AudioPanelState, align_up_ms, shade_color};
use audio_view::compute_ruler_ticks;
use egui::{
    Color32, ColorImage, FontId, Pos2, Rect, Shape, TextureFilter, TextureOptions, TextureWrapMode,
    Ui, Vec2,
};
use std::fmt::Write as _;
use std::sync::Arc;
use theme::Palette;
use ui_theme::{rgba, snap_px};

/// Baked 1-major-interval repeating ruler tile cache key (independent of `scroll_ms`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RulerCacheKey {
    pub ms_per_px_bits: u64,
    pub phys_h: usize,
    pub palette_rev: u64,
    pub ppp_bits: u32,
}

/// Ruler label cache key; `generation` is the [`ui_theme::GalleyEpoch`] generation so labels laid
/// out before an atlas reset are never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RulerLabelKey {
    pub start_ms: i64,
    pub end_ms: i64,
    pub ms_per_px_bits: u64,
    pub width_bits: u32,
    pub ppp_bits: u32,
    pub generation: u64,
}

const REPEAT_NEAREST: TextureOptions = TextureOptions {
    magnification: TextureFilter::Nearest,
    minification: TextureFilter::Nearest,
    wrap_mode: TextureWrapMode::Repeat,
    mipmap_mode: None,
};

#[inline]
fn sanitize_ppp(ppp: f32) -> f32 {
    if ppp.is_finite() {
        ppp.clamp(0.5, 16.0)
    } else {
        1.0
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn ensure_ruler_tile_texture(
    state: &mut AudioPanelState,
    ctx: &egui::Context,
    phys_h: usize,
    ppp: f32,
    palette: &Palette,
    palette_rev: u64,
) {
    let safe_ppp = sanitize_ppp(ppp);
    let ms_per_px = if state.viewport.ms_per_px.is_finite() {
        state.viewport.ms_per_px.max(1e-6)
    } else {
        10.0
    };
    let key = RulerCacheKey {
        ms_per_px_bits: ms_per_px.to_bits(),
        phys_h,
        palette_rev,
        ppp_bits: safe_ppp.to_bits(),
    };
    if state.ruler_cache_key == Some(key) && state.ruler_texture.is_some() {
        return;
    }

    if state.max_texture_side == 0 {
        state.max_texture_side = ctx.input(|i| i.max_texture_side).max(1);
    }
    let max_side = state.max_texture_side;
    let spec = compute_ruler_ticks(ms_per_px);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let tile_w = (((spec.major_ms as f64 / ms_per_px) * f64::from(safe_ppp)).round() as usize)
        .clamp(4, max_side);
    let tile_h = phys_h.min(max_side).max(1);

    let bg = shade_color(rgba(palette.panel_bg), -8);
    let border_col = rgba(palette.border);
    let minor_col = rgba(palette.text_disabled);
    let medium_col = rgba(palette.text_secondary);
    let major_col = rgba(palette.text_primary);

    let total = tile_w.saturating_mul(tile_h);
    if state.ruler_pixel_buf.len() == total {
        state.ruler_pixel_buf.fill(bg);
    } else {
        state.ruler_pixel_buf.resize(total, bg);
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let tick_w = (safe_ppp.round() as usize).clamp(1, 4);

    // Bottom horizontal baseline.
    let base_y0 = tile_h.saturating_sub(tick_w);
    for y in base_y0..tile_h {
        let row = y * tile_w;
        state.ruler_pixel_buf[row..row + tile_w].fill(border_col);
    }

    let minor_h = ((tile_h * 26) / 100).max(tick_w + 1);
    let medium_h = ((tile_h * 44) / 100).max(minor_h + 1);
    let major_h = ((tile_h * 66) / 100).max(medium_h + 1);

    let major_f = spec.major_ms.max(1) as f64;
    let minor_step = spec.minor_ms.max(1);
    let medium_step = spec.medium_ms.max(1);
    let mut t = 0i64;
    while t < spec.major_ms {
        let frac = (t as f64 / major_f).clamp(0.0, 1.0);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let x0 = ((frac * (tile_w as f64)).round() as usize).min(tile_w - 1);
        let (th, col) = if t == 0 {
            (major_h, major_col)
        } else if t % medium_step == 0 {
            (medium_h, medium_col)
        } else {
            (minor_h, minor_col)
        };
        let y0 = tile_h.saturating_sub(th);
        let x1 = (x0 + tick_w).min(tile_w);
        for y in y0..tile_h {
            let row = y * tile_w;
            state.ruler_pixel_buf[(row + x0)..(row + x1)].fill(col);
        }
        let Some(next_t) = t.checked_add(minor_step) else {
            break;
        };
        t = next_t;
    }

    let img = ColorImage {
        size: [tile_w, tile_h],
        source_size: Vec2::new(tile_w as f32, tile_h as f32),
        pixels: state.ruler_pixel_buf.clone(),
    };
    if let Some(ref mut tex) = state.ruler_texture {
        tex.set(img, REPEAT_NEAREST);
    } else {
        state.ruler_texture = Some(ctx.load_texture("hlouis_audio_ruler", img, REPEAT_NEAREST));
    }
    state.ruler_cache_key = Some(key);
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(super) fn paint_time_ruler(
    ui: &mut Ui,
    state: &mut AudioPanelState,
    ruler_rect: Rect,
    canvas_w: f32,
    start_ms: i64,
    end_ms: i64,
    span_ms: i64,
    ppp: f32,
    generation: u64,
    palette: &Palette,
    palette_rev: u64,
) {
    if !ruler_rect.is_finite() || ruler_rect.width() <= 0.0 || ruler_rect.height() <= 0.0 {
        return;
    }
    let safe_ppp = sanitize_ppp(ppp);
    let ms_per_px = if state.viewport.ms_per_px.is_finite() {
        state.viewport.ms_per_px.max(1e-6)
    } else {
        10.0
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let ruler_phys_h = ((ruler_rect.height() * safe_ppp).round() as usize).clamp(1, 128);
    ensure_ruler_tile_texture(
        state,
        ui.ctx(),
        ruler_phys_h,
        safe_ppp,
        palette,
        palette_rev,
    );

    let spec = compute_ruler_ticks(ms_per_px);
    let rp = ui.painter_at(ruler_rect);
    if let Some(ref rtex) = state.ruler_texture {
        let major_f = spec.major_ms.max(1) as f64;
        #[allow(clippy::cast_possible_truncation)]
        let u0 = ((start_ms as f64) / major_f).rem_euclid(1.0) as f32;
        #[allow(clippy::cast_possible_truncation)]
        let u_span = ((end_ms.saturating_sub(start_ms)).max(1) as f64 / major_f) as f32;
        rp.image(
            rtex.id(),
            ruler_rect,
            Rect::from_min_max(Pos2::new(u0, 0.0), Pos2::new(u0 + u_span, 1.0)),
            Color32::WHITE,
        );
    } else {
        rp.rect_filled(ruler_rect, 0.0, shade_color(rgba(palette.panel_bg), -8));
    }

    // Non-overlapping second labels over the repeating tick tile (cached galleys).
    let tick_font = FontId::proportional(9.5);
    let tick_col = rgba(palette.text_secondary);
    let rkey = RulerLabelKey {
        start_ms,
        end_ms,
        ms_per_px_bits: ms_per_px.to_bits(),
        width_bits: canvas_w.to_bits(),
        ppp_bits: safe_ppp.to_bits(),
        generation,
    };
    if state.ruler_key != Some(rkey) {
        state.ruler_ticks.clear();
        let sk = (tick_col, generation);
        if state.ruler_sec_key != sk {
            for slot in &mut state.ruler_sec_galleys {
                *slot = None;
            }
            state.ruler_full_galleys.clear();
            state.ruler_sec_key = sk;
        }
        let step_ms = spec.major_ms.max(1);
        let first_label = if start_ms > i64::MAX - step_ms {
            start_ms
        } else {
            align_up_ms(start_ms, step_ms)
        };
        let mut t_ms = first_label;
        let mut tick_idx = 0usize;
        let mut last_label_right = -100.0f32;
        let inv_span = 1.0 / (span_ms.max(1) as f32);
        let ruler_w = ruler_rect.width();
        while t_ms <= end_ms {
            let rel_x = ((t_ms.saturating_sub(start_ms)) as f32 * inv_span) * ruler_w;
            let total_s = (t_ms / 1_000).max(0);
            let s = total_s % 60;
            let is_full = tick_idx == 0 || s == 0;
            let est_w = if is_full { 44.0 } else { 20.0 };
            if rel_x >= last_label_right + 6.0 && rel_x + est_w <= ruler_w + 4.0 {
                let g = if !is_full && (0..60).contains(&s) {
                    #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
                    let sidx = s as usize;
                    if let Some(ref existing) = state.ruler_sec_galleys[sidx] {
                        Arc::clone(existing)
                    } else {
                        state.ruler_buf.clear();
                        let _ = write!(state.ruler_buf, "{s:02}");
                        let built = ui.fonts_mut(|f| {
                            f.layout_no_wrap(state.ruler_buf.clone(), tick_font.clone(), tick_col)
                        });
                        state.ruler_sec_galleys[sidx] = Some(Arc::clone(&built));
                        built
                    }
                } else if let Some((_, existing)) = state
                    .ruler_full_galleys
                    .iter()
                    .find(|(ts, _)| *ts == total_s)
                {
                    Arc::clone(existing)
                } else {
                    let h = total_s / 3600;
                    let m = (total_s / 60) % 60;
                    state.ruler_buf.clear();
                    let _ = write!(state.ruler_buf, "{h}:{m:02}:{s:02}");
                    let built = ui.fonts_mut(|f| {
                        f.layout_no_wrap(state.ruler_buf.clone(), tick_font.clone(), tick_col)
                    });
                    if state.ruler_full_galleys.len() >= 16 {
                        state.ruler_full_galleys.remove(0);
                    }
                    state.ruler_full_galleys.push((total_s, Arc::clone(&built)));
                    built
                };
                state.ruler_ticks.push((rel_x, g));
                last_label_right = rel_x + est_w;
            }
            let Some(next_ms) = t_ms.checked_add(step_ms) else {
                break;
            };
            t_ms = next_ms;
            tick_idx += 1;
        }
        state.ruler_key = Some(rkey);
    }
    if !state.ruler_ticks.is_empty() {
        let left = ruler_rect.left();
        let top = ruler_rect.top() + 1.0;
        rp.extend(state.ruler_ticks.iter().map(|(rel_x, g)| {
            let tx = snap_px(left + *rel_x, safe_ppp);
            Shape::galley(Pos2::new(tx + 2.0, top), Arc::clone(g), tick_col)
        }));
    }
}
