//! Zero-allocation Accel World 4-tier Cyber-HUD helpers and physical-pixel snapping
//! (`W18-UI-01`, `W18-UI-02`) for `ui-dialogs-extra`.

use egui::epaint::RectShape;
use egui::{
    Color32, CornerRadius, Frame, Margin, Rect, Role, Sense, Shape, Stroke, TextStyle, Ui, Vec2,
    WidgetInfo,
};
use std::sync::Arc;
use ui_theme::{snap_px, snap_rect_px};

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
    let card_bg = if is_dark {
        blend_color(dialog_bg, Color32::WHITE, 1, 18)
    } else {
        blend_color(dialog_bg, Color32::WHITE, 1, 2)
    };
    let top_highlight =
        Color32::from_rgba_unmultiplied(255, 255, 255, if is_dark { 24 } else { 195 });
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

/// Paints crisp `1 px` physical-pixel elevation edges (`tier 0` recessed well, `tier 2` raised card,
/// `tier 3+` modal rim) without heap allocation or stroke-path tessellation.
pub(crate) fn paint_visuals_elevation_edges(
    painter: &egui::Painter,
    rect: Rect,
    colors: &VisualsHudColors,
    tier: u8,
    rounding: f32,
) {
    let ppp = painter.ctx().pixels_per_point().clamp(0.5, 16.0);
    paint_visuals_elevation_edges_ppp(painter, rect, colors, tier, rounding, ppp);
}

fn paint_visuals_elevation_edges_ppp(
    painter: &egui::Painter,
    rect: Rect,
    colors: &VisualsHudColors,
    tier: u8,
    rounding: f32,
    ppp: f32,
) {
    if !rect.is_finite() || rect.width() <= 2.0 || rect.height() <= 2.0 {
        return;
    }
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
        if tier >= 3 {
            let accent_end = (x0 + 22.0).min(x1);
            painter.rect_filled(
                Rect::from_min_max(
                    egui::pos2(x0, top_y),
                    egui::pos2(accent_end, top_y + one_px * 1.5),
                ),
                CornerRadius::ZERO,
                colors.accent,
            );
        }
        painter.rect_filled(
            Rect::from_min_max(egui::pos2(x0, bot_y), egui::pos2(x1, bot_y + one_px)),
            CornerRadius::ZERO,
            colors.inner_shadow,
        );
    }
}

/// Populates a pre-reserved `Shape::Noop` slot for a Tier 2 Cyber-HUD card background behind children
/// and draws snapped elevation edges, performing zero heap allocations.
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
    paint_visuals_elevation_edges_ppp(painter, r, colors, 2, rounding, ppp);
}

/// Paints an Accel World chamfered section header using a pre-cached [`Arc<egui::Galley>`] with
/// zero heap allocations.
pub(crate) fn fast_paint_visuals_section_header(
    ui: &mut Ui,
    galley: &Arc<egui::Galley>,
    colors: &VisualsHudColors,
    a11y: bool,
) -> egui::Id {
    let ppp = ui.ctx().pixels_per_point().clamp(0.5, 16.0);
    let one_px = 1.0 / ppp;
    let text_h = galley.size().y.clamp(12.0, 28.0);
    let row_h = (text_h + 4.0).ceil();
    let min_w = (galley.size().x + 24.0).max(80.0);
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
    let text_x = snap_px(bar_rect.max.x + 6.0, ppp);
    let text_y = snap_px(rect.center().y - galley.size().y * 0.5, ppp);
    let max_text_w = (rect.max.x - text_x - 4.0).max(0.0);
    if ui.is_rect_visible(raw_rect) {
        let painter = ui.painter();
        painter.rect_filled(bar_rect, CornerRadius::ZERO, colors.accent);
        if galley.size().x <= max_text_w {
            painter.galley(
                egui::Pos2::new(text_x, text_y),
                Arc::clone(galley),
                colors.text_primary,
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
                    colors.text_primary,
                );
        }
        let rule_x0 = snap_px(text_x + galley.size().x + 8.0, ppp);
        let rule_x1 = rect.max.x - 1.0;
        if rule_x1 > rule_x0 + 4.0 {
            let rule_y = snap_px(rect.center().y, ppp);
            let lead_x = (rule_x0 + 14.0).min(rule_x1);
            painter.rect_filled(
                Rect::from_min_max(
                    egui::pos2(rule_x0, rule_y),
                    egui::pos2(lead_x, rule_y + one_px),
                ),
                CornerRadius::ZERO,
                colors.accent,
            );
            if rule_x1 > lead_x {
                painter.rect_filled(
                    Rect::from_min_max(
                        egui::pos2(lead_x, rule_y),
                        egui::pos2(rule_x1, rule_y + one_px),
                    ),
                    CornerRadius::ZERO,
                    colors.border,
                );
            }
        }
    }
    let lbl_id = ui
        .scope_id()
        .with(("extra_fast_cyber_hdr", galley.text().len()));
    if a11y {
        let label_rect = Rect::from_min_size(
            egui::pos2(text_x, text_y),
            Vec2::new(galley.size().x.min(max_text_w), galley.size().y),
        );
        ui.interact(label_rect, lbl_id, Sense::hover())
            .widget_info(|| WidgetInfo::labeled(Role::Label, true, galley.text()));
    }
    lbl_id
}

pub(crate) fn paint_visuals_section_header(ui: &mut Ui, colors: &VisualsHudColors, title: &str) {
    let font = TextStyle::Body.resolve(ui.style());
    let galley = ui.fonts_mut(|f| f.layout_no_wrap(title.to_owned(), font, colors.text_primary));
    let _ = fast_paint_visuals_section_header(ui, &galley, colors, true);
}

/// Tier 2 raised Cyber-HUD card with Accel World section header for dialogs using `&Ui` visuals.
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
        .inner_margin(Margin::symmetric(10, 8));
    let resp = frame.show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        if !title.is_empty() {
            paint_visuals_section_header(ui, &colors, title);
            ui.add_space(3.0);
        }
        add_contents(ui)
    });
    paint_visuals_elevation_edges(ui.painter(), resp.response.rect, &colors, 2, 4.0);
    resp.inner
}

/// Tier 0 recessed Cyber-HUD well for lists, previews, tables, and logs.
pub(crate) fn cyber_well_visuals<R>(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> R {
    let colors = hud_colors_from_visuals(ui.visuals());
    let frame = Frame::NONE
        .fill(colors.well_bg)
        .stroke(Stroke::new(1.0, colors.border))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::same(6));
    let resp = frame.show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        add_contents(ui)
    });
    paint_visuals_elevation_edges(ui.painter(), resp.response.rect, &colors, 0, 3.0);
    resp.inner
}
