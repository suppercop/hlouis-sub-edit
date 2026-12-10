//! Repeating 1-major-interval time ruler texture and cached timestamp galleys.
//!
//! Because `compute_ruler_ticks` always chooses `major_ms` as an exact multiple of `medium_ms` and
//! `minor_ms`, the tick pattern is strictly periodic with period `major_ms`. Baking a single
//! repeating tile texture and shifting UVs on horizontal scroll requires **0 CPU writes and 0 GPU
//! texture uploads** during scroll.

use super::{AudioPanelState, align_up_ms, blend_color, shade_color};
use audio_view::compute_ruler_ticks;
use egui::{
    Color32, ColorImage, FontId, Pos2, Rect, Shape, TextureFilter, TextureOptions, TextureWrapMode,
    Ui, Vec2,
};
use std::fmt::Write as _;
use std::sync::Arc;
use theme::Palette;
use ui_theme::{rgba, snap_px};

/// Theme-derived acoustic chrome colors for the audio time ruler (Light, Dark, `AquaSplash`, `EyeComfort`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RulerColors {
    bg: Color32,
    border: Color32,
    tick_minor: Color32,
    tick_medium: Color32,
    tick_major: Color32,
    label: Color32,
}

impl RulerColors {
    #[inline]
    fn from_palette(pal: &Palette) -> Self {
        let bg = shade_color(rgba(pal.audio_bg), -10);
        let accent = rgba(pal.audio_line_boundary);
        let ink = rgba(pal.audio_play_cursor);
        Self {
            bg,
            border: blend_color(bg, accent, 0.25),
            tick_minor: blend_color(bg, accent, 0.50),
            tick_medium: blend_color(bg, accent, 0.80),
            tick_major: ink,
            label: ink,
        }
    }
}

/// Baked 1-major-interval repeating ruler tile cache key (independent of `scroll_ms`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RulerCacheKey {
    pub tile_w: usize,
    pub minor_ms: i64,
    pub medium_ms: i64,
    pub major_ms: i64,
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
    pub scroll_ms_bits: u64,
    pub ms_per_px_bits: u64,
    pub width_bits: u32,
    pub ppp_bits: u32,
    pub generation: u64,
    pub tick_col: Color32,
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
    spec: audio_view::RulerTickSpec,
) {
    let safe_ppp = sanitize_ppp(ppp);
    let ms_per_px = if state.viewport.ms_per_px.is_finite() {
        state.viewport.ms_per_px.max(1e-6)
    } else {
        10.0
    };
    if state.max_texture_side == 0 {
        state.max_texture_side = ctx.input(|i| i.max_texture_side).max(1);
    }
    let max_side = state.max_texture_side;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let tile_w = (((spec.major_ms as f64 / ms_per_px) * f64::from(safe_ppp)).round() as usize)
        .clamp(4, max_side);
    let key = RulerCacheKey {
        tile_w,
        minor_ms: spec.minor_ms,
        medium_ms: spec.medium_ms,
        major_ms: spec.major_ms,
        phys_h,
        palette_rev,
        ppp_bits: safe_ppp.to_bits(),
    };
    if state.ruler_cache_key == Some(key) && state.ruler_texture.is_some() {
        return;
    }

    let tile_h = phys_h.min(max_side).max(1);

    let cols = RulerColors::from_palette(palette);
    let bg = cols.bg;
    let border_col = cols.border;
    let minor_col = cols.tick_minor;
    let medium_col = cols.tick_medium;
    let major_col = cols.tick_major;

    let total = tile_w.saturating_mul(tile_h);
    // Unconditionally clear before drawing: `Vec::resize` alone preserves `[0..old_len]` across
    // horizontal-zoom width changes, shearing stale ticks into white static noise.
    state.ruler_pixel_buf.clear();
    state.ruler_pixel_buf.resize(total, bg);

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
    _span_ms: i64,
    ppp: f32,
    generation: u64,
    palette: &Palette,
    palette_rev: u64,
) {
    if !ruler_rect.is_finite() || ruler_rect.width() <= 0.0 || ruler_rect.height() <= 0.0 {
        return;
    }
    let safe_ppp = sanitize_ppp(ppp);
    let ms_per_px = if state.viewport.ms_per_px.is_finite() && state.viewport.ms_per_px > 0.0 {
        state.viewport.ms_per_px.max(1e-6)
    } else {
        10.0
    };
    let scroll_ms = state.viewport.safe_scroll_ms();
    let vis_span_ms = f64::from(ruler_rect.width().max(1.0)) * ms_per_px;
    let spec = compute_ruler_ticks(ms_per_px);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let ruler_phys_h = ((ruler_rect.height() * safe_ppp).round() as usize).clamp(1, 128);
    ensure_ruler_tile_texture(
        state,
        ui.ctx(),
        ruler_phys_h,
        safe_ppp,
        palette,
        palette_rev,
        spec,
    );

    let cols = RulerColors::from_palette(palette);
    let rp = ui.painter_at(ruler_rect);
    if let Some(ref rtex) = state.ruler_texture {
        let major_f = spec.major_ms.max(1) as f64;
        #[allow(clippy::cast_possible_truncation)]
        let u0 = (scroll_ms / major_f).rem_euclid(1.0) as f32;
        #[allow(clippy::cast_possible_truncation)]
        let u_span = (vis_span_ms / major_f) as f32;
        rp.image(
            rtex.id(),
            ruler_rect,
            Rect::from_min_max(Pos2::new(u0, 0.0), Pos2::new(u0 + u_span, 1.0)),
            Color32::WHITE,
        );
    } else {
        rp.rect_filled(ruler_rect, 0.0, cols.bg);
    }

    // Non-overlapping timestamp labels over the repeating tick tile (cached galleys).
    let tick_font = FontId::proportional(10.5);
    let tick_col = cols.label;
    let rkey = RulerLabelKey {
        start_ms,
        end_ms,
        scroll_ms_bits: scroll_ms.to_bits(),
        ms_per_px_bits: ms_per_px.to_bits(),
        width_bits: canvas_w.to_bits(),
        ppp_bits: safe_ppp.to_bits(),
        generation,
        tick_col,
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
        let sub_second = step_ms < 1_000;
        let first_label = if start_ms > i64::MAX - step_ms {
            start_ms
        } else {
            align_up_ms(start_ms, step_ms)
        };
        let mut t_ms = first_label;
        let mut tick_idx = 0usize;
        let mut last_label_right = -100.0f32;
        let ruler_w = ruler_rect.width();
        while t_ms <= end_ms {
            let rel_x = state.viewport.ms_to_x(t_ms);
            let total_tenths = ((t_ms + 50) / 100).max(0);
            let tenth = total_tenths % 10;
            let total_s = if sub_second {
                total_tenths / 10
            } else {
                (t_ms / 1_000).max(0)
            };
            let s = total_s % 60;
            let is_full = tick_idx == 0 || (s == 0 && (!sub_second || tenth == 0));
            let est_w = if is_full {
                if sub_second { 48.0 } else { 46.0 }
            } else if sub_second {
                34.0
            } else {
                22.0
            };
            if rel_x >= last_label_right + 6.0 && rel_x + est_w <= ruler_w + 4.0 {
                let g = if !sub_second && !is_full && (0..60).contains(&s) {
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
                } else {
                    let cache_key_i64 = if sub_second {
                        if is_full {
                            total_tenths.saturating_mul(4).saturating_add(1)
                        } else {
                            (s * 10 + tenth).saturating_mul(4).saturating_add(2)
                        }
                    } else {
                        total_s.saturating_mul(4)
                    };
                    if let Some((_, existing)) = state
                        .ruler_full_galleys
                        .iter()
                        .find(|(ts, _)| *ts == cache_key_i64)
                    {
                        Arc::clone(existing)
                    } else {
                        let h = total_s / 3600;
                        let m = (total_s / 60) % 60;
                        state.ruler_buf.clear();
                        if sub_second {
                            if is_full {
                                if h > 0 {
                                    let _ = write!(state.ruler_buf, "{h}:{m:02}:{s:02}.{tenth}");
                                } else {
                                    let _ = write!(state.ruler_buf, "{m}:{s:02}.{tenth}");
                                }
                            } else {
                                let _ = write!(state.ruler_buf, ":{s:02}.{tenth}");
                            }
                        } else {
                            let _ = write!(state.ruler_buf, "{h}:{m:02}:{s:02}");
                        }
                        let built = ui.fonts_mut(|f| {
                            f.layout_no_wrap(state.ruler_buf.clone(), tick_font.clone(), tick_col)
                        });
                        if state.ruler_full_galleys.len() >= 32 {
                            state.ruler_full_galleys.remove(0);
                        }
                        state
                            .ruler_full_galleys
                            .push((cache_key_i64, Arc::clone(&built)));
                        built
                    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h_zoom_ruler_sweep_never_leaves_static_residue_and_hits_tile_w_cache() {
        let ctx = egui::Context::default();
        let mut state = AudioPanelState::new(120_000);
        let pal = theme::palette(theme::ThemeSpec::Dark);
        let bg = RulerColors::from_palette(&pal).bg;
        let phys_h = 16usize;
        let mut distinct_widths = std::collections::HashSet::new();

        // Sweep horizontal zoom up and down across 25 steps so tile_w grows and shrinks
        // repeatedly across distinct buffer strides.
        let zoom_steps: [f64; 25] = [
            12.0, 9.5, 7.25, 5.5, 4.1, 3.0, 2.2, 1.5, 0.85, 0.5, 1.2, 2.8, 4.7, 6.9, 10.5, 18.0,
            26.0, 38.0, 55.0, 22.0, 14.0, 8.2, 3.6, 1.8, 12.0,
        ];
        for ms_per_px in zoom_steps {
            state.viewport.ms_per_px = ms_per_px;
            let spec = compute_ruler_ticks(ms_per_px);
            ensure_ruler_tile_texture(&mut state, &ctx, phys_h, 1.0, &pal, 1, spec);
            let key = state.ruler_cache_key.expect("ruler key populated");
            distinct_widths.insert(key.tile_w);
            assert_eq!(state.ruler_pixel_buf.len(), key.tile_w * phys_h);

            let major_h = ((phys_h * 66) / 100).max(2);
            let clear_rows = phys_h.saturating_sub(major_h);
            for y in 0..clear_rows {
                let row = &state.ruler_pixel_buf[y * key.tile_w..(y + 1) * key.tile_w];
                assert!(
                    row.iter().all(|&px| px == bg),
                    "stale tick pixel residue found at row {y} for ms_per_px={ms_per_px} tile_w={}",
                    key.tile_w
                );
            }
        }
        assert!(
            distinct_widths.len() >= 10,
            "expected >= 10 distinct ruler tile widths across sweep, got {}",
            distinct_widths.len()
        );

        // Two sub-pixel zoom values producing the same (tile_w, spec) must reuse the cached key
        // without rebuilding the pixel buffer.
        state.viewport.ms_per_px = 10.0;
        let spec0 = compute_ruler_ticks(10.0);
        ensure_ruler_tile_texture(&mut state, &ctx, phys_h, 1.0, &pal, 1, spec0);
        let key0 = state.ruler_cache_key.expect("key0");
        let sentinel = Color32::from_rgb(0x11, 0x22, 0x33);
        state.ruler_pixel_buf[0] = sentinel;
        let tiny_zoom = 10.000_01;
        let spec1 = compute_ruler_ticks(tiny_zoom);
        assert_eq!(spec1, spec0);
        state.viewport.ms_per_px = tiny_zoom;
        ensure_ruler_tile_texture(&mut state, &ctx, phys_h, 1.0, &pal, 1, spec1);
        assert_eq!(state.ruler_cache_key, Some(key0));
        assert_eq!(
            state.ruler_pixel_buf[0], sentinel,
            "identical (tile_w, spec) must skip redundant CPU tile rebuild"
        );

        // Light theme must use dark acoustic chrome derived from its Palette tokens.
        let light_pal = theme::palette(theme::ThemeSpec::Light);
        let light_cols = RulerColors::from_palette(&light_pal);
        let mut light_state = AudioPanelState::new(120_000);
        let light_spec = compute_ruler_ticks(10.0);
        ensure_ruler_tile_texture(
            &mut light_state,
            &ctx,
            phys_h,
            1.0,
            &light_pal,
            2,
            light_spec,
        );
        let light_key = light_state.ruler_cache_key.expect("light ruler key");
        assert_eq!(light_state.ruler_pixel_buf[0], light_cols.bg);
        assert!(light_state.ruler_pixel_buf[..light_key.tile_w].contains(&light_cols.bg));
    }

    #[test]
    fn h09_11_ruler_renders_distinct_pixels_across_palettes() {
        let ctx = egui::Context::default();
        let phys_h = 16usize;
        let spec = compute_ruler_ticks(10.0);

        let dark_pal = theme::palette(theme::ThemeSpec::Dark);
        let warm_pal = theme::palette(theme::ThemeSpec::EyeComfort {
            base: theme::BaseTheme::Dark,
            strength: 85,
        });
        let light_pal = theme::palette(theme::ThemeSpec::Light);

        let mut dark_state = AudioPanelState::new(120_000);
        let mut warm_state = AudioPanelState::new(120_000);
        let mut light_state = AudioPanelState::new(120_000);

        ensure_ruler_tile_texture(&mut dark_state, &ctx, phys_h, 1.0, &dark_pal, 1, spec);
        ensure_ruler_tile_texture(&mut warm_state, &ctx, phys_h, 1.0, &warm_pal, 2, spec);
        ensure_ruler_tile_texture(&mut light_state, &ctx, phys_h, 1.0, &light_pal, 3, spec);

        assert_ne!(
            dark_state.ruler_pixel_buf, warm_state.ruler_pixel_buf,
            "EyeComfort palette_rev update must re-render ruler pixels cleanly"
        );
        assert_ne!(
            dark_state.ruler_pixel_buf, light_state.ruler_pixel_buf,
            "Light vs Dark palettes must yield distinct ruler pixels"
        );
        assert_ne!(
            warm_state.ruler_pixel_buf, light_state.ruler_pixel_buf,
            "EyeComfort vs Light palettes must yield distinct ruler pixels"
        );
    }

    #[test]
    fn opus_53_ruler_label_key_invalidates_and_recolors_galleys_on_tick_col_change() {
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let mut state = AudioPanelState::new(60_000);
        state.viewport.width_px = 600.0;
        state.viewport.ms_per_px = 10.0;
        state.viewport.scroll_ms = 0.0;
        let mut pal = theme::palette(theme::ThemeSpec::Dark);
        let ruler_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 16.8));

        let run_ruler = |st: &mut AudioPanelState, palette: &Palette| {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 40.0))),
                    ..Default::default()
                },
                |ui| {
                    paint_time_ruler(
                        ui, st, ruler_rect, 600.0, 0, 6_000, 6_000, 1.0, 1, palette, 1,
                    );
                },
            );
            out.textures_delta.clear();
        };

        run_ruler(&mut state, &pal);
        let tick_before = state.ruler_key.expect("ruler key populated").tick_col;
        let galley_before = Arc::clone(&state.ruler_ticks.first().expect("tick galley").1);
        assert_eq!(tick_before, rgba(pal.audio_play_cursor));

        // Same viewport + same palette_rev = 1, only audio_play_cursor changes:
        pal.audio_play_cursor = theme::Rgba8::rgb(120, 210, 255);
        run_ruler(&mut state, &pal);
        let tick_after = state.ruler_key.expect("ruler key refreshed").tick_col;
        let galley_after = Arc::clone(&state.ruler_ticks.first().expect("tick galley").1);
        assert_eq!(tick_after, rgba(pal.audio_play_cursor));
        assert_ne!(tick_before, tick_after);
        assert_eq!(state.ruler_sec_key.0, tick_after);
        assert!(
            !Arc::ptr_eq(&galley_before, &galley_after),
            "changing ruler tick_col at identical palette_rev must rebuild cached label galleys"
        );
    }
}
