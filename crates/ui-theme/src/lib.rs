//! `theme::Palette` → `egui::Visuals` / `egui::Style` mapping, font fallback setup (Windows UI
//! and monospace edit-box + CJK/Vietnamese chain), DPI pixel-snapping helpers, and Aegisub 3.2.2
//! compact density for `hlouis-sub-edit`.
//!
//! All colours come strictly from [`theme::Palette`] (never hard-coded). Caret blink is off by
//! default; animations are capped at `<= 150 ms` (`0.12 s`) and triggered only by user actions.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod color_picker;
pub mod file_icons;
pub mod fonts;
pub mod icon_atlas;
pub mod menu_icons;
pub mod modal;
pub mod spring;

pub use icon_atlas::{
    IconAtlasBuilder, IconColors, IconSlot, slot_uv, slot_uv_grid_inset, slot_uv_inset,
};
pub use spring::{
    CRIT_SPRING_DAMPING_RATIO, CRIT_SPRING_OMEGA_N, SPRING_DAMPING, SPRING_DISABLED_OPACITY,
    SPRING_HOVER_SCALE, SPRING_PRESS_SCALE, SPRING_PRESS_SINK_PX, SPRING_STIFFNESS, SpringVisuals,
    eval_modal_open_spring, eval_popup_open_spring, eval_tab_transition_spring, eval_toggle_spring,
    paint_spring_pill, paint_spring_pill_shapes, show_spring_atlas_button, spring_icon_rect,
    step_spring_button,
};

pub use color_picker::{
    exact_color_edit_button_srgb, exact_color_edit_button_srgb_localized,
    exact_color_edit_button_srgb_sized_localized, hsv_to_srgb, hue_pointer_to_h,
    show_exact_color_picker_srgb_contents, srgb_to_hsv, sv_pointer_to_srgb,
};
pub use file_icons::{
    FILE_MENU_ICON_COUNT, FileMenuIcon, build_file_menu_icon_atlas, draw_modern_toolbar_file_icon,
};
pub use fonts::{
    BUNDLED_MONO_FONT_BYTES, BUNDLED_MONO_FONT_NAME, BUNDLED_UI_DARK_FONT_BYTES,
    BUNDLED_UI_DARK_FONT_NAME, BUNDLED_UI_FONT_BYTES, BUNDLED_UI_FONT_NAME,
    BUNDLED_UI_LIGHT_FONT_BYTES, BUNDLED_UI_LIGHT_FONT_NAME, DEFAULT_UI_FONT_NAME,
    EDIT_BOX_FONT_FAMILY_NAME, FontConfig, GRID_FONT_FAMILY_NAME, MAX_PREVIEW_FONT_FAMILIES,
    PreviewFontState, active_font_definitions, apply_background_font_definitions,
    apply_polarity_to_font_definitions, build_fast_font_definitions,
    build_fast_font_definitions_for_polarity, build_font_definitions,
    build_font_definitions_for_polarity, bundled_ui_font_key, default_cjk_vi_fallback_candidates,
    default_windows_mono_font_candidates, default_windows_ui_font_candidates,
    ensure_preview_font_family, install_font_definitions, installed_system_font_families,
    is_system_font_installed, refresh_installed_system_font_families,
    register_custom_font_families, spawn_background_font_loader,
    spawn_background_font_loader_for_polarity, sync_ctx_font_polarity,
};
pub use menu_icons::{
    MENU_ATLAS_COLS, MENU_ATLAS_ROWS, MENU_ICON_COUNT, MenuIcon, build_menu_icon_atlas,
    build_menu_icon_atlas_padded, draw_menu_icon,
};
pub use modal::{
    clamp_window_pos, dialog_button, dialog_button_enabled, dialog_footer_buttons,
    dialog_footer_right, fast_dialog_button, fast_dialog_footer_buttons_a11y,
    fast_dialog_footer_right, fast_titled_group_box, fast_titled_group_box_a11y,
    paint_titled_group_frame, show_modal_dialog_window, show_modal_dialog_window_with_min,
    show_submodal_dialog_window, sunken_list_frame, titled_group_box,
};

use egui::style::{Selection, WidgetVisuals, Widgets};
use egui::{
    Color32, CornerRadius, FontDefinitions, FontFamily, FontId, Margin, Stroke, Style, TextStyle,
    Vec2, Visuals,
};
use settings::{AppearancePrefs, ThemeMode};
use std::sync::{Arc, OnceLock};
use theme::{BaseTheme, Palette, Rgba8, ThemeSpec, eye_comfort_active};

/// Maximum animation duration (seconds) allowed across the UI (`<= 150 ms`).
pub const MAX_ANIMATION_SECS: f32 = 0.12;

/// Converts [`theme::Rgba8`] into [`egui::Color32`] with zero allocations.
#[allow(clippy::inline_always)]
#[inline(always)]
#[must_use]
pub fn rgba(c: Rgba8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r, c.g, c.b, c.a)
}

#[allow(clippy::inline_always)]
#[inline(always)]
fn sanitize_ppp(pixels_per_point: f32) -> f32 {
    if pixels_per_point.is_finite() {
        pixels_per_point.clamp(0.5, 16.0)
    } else {
        1.0
    }
}

/// Snaps a logical coordinate to the nearest physical pixel center for crisp 1-px lines at any DPI.
#[allow(clippy::inline_always, clippy::float_cmp)]
#[inline(always)]
#[must_use]
pub fn snap_px(coord: f32, pixels_per_point: f32) -> f32 {
    if !coord.is_finite() {
        return 0.0;
    }
    let ppp = sanitize_ppp(pixels_per_point);
    if ppp == 1.0 {
        coord.round()
    } else if ppp == 2.0 {
        (coord * 2.0).round() * 0.5
    } else {
        (coord * ppp).round() / ppp
    }
}

/// Snaps all four edges of `rect` to integer physical pixels at `ppp` (`pixels_per_point`)
/// so borders, text baselines, and Cyber-HUD hairlines never blur at 100%–200% DPI.
#[allow(clippy::inline_always, clippy::float_cmp)]
#[inline(always)]
#[must_use]
pub fn snap_rect_px(rect: egui::Rect, ppp: f32) -> egui::Rect {
    if !rect.is_finite() {
        return rect;
    }
    let scale = sanitize_ppp(ppp);
    if scale == 1.0 {
        let min_x = rect.min.x.round();
        let min_y = rect.min.y.round();
        let max_x = rect.max.x.round().max(min_x);
        let max_y = rect.max.y.round().max(min_y);
        return egui::Rect::from_min_max(
            egui::Pos2::new(min_x, min_y),
            egui::Pos2::new(max_x, max_y),
        );
    }
    if scale == 2.0 {
        let min_x = (rect.min.x * 2.0).round() * 0.5;
        let min_y = (rect.min.y * 2.0).round() * 0.5;
        let max_x = ((rect.max.x * 2.0).round() * 0.5).max(min_x);
        let max_y = ((rect.max.y * 2.0).round() * 0.5).max(min_y);
        return egui::Rect::from_min_max(
            egui::Pos2::new(min_x, min_y),
            egui::Pos2::new(max_x, max_y),
        );
    }
    let min_x = (rect.min.x * scale).round() / scale;
    let min_y = (rect.min.y * scale).round() / scale;
    let max_x = ((rect.max.x * scale).round() / scale).max(min_x);
    let max_y = ((rect.max.y * scale).round() / scale).max(min_y);
    egui::Rect::from_min_max(egui::Pos2::new(min_x, min_y), egui::Pos2::new(max_x, max_y))
}

#[inline]
const fn palette_is_dark(pal: &Palette) -> bool {
    (pal.panel_bg.r as u16 + pal.panel_bg.g as u16 + pal.panel_bg.b as u16) < 384
}

/// Tier 3 Cyber-HUD modal / floating dialog outer frame with crisp border & subtle elevation shadow.
pub fn cyber_dialog_frame(palette: &Palette) -> egui::Frame {
    let shadow_alpha = if palette_is_dark(palette) { 80 } else { 36 };
    egui::Frame::NONE
        .fill(rgba(palette.dialog_bg))
        .stroke(Stroke::new(1.0, rgba(palette.border)))
        .corner_radius(CornerRadius::same(6))
        .shadow(egui::Shadow {
            offset: [0, 6],
            blur: 16,
            spread: 0,
            color: Color32::from_black_alpha(shadow_alpha),
        })
        .inner_margin(Margin::ZERO)
}

/// Derives a warm-filtered peak highlight RGB from `egui::Visuals` without bypassing `EyeComfort`.
///
/// On standard Dark (`text_primary.r <= text_primary.b`), returns pure white so the W18 Dark
/// Cyber-HUD look stays unchanged byte for byte. On warm `EyeComfort` Dark and all light surfaces,
/// scales the warm-filtered surface/ink token to peak luminance preserving its R:G:B temperature.
#[inline]
#[must_use]
#[allow(clippy::cast_possible_truncation)]
pub fn warm_highlight_rgb(v: &egui::Visuals, is_dark: bool) -> Color32 {
    let src = if is_dark {
        let txt = v.override_text_color.unwrap_or_else(|| v.text_color());
        if txt.r() <= txt.b() {
            return Color32::WHITE;
        }
        txt
    } else {
        v.window_fill
    };
    let max_ch = src.r().max(src.g()).max(src.b());
    if max_ch == 0 {
        return Color32::WHITE;
    }
    let scale =
        |c: u8| -> u8 { ((u16::from(c) * 255 + u16::from(max_ch) / 2) / u16::from(max_ch)) as u8 };
    Color32::from_rgb(scale(src.r()), scale(src.g()), scale(src.b()))
}

/// Tier 2 Cyber-HUD grouped card / raised toolbar section frame.
pub fn cyber_card_frame(palette: &Palette) -> egui::Frame {
    let shadow_alpha = if palette_is_dark(palette) { 40 } else { 16 };
    egui::Frame::NONE
        .fill(rgba(palette.elevated_card_bg))
        .stroke(Stroke::new(1.0, rgba(palette.border)))
        .corner_radius(CornerRadius::same(4))
        .shadow(egui::Shadow {
            offset: [0, 1],
            blur: 4,
            spread: 0,
            color: Color32::from_black_alpha(shadow_alpha),
        })
        .inner_margin(Margin::symmetric(10, 8))
}

/// Tier 0 Cyber-HUD recessed list / preview / input well frame.
pub fn cyber_well_frame(palette: &Palette) -> egui::Frame {
    egui::Frame::NONE
        .fill(rgba(palette.grid_bg))
        .stroke(Stroke::new(1.0, rgba(palette.border)))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::same(6))
}

#[inline]
fn scale_rgba_alpha(c: Rgba8, num: u16, den: u16) -> Color32 {
    #[allow(clippy::cast_possible_truncation)]
    let a = ((u16::from(c.a) * num) / den).min(255) as u8;
    Color32::from_rgba_unmultiplied(c.r, c.g, c.b, a)
}

/// Appends snapped Tier 0..3 top/bottom axis-aligned elevation edges into `out` (`0` painter locks).
#[inline]
pub fn push_cyber_elevation_edges_ppp(
    out: &mut Vec<egui::Shape>,
    rect: egui::Rect,
    ppp: f32,
    palette: &Palette,
    tier: u8,
    rounding: f32,
) {
    if !rect.is_finite() || rect.width() <= 2.0 || rect.height() <= 2.0 {
        return;
    }
    let ppp = sanitize_ppp(ppp);
    let r = snap_rect_px(rect, ppp);
    let one_px = 1.0 / ppp;
    let half = one_px * 0.5;
    let safe_round = if rounding.is_finite() {
        rounding.clamp(0.0, 12.0)
    } else {
        0.0
    };
    let x_pad = (safe_round * 0.45).max(one_px);
    let x0 = r.min.x + x_pad;
    let x1 = r.max.x - x_pad;
    if x1 <= x0 {
        return;
    }
    let top_y = snap_px(r.min.y + one_px, ppp) + half;
    let bot_y = snap_px(r.max.y - one_px * 2.0, ppp) + half;
    if bot_y <= top_y {
        return;
    }

    let (top_col, bot_col) = match tier {
        0 => (
            rgba(palette.well_inner_shadow),
            scale_rgba_alpha(palette.elevated_top_highlight, 1, 2),
        ),
        1 => (
            scale_rgba_alpha(palette.elevated_top_highlight, 1, 3),
            scale_rgba_alpha(palette.well_inner_shadow, 1, 3),
        ),
        2 => (
            rgba(palette.elevated_top_highlight),
            scale_rgba_alpha(palette.well_inner_shadow, 3, 4),
        ),
        _ => (
            rgba(palette.elevated_top_highlight),
            rgba(palette.well_inner_shadow),
        ),
    };
    out.push(egui::Shape::line_segment(
        [egui::Pos2::new(x0, top_y), egui::Pos2::new(x1, top_y)],
        Stroke::new(one_px, top_col),
    ));
    out.push(egui::Shape::line_segment(
        [egui::Pos2::new(x0, bot_y), egui::Pos2::new(x1, bot_y)],
        Stroke::new(one_px, bot_col),
    ));
}

/// Paints snapped Tier 0..3 top/bottom axis-aligned elevation edges directly onto `painter`
/// using caller-supplied `ppp` (`0` context locks, `0` stack `Shape` copies).
#[inline]
pub fn paint_cyber_elevation_edges_ppp(
    painter: &egui::Painter,
    rect: egui::Rect,
    ppp: f32,
    palette: &Palette,
    tier: u8,
    rounding: f32,
) {
    if !rect.is_finite() || rect.width() <= 2.0 || rect.height() <= 2.0 {
        return;
    }
    let ppp = sanitize_ppp(ppp);
    let r = snap_rect_px(rect, ppp);
    let one_px = 1.0 / ppp;
    let half = one_px * 0.5;
    let safe_round = if rounding.is_finite() {
        rounding.clamp(0.0, 12.0)
    } else {
        0.0
    };
    let x_pad = (safe_round * 0.45).max(one_px);
    let x0 = r.min.x + x_pad;
    let x1 = r.max.x - x_pad;
    if x1 <= x0 {
        return;
    }
    let top_y = snap_px(r.min.y + one_px, ppp) + half;
    let bot_y = snap_px(r.max.y - one_px * 2.0, ppp) + half;
    if bot_y <= top_y {
        return;
    }

    let (top_col, bot_col) = match tier {
        0 => (
            rgba(palette.well_inner_shadow),
            scale_rgba_alpha(palette.elevated_top_highlight, 1, 2),
        ),
        1 => (
            scale_rgba_alpha(palette.elevated_top_highlight, 1, 3),
            scale_rgba_alpha(palette.well_inner_shadow, 1, 3),
        ),
        2 => (
            rgba(palette.elevated_top_highlight),
            scale_rgba_alpha(palette.well_inner_shadow, 3, 4),
        ),
        _ => (
            rgba(palette.elevated_top_highlight),
            rgba(palette.well_inner_shadow),
        ),
    };
    painter.extend([
        egui::Shape::line_segment(
            [egui::Pos2::new(x0, top_y), egui::Pos2::new(x1, top_y)],
            Stroke::new(one_px, top_col),
        ),
        egui::Shape::line_segment(
            [egui::Pos2::new(x0, bot_y), egui::Pos2::new(x1, bot_y)],
            Stroke::new(one_px, bot_col),
        ),
    ]);
}

/// Appends a pre-cached Cyber-HUD section header directly into `out` when `galley` fits within
/// `raw_rect` without clipping (`0` painter locks, `0` allocs). Returns `false` if text needs
/// clipping (caller should call [`fast_paint_cyber_section_header_in_rect`]).
#[allow(clippy::too_many_arguments)]
pub fn push_cyber_section_header_in_rect(
    out: &mut Vec<egui::Shape>,
    ui: &mut egui::Ui,
    raw_rect: egui::Rect,
    ppp: f32,
    palette: &Palette,
    galley: &Arc<egui::Galley>,
    a11y: bool,
) -> bool {
    if !ui.is_rect_visible(raw_rect) {
        return true;
    }
    let ppp = sanitize_ppp(ppp);
    let one_px = 1.0 / ppp;
    let rect = snap_rect_px(raw_rect, ppp);
    let bar_top = snap_px(rect.min.y + 3.0, ppp);
    let bar_bot = snap_px(rect.max.y - 3.0, ppp);
    let bar_x = snap_px(rect.min.x + 1.0, ppp);
    let bar_rect = egui::Rect::from_min_max(
        egui::Pos2::new(bar_x, bar_top),
        egui::Pos2::new(snap_px(bar_x + 3.0, ppp), bar_bot),
    );
    let text_x = snap_px(bar_rect.max.x + 6.0, ppp);
    let max_text_w = (rect.max.x - text_x - 4.0).max(0.0);
    if galley.size().x > max_text_w {
        return false;
    }
    let text_y = snap_px(rect.center().y - galley.size().y * 0.5, ppp);
    if a11y {
        let title = galley.text();
        let label_rect = egui::Rect::from_min_size(
            egui::Pos2::new(text_x, text_y),
            Vec2::new(galley.size().x, galley.size().y),
        );
        ui.interact(
            label_rect,
            ui.scope_id().with(("cyber_section_header", title)),
            egui::Sense::hover(),
        )
        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, title));
    }
    let accent_col = rgba(palette.cyber_header_accent);
    out.push(egui::Shape::rect_filled(
        bar_rect,
        CornerRadius::ZERO,
        accent_col,
    ));
    out.push(egui::Shape::galley(
        egui::Pos2::new(text_x, text_y),
        Arc::clone(galley),
        rgba(palette.text_primary),
    ));
    let rule_x0 = snap_px(text_x + galley.size().x + 8.0, ppp);
    let rule_x1 = rect.max.x - 1.0;
    if rule_x1 > rule_x0 + 4.0 {
        let rule_y = snap_px(rect.center().y - one_px * 0.5, ppp);
        let lead_x = (rule_x0 + 14.0).min(rule_x1);
        out.push(egui::Shape::rect_filled(
            egui::Rect::from_min_max(
                egui::Pos2::new(rule_x0, rule_y),
                egui::Pos2::new(lead_x, rule_y + one_px * 1.25),
            ),
            CornerRadius::ZERO,
            accent_col,
        ));
        if rule_x1 > lead_x {
            out.push(egui::Shape::rect_filled(
                egui::Rect::from_min_max(
                    egui::Pos2::new(lead_x, rule_y),
                    egui::Pos2::new(rule_x1, rule_y + one_px),
                ),
                CornerRadius::ZERO,
                rgba(palette.border),
            ));
        }
    }
    true
}

/// Paints crisp `1 px` physical-pixel elevation rim highlights/shadows inside `rect` for
/// elevation `tier` (`0`: recessed well top inner shadow + bottom catch-light; `1`: subtle
/// neutral edge; `2`: raised card/toolbar top glass highlight + bottom shadow; `3+`: Tier 3
/// modal/HUD top glass edge + bottom shadow).
pub fn paint_cyber_elevation_edges(
    painter: &egui::Painter,
    rect: egui::Rect,
    palette: &Palette,
    tier: u8,
    rounding: f32,
) {
    let ppp = painter.ctx().pixels_per_point();
    paint_cyber_elevation_edges_ppp(painter, rect, ppp, palette, tier, rounding);
}

/// Paints a pre-cached Cyber-HUD section header directly inside `raw_rect` (`0` child `Ui`,
/// `0` stack `[Shape; N]` array clones, `0` context locks).
#[allow(clippy::too_many_arguments)]
pub fn fast_paint_cyber_section_header_in_rect(
    ui: &mut egui::Ui,
    raw_rect: egui::Rect,
    ppp: f32,
    palette: &Palette,
    galley: &Arc<egui::Galley>,
    a11y: bool,
) {
    if !ui.is_rect_visible(raw_rect) {
        return;
    }
    let ppp = sanitize_ppp(ppp);
    let one_px = 1.0 / ppp;
    let rect = snap_rect_px(raw_rect, ppp);
    let painter = ui.painter();

    let accent_col = rgba(palette.cyber_header_accent);
    let bar_top = snap_px(rect.min.y + 3.0, ppp);
    let bar_bot = snap_px(rect.max.y - 3.0, ppp);
    let bar_x = snap_px(rect.min.x + 1.0, ppp);
    let bar_rect = egui::Rect::from_min_max(
        egui::Pos2::new(bar_x, bar_top),
        egui::Pos2::new(snap_px(bar_x + 3.0, ppp), bar_bot),
    );

    let text_x = snap_px(bar_rect.max.x + 6.0, ppp);
    let text_y = snap_px(rect.center().y - galley.size().y * 0.5, ppp);
    let max_text_w = (rect.max.x - text_x - 4.0).max(0.0);

    if a11y {
        let title = galley.text();
        let label_rect = egui::Rect::from_min_size(
            egui::Pos2::new(text_x, text_y),
            Vec2::new(galley.size().x.min(max_text_w), galley.size().y),
        );
        ui.interact(
            label_rect,
            ui.scope_id().with(("cyber_section_header", title)),
            egui::Sense::hover(),
        )
        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, title));
    }

    painter.rect_filled(bar_rect, CornerRadius::ZERO, accent_col);
    if galley.size().x <= max_text_w {
        painter.galley(
            egui::Pos2::new(text_x, text_y),
            Arc::clone(galley),
            rgba(palette.text_primary),
        );
    } else {
        let text_clip = egui::Rect::from_min_max(
            egui::Pos2::new(text_x, rect.min.y),
            egui::Pos2::new(text_x + max_text_w, rect.max.y),
        );
        painter
            .with_clip_rect(painter.clip_rect().intersect(text_clip))
            .galley(
                egui::Pos2::new(text_x, text_y),
                Arc::clone(galley),
                rgba(palette.text_primary),
            );
    }

    let rule_x0 = snap_px(text_x + galley.size().x + 8.0, ppp);
    let rule_x1 = rect.max.x - 1.0;
    if rule_x1 > rule_x0 + 4.0 {
        let rule_y = snap_px(rect.center().y - one_px * 0.5, ppp);
        let lead_x = (rule_x0 + 14.0).min(rule_x1);
        painter.rect_filled(
            egui::Rect::from_min_max(
                egui::Pos2::new(rule_x0, rule_y),
                egui::Pos2::new(lead_x, rule_y + one_px * 1.25),
            ),
            CornerRadius::ZERO,
            accent_col,
        );
        if rule_x1 > lead_x {
            painter.rect_filled(
                egui::Rect::from_min_max(
                    egui::Pos2::new(lead_x, rule_y),
                    egui::Pos2::new(rule_x1, rule_y + one_px),
                ),
                CornerRadius::ZERO,
                rgba(palette.border),
            );
        }
    }
}

fn paint_cyber_section_header_galley(
    ui: &mut egui::Ui,
    palette: &Palette,
    galley: &Arc<egui::Galley>,
    a11y: bool,
) {
    let ppp = ui.ctx().pixels_per_point();
    let text_h = galley.size().y.clamp(12.0, 28.0);
    let row_h = (text_h + 6.0).ceil();
    let min_w = (galley.size().x + 24.0).max(80.0);
    let avail_w = if ui.available_width().is_finite() {
        ui.available_width().max(min_w)
    } else {
        min_w
    };
    let (_, raw_rect) = ui.allocate_space(Vec2::new(avail_w, row_h));
    fast_paint_cyber_section_header_in_rect(ui, raw_rect, ppp, palette, galley, a11y);
}

/// Paints a compact Accel World Cyber-HUD section heading with chamfered accent bar and trailing
/// cyber rule, snapped to physical pixels (`W18-UI-01`).
pub fn paint_cyber_section_header(ui: &mut egui::Ui, palette: &Palette, title: &str) {
    let font = TextStyle::Body.resolve(ui.style());
    let text_col = rgba(palette.text_primary);
    let galley = ui.fonts_mut(|f| f.layout_no_wrap(title.to_owned(), font, text_col));
    let a11y = cfg!(debug_assertions) || ui.ctx().has_accesskit_node(egui::accesskit_root_id());
    paint_cyber_section_header_galley(ui, palette, &galley, a11y);
}

/// Zero-shaping variant of [`paint_cyber_section_header`] using a pre-cached `Arc<egui::Galley>`.
#[inline]
pub fn fast_paint_cyber_section_header(
    ui: &mut egui::Ui,
    palette: &Palette,
    title_galley: &Arc<egui::Galley>,
    a11y: bool,
) {
    paint_cyber_section_header_galley(ui, palette, title_galley, a11y);
}

/// Returns a crisp 1-physical-pixel [`Stroke`] at `pixels_per_point`.
#[inline]
#[must_use]
pub fn one_px_stroke(color: Rgba8, pixels_per_point: f32) -> Stroke {
    let ppp = sanitize_ppp(pixels_per_point);
    Stroke::new(1.0 / ppp, rgba(color))
}

/// Resolves [`AppearancePrefs`] + system polarity + current minute-of-day (`0..1440`) into a
/// concrete [`ThemeSpec`] (zero allocations).
#[allow(clippy::inline_always)]
#[inline(always)]
#[must_use]
pub const fn resolve_theme_spec(
    prefs: &AppearancePrefs,
    system_is_dark: bool,
    now_minutes: u16,
) -> ThemeSpec {
    let sys_base = if system_is_dark {
        BaseTheme::Dark
    } else {
        BaseTheme::Light
    };
    let (base, forced_eye) = match prefs.theme_mode {
        ThemeMode::System => (sys_base, false),
        ThemeMode::Light => (BaseTheme::Light, false),
        ThemeMode::Dark => (BaseTheme::Dark, false),
        ThemeMode::AquaSplash => (BaseTheme::AquaSplash, false),
        ThemeMode::EyeComfortLight => (BaseTheme::Light, true),
        ThemeMode::EyeComfortDark => (BaseTheme::Dark, true),
        ThemeMode::EyeComfortAquaSplash => (BaseTheme::AquaSplash, true),
    };
    let eye_on = forced_eye
        | (prefs.eye_comfort_schedule_enabled
            & eye_comfort_active(
                now_minutes,
                prefs.eye_comfort_from_min,
                prefs.eye_comfort_to_min,
            ));
    if eye_on {
        ThemeSpec::EyeComfort {
            base,
            strength: prefs.eye_comfort_strength,
        }
    } else {
        match base {
            BaseTheme::Light => ThemeSpec::Light,
            BaseTheme::Dark => ThemeSpec::Dark,
            BaseTheme::AquaSplash => ThemeSpec::AquaSplash,
        }
    }
}

/// Returns `true` if `spec` is a dark polarity theme.
#[inline]
#[must_use]
pub const fn is_dark_spec(spec: ThemeSpec) -> bool {
    spec.is_dark()
}

const DEFAULT_UI_SIZE: f32 = 12.0;
const DEFAULT_GRID_SIZE: f32 = 12.0;
const DEFAULT_SMALL_SIZE: f32 = 10.5;
const DEFAULT_HEADING_SIZE: f32 = 14.0;
const DEFAULT_EDIT_BOX_SIZE: f32 = 13.0;
const CTRL_ROUNDING: CornerRadius = CornerRadius::same(3);

/// Returns the configured logical font size for the subtitle grid (`12.0` default) from
/// `ui.style().text_styles` without allocating.
#[must_use]
pub fn grid_font_size(ui: &egui::Ui) -> f32 {
    for (style, font_id) in &ui.style().text_styles {
        if let TextStyle::Name(name) = style
            && name.as_ref() == GRID_FONT_FAMILY_NAME
        {
            return font_id.size;
        }
    }
    DEFAULT_GRID_SIZE
}

/// Returns the configured logical font size for the subtitle edit box (`13.0` default) from
/// `ui.style().text_styles` without allocating.
#[must_use]
pub fn edit_box_font_size(ui: &egui::Ui) -> f32 {
    for (style, font_id) in &ui.style().text_styles {
        if let TextStyle::Name(name) = style
            && name.as_ref() == EDIT_BOX_FONT_FAMILY_NAME
        {
            return font_id.size;
        }
    }
    DEFAULT_EDIT_BOX_SIZE
}

/// Branchless integer RGB blend (`num / den`, power-of-2 `den` preferred) staying in `Palette`'s
/// colour space (so Eye Comfort warmth and Aqua Splash accents are never polluted by raw blue).
#[inline]
#[allow(clippy::cast_possible_truncation)]
const fn mix_rgb_color(a: Rgba8, b: Rgba8, num: u16, den: u16) -> Color32 {
    let inv = den - num;
    Color32::from_rgb(
        ((a.r as u16 * inv + b.r as u16 * num) / den) as u8,
        ((a.g as u16 * inv + b.g as u16 * num) / den) as u8,
        ((a.b as u16 * inv + b.b as u16 * num) / den) as u8,
    )
}

/// Power-of-two shift variant of [`mix_rgb_color`] (`num / (1 << shift)`).
#[inline]
#[allow(clippy::cast_possible_truncation)]
const fn mix_rgb_color_shift(a: Rgba8, b: Rgba8, num: u16, shift: u8) -> Color32 {
    let inv = (1u16 << shift) - num;
    Color32::from_rgb(
        ((a.r as u16 * inv + b.r as u16 * num) >> shift) as u8,
        ((a.g as u16 * inv + b.g as u16 * num) >> shift) as u8,
        ((a.b as u16 * inv + b.b as u16 * num) >> shift) as u8,
    )
}

#[allow(clippy::inline_always)]
#[inline(always)]
fn apply_palette_to_visuals(v: &mut Visuals, pal: &Palette) {
    let focus_col = rgba(pal.focus_ring);
    let text_primary_col = rgba(pal.text_primary);
    let border_stroke = Stroke::new(1.0, rgba(pal.border));
    // W22: idle interactive controls (text fields, check boxes, buttons, combo boxes) are
    // outlined with the >= 3:1 `control_border` (WCAG 2.2 SC 1.4.11); `border` stays the soft
    // separator for frames and `noninteractive` widgets.
    let control_stroke = Stroke::new(1.0, rgba(pal.control_border));
    let focus_stroke = Stroke::new(1.0, focus_col);
    let active_stroke = Stroke::new(1.2, focus_col);
    let text_primary_stroke = Stroke::new(1.0, text_primary_col);
    let selection_text_stroke = Stroke::new(1.0, rgba(pal.selection_text));
    let rounding = CornerRadius::same(2);

    let panel_bg = rgba(pal.panel_bg);
    let toolbar_bg = rgba(pal.toolbar_bg);
    let selection_bg = rgba(pal.selection_bg);
    let menu_bg = rgba(pal.menu_bg);

    v.panel_fill = panel_bg;
    v.window_fill = rgba(pal.dialog_bg);
    v.faint_bg_color = rgba(pal.grid_zebra_bg);
    v.extreme_bg_color = rgba(pal.grid_bg);
    v.code.bg_color = panel_bg;
    v.hyperlink_color = focus_col;
    v.window_stroke = border_stroke;
    v.window_corner_radius = CTRL_ROUNDING;
    v.menu_corner_radius = rounding;
    v.warn_fg_color = rgba(pal.warning);
    v.error_fg_color = rgba(pal.error);
    v.override_text_color = Some(text_primary_col);
    // W22 (baseline D10 / D14): egui's default "weak" text (placeholders, `.weak()` labels,
    // Hotkeys Context / Default columns) is the body colour at 60 % alpha (3.4-3.7:1, and 1.7:1
    // on the Aqua selection). Use the opaque `text_secondary` token (>= 4.5:1 on every surface,
    // the selection fill and the hover fill).
    v.weak_text_color = Some(rgba(pal.text_secondary));

    v.selection = Selection {
        bg_fill: selection_bg,
        stroke: selection_text_stroke,
    };

    v.text_cursor.stroke = Stroke::new(1.5, focus_col);
    v.text_cursor.preview = false;
    v.text_cursor.blink = false; // Caret blink OFF by default per UI spec
    v.slider_trailing_fill = true;

    let inactive_fill = mix_rgb_color_shift(pal.grid_bg, pal.panel_bg, 1, 1);
    let rail_fill = mix_rgb_color_shift(pal.panel_bg, pal.border, 1, 1);
    let hovered_fill = mix_rgb_color_shift(pal.hover, pal.selection_bg, 1, 2);
    // W22: the pressed fill leans a quarter of the way to the accent; the old hover/selection 3/8
    // blend sat within dE 0.8-2.9 of the hover fill (pressed state invisible, Aqua worst).
    let active_fill = mix_rgb_color_shift(pal.hover, pal.focus_ring, 1, 2);

    let inactive_ctrl = WidgetVisuals {
        bg_fill: rail_fill,
        weak_bg_fill: inactive_fill,
        bg_stroke: control_stroke,
        corner_radius: CTRL_ROUNDING,
        fg_stroke: text_primary_stroke,
        expansion: 0.0,
    };
    let hovered_ctrl = WidgetVisuals {
        bg_fill: hovered_fill,
        weak_bg_fill: hovered_fill,
        bg_stroke: focus_stroke,
        corner_radius: CTRL_ROUNDING,
        fg_stroke: text_primary_stroke,
        expansion: 0.0,
    };
    let active_ctrl = WidgetVisuals {
        bg_fill: active_fill,
        weak_bg_fill: active_fill,
        bg_stroke: active_stroke,
        corner_radius: CTRL_ROUNDING,
        fg_stroke: text_primary_stroke,
        expansion: 0.0,
    };

    v.widgets = Widgets {
        noninteractive: WidgetVisuals {
            bg_fill: panel_bg,
            weak_bg_fill: toolbar_bg,
            bg_stroke: border_stroke,
            corner_radius: rounding,
            fg_stroke: text_primary_stroke,
            expansion: 0.0,
        },
        inactive: inactive_ctrl,
        hovered: hovered_ctrl,
        active: active_ctrl,
        open: WidgetVisuals {
            bg_fill: menu_bg,
            weak_bg_fill: menu_bg,
            bg_stroke: focus_stroke,
            corner_radius: CTRL_ROUNDING,
            fg_stroke: text_primary_stroke,
            expansion: 0.0,
        },
    };
}

fn init_base_style(dark: bool) -> Style {
    let mut style = Style {
        visuals: if dark {
            Visuals::dark()
        } else {
            Visuals::light()
        },
        animation_time: MAX_ANIMATION_SECS,
        ..Style::default()
    };

    // Classic Aegisub 3.2.2 compact spacing & density.
    style.spacing.item_spacing = Vec2::new(3.0, 2.0);
    style.spacing.button_padding = Vec2::new(4.0, 1.5);
    style.spacing.window_margin = Margin::same(6);
    style.spacing.menu_margin = Margin::same(4);
    style.spacing.indent = 12.0;
    style.spacing.interact_size = Vec2::new(24.0, 17.0);
    style.spacing.scroll.bar_width = 10.0;

    // W18-UI-07: Instant 0 ms tooltips on toolbar/panel hover without requiring stationary wait.
    style.interaction.tooltip_delay = 0.0;
    style.interaction.show_tooltips_only_when_still = false;

    for (text_style, font_id) in &mut style.text_styles {
        match text_style {
            TextStyle::Body | TextStyle::Button => {
                *font_id = FontId::proportional(DEFAULT_UI_SIZE);
            }
            TextStyle::Small => {
                *font_id = FontId::proportional(DEFAULT_SMALL_SIZE);
            }
            TextStyle::Heading => {
                *font_id = FontId::proportional(DEFAULT_HEADING_SIZE);
            }
            TextStyle::Monospace => {
                *font_id = FontId::monospace(DEFAULT_EDIT_BOX_SIZE);
            }
            TextStyle::Name(_) => {}
        }
    }

    style
}

fn base_style_template(dark: bool) -> &'static Style {
    static DARK: OnceLock<Style> = OnceLock::new();
    static LIGHT: OnceLock<Style> = OnceLock::new();
    if dark {
        DARK.get_or_init(|| init_base_style(true))
    } else {
        LIGHT.get_or_init(|| init_base_style(false))
    }
}

#[cold]
#[inline(never)]
fn clone_custom_text_styles(
    base_styles: &std::collections::BTreeMap<TextStyle, FontId>,
    fonts: &FontConfig,
) -> std::collections::BTreeMap<TextStyle, FontId> {
    let mut text_styles = base_styles.clone();
    for (text_style, font_id) in &mut text_styles {
        match text_style {
            TextStyle::Body | TextStyle::Button => {
                *font_id = FontId::proportional(fonts.ui_size);
            }
            TextStyle::Small => {
                *font_id = FontId::proportional(fonts.small_size);
            }
            TextStyle::Heading => {
                *font_id = FontId::proportional(fonts.heading_size);
            }
            TextStyle::Monospace => {
                *font_id = FontId::monospace(fonts.edit_box_size);
            }
            TextStyle::Name(_) => {}
        }
    }
    if fonts.grid_size.to_bits() != DEFAULT_GRID_SIZE.to_bits() {
        let fam: Arc<str> = Arc::from(GRID_FONT_FAMILY_NAME);
        text_styles.insert(
            TextStyle::Name(Arc::clone(&fam)),
            FontId::new(fonts.grid_size, FontFamily::Name(fam)),
        );
    }
    if fonts.edit_box_size.to_bits() != DEFAULT_EDIT_BOX_SIZE.to_bits() {
        let fam: Arc<str> = Arc::from(EDIT_BOX_FONT_FAMILY_NAME);
        text_styles.insert(
            TextStyle::Name(Arc::clone(&fam)),
            FontId::new(fonts.edit_box_size, FontFamily::Name(fam)),
        );
    }
    text_styles
}

/// Maps [`Palette`] + [`FontConfig`] into a full [`egui::Style`] matching Aegisub 3.2.2 density.
#[must_use]
pub fn build_style(pal: &Palette, dark: bool, fonts: &FontConfig) -> Style {
    let base = base_style_template(dark);
    let custom_bits = (fonts.ui_size.to_bits() ^ DEFAULT_UI_SIZE.to_bits())
        | (fonts.grid_size.to_bits() ^ DEFAULT_GRID_SIZE.to_bits())
        | (fonts.small_size.to_bits() ^ DEFAULT_SMALL_SIZE.to_bits())
        | (fonts.heading_size.to_bits() ^ DEFAULT_HEADING_SIZE.to_bits())
        | (fonts.edit_box_size.to_bits() ^ DEFAULT_EDIT_BOX_SIZE.to_bits());
    let text_styles = if custom_bits == 0 {
        base.text_styles.clone()
    } else {
        clone_custom_text_styles(&base.text_styles, fonts)
    };

    let mut style = Style {
        override_text_style: None,
        override_font_id: None,
        override_text_valign: None,
        text_styles,
        drag_value_text_style: TextStyle::Button,
        number_formatter: base.number_formatter.clone(),
        wrap_mode: None,
        spacing: base.spacing.clone(),
        interaction: base.interaction.clone(),
        visuals: base.visuals.clone(),
        animation_time: MAX_ANIMATION_SECS,
        ..*base
    };
    apply_palette_to_visuals(&mut style.visuals, pal);
    style
}

/// Live theme state controller caching the resolved [`ThemeSpec`] and [`Palette`] so egui style
/// is only re-applied when the spec or font sizes actually change.
#[derive(Debug, Clone)]
pub struct ThemeController {
    spec: ThemeSpec,
    palette: Palette,
    fonts: FontConfig,
    revision: u64,
}

impl Default for ThemeController {
    fn default() -> Self {
        Self::new(ThemeSpec::Light, FontConfig::default())
    }
}

impl ThemeController {
    /// Creates a new controller initialized to `spec`.
    #[must_use]
    pub fn new(spec: ThemeSpec, fonts: FontConfig) -> Self {
        let palette = theme::palette(spec);
        Self {
            spec,
            palette,
            fonts,
            revision: 1,
        }
    }

    #[inline]
    #[must_use]
    pub const fn spec(&self) -> ThemeSpec {
        self.spec
    }

    #[inline]
    #[must_use]
    pub const fn palette(&self) -> &Palette {
        &self.palette
    }

    #[inline]
    #[must_use]
    pub const fn fonts(&self) -> &FontConfig {
        &self.fonts
    }

    #[inline]
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Updates the theme specification if changed, recomputing the palette. Returns `true` if
    /// the palette changed.
    pub fn set_spec(&mut self, spec: ThemeSpec) -> bool {
        if self.spec == spec {
            return false;
        }
        self.spec = spec;
        self.palette = theme::palette(spec);
        self.revision += 1;
        true
    }

    /// Updates the font configuration if changed. Returns `true` if the config changed.
    pub fn set_fonts(&mut self, fonts: FontConfig) -> bool {
        if self.fonts == fonts {
            return false;
        }
        self.fonts = fonts;
        self.revision += 1;
        true
    }

    /// Evaluates [`AppearancePrefs`] + system polarity + time of day, updating live if needed.
    pub fn sync_from_prefs(
        &mut self,
        prefs: &AppearancePrefs,
        system_is_dark: bool,
        now_minutes: u16,
    ) -> bool {
        let next = resolve_theme_spec(prefs, system_is_dark, now_minutes);
        self.set_spec(next)
    }

    /// Applies the current theme style to `ctx` and switches bundled `HLouis Sans` font polarity
    /// (`Light` vs `Dark`) with zero disk I/O whenever theme polarity changed.
    pub fn apply_style(&self, ctx: &egui::Context) {
        let dark = is_dark_spec(self.spec);
        let style = build_style(&self.palette, dark, &self.fonts);
        ctx.set_global_style(style);
        let _ = sync_ctx_font_polarity(ctx, dark);
    }

    /// Alias for [`Self::apply_style`], applying palette visuals and polarity-matched UI fonts.
    pub fn apply(&self, ctx: &egui::Context) {
        self.apply_style(ctx);
    }

    /// Installs polarity-matched fonts into `ctx` (call once at startup or when font config changes).
    pub fn install_fonts(&self, ctx: &egui::Context) {
        install_font_definitions(
            ctx,
            build_font_definitions_for_polarity(&self.fonts, is_dark_spec(self.spec)),
        );
    }

    /// Installs bundled dual-weight `HLouis Sans` and `HLouis Mono` synchronously for instant
    /// Frame-1 rendering and loads optional disk fallback fonts on a background thread.
    #[must_use]
    pub fn install_fast_startup_fonts(
        &self,
        ctx: &egui::Context,
    ) -> std::sync::mpsc::Receiver<FontDefinitions> {
        let dark = is_dark_spec(self.spec);
        install_font_definitions(ctx, build_fast_font_definitions_for_polarity(dark));
        spawn_background_font_loader_for_polarity(self.fonts.clone(), dark)
    }

    /// Applies background-loaded [`FontDefinitions`] to `ctx`, aligning the bundled `HLouis Sans`
    /// weight to the controller's current polarity (in case the theme changed while loading) and
    /// preserving any custom Grid / `EditBox` font overrides.
    pub fn apply_received_fonts(&self, ctx: &egui::Context, defs: FontDefinitions) {
        apply_background_font_definitions(ctx, defs, is_dark_spec(self.spec));
    }
}

/// Renders a representative sample panel showing surfaces, buttons, grid rows, CPS badges, and
/// syntax-coloured text for visual inspection and snapshot testing.
pub fn show_theme_sample_panel(ui: &mut egui::Ui, pal: &Palette) {
    ui.vertical(|ui| {
        ui.heading("HLouis Sub Edit — Theme Preview");
        ui.horizontal(|ui| {
            let _ = ui.button("Open");
            let _ = ui.button("Save");
            let _ = ui.selectable_label(true, "Active Tool");
            ui.colored_label(rgba(pal.grid_cps_ok), "CPS 14");
            ui.colored_label(rgba(pal.grid_cps_warn), "CPS 21");
            ui.colored_label(rgba(pal.grid_cps_error), "CPS 29");
        });
        ui.separator();
        ui.horizontal(|ui| {
            ui.colored_label(rgba(pal.syntax_brace), "{");
            ui.colored_label(rgba(pal.syntax_tag_name), r"\pos");
            ui.colored_label(rgba(pal.syntax_tag_value), "(960,540)");
            ui.colored_label(rgba(pal.syntax_brace), "}");
            ui.colored_label(rgba(pal.syntax_plain), "Xin chào thế giới");
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::Harness;

    #[test]
    fn renders_sample_panel_in_light_dark_and_eye_comfort() {
        let specs = [
            ThemeSpec::Light,
            ThemeSpec::Dark,
            ThemeSpec::AquaSplash,
            ThemeSpec::EyeComfort {
                base: BaseTheme::Dark,
                strength: 60,
            },
            ThemeSpec::EyeComfort {
                base: BaseTheme::Light,
                strength: 50,
            },
            ThemeSpec::EyeComfort {
                base: BaseTheme::AquaSplash,
                strength: 60,
            },
        ];

        for spec in specs {
            let ctrl = ThemeController::new(spec, FontConfig::default());
            let pal = ctrl.palette().clone();
            let style = build_style(&pal, is_dark_spec(spec), ctrl.fonts());
            assert!(!style.visuals.text_cursor.blink);
            assert!(style.animation_time <= 0.15);
            assert_eq!(style.visuals.hyperlink_color, rgba(pal.focus_ring));
            assert_eq!(
                style.text_styles.get(&TextStyle::Body),
                Some(&FontId::proportional(ctrl.fonts().ui_size))
            );
            assert_eq!(
                style.text_styles.get(&TextStyle::Monospace),
                Some(&FontId::monospace(ctrl.fonts().edit_box_size))
            );

            let fonts_defs = build_font_definitions(ctrl.fonts());
            let mut inited = false;
            let expected_grid = ctrl.fonts().grid_size;
            let expected_edit = ctrl.fonts().edit_box_size;
            let mut harness = Harness::new_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts_defs.clone());
                    ui.ctx().set_global_style(style.clone());
                    inited = true;
                }
                assert!((grid_font_size(ui) - expected_grid).abs() < 1e-4);
                assert!((edit_box_font_size(ui) - expected_edit).abs() < 1e-4);
                show_theme_sample_panel(ui, &pal);
            });
            harness.run();
        }
    }

    #[test]
    fn build_style_propagates_custom_grid_and_edit_box_font_sizes() {
        let fonts = FontConfig {
            grid_size: 16.5,
            edit_box_size: 18.0,
            ..FontConfig::default()
        };
        let pal = theme::palette(ThemeSpec::Light);
        let style = build_style(&pal, false, &fonts);
        let got_grid = std::rc::Rc::new(std::cell::Cell::new(0.0_f32));
        let got_edit = std::rc::Rc::new(std::cell::Cell::new(0.0_f32));
        let got_grid_ui = std::rc::Rc::clone(&got_grid);
        let got_edit_ui = std::rc::Rc::clone(&got_edit);
        let mut h = Harness::new_ui(move |ui| {
            ui.ctx().set_global_style(style.clone());
            got_grid_ui.set(grid_font_size(ui));
            got_edit_ui.set(edit_box_font_size(ui));
        });
        h.run();
        assert!((got_grid.get() - 16.5).abs() < 1e-4);
        assert!((got_edit.get() - 18.0).abs() < 1e-4);
    }

    #[test]
    fn build_style_preserves_base_template_and_handles_translucent_palette_tokens() {
        let fonts = FontConfig::default();
        for spec in [
            ThemeSpec::Light,
            ThemeSpec::Dark,
            ThemeSpec::AquaSplash,
            ThemeSpec::EyeComfort {
                base: BaseTheme::Dark,
                strength: 65,
            },
        ] {
            let dark = is_dark_spec(spec);
            let mut pal = theme::palette(spec);
            let base = base_style_template(dark);
            let style = build_style(&pal, dark, &fonts);
            assert_eq!(style.visuals.dark_mode, dark);
            assert_eq!(style.spacing, base.spacing);
            assert_eq!(style.interaction, base.interaction);
            assert_eq!(style.text_styles, base.text_styles);
            assert!((style.animation_time - MAX_ANIMATION_SECS).abs() < f32::EPSILON);
            assert!(!style.visuals.text_cursor.blink);
            assert!(!style.visuals.text_cursor.preview);
            assert_eq!(style.visuals.panel_fill, rgba(pal.panel_bg));
            assert_eq!(style.visuals.window_fill, rgba(pal.dialog_bg));
            assert_eq!(style.visuals.hyperlink_color, rgba(pal.focus_ring));

            // Exercise non-255 alpha fallback in `rgba_fast_opaque`.
            pal.selection_bg = Rgba8::rgba(100, 150, 200, 128);
            pal.warning = Rgba8::rgba(255, 180, 40, 0);
            let translucent = build_style(&pal, dark, &fonts);
            assert_eq!(
                translucent.visuals.selection.bg_fill,
                rgba(Rgba8::rgba(100, 150, 200, 128))
            );
            assert_eq!(translucent.visuals.warn_fg_color, Color32::TRANSPARENT);
        }
    }

    #[test]
    fn titled_group_box_renders_in_light_dark_and_eye_comfort() {
        for spec in [
            ThemeSpec::Light,
            ThemeSpec::Dark,
            ThemeSpec::AquaSplash,
            ThemeSpec::EyeComfort {
                base: BaseTheme::Dark,
                strength: 60,
            },
        ] {
            let ctrl = ThemeController::new(spec, FontConfig::default());
            let style = build_style(ctrl.palette(), is_dark_spec(spec), ctrl.fonts());
            let mut inited = false;
            let mut harness = Harness::new_ui(move |ui| {
                if !inited {
                    ui.ctx().set_global_style(style.clone());
                    inited = true;
                }
                let inner_val = titled_group_box(ui, "Group Title", |ui| {
                    ui.label("Inside group");
                    42usize
                });
                assert_eq!(inner_val, 42);
            });
            harness.run();
        }
    }

    #[test]
    fn bundled_hlouis_fonts_are_primary_proportional_and_mono() {
        use egui::FontFamily;

        // All bundled font payloads must be non-empty TrueType SFNT files (0x00010000).
        assert!(BUNDLED_UI_LIGHT_FONT_BYTES.starts_with(&[0x00, 0x01, 0x00, 0x00]));
        assert!(BUNDLED_UI_DARK_FONT_BYTES.starts_with(&[0x00, 0x01, 0x00, 0x00]));
        assert!(BUNDLED_MONO_FONT_BYTES.starts_with(&[0x00, 0x01, 0x00, 0x00]));

        let defs = build_font_definitions(&FontConfig::default());
        assert!(defs.font_data.contains_key(BUNDLED_UI_LIGHT_FONT_NAME));
        assert!(defs.font_data.contains_key(BUNDLED_UI_DARK_FONT_NAME));
        assert!(defs.font_data.contains_key(BUNDLED_MONO_FONT_NAME));
        assert!(
            !defs.font_data.contains_key("hlouis_cjk_vi_p"),
            "fallback font must not be loaded twice"
        );
        let prop = defs
            .families
            .get(&FontFamily::Proportional)
            .expect("proportional family");
        assert_eq!(
            prop.first().map(String::as_str),
            Some(BUNDLED_UI_LIGHT_FONT_NAME)
        );
        let mono = defs
            .families
            .get(&FontFamily::Monospace)
            .expect("monospace family");
        assert_eq!(
            mono.first().map(String::as_str),
            Some(BUNDLED_MONO_FONT_NAME)
        );
        assert!(mono.iter().any(|name| name == BUNDLED_UI_LIGHT_FONT_NAME));

        // Verify egui actually parses and shapes both custom TTFs (ASCII, timecodes, Vietnamese).
        let ctx = egui::Context::default();
        ctx.set_fonts(defs);
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.fonts_mut(|f| {
                let g_sans = f.layout_no_wrap(
                    "0:01:50.50 Xin chào thế giới".to_owned(),
                    FontId::proportional(12.0),
                    Color32::WHITE,
                );
                assert!(g_sans.rect.width() > 10.0);
                let g_mono = f.layout_no_wrap(
                    "{\\pos(960,540)}0:00:01.00".to_owned(),
                    FontId::monospace(13.0),
                    Color32::WHITE,
                );
                assert!(g_mono.rect.width() > 10.0);
            });
        });
        out.textures_delta.clear();
    }

    #[test]
    fn w16_dual_weight_fonts_switch_between_light_and_dark_with_matching_line_height() {
        use egui::FontFamily;

        let prop_head = |ctx: &egui::Context| -> Option<String> {
            ctx.fonts(|f| {
                f.definitions()
                    .families
                    .get(&FontFamily::Proportional)
                    .and_then(|v| v.first())
                    .cloned()
            })
        };
        let measure_height = |ctx: &egui::Context| -> f32 {
            let mut h = 0.0_f32;
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                h = ui.fonts_mut(|f| {
                    f.layout_no_wrap(
                        "0:01:50.38 Tiếng Việt".to_owned(),
                        FontId::proportional(12.0),
                        Color32::WHITE,
                    )
                    .rect
                    .height()
                });
            });
            out.textures_delta.clear();
            h
        };

        let empty_cfg = FontConfig {
            proportional_paths: Vec::new(),
            monospace_paths: Vec::new(),
            fallback_paths: Vec::new(),
            ..FontConfig::default()
        };

        // Polarity predicate matches Light/AquaSplash/EyeComfort{Light,Aqua} vs Dark/EyeComfort{Dark}.
        assert!(!is_dark_spec(ThemeSpec::Light));
        assert!(!is_dark_spec(ThemeSpec::AquaSplash));
        assert!(!is_dark_spec(ThemeSpec::EyeComfort {
            base: BaseTheme::Light,
            strength: 50,
        }));
        assert!(!is_dark_spec(ThemeSpec::EyeComfort {
            base: BaseTheme::AquaSplash,
            strength: 50,
        }));
        assert!(is_dark_spec(ThemeSpec::Dark));
        assert!(is_dark_spec(ThemeSpec::EyeComfort {
            base: BaseTheme::Dark,
            strength: 50,
        }));

        // Start in Light theme -> Proportional[0] == "hlouis_sans_light".
        let mut ctrl = ThemeController::new(ThemeSpec::Light, empty_cfg);
        let ctx = egui::Context::default();
        let rx = ctrl.install_fast_startup_fonts(&ctx);
        let light_height = measure_height(&ctx);
        assert_eq!(prop_head(&ctx).as_deref(), Some(BUNDLED_UI_LIGHT_FONT_NAME));

        // Live switch to Dark -> apply() swaps Proportional[0] to "hlouis_sans_dark" with zero disk I/O.
        assert!(ctrl.set_spec(ThemeSpec::Dark));
        ctrl.apply(&ctx);
        let dark_height = measure_height(&ctx);
        assert_eq!(prop_head(&ctx).as_deref(), Some(BUNDLED_UI_DARK_FONT_NAME));
        assert!(
            (light_height - dark_height).abs() < 0.01,
            "HLouisSans-Light and HLouisSans-Regular must have identical line height: light={light_height}, dark={dark_height}"
        );

        // Async background font arrival after switching to Dark must stay aligned to Dark!
        let bg_defs = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("bg fonts");
        ctrl.apply_received_fonts(&ctx, bg_defs);
        let _ = measure_height(&ctx);
        assert_eq!(prop_head(&ctx).as_deref(), Some(BUNDLED_UI_DARK_FONT_NAME));

        // Switch to AquaSplash -> back to Light weight.
        assert!(ctrl.set_spec(ThemeSpec::AquaSplash));
        ctrl.apply_style(&ctx);
        let _ = measure_height(&ctx);
        assert_eq!(prop_head(&ctx).as_deref(), Some(BUNDLED_UI_LIGHT_FONT_NAME));
    }

    #[test]
    fn w16_system_font_discovery_and_custom_widget_families() {
        use egui::FontFamily;
        use std::sync::Arc;

        let families = installed_system_font_families();
        assert_eq!(
            families.first().map(String::as_str),
            Some(DEFAULT_UI_FONT_NAME)
        );
        // Sorted after option 0 (case-insensitive order).
        for win in families.get(1..).unwrap_or(&[]).windows(2) {
            assert!(
                win[0].to_ascii_lowercase() <= win[1].to_ascii_lowercase(),
                "system font list not sorted: {} > {}",
                win[0],
                win[1]
            );
        }

        // Calling register_custom_font_families BEFORE first Context::run() must never panic!
        let ctx = egui::Context::default();
        install_font_definitions(&ctx, build_fast_font_definitions_for_polarity(false));
        register_custom_font_families(&ctx, "", DEFAULT_UI_FONT_NAME, false);
        let mut out = ctx.run_ui(egui::RawInput::default(), |_| {});
        out.textures_delta.clear();
        let grid_fam = FontFamily::Name(Arc::from(GRID_FONT_FAMILY_NAME));
        let edit_fam = FontFamily::Name(Arc::from(EDIT_BOX_FONT_FAMILY_NAME));
        assert_eq!(
            ctx.fonts(|f| {
                f.definitions()
                    .families
                    .get(&grid_fam)
                    .and_then(|v| v.first())
                    .cloned()
            })
            .as_deref(),
            Some(BUNDLED_UI_LIGHT_FONT_NAME)
        );
        assert_eq!(
            ctx.fonts(|f| {
                f.definitions()
                    .families
                    .get(&edit_fam)
                    .and_then(|v| v.first())
                    .cloned()
            })
            .as_deref(),
            Some(BUNDLED_UI_LIGHT_FONT_NAME)
        );

        // If at least one system font is installed (e.g. Arial / Segoe UI on Windows), verify it binds
        // as primary for hlouis_grid while preserving bundled HLouis Sans as fallback behind it.
        if let Some(sys_face) = families.get(1) {
            register_custom_font_families(&ctx, sys_face, "NonExistentFaceW16", true);
            let mut out = ctx.run_ui(egui::RawInput::default(), |_| {});
            out.textures_delta.clear();
            ctx.fonts(|f| {
                let defs = f.definitions();
                let grid_list = defs.families.get(&grid_fam).expect("grid family");
                assert!(
                    grid_list
                        .first()
                        .is_some_and(|k| k.starts_with("hlouis_sys_")),
                    "expected custom system font primary, got {grid_list:?}"
                );
                assert_eq!(
                    grid_list.get(1).map(String::as_str),
                    Some(BUNDLED_UI_DARK_FONT_NAME)
                );
                // Missing font cleanly falls back to bundled dark weight.
                let edit_list = defs.families.get(&edit_fam).expect("edit family");
                assert_eq!(
                    edit_list.first().map(String::as_str),
                    Some(BUNDLED_UI_DARK_FONT_NAME)
                );
            });
        }

        // Refreshing live catalog preserves DEFAULT_UI_FONT_NAME at index 0 and reports missing fonts false.
        let refreshed = refresh_installed_system_font_families();
        assert_eq!(
            refreshed.first().map(String::as_str),
            Some(DEFAULT_UI_FONT_NAME)
        );
        assert!(is_system_font_installed(DEFAULT_UI_FONT_NAME));
        assert!(!is_system_font_installed("NonExistentFaceW16"));
    }

    #[test]
    fn theme_controller_set_fonts_bumps_revision_only_on_change() {
        let mut ctrl = ThemeController::default();
        let rev0 = ctrl.revision();
        assert!(!ctrl.set_fonts(FontConfig::default()));
        assert_eq!(ctrl.revision(), rev0);

        let updated = FontConfig {
            ui_size: 13.0,
            ..FontConfig::default()
        };
        assert!(ctrl.set_fonts(updated));
        assert_eq!(ctrl.revision(), rev0 + 1);
    }

    #[test]
    fn snap_px_and_one_px_stroke_guard_nan_inf_and_zero_dpi() {
        for bad_ppp in [0.0_f32, -2.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let s = snap_px(12.3, bad_ppp);
            assert!(
                s.is_finite(),
                "snap_px returned non-finite for ppp={bad_ppp}"
            );
            let st = one_px_stroke(Rgba8::rgb(200, 180, 160), bad_ppp);
            assert!(
                st.width.is_finite() && st.width > 0.0,
                "one_px_stroke width invalid for ppp={bad_ppp}: {}",
                st.width
            );
        }
        assert_eq!(snap_px(f32::NAN, 1.5), 0.0);
        assert_eq!(snap_px(f32::INFINITY, 1.5), 0.0);
        assert_eq!(snap_px(f32::NEG_INFINITY, 1.5), 0.0);
    }

    #[test]
    fn visuals_have_distinct_hover_and_active_feedback_in_all_themes() {
        for spec in [
            ThemeSpec::Light,
            ThemeSpec::Dark,
            ThemeSpec::AquaSplash,
            ThemeSpec::EyeComfort {
                base: BaseTheme::Light,
                strength: 50,
            },
            ThemeSpec::EyeComfort {
                base: BaseTheme::Dark,
                strength: 50,
            },
            ThemeSpec::EyeComfort {
                base: BaseTheme::AquaSplash,
                strength: 50,
            },
        ] {
            let pal = theme::palette(spec);
            let mut visuals = egui::Visuals::default();
            apply_palette_to_visuals(&mut visuals, &pal);
            assert_ne!(
                visuals.widgets.hovered.weak_bg_fill, visuals.widgets.inactive.weak_bg_fill,
                "hovered fill must differ from idle for {spec:?}"
            );
            assert_ne!(
                visuals.widgets.active.weak_bg_fill, visuals.widgets.hovered.weak_bg_fill,
                "active press fill must differ from hovered for {spec:?}"
            );
            assert_ne!(
                visuals.widgets.hovered.bg_stroke, visuals.widgets.inactive.bg_stroke,
                "hovered border must differ from idle for {spec:?}"
            );
        }
    }

    #[test]
    fn resolve_aqua_splash_and_light_default_controller() {
        assert_eq!(ThemeController::default().spec(), ThemeSpec::Light);
        let mut prefs = AppearancePrefs::default();
        assert_eq!(prefs.theme_mode, ThemeMode::Light);
        assert_eq!(resolve_theme_spec(&prefs, true, 12 * 60), ThemeSpec::Light);

        prefs.theme_mode = ThemeMode::AquaSplash;
        assert_eq!(
            resolve_theme_spec(&prefs, true, 12 * 60),
            ThemeSpec::AquaSplash
        );
        prefs.eye_comfort_schedule_enabled = true;
        assert_eq!(
            resolve_theme_spec(&prefs, true, 22 * 60),
            ThemeSpec::EyeComfort {
                base: BaseTheme::AquaSplash,
                strength: prefs.eye_comfort_strength,
            }
        );

        prefs.eye_comfort_schedule_enabled = false;
        prefs.theme_mode = ThemeMode::EyeComfortAquaSplash;
        assert_eq!(
            resolve_theme_spec(&prefs, false, 12 * 60),
            ThemeSpec::EyeComfort {
                base: BaseTheme::AquaSplash,
                strength: prefs.eye_comfort_strength,
            }
        );

        // Forced EyeComfort variants ignore schedule disabled and preserve BaseTheme.
        for (mode, sys_dark, expected_base) in [
            (ThemeMode::EyeComfortLight, true, BaseTheme::Light),
            (ThemeMode::EyeComfortDark, false, BaseTheme::Dark),
            (ThemeMode::EyeComfortAquaSplash, true, BaseTheme::AquaSplash),
            (ThemeMode::System, true, BaseTheme::Dark),
            (ThemeMode::System, false, BaseTheme::Light),
        ] {
            prefs.theme_mode = mode;
            let got = resolve_theme_spec(&prefs, sys_dark, 12 * 60);
            assert_eq!(got.base_theme(), expected_base);
            assert_eq!(got.is_eye_comfort(), mode != ThemeMode::System);
        }
    }

    #[test]
    fn widget_visuals_meet_contrast_and_eye_comfort_bounds_across_all_themes() {
        fn rel_lum(c: Color32) -> f64 {
            let chan = |v: u8| {
                let s = f64::from(v) / 255.0;
                if s <= 0.04045 {
                    s / 12.92
                } else {
                    ((s + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * chan(c.r()) + 0.7152 * chan(c.g()) + 0.0722 * chan(c.b())
        }
        let ratio = |fg: Color32, bg: Color32| {
            let l1 = rel_lum(fg);
            let l2 = rel_lum(bg);
            let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
            (hi + 0.05) / (lo + 0.05)
        };
        for spec in [
            ThemeSpec::Light,
            ThemeSpec::Dark,
            ThemeSpec::AquaSplash,
            ThemeSpec::EyeComfort {
                base: BaseTheme::Light,
                strength: 50,
            },
            ThemeSpec::EyeComfort {
                base: BaseTheme::Light,
                strength: 100,
            },
            ThemeSpec::EyeComfort {
                base: BaseTheme::Dark,
                strength: 50,
            },
            ThemeSpec::EyeComfort {
                base: BaseTheme::Dark,
                strength: 100,
            },
            ThemeSpec::EyeComfort {
                base: BaseTheme::AquaSplash,
                strength: 65,
            },
        ] {
            let pal = theme::palette(spec);
            let mut visuals = egui::Visuals::default();
            apply_palette_to_visuals(&mut visuals, &pal);
            for (name, wv) in [
                ("noninteractive", visuals.widgets.noninteractive),
                ("inactive", visuals.widgets.inactive),
                ("hovered", visuals.widgets.hovered),
                ("active", visuals.widgets.active),
                ("open", visuals.widgets.open),
            ] {
                let c = ratio(wv.fg_stroke.color, wv.bg_fill);
                assert!(
                    c >= 4.5,
                    "{spec:?} {name} contrast too low: {c:.2}:1 (fg={:?}, bg={:?})",
                    wv.fg_stroke.color,
                    wv.bg_fill
                );
                if spec.is_eye_comfort() && spec.base_theme() != BaseTheme::AquaSplash {
                    assert!(
                        c <= 10.0,
                        "{spec:?} {name} contrast exceeds Eye Comfort ceiling: {c:.2}:1"
                    );
                }
            }
        }
    }

    #[test]
    fn modal_window_closes_on_first_x_click_blocks_backdrop_and_aligns_footer() {
        use egui_kittest::kittest::Queryable;
        use std::cell::Cell;
        use std::rc::Rc;

        for ppp in [1.0_f32, 2.0_f32] {
            let pal = theme::palette(ThemeSpec::Light);
            let open = Rc::new(Cell::new(true));
            let bg_clicked = Rc::new(Cell::new(false));
            let ok_clicked = Rc::new(Cell::new(false));

            let open_ui = Rc::clone(&open);
            let bg_ui = Rc::clone(&bg_clicked);
            let ok_ui = Rc::clone(&ok_clicked);
            let pal_c = pal.clone();

            let mut harness = Harness::builder()
                .with_size(Vec2::new(640.0, 480.0))
                .with_pixels_per_point(ppp)
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if ui.button("Background Button").clicked() {
                        bg_ui.set(true);
                    }
                    if open_ui.get() {
                        let (_, closed_x) = show_modal_dialog_window(
                            ui.ctx(),
                            egui::Id::unique("test_modal_win"),
                            "Test Modal",
                            "Đóng cửa sổ",
                            Vec2::new(360.0, 180.0),
                            false,
                            &pal_c,
                            |ui| {
                                ui.label("Modal body");
                                let [ok_c, _, _] = dialog_footer_buttons(
                                    ui,
                                    [
                                        ("OK", true, true),
                                        ("Cancel", true, false),
                                        ("Help", true, false),
                                    ],
                                );
                                if ok_c {
                                    ok_ui.set(true);
                                }
                            },
                        );
                        if closed_x {
                            open_ui.set(false);
                        }
                    }
                });
            harness.run_steps(2);

            let ok_r = harness.get_by_label("OK").rect();
            let cancel_r = harness.get_by_label("Cancel").rect();
            let help_r = harness.get_by_label("Help").rect();
            assert!(
                ok_r.width() >= 77.5 && ok_r.height() >= 24.5,
                "ok_r={ok_r:?}"
            );
            assert!(
                ok_r.min.x < cancel_r.min.x && cancel_r.min.x < help_r.min.x,
                "left-to-right footer order broken: ok={ok_r:?}, cancel={cancel_r:?}, help={help_r:?}"
            );
            assert!(
                help_r.max.x >= 480.0 && ok_r.min.x >= 230.0,
                "footer must be right-aligned inside centered 360px modal on 640px screen: ok={ok_r:?}, help={help_r:?}"
            );

            // Clicking OK inside modal registers on first click without passing to backdrop.
            harness.get_by_label("OK").click();
            harness.run();
            assert!(ok_clicked.get());
            assert!(!bg_clicked.get());

            // Clicking custom [X] closes modal on first click.
            harness.get_by_label("Đóng cửa sổ").click();
            harness.run();
            assert!(!open.get());
        }
    }

    #[test]
    fn fast_startup_fonts_load_bundled_hlouis_fonts_without_disk_paths() {
        use egui::FontFamily;

        let fast = build_fast_font_definitions();
        assert!(fast.font_data.contains_key(BUNDLED_UI_LIGHT_FONT_NAME));
        assert!(fast.font_data.contains_key(BUNDLED_UI_DARK_FONT_NAME));
        assert!(fast.font_data.contains_key(BUNDLED_MONO_FONT_NAME));
        assert!(!fast.font_data.contains_key("hlouis_ui_fallback"));
        assert!(!fast.font_data.contains_key("hlouis_mono_fallback"));
        assert!(!fast.font_data.contains_key("hlouis_cjk_vi"));
        assert_eq!(
            fast.families
                .get(&FontFamily::Proportional)
                .and_then(|v| v.first())
                .map(String::as_str),
            Some(BUNDLED_UI_LIGHT_FONT_NAME)
        );
        assert_eq!(
            fast.families
                .get(&FontFamily::Monospace)
                .and_then(|v| v.first())
                .map(String::as_str),
            Some(BUNDLED_MONO_FONT_NAME)
        );
        assert!(
            fast.families
                .get(&FontFamily::Monospace)
                .is_some_and(|v| v.iter().any(|name| name == BUNDLED_UI_LIGHT_FONT_NAME))
        );

        let controller = ThemeController::new(
            ThemeSpec::Dark,
            FontConfig {
                proportional_paths: Vec::new(),
                monospace_paths: Vec::new(),
                fallback_paths: Vec::new(),
                ..FontConfig::default()
            },
        );
        let ctx = egui::Context::default();
        let rx = controller.install_fast_startup_fonts(&ctx);
        let full = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("background font loader must deliver FontDefinitions");
        assert!(full.font_data.contains_key(BUNDLED_UI_LIGHT_FONT_NAME));
        assert!(full.font_data.contains_key(BUNDLED_UI_DARK_FONT_NAME));
        assert!(full.font_data.contains_key(BUNDLED_MONO_FONT_NAME));
        assert_eq!(
            build_font_definitions_for_polarity(&controller.fonts, true).families,
            full.families
        );
    }

    #[test]
    fn resizable_modal_respects_default_width_on_1080p_and_remains_resizable() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use std::cell::Cell;
        use std::rc::Rc;

        let pal = theme::palette(ThemeSpec::Dark);
        let pal_c = pal.clone();
        let win_id = egui::Id::unique("test_resizable_1080p_modal");
        let win_rect = Rc::new(Cell::new(egui::Rect::NOTHING));
        let win_rect_ui = Rc::clone(&win_rect);

        let mut harness = Harness::builder()
            .with_size(Vec2::new(1920.0, 1080.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let (_, _) = show_modal_dialog_window(
                    ui.ctx(),
                    win_id,
                    "Styles Manager",
                    "Close window",
                    Vec2::new(740.0, 475.0),
                    true,
                    &pal_c,
                    |ui| {
                        let avail_w = ui.available_width().max(260.0);
                        ui.set_min_width(avail_w);
                        ui.label("Resizable body");
                        ui.add_space(180.0);
                        let _ = dialog_footer_buttons(ui, [("Close", true, true)]);
                    },
                );
                if let Some(r) = ui.ctx().memory(|m| m.area_rect(win_id)) {
                    win_rect_ui.set(r);
                }
            });
        harness.run_steps(3);

        let r0 = win_rect.get();
        assert!(
            r0.width() >= 720.0 && r0.width() <= 764.0,
            "resizable modal must keep default width (~740 px) on 1080p viewport, got {r0:?}"
        );
        let close_r = harness.get_by_label("Close").rect();
        assert!(
            close_r.max.x <= r0.max.x + 1.0 && close_r.min.x >= r0.min.x,
            "footer must stay inside modal bounds: close={close_r:?}, win={r0:?}"
        );

        // Resizable corner on bottom-right expands window cleanly on Frame 2+.
        let corner = egui::pos2(r0.max.x - 2.0, r0.max.y - 2.0);
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(corner));
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: corner,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        harness.run();
        let moved = egui::pos2(corner.x + 120.0, corner.y + 40.0);
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(moved));
        harness.run();
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: moved,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        harness.run_steps(2);
        let r1 = win_rect.get();
        assert!(
            r1.width() > r0.width() + 50.0,
            "resizable modal failed to resize on drag: before={r0:?}, after={r1:?}"
        );
    }

    #[test]
    fn bug_s1_4_s3_1_s5_3_slider_rail_fill_contrasts_against_window_and_menu_bg_all_themes() {
        for (spec, is_dark) in [
            (ThemeSpec::Light, false),
            (ThemeSpec::Dark, true),
            (ThemeSpec::AquaSplash, false),
            (
                ThemeSpec::EyeComfort {
                    base: theme::BaseTheme::Light,
                    strength: 60,
                },
                false,
            ),
        ] {
            let pal = theme::palette(spec);
            let style = build_style(&pal, is_dark, &FontConfig::default());
            assert!(
                style.visuals.slider_trailing_fill,
                "slider_trailing_fill must be enabled for {spec:?}"
            );
            let rail = style.visuals.widgets.inactive.bg_fill;
            let win = style.visuals.window_fill;
            let diff = i16::from(rail.r()).abs_diff(i16::from(win.r()))
                + i16::from(rail.g()).abs_diff(i16::from(win.g()))
                + i16::from(rail.b()).abs_diff(i16::from(win.b()));
            assert!(
                diff >= 40,
                "slider rail {rail:?} must clearly stand out against window_fill {win:?} in {spec:?} (sum diff={diff})"
            );
        }
    }

    #[test]
    fn w18_instant_tooltips_and_cyber_elevation_helpers_render_cleanly() {
        for (spec, dark) in [
            (ThemeSpec::Light, false),
            (ThemeSpec::Dark, true),
            (ThemeSpec::AquaSplash, false),
            (
                ThemeSpec::EyeComfort {
                    base: BaseTheme::Dark,
                    strength: 65,
                },
                true,
            ),
        ] {
            let pal = theme::palette(spec);
            let style = build_style(&pal, dark, &FontConfig::default());
            assert_eq!(style.interaction.tooltip_delay, 0.0);
            assert!(!style.interaction.show_tooltips_only_when_still);
            assert_eq!(style.visuals.extreme_bg_color, rgba(pal.grid_bg));

            // Snap rect checks across 100%, 150%, 200% DPI.
            for ppp in [1.0_f32, 1.5, 2.0] {
                let raw = egui::Rect::from_min_max(
                    egui::Pos2::new(10.33, 20.67),
                    egui::Pos2::new(100.41, 80.19),
                );
                let snapped = snap_rect_px(raw, ppp);
                assert!((snapped.min.x - snap_px(raw.min.x, ppp)).abs() < 1e-5);
                assert!((snapped.min.y - snap_px(raw.min.y, ppp)).abs() < 1e-5);
                assert!((snapped.max.x - snap_px(raw.max.x, ppp)).abs() < 1e-5);
                assert!((snapped.max.y - snap_px(raw.max.y, ppp)).abs() < 1e-5);
            }

            let mut harness = Harness::builder()
                .with_size(Vec2::new(400.0, 260.0))
                .with_pixels_per_point(2.0)
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    cyber_dialog_frame(&pal).show(ui, |ui| {
                        paint_cyber_section_header(ui, &pal, "Cyber HUD Section");
                        let card = cyber_card_frame(&pal).show(ui, |ui| {
                            ui.label("Tier 2 Card");
                            let well = cyber_well_frame(&pal).show(ui, |ui| {
                                ui.label("Tier 0 Well");
                            });
                            paint_cyber_elevation_edges(
                                ui.painter(),
                                well.response.rect,
                                &pal,
                                0,
                                3.0,
                            );
                        });
                        paint_cyber_elevation_edges(ui.painter(), card.response.rect, &pal, 2, 4.0);
                    });
                });
            harness.run();
        }
    }

    #[test]
    fn w18_polish_tier3_no_blue_dash_and_section_header_no_corner_hook() {
        fn collect_all(shape: &egui::epaint::Shape, out: &mut Vec<egui::epaint::Shape>) {
            match shape {
                egui::epaint::Shape::Vec(v) => {
                    for s in v {
                        collect_all(s, out);
                    }
                }
                other => out.push(other.clone()),
            }
        }

        let pal = theme::palette(theme::ThemeSpec::Dark);
        let ctx = egui::Context::default();
        ctx.set_fonts(build_font_definitions(&FontConfig::default()));
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(400.0, 200.0),
                )),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    paint_cyber_section_header(ui, &pal, "Section");
                    let rect = egui::Rect::from_min_size(
                        egui::Pos2::new(16.0, 60.0),
                        egui::Vec2::new(240.0, 80.0),
                    );
                    paint_cyber_elevation_edges(ui.painter(), rect, &pal, 3, 4.0);
                });
            },
        );
        out.textures_delta.clear();
        let mut shapes = Vec::new();
        for cs in &out.shapes {
            collect_all(&cs.shape, &mut shapes);
        }

        // Neither diagonal 2x2 corner hook nor 22dp top-left Tier-3 blue dash should exist.
        let diag_hooks = shapes
            .iter()
            .filter(|s| matches!(
                s,
                egui::epaint::Shape::LineSegment { points, .. }
                    if (points[0].x - points[1].x).abs() > 0.5 && (points[0].y - points[1].y).abs() > 0.5
            ))
            .count();
        assert_eq!(diag_hooks, 0, "section header must not emit corner hook");

        let accent = rgba(pal.cyber_header_accent);
        let top_left_dashes = shapes
            .iter()
            .filter(|s| {
                matches!(
                    s,
                    egui::epaint::Shape::LineSegment { points, stroke }
                        if stroke.color == accent
                            && (points[0].y - points[1].y).abs() < 0.1
                            && ((points[1].x - points[0].x).abs() - 22.0).abs() <= 1.0
                )
            })
            .count();
        assert_eq!(
            top_left_dashes, 0,
            "Tier-3 elevation edges must not emit stray 22dp accent dash"
        );
    }
}

/// Detects when egui invalidated every cached text layout, so widgets may keep `Arc<Galley>`
/// across frames safely.
///
/// A galley embeds font-atlas UVs and the pixels-per-point it was laid out at. egui clears its
/// whole galley cache exactly when those become invalid (atlas reset at 80% fill, new text
/// options or pixels-per-point, new fonts or glyph rasterizers). A sentinel galley laid out every
/// frame is served from that cache, so as long as it is the same `Arc` as last frame nothing was
/// invalidated; a different `Arc` means a reset and [`GalleyEpoch::sync`] bumps the generation.
/// Widgets store the generation next to every cached galley and treat a mismatch as a miss.
#[derive(Clone, Default)]
pub struct GalleyEpoch {
    sentinel: Option<std::sync::Arc<egui::Galley>>,
    generation: u64,
}

impl std::fmt::Debug for GalleyEpoch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GalleyEpoch")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl GalleyEpoch {
    /// Call once per frame before using cached galleys; returns the current generation.
    pub fn sync(&mut self, ctx: &egui::Context) -> u64 {
        let fresh = ctx.fonts_mut(|f| {
            f.layout_no_wrap(
                String::new(),
                egui::FontId::proportional(10.0),
                egui::Color32::WHITE,
            )
        });
        let same = self
            .sentinel
            .as_ref()
            .is_some_and(|s| std::sync::Arc::ptr_eq(s, &fresh));
        if !same {
            self.generation += 1;
            self.sentinel = Some(fresh);
        }
        self.generation
    }
}

/// Helpers for tests that guard against stale `Arc<Galley>` values (galleys embed font-atlas
/// UVs and the pixels-per-point they were laid out at, so keeping one across frames breaks
/// as soon as egui grows or rebuilds its font atlas).
pub mod galley_check {
    use egui::epaint::{ClippedShape, Shape};
    use egui::{Context, Galley};
    use std::sync::Arc;

    fn collect(shape: &Shape, out: &mut Vec<Arc<Galley>>) {
        match shape {
            Shape::Text(t) => out.push(Arc::clone(&t.galley)),
            Shape::Vec(v) => {
                for s in v {
                    collect(s, out);
                }
            }
            _ => {}
        }
    }

    /// Every text galley painted by `shapes`.
    #[must_use]
    pub fn text_galleys(shapes: &[ClippedShape]) -> Vec<Arc<Galley>> {
        let mut out = Vec::new();
        for cs in shapes {
            collect(&cs.shape, &mut out);
        }
        out
    }

    fn uvs(g: &Galley) -> Vec<[u32; 2]> {
        g.rows
            .iter()
            .flat_map(|r| r.row.visuals.mesh.vertices.iter())
            .map(|v| [v.uv.x.to_bits(), v.uv.y.to_bits()])
            .collect()
    }

    /// Number of painted galleys that differ from a fresh layout of the same job at the
    /// current pixels-per-point (wrong scale or stale atlas UVs). Must be `0`.
    #[must_use]
    pub fn count_stale(ctx: &Context, shapes: &[ClippedShape]) -> usize {
        let ppp = ctx.pixels_per_point();
        text_galleys(shapes)
            .iter()
            .filter(|g| {
                if (g.pixels_per_point - ppp).abs() > f32::EPSILON {
                    return true;
                }
                let fresh = ctx.fonts_mut(|f| f.layout_job((*g.job).clone()));
                !Arc::ptr_eq(g, &fresh) && uvs(g) != uvs(&fresh)
            })
            .count()
    }
}
