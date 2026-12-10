//! High-contrast Light/Dark vertical sliders and anti-aliased multi-color float-SDF
//! toolbar icon atlas (`LINEAR` filtering + `2 px` cell pad + `0.5 px` UV inset) with
//! zero-allocation iOS fluid spring physics for `ui-audio`.

use super::{blend_color, is_light_palette, shade_color};
use egui::{
    Color32, CornerRadius, Id, Key, Mesh, Pos2, Rect, Role, Sense, Shape, Stroke, TextureHandle,
    TextureId, TextureOptions, Ui, Vec2, WidgetInfo,
};
use i18n_catalog::Catalog;
use std::f32::consts::TAU;
use theme::{Palette, Rgba8};
use ui_theme::icon_atlas::{IconAtlasBuilder, IconColors, slot_uv_inset};
use ui_theme::{
    paint_spring_pill_shapes, rgba, snap_rect_px, spring_icon_rect, step_spring_button,
};

type AudioAtlasKey = (u32, Rgba8, Rgba8, Rgba8, Rgba8);

#[derive(Clone)]
struct CachedAudioAtlas {
    key: AudioAtlasKey,
    tex: TextureHandle,
    cell_px: usize,
}

/// Number of vector SDF icons in the Audio bottom toolbar atlas (`21` buttons across 7 clusters).
pub(super) const AUDIO_ICON_COUNT: usize = 21;

#[repr(usize)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AudioToolIcon {
    PrevLine = 0,
    NextLine = 1,
    PlaySel = 2,
    PlayLine = 3,
    Stop = 4,
    PlayBeforeStart = 5,
    PlayAfterEnd = 6,
    PlayFirst500 = 7,
    PlayLast500 = 8,
    PlayToEnd = 9,
    LeadIn = 10,
    LeadOut = 11,
    Commit = 12,
    GoToSelection = 13,
    AutoCommit = 14,
    AutoNext = 15,
    AutoScroll = 16,
    SnapKeyframes = 17,
    Spectrum = 18,
    AudioEqualizer = 19,
    Karaoke = 20,
}

impl AudioToolIcon {
    #[inline]
    pub(super) const fn slot_index(self) -> usize {
        self as usize
    }
}

/// High-contrast Light & Dark palette tokens for the 3-slider vertical strip (`H-Zoom`, `V-Zoom`, `Volume`).
#[derive(Clone, Copy)]
pub(super) struct SliderColors {
    pub track_bg: Color32,
    pub track_bd: Color32,
    pub active_thumb_fill: Color32,
    pub active_thumb_bd: Color32,
    pub muted_thumb_fill: Color32,
    pub muted_thumb_bd: Color32,
    pub hover_tint: Color32,
}

impl SliderColors {
    #[inline]
    pub(super) fn from_palette(pal: &Palette) -> Self {
        let is_light = is_light_palette(pal);
        let panel_bg = rgba(pal.panel_bg);
        let focus = rgba(pal.focus_ring);
        let border = rgba(pal.border);
        let muted_fill = if is_light {
            shade_color(blend_color(border, panel_bg, 0.25), -14)
        } else {
            shade_color(blend_color(border, rgba(pal.text_secondary), 0.35), -8)
        };
        Self {
            track_bg: rgba(pal.well_bg),
            track_bd: if is_light {
                shade_color(border, -28)
            } else {
                blend_color(border, rgba(pal.text_primary), 0.22)
            },
            active_thumb_fill: focus,
            active_thumb_bd: if is_light {
                shade_color(focus, -44)
            } else {
                shade_color(focus, -32)
            },
            muted_thumb_fill: muted_fill,
            muted_thumb_bd: if is_light {
                shade_color(muted_fill, -36)
            } else {
                shade_color(muted_fill, -26)
            },
            hover_tint: blend_color(focus, rgba(pal.audio_play_cursor), 0.35),
        }
    }
}

/// Renders an Aegisub-style crisp `5.0 px` groove + rectangular `18.0 × 10.0 px` thumb vertical
/// slider (`0.0` rounding). When `linked_muted_at_rest` is `true`, the resting thumb paints in a
/// calm neutral grey to show V-Zoom leads Volume while staying 100% interactive on hover/drag.
#[allow(clippy::too_many_arguments)]
pub(super) fn vertical_blue_slider_in_rect(
    ui: &mut Ui,
    shapes: &mut Vec<Shape>,
    rect: Rect,
    id: Id,
    ppp: f32,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    cols: &SliderColors,
    linked_muted_at_rest: bool,
    enabled: bool,
    catalog: &Catalog,
    tip_key: &str,
    fallback_tip: &str,
) -> bool {
    let resp = ui.interact(rect, id, Sense::click_and_drag());
    let height = rect.height();
    let mut changed = false;
    let min_v = *range.start();
    let max_v = *range.end();
    if !value.is_finite() {
        *value = min_v;
    }
    if (resp.clicked() || resp.dragged())
        && let Some(pos) = resp.interact_pointer_pos()
    {
        let usable = (height - 10.0).max(1.0);
        let frac = 1.0 - ((pos.y - (rect.top() + 5.0)) / usable).clamp(0.0, 1.0);
        *value = (min_v + frac * (max_v - min_v)).clamp(min_v, max_v);
        changed = true;
    }
    let current_val = f64::from(*value);
    resp.widget_info(|| {
        let tooltip = catalog.get(tip_key).unwrap_or(fallback_tip);
        WidgetInfo::slider(enabled, current_val, tooltip)
    });

    let frac = ((*value - min_v) / (max_v - min_v).max(f32::EPSILON)).clamp(0.0, 1.0);
    let track_h = (height - 4.0).max(12.0);
    let track = snap_rect_px(
        Rect::from_center_size(rect.center(), Vec2::new(5.0, track_h)),
        ppp,
    );
    shapes.push(Shape::rect_filled(track, CornerRadius::ZERO, cols.track_bg));
    shapes.push(Shape::rect_stroke(
        track,
        CornerRadius::ZERO,
        Stroke::new(1.0 / ppp.max(0.5), cols.track_bd),
        egui::StrokeKind::Inside,
    ));

    let thumb_y = rect.bottom() - 5.0 - frac * (height - 10.0).max(1.0);
    let thumb = snap_rect_px(
        Rect::from_center_size(Pos2::new(rect.center().x, thumb_y), Vec2::new(18.0, 10.0)),
        ppp,
    );
    let hovered = enabled && (resp.hovered() || resp.dragged());
    let active_t = step_spring_button(ui, id.with("slider_hover"), enabled, hovered, false).hover_t;
    let show_muted = linked_muted_at_rest && !resp.hovered() && !resp.dragged();
    let (base_fill, thumb_bd) = if show_muted {
        (cols.muted_thumb_fill, cols.muted_thumb_bd)
    } else {
        (cols.active_thumb_fill, cols.active_thumb_bd)
    };
    let thumb_fill = if active_t > 0.0 {
        blend_color(base_fill, cols.hover_tint, active_t * 0.45)
    } else {
        base_fill
    };
    shapes.push(Shape::rect_filled(thumb, CornerRadius::ZERO, thumb_fill));
    shapes.push(Shape::rect_stroke(
        thumb,
        CornerRadius::ZERO,
        Stroke::new(1.0 / ppp.max(0.5), thumb_bd),
        egui::StrokeKind::Inside,
    ));
    if resp.hovered() {
        let tooltip = catalog.get(tip_key).unwrap_or(fallback_tip);
        let _ = resp.on_hover_text(tooltip);
    }
    changed
}

#[allow(clippy::too_many_lines)]
fn paint_audio_tool_icons(atlas: &mut IconAtlasBuilder, pal: &Palette) {
    let ic = IconColors::from_palette(pal);
    let spectrum_0 = rgba(pal.spectrum_stops[2]);
    let spectrum_1 = rgba(pal.spectrum_stops[4]);
    let spectrum_2 = rgba(pal.spectrum_stops[3]);
    let spectrum_3 = rgba(pal.spectrum_stops[1]);

    // 0: Previous line (`<<`)
    {
        let mut s = atlas.slot(AudioToolIcon::PrevLine.slot_index());
        s.fill_tri([8.2, 3.6], [2.4, 8.0], [8.2, 12.4], ic.blue);
        s.fill_tri([13.6, 3.6], [7.8, 8.0], [13.6, 12.4], ic.cyber);
    }
    // 1: Next line (`>>`)
    {
        let mut s = atlas.slot(AudioToolIcon::NextLine.slot_index());
        s.fill_tri([2.4, 3.6], [8.2, 8.0], [2.4, 12.4], ic.cyber);
        s.fill_tri([7.8, 3.6], [13.6, 8.0], [7.8, 12.4], ic.blue);
    }
    // 2: Play selection (`]|[`)
    {
        let mut s = atlas.slot(AudioToolIcon::PlaySel.slot_index());
        s.line(3.0, 2.8, 3.0, 13.2, 1.5, ic.blue);
        s.line(1.6, 2.8, 3.6, 2.8, 1.4, ic.blue);
        s.line(1.6, 13.2, 3.6, 13.2, 1.4, ic.blue);
        s.line(13.0, 2.8, 13.0, 13.2, 1.5, ic.blue);
        s.line(12.4, 2.8, 14.4, 2.8, 1.4, ic.blue);
        s.line(12.4, 13.2, 14.4, 13.2, 1.4, ic.blue);
        s.fill_tri([5.2, 3.6], [11.6, 8.0], [5.2, 12.4], ic.emerald);
    }
    // 3: Play current line (`[>]`)
    {
        let mut s = atlas.slot(AudioToolIcon::PlayLine.slot_index());
        s.stroke_rect(2.2, 3.2, 13.8, 12.8, 0.8, 1.35, ic.err);
        s.fill_tri([5.6, 4.8], [11.2, 8.0], [5.6, 11.2], ic.emerald);
    }
    // 4: Stop
    {
        let mut s = atlas.slot(AudioToolIcon::Stop.slot_index());
        s.fill_rect(3.8, 3.8, 12.2, 12.2, 1.0, ic.err);
    }
    // 5: Play 500ms before selection (`->|`)
    {
        let mut s = atlas.slot(AudioToolIcon::PlayBeforeStart.slot_index());
        s.line(12.2, 2.8, 12.2, 13.2, 1.7, ic.err);
        s.line(12.2, 2.8, 14.2, 2.8, 1.4, ic.err);
        s.line(12.2, 13.2, 14.2, 13.2, 1.4, ic.err);
        s.fill_tri([2.4, 4.0], [10.4, 8.0], [2.4, 12.0], ic.emerald);
    }
    // 6: Play 500ms after selection (`|->`)
    {
        let mut s = atlas.slot(AudioToolIcon::PlayAfterEnd.slot_index());
        s.line(3.8, 2.8, 3.8, 13.2, 1.7, ic.err);
        s.line(1.8, 2.8, 3.8, 2.8, 1.4, ic.err);
        s.line(1.8, 13.2, 3.8, 13.2, 1.4, ic.err);
        s.fill_tri([5.6, 4.0], [13.6, 8.0], [5.6, 12.0], ic.emerald);
    }
    // 7: Play first 500ms (`[->`)
    {
        let mut s = atlas.slot(AudioToolIcon::PlayFirst500.slot_index());
        s.line(3.0, 2.8, 3.0, 13.2, 1.6, ic.blue);
        s.line(3.0, 2.8, 5.4, 2.8, 1.4, ic.blue);
        s.line(3.0, 13.2, 5.4, 13.2, 1.4, ic.blue);
        s.fill_tri([5.6, 4.2], [12.4, 8.0], [5.6, 11.8], ic.cyber);
    }
    // 8: Play last 500ms (`->]` )
    {
        let mut s = atlas.slot(AudioToolIcon::PlayLast500.slot_index());
        s.line(13.0, 2.8, 13.0, 13.2, 1.6, ic.blue);
        s.line(10.6, 2.8, 13.0, 2.8, 1.4, ic.blue);
        s.line(10.6, 13.2, 13.0, 13.2, 1.4, ic.blue);
        s.fill_tri([3.6, 4.2], [10.4, 8.0], [3.6, 11.8], ic.cyber);
    }
    // 9: Play to end (`|-->>`)
    {
        let mut s = atlas.slot(AudioToolIcon::PlayToEnd.slot_index());
        s.line(2.4, 3.2, 2.4, 12.8, 1.5, ic.blue);
        s.fill_tri([4.4, 4.0], [10.4, 8.0], [4.4, 12.0], ic.emerald);
        s.line(10.8, 8.0, 14.4, 8.0, 1.6, ic.warn);
    }
    // 10: Add lead-in (`--[`)
    {
        let mut s = atlas.slot(AudioToolIcon::LeadIn.slot_index());
        s.line(11.4, 2.8, 11.4, 13.2, 1.6, ic.err);
        s.line(11.4, 2.8, 13.8, 2.8, 1.5, ic.err);
        s.line(11.4, 13.2, 13.8, 13.2, 1.5, ic.err);
        s.line(2.2, 8.0, 9.6, 8.0, 1.7, ic.emerald);
    }
    // 11: Add lead-out (`]--`)
    {
        let mut s = atlas.slot(AudioToolIcon::LeadOut.slot_index());
        s.line(4.6, 2.8, 4.6, 13.2, 1.6, ic.violet);
        s.line(2.2, 2.8, 4.6, 2.8, 1.5, ic.violet);
        s.line(2.2, 13.2, 4.6, 13.2, 1.5, ic.violet);
        s.line(6.4, 8.0, 13.8, 8.0, 1.7, ic.emerald);
    }
    // 12: Commit checkmark
    {
        let mut s = atlas.slot(AudioToolIcon::Commit.slot_index());
        s.line(2.8, 8.4, 6.4, 12.0, 2.1, ic.emerald);
        s.line(6.4, 12.0, 13.2, 4.2, 2.1, ic.emerald);
    }
    // 13: Go to selection (right focus arrow into bracket)
    {
        let mut s = atlas.slot(AudioToolIcon::GoToSelection.slot_index());
        s.line(2.2, 8.0, 9.6, 8.0, 1.7, ic.cyber);
        s.fill_tri([11.4, 8.0], [7.2, 4.6], [7.2, 11.4], ic.cyber);
        s.line(13.2, 3.0, 13.2, 13.0, 1.6, ic.blue);
    }
    // 14: Auto-commit (loop dot + emerald check)
    {
        let mut s = atlas.slot(AudioToolIcon::AutoCommit.slot_index());
        s.arc(7.8, 8.0, 5.2, 5.2, -0.4, 4.4, 1.4, ic.cyber);
        s.line(5.2, 8.4, 7.6, 10.8, 1.8, ic.emerald);
        s.line(7.6, 10.8, 12.2, 5.2, 1.8, ic.emerald);
    }
    // 15: Auto go to next line (auto badge + next arrow)
    {
        let mut s = atlas.slot(AudioToolIcon::AutoNext.slot_index());
        s.fill_circle(3.8, 4.2, 1.55, ic.emerald);
        s.line(3.2, 9.2, 12.4, 9.2, 1.7, ic.blue);
        s.fill_tri([13.6, 9.2], [9.6, 5.8], [9.6, 12.6], ic.cyber);
    }
    // 16: Auto-scroll audio to active line
    {
        let mut s = atlas.slot(AudioToolIcon::AutoScroll.slot_index());
        s.line(2.6, 5.4, 12.4, 5.4, 1.5, ic.warn);
        s.fill_tri([13.6, 5.4], [10.4, 3.0], [10.4, 7.8], ic.warn);
        s.line(3.6, 10.8, 13.4, 10.8, 1.5, ic.cyber);
        s.fill_tri([2.4, 10.8], [5.6, 8.4], [5.6, 13.2], ic.cyber);
    }
    // 17: Auto-snap to keyframes (magnetic pulse + keyframe diamond)
    {
        let mut s = atlas.slot(AudioToolIcon::SnapKeyframes.slot_index());
        s.line(3.2, 2.8, 3.2, 13.2, 1.65, ic.violet);
        s.fill_circle(3.2, 8.0, 1.9, ic.warn);
        s.line(6.4, 8.0, 13.2, 8.0, 1.55, ic.cyber);
        s.fill_tri([5.2, 8.0], [8.8, 5.4], [8.8, 10.6], ic.cyber);
    }
    // 18: Spectrum / Waveform display
    {
        let mut s = atlas.slot(AudioToolIcon::Spectrum.slot_index());
        for (x0, top, col) in [
            (2.2, 9.0, spectrum_0),
            (5.4, 3.2, spectrum_1),
            (8.6, 5.4, spectrum_2),
            (11.8, 7.4, spectrum_3),
        ] {
            s.fill_rect(x0, top, x0 + 2.2, 13.4, 0.4, col);
        }
    }
    // 19: Audio Equalizer (3 precision fader channels)
    {
        let mut s = atlas.slot(AudioToolIcon::AudioEqualizer.slot_index());
        for (cx, ky, col) in [
            (3.8, 5.6, ic.cyber),
            (8.0, 10.4, ic.emerald),
            (12.2, 6.8, ic.warn),
        ] {
            s.line(cx, 2.6, cx, 13.4, 1.35, ic.muted);
            s.fill_rect(cx - 1.7, ky - 1.4, cx + 1.7, ky + 1.4, 0.5, col);
        }
    }
    // 20: Karaoke timing mode (eight-note / syllable glow)
    {
        let mut s = atlas.slot(AudioToolIcon::Karaoke.slot_index());
        s.fill_circle(5.4, 11.4, 2.2, ic.violet);
        s.fill_circle(11.4, 10.2, 2.0, ic.cyber);
        s.line(7.2, 11.4, 7.2, 3.4, 1.5, ic.fg);
        s.line(13.0, 10.2, 13.0, 2.6, 1.5, ic.fg);
        s.line(7.2, 3.4, 13.0, 2.6, 1.8, ic.warn);
        s.arc(10.0, 8.0, 0.2, 0.2, 0.0, TAU, 0.0, ic.fg);
    }
}

/// Ensures the anti-aliased `LINEAR` UV-inset 21-slot audio bottom toolbar atlas is cached.
pub(super) fn ensure_audio_tool_atlas(
    ctx: &egui::Context,
    slot_tex: &mut Option<TextureHandle>,
    slot_key: &mut Option<(u32, Rgba8, Rgba8, Rgba8, Rgba8)>,
    slot_cell_px: &mut usize,
    ppp: f32,
    pal: &Palette,
) -> (TextureId, usize) {
    let safe_ppp = if ppp.is_finite() {
        ppp.clamp(0.5, 4.0)
    } else {
        1.0
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let inner_px = ((18.0 * safe_ppp).round() as usize).clamp(18, 48);
    let pad_px = 2usize;
    let key = (
        safe_ppp.to_bits(),
        pal.panel_bg,
        pal.toolbar_bg,
        pal.text_primary,
        pal.focus_ring,
    );
    if *slot_key == Some(key)
        && let Some(ref tex) = *slot_tex
    {
        return (tex.id(), *slot_cell_px);
    }

    // Reuse context-level cached atlas across fresh `AudioPanelState` instances (`0` SDF rebuilds).
    let cache_id = Id::NULL.with("hlouis_audio_toolbar_atlas_v16");
    if let Some(cached) = ctx.data(|d| d.get_temp::<CachedAudioAtlas>(cache_id))
        && cached.key == key
    {
        let id = cached.tex.id();
        *slot_tex = Some(cached.tex);
        *slot_key = Some(key);
        *slot_cell_px = cached.cell_px;
        return (id, cached.cell_px);
    }

    let mut atlas = IconAtlasBuilder::new_padded(AUDIO_ICON_COUNT, inner_px, pad_px);
    let cell_px = atlas.cell_px();
    paint_audio_tool_icons(&mut atlas, pal);
    let img = atlas.into_color_image();
    let tex = ctx.load_texture("hlouis_audio_toolbar_icons", img, TextureOptions::LINEAR);
    let tex_id = tex.id();
    ctx.data_mut(|d| {
        d.insert_temp(
            cache_id,
            CachedAudioAtlas {
                key,
                tex: tex.clone(),
                cell_px,
            },
        );
    });
    *slot_tex = Some(tex);
    *slot_key = Some(key);
    *slot_cell_px = cell_px;
    (tex_id, cell_px)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn audio_tool_button_in_rect(
    ui: &mut Ui,
    shapes: &mut Vec<Shape>,
    icon_mesh: &mut Mesh,
    rect: Rect,
    id: Id,
    cell_px: usize,
    icon: AudioToolIcon,
    active: bool,
    enabled: bool,
    primary_pressed: bool,
    pal: &Palette,
    catalog: &Catalog,
    tip_key: &str,
    fallback_tip: &str,
) -> bool {
    let side = rect.height().clamp(16.0, 28.0);
    let resp = ui.interact(rect, id, Sense::click());
    resp.widget_info(|| {
        let tooltip = catalog.get(tip_key).unwrap_or(fallback_tip);
        WidgetInfo::selected(Role::Button, enabled, active, tooltip)
    });
    let hovered = enabled && resp.hovered();
    let pressed = enabled
        && (resp.is_pointer_button_down_on()
            || (resp.has_focus() && ui.input(|i| i.key_down(Key::Space))));
    let spring = step_spring_button(ui, id, enabled, hovered, pressed);
    paint_spring_pill_shapes(shapes, rect, 4.0, pal, spring.hover_t, active, enabled);
    let icon_side = (side - 4.0).clamp(14.0, 20.0);
    let icon_rect = spring_icon_rect(rect, Vec2::splat(icon_side), spring);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let alpha = (spring.opacity * 255.0).round().clamp(0.0, 255.0) as u8;
    icon_mesh.add_rect_with_uv(
        icon_rect,
        slot_uv_inset(icon.slot_index(), AUDIO_ICON_COUNT, cell_px),
        Color32::from_rgba_unmultiplied(255, 255, 255, alpha),
    );

    let immediate_press = matches!(
        icon,
        AudioToolIcon::PlaySel
            | AudioToolIcon::PlayLine
            | AudioToolIcon::Stop
            | AudioToolIcon::PlayBeforeStart
            | AudioToolIcon::PlayAfterEnd
            | AudioToolIcon::PlayFirst500
            | AudioToolIcon::PlayLast500
            | AudioToolIcon::PlayToEnd
    );
    let clicked = if immediate_press {
        (primary_pressed
            && (resp.is_pointer_button_down_on() || resp.clicked_by(egui::PointerButton::Primary)))
            || (resp.clicked() && !resp.clicked_by(egui::PointerButton::Primary))
    } else {
        resp.clicked()
    };
    if resp.hovered() {
        let tooltip = catalog.get(tip_key).unwrap_or(fallback_tip);
        let _ = resp.on_hover_text(tooltip);
    }
    clicked
}
