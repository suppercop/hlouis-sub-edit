//! Accel World 4-tier Cyber-HUD helpers and physical-pixel snapping (`W18-UI-01`, `W18-UI-02`)
//! for `ui-style-manager`.

use egui::epaint::RectShape;
use egui::{
    Color32, CornerRadius, Frame, Margin, Rect, Role, Sense, Shape, Stroke, TextStyle, Ui, Vec2,
    WidgetInfo,
};
use std::sync::Arc;
use theme::Palette;
use ui_theme::{
    cyber_card_frame, cyber_well_frame, paint_cyber_elevation_edges, rgba, snap_px, snap_rect_px,
};

#[derive(Clone, Copy)]
pub(crate) struct VisualsHudColors {
    pub card_bg: Color32,
    pub well_bg: Color32,
    pub border: Color32,
    pub top_highlight: Color32,
    pub inner_shadow: Color32,
    pub accent: Color32,
    pub text_primary: Color32,
    pub is_dark: bool,
}

#[inline]
#[allow(clippy::cast_possible_truncation)]
fn blend_color(a: Color32, b: Color32, num: u16, den: u16) -> Color32 {
    let inv = den - num;
    Color32::from_rgb(
        ((u16::from(a.r()) * inv + u16::from(b.r()) * num) / den) as u8,
        ((u16::from(a.g()) * inv + u16::from(b.g()) * num) / den) as u8,
        ((u16::from(a.b()) * inv + u16::from(b.b()) * num) / den) as u8,
    )
}

#[must_use]
pub(crate) fn hud_colors_from_visuals(v: &egui::Visuals) -> VisualsHudColors {
    let panel = v.panel_fill;
    let is_dark = (u16::from(panel.r()) + u16::from(panel.g()) + u16::from(panel.b())) < 384;
    let dialog_bg = v.window_fill;
    let highlight = ui_theme::warm_highlight_rgb(v, is_dark);
    let card_bg = if is_dark {
        blend_color(dialog_bg, highlight, 1, 18)
    } else {
        blend_color(dialog_bg, highlight, 1, 2)
    };
    let top_highlight = Color32::from_rgba_unmultiplied(
        highlight.r(),
        highlight.g(),
        highlight.b(),
        if is_dark { 24 } else { 195 },
    );
    let inner_shadow = Color32::from_rgba_unmultiplied(0, 0, 0, if is_dark { 105 } else { 26 });
    VisualsHudColors {
        card_bg,
        well_bg: v.extreme_bg_color,
        border: v.widgets.noninteractive.bg_stroke.color,
        top_highlight,
        inner_shadow,
        accent: v.hyperlink_color,
        text_primary: v.override_text_color.unwrap_or_else(|| v.text_color()),
        is_dark,
    }
}

pub(crate) fn paint_visuals_elevation_edges(
    painter: &egui::Painter,
    rect: Rect,
    colors: &VisualsHudColors,
    tier: u8,
    rounding: f32,
) {
    if !rect.is_finite() || rect.width() <= 2.0 || rect.height() <= 2.0 {
        return;
    }
    let ppp = painter.ctx().pixels_per_point().clamp(0.5, 16.0);
    let r = snap_rect_px(rect, ppp);
    let one_px = 1.0 / ppp;
    let x_pad = (rounding.clamp(0.0, 12.0) * 0.45).max(one_px);
    let x0 = r.min.x + x_pad;
    let x1 = r.max.x - x_pad;
    if x1 <= x0 {
        return;
    }
    let top_y = snap_px(r.min.y + one_px * 1.5, ppp);
    let bot_y = snap_px(r.max.y - one_px * 1.5, ppp);
    if bot_y <= top_y {
        return;
    }
    if tier == 0 {
        painter.rect_filled(
            Rect::from_min_max(egui::pos2(x0, top_y), egui::pos2(x1, top_y + one_px)),
            CornerRadius::ZERO,
            colors.inner_shadow,
        );
        let catch = Color32::from_rgba_unmultiplied(
            colors.top_highlight.r(),
            colors.top_highlight.g(),
            colors.top_highlight.b(),
            colors.top_highlight.a() >> 1,
        );
        painter.rect_filled(
            Rect::from_min_max(egui::pos2(x0, bot_y), egui::pos2(x1, bot_y + one_px)),
            CornerRadius::ZERO,
            catch,
        );
    } else {
        painter.rect_filled(
            Rect::from_min_max(egui::pos2(x0, top_y), egui::pos2(x1, top_y + one_px)),
            CornerRadius::ZERO,
            colors.top_highlight,
        );
        painter.rect_filled(
            Rect::from_min_max(egui::pos2(x0, bot_y), egui::pos2(x1, bot_y + one_px)),
            CornerRadius::ZERO,
            colors.inner_shadow,
        );
    }
}

fn paint_header_decorations(
    ui: &mut Ui,
    galley: &Arc<egui::Galley>,
    accent: Color32,
    text_primary: Color32,
    border: Color32,
    salt: &str,
) -> egui::Id {
    let ppp = ui.ctx().pixels_per_point().clamp(0.5, 16.0);
    let one_px = 1.0 / ppp;
    let text_h = galley.size().y.clamp(12.0, 26.0);
    let row_h = (text_h + 4.0).ceil();
    let min_w = (galley.size().x + 20.0).max(72.0);
    let avail_w = if ui.available_width().is_finite() {
        ui.available_width().max(min_w)
    } else {
        min_w
    };
    let (_, raw_rect) = ui.allocate_space(Vec2::new(avail_w, row_h));
    let rect = snap_rect_px(raw_rect, ppp);
    let bar_x = snap_px(rect.min.x + 1.0, ppp);
    let bar_top = snap_px(rect.min.y + 2.0, ppp);
    let bar_bot = snap_px(rect.max.y - 2.0, ppp);
    let bar_rect = Rect::from_min_max(
        egui::pos2(bar_x, bar_top),
        egui::pos2(snap_px(bar_x + 3.0, ppp), bar_bot),
    );
    let text_x = snap_px(bar_rect.max.x + 5.0, ppp);
    let text_y = snap_px(rect.center().y - galley.size().y * 0.5, ppp);
    let max_text_w = (rect.max.x - text_x - 4.0).max(0.0);
    if ui.is_rect_visible(raw_rect) {
        let painter = ui.painter();
        painter.rect_filled(bar_rect, CornerRadius::ZERO, accent);
        if galley.size().x <= max_text_w {
            painter.galley(
                egui::Pos2::new(text_x, text_y),
                Arc::clone(galley),
                text_primary,
            );
        } else {
            let text_clip = Rect::from_min_max(
                egui::pos2(text_x, rect.min.y),
                egui::pos2(text_x + max_text_w, rect.max.y),
            );
            painter
                .with_clip_rect(painter.clip_rect().intersect(text_clip))
                .galley(
                    egui::Pos2::new(text_x, text_y),
                    Arc::clone(galley),
                    text_primary,
                );
        }
        let rule_x0 = snap_px(text_x + galley.size().x + 6.0, ppp);
        let rule_x1 = rect.max.x - 1.0;
        if rule_x1 > rule_x0 + 4.0 {
            let rule_y = snap_px(rect.center().y, ppp);
            let lead_x = (rule_x0 + 12.0).min(rule_x1);
            painter.rect_filled(
                Rect::from_min_max(
                    egui::pos2(rule_x0, rule_y),
                    egui::pos2(lead_x, rule_y + one_px),
                ),
                CornerRadius::ZERO,
                accent,
            );
            if rule_x1 > lead_x {
                painter.rect_filled(
                    Rect::from_min_max(
                        egui::pos2(lead_x, rule_y),
                        egui::pos2(rule_x1, rule_y + one_px),
                    ),
                    CornerRadius::ZERO,
                    border,
                );
            }
        }
    }
    let title = galley.text();
    let label_rect = Rect::from_min_size(
        egui::pos2(text_x, text_y),
        Vec2::new(galley.size().x.min(max_text_w), galley.size().y),
    );
    let resp = ui.interact(
        label_rect,
        ui.scope_id().with((salt, title)),
        Sense::hover(),
    );
    let id = resp.id;
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, title));
    id
}

pub(crate) fn paint_palette_section_header_id(
    ui: &mut Ui,
    palette: &Palette,
    title: &str,
) -> egui::Id {
    let font = TextStyle::Body.resolve(ui.style());
    let text_primary = rgba(palette.text_primary);
    let galley = ui.fonts_mut(|f| f.layout_no_wrap(title.to_owned(), font, text_primary));
    paint_header_decorations(
        ui,
        &galley,
        rgba(palette.cyber_header_accent),
        text_primary,
        rgba(palette.border),
        "sm_cyber_hdr",
    )
}

/// Compact Tier 2 Cyber-HUD card for `Style Editor` preserving tight 2-column vertical fit (`<= 415 px`).
pub(crate) fn cyber_card_compact<R>(
    ui: &mut Ui,
    palette: &Palette,
    title: &str,
    add_contents: impl FnOnce(&mut Ui, Option<egui::Id>) -> R,
) -> R {
    cyber_card_compact_min_h(ui, palette, title, 0.0, add_contents).0
}

/// Variant of [`cyber_card_compact`] enforcing a minimum inner height and returning the outer card rect.
pub(crate) fn cyber_card_compact_min_h<R>(
    ui: &mut Ui,
    palette: &Palette,
    title: &str,
    min_inner_h: f32,
    add_contents: impl FnOnce(&mut Ui, Option<egui::Id>) -> R,
) -> (R, Rect) {
    let mut frame = cyber_card_frame(palette);
    frame.inner_margin = Margin::symmetric(8, 3);
    let resp = frame.show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        if min_inner_h > 0.0 {
            ui.set_min_height(min_inner_h);
        }
        let hdr_id = if title.is_empty() {
            None
        } else {
            let id = paint_palette_section_header_id(ui, palette, title);
            ui.add_space(1.0);
            Some(id)
        };
        add_contents(ui, hdr_id)
    });
    let ppp = ui.ctx().pixels_per_point();
    paint_cyber_elevation_edges(
        ui.painter(),
        snap_rect_px(resp.response.rect, ppp),
        palette,
        2,
        4.0,
    );
    (resp.inner, resp.response.rect)
}

/// Visuals-based Tier 2 Cyber-HUD card for `Styles Manager` (no extra `&Palette` parameter).
pub(crate) fn cyber_card_visuals<R>(
    ui: &mut Ui,
    title: &str,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    let colors = hud_colors_from_visuals(ui.visuals());
    let shadow_alpha = if colors.is_dark { 40 } else { 16 };
    let frame = Frame::NONE
        .fill(colors.card_bg)
        .stroke(Stroke::new(1.0, colors.border))
        .corner_radius(CornerRadius::same(4))
        .shadow(egui::Shadow {
            offset: [0, 1],
            blur: 4,
            spread: 0,
            color: Color32::from_black_alpha(shadow_alpha),
        })
        .inner_margin(Margin::symmetric(8, 4));
    let resp = frame.show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        if !title.is_empty() {
            let font = TextStyle::Body.resolve(ui.style());
            let galley =
                ui.fonts_mut(|f| f.layout_no_wrap(title.to_owned(), font, colors.text_primary));
            let _ = paint_header_decorations(
                ui,
                &galley,
                colors.accent,
                colors.text_primary,
                colors.border,
                "sm_vis_cyber_hdr",
            );
            ui.add_space(2.0);
        }
        add_contents(ui)
    });
    paint_visuals_elevation_edges(ui.painter(), resp.response.rect, &colors, 2, 4.0);
    resp.inner
}

/// Zero-alloc `Shape::Noop`-backed Tier 2 card wrapper for hot lists or inline sub-cards.
#[allow(dead_code)]
pub(crate) fn finish_no_alloc_card_slot(
    ui: &Ui,
    bg_slot: egui::layers::ShapeIdx,
    rect: Rect,
    colors: &VisualsHudColors,
    rounding: f32,
) {
    let ppp = ui.ctx().pixels_per_point().clamp(0.5, 16.0);
    let r = snap_rect_px(rect, ppp);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let cr = CornerRadius::same(rounding.round().clamp(0.0, 12.0) as u8);
    let painter = ui.painter();
    painter.set(
        bg_slot,
        Shape::Rect(RectShape::new(
            r,
            cr,
            colors.card_bg,
            Stroke::new(1.0 / ppp, colors.border),
            egui::StrokeKind::Inside,
        )),
    );
    paint_visuals_elevation_edges(painter, r, colors, 2, rounding);
}

/// Visuals-based Tier 0 recessed Cyber-HUD well for `Styles Manager` lists.
pub(crate) fn cyber_well_visuals<R>(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> R {
    let colors = hud_colors_from_visuals(ui.visuals());
    let frame = Frame::NONE
        .fill(colors.well_bg)
        .stroke(Stroke::new(1.0, colors.border))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::same(4));
    let resp = frame.show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        add_contents(ui)
    });
    paint_visuals_elevation_edges(ui.painter(), resp.response.rect, &colors, 0, 3.0);
    resp.inner
}

/// Tier 0 preview frame backed by `palette.well_bg` with recessed edges (unused in `manager`, used in `editor`).
#[allow(dead_code)]
pub(crate) fn preview_well_frame(palette: &Palette) -> Frame {
    cyber_well_frame(palette)
}

#[cfg(test)]
mod hud_tests {
    use super::{blend_color, hud_colors_from_visuals};
    use egui::Color32;
    use theme::{BaseTheme, ThemeSpec, palette};

    #[test]
    fn n17_hud_colors_eye_comfort_no_white_bypass_and_dark_unchanged() {
        for base in [BaseTheme::Light, BaseTheme::AquaSplash, BaseTheme::Dark] {
            let pal = palette(ThemeSpec::EyeComfort {
                base,
                strength: 100,
            });
            let style = ui_theme::build_style(
                &pal,
                base == BaseTheme::Dark,
                &ui_theme::FontConfig::default(),
            );
            let c = hud_colors_from_visuals(&style.visuals);
            assert!(
                c.top_highlight.b() < c.top_highlight.r(),
                "{base:?}@100: top_highlight {:?} bypassed EyeComfort warm filter",
                c.top_highlight
            );
            assert!(
                c.card_bg.b() <= c.card_bg.r(),
                "{base:?}@100: card_bg {:?} has blue > red",
                c.card_bg
            );
        }
        let dark = palette(ThemeSpec::Dark);
        let dark_style = ui_theme::build_style(&dark, true, &ui_theme::FontConfig::default());
        let dc = hud_colors_from_visuals(&dark_style.visuals);
        assert_eq!(
            dc.card_bg,
            blend_color(dark_style.visuals.window_fill, Color32::WHITE, 1, 18)
        );
        assert_eq!(
            dc.top_highlight,
            Color32::from_rgba_unmultiplied(255, 255, 255, 24)
        );
        assert_eq!(
            dc.inner_shadow,
            Color32::from_rgba_unmultiplied(0, 0, 0, 105)
        );
    }
}
