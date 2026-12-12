//! Zero-allocation Accel World 4-tier Cyber-HUD helpers and physical-pixel snapping
//! (`W18-UI-01`, `W18-UI-02`) for `ui-dialogs-extra`.

use egui::epaint::RectShape;
use egui::{
    Color32, CornerRadius, Frame, Margin, Rect, Role, Sense, Shape, Stroke, TextStyle, Ui, Vec2,
    WidgetInfo,
};
use std::sync::Arc;
use ui_theme::{snap_px, snap_rect_px};

#[derive(Clone, Copy, PartialEq)]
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
pub(crate) fn snap_px_inv(v: f32, ppp: f32, inv_ppp: f32) -> f32 {
    (v * ppp).round() * inv_ppp
}

#[inline]
pub(crate) fn snap_rect_px_inv(rect: Rect, ppp: f32, inv_ppp: f32) -> Rect {
    Rect::from_min_max(
        egui::pos2(
            snap_px_inv(rect.min.x, ppp, inv_ppp),
            snap_px_inv(rect.min.y, ppp, inv_ppp),
        ),
        egui::pos2(
            snap_px_inv(rect.max.x, ppp, inv_ppp),
            snap_px_inv(rect.max.y, ppp, inv_ppp),
        ),
    )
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

#[inline]
fn elevation_edge_quads_inv(
    snapped_rect: Rect,
    colors: &VisualsHudColors,
    tier: u8,
    rounding: f32,
    ppp: f32,
    inv_ppp: f32,
) -> Option<[(Rect, Color32); 2]> {
    if !snapped_rect.is_finite() || snapped_rect.width() <= 2.0 || snapped_rect.height() <= 2.0 {
        return None;
    }
    let one_px = inv_ppp;
    let x_pad = (rounding.clamp(0.0, 12.0) * 0.45).max(one_px);
    let x0 = snapped_rect.min.x + x_pad;
    let x1 = snapped_rect.max.x - x_pad;
    if x1 <= x0 {
        return None;
    }
    let top_y = snap_px_inv(snapped_rect.min.y + one_px * 1.5, ppp, inv_ppp);
    let bot_y = snap_px_inv(snapped_rect.max.y - one_px * 1.5, ppp, inv_ppp);
    if bot_y <= top_y {
        return None;
    }
    let (top_col, bot_col) = if tier == 0 {
        let catch = Color32::from_rgba_unmultiplied(
            colors.top_highlight.r(),
            colors.top_highlight.g(),
            colors.top_highlight.b(),
            colors.top_highlight.a() >> 1,
        );
        (colors.inner_shadow, catch)
    } else {
        (colors.top_highlight, colors.inner_shadow)
    };
    Some([
        (
            Rect::from_min_max(egui::pos2(x0, top_y), egui::pos2(x1, top_y + one_px)),
            top_col,
        ),
        (
            Rect::from_min_max(egui::pos2(x0, bot_y), egui::pos2(x1, bot_y + one_px)),
            bot_col,
        ),
    ])
}

#[inline]
fn elevation_edge_quads(
    rect: Rect,
    colors: &VisualsHudColors,
    tier: u8,
    rounding: f32,
    ppp: f32,
) -> Option<[(Rect, Color32); 2]> {
    let inv_ppp = 1.0 / ppp;
    let r = snap_rect_px_inv(rect, ppp, inv_ppp);
    elevation_edge_quads_inv(r, colors, tier, rounding, ppp, inv_ppp)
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

#[inline]
pub(crate) fn paint_visuals_elevation_edges_ppp(
    painter: &egui::Painter,
    rect: Rect,
    colors: &VisualsHudColors,
    tier: u8,
    rounding: f32,
    ppp: f32,
) {
    if let Some([(q0, c0), (q1, c1)]) = elevation_edge_quads(rect, colors, tier, rounding, ppp) {
        painter.rect_filled(q0, CornerRadius::ZERO, c0);
        painter.rect_filled(q1, CornerRadius::ZERO, c1);
    }
}

#[inline]
pub(crate) fn push_visuals_elevation_edges_shapes(
    shapes: &mut Vec<Shape>,
    snapped_rect: Rect,
    colors: &VisualsHudColors,
    tier: u8,
    rounding: f32,
    ppp: f32,
    inv_ppp: f32,
) {
    if let Some([(q0, c0), (q1, c1)]) =
        elevation_edge_quads_inv(snapped_rect, colors, tier, rounding, ppp, inv_ppp)
    {
        shapes.push(Shape::rect_filled(q0, CornerRadius::ZERO, c0));
        shapes.push(Shape::rect_filled(q1, CornerRadius::ZERO, c1));
    }
}

/// Populates a pre-reserved `Shape::Noop` slot for a Tier 2 Cyber-HUD card background behind children
/// and paints snapped elevation edges, performing zero heap allocations.
pub(crate) fn finish_no_alloc_card_slot(
    ui: &Ui,
    bg_slot: egui::layers::ShapeIdx,
    rect: Rect,
    colors: &VisualsHudColors,
    rounding: f32,
) {
    let ppp = ui.ctx().pixels_per_point().clamp(0.5, 16.0);
    let inv_ppp = 1.0 / ppp;
    let r = snap_rect_px_inv(rect, ppp, inv_ppp);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let cr = CornerRadius::same(rounding.round().clamp(0.0, 12.0) as u8);
    let painter = ui.painter();
    painter.set(
        bg_slot,
        Shape::Rect(RectShape::new(
            r,
            cr,
            colors.card_bg,
            Stroke::new(inv_ppp, colors.border),
            egui::StrokeKind::Inside,
        )),
    );
    paint_visuals_elevation_edges_ppp(painter, r, colors, 2, rounding, ppp);
}

/// Metadata needed to emit section header quads later (or compare cached geometry on steady frames).
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct HeaderQuadSpec {
    pub raw_rect: Rect,
    pub galley_w: f32,
    pub visible: bool,
}

#[inline]
fn header_quads_inv(
    raw_rect: Rect,
    galley_w: f32,
    ppp: f32,
    inv_ppp: f32,
) -> (Rect, Option<Rect>, Option<Rect>, f32, f32) {
    let rect = snap_rect_px_inv(raw_rect, ppp, inv_ppp);
    let one_px = inv_ppp;
    let bar_x = snap_px_inv(rect.min.x + 1.0, ppp, inv_ppp);
    let bar_top = snap_px_inv(rect.min.y + 2.0, ppp, inv_ppp);
    let bar_bot = snap_px_inv(rect.max.y - 2.0, ppp, inv_ppp);
    let bar_rect = Rect::from_min_max(
        egui::pos2(bar_x, bar_top),
        egui::pos2(snap_px_inv(bar_x + 3.0, ppp, inv_ppp), bar_bot),
    );
    let text_x = snap_px_inv(bar_rect.max.x + 6.0, ppp, inv_ppp);
    let rule_x0 = snap_px_inv(text_x + galley_w + 8.0, ppp, inv_ppp);
    let rule_x1 = rect.max.x - 1.0;
    let (lead_rect, rest_rect) = if rule_x1 > rule_x0 + 4.0 {
        let rule_y = snap_px_inv(rect.center().y, ppp, inv_ppp);
        let lead_x = (rule_x0 + 14.0).min(rule_x1);
        let lr = Rect::from_min_max(
            egui::pos2(rule_x0, rule_y),
            egui::pos2(lead_x, rule_y + one_px),
        );
        let rr = (rule_x1 > lead_x).then(|| {
            Rect::from_min_max(
                egui::pos2(lead_x, rule_y),
                egui::pos2(rule_x1, rule_y + one_px),
            )
        });
        (Some(lr), rr)
    } else {
        (None, None)
    };
    (bar_rect, lead_rect, rest_rect, rect.max.x, text_x)
}

#[inline]
pub(crate) fn push_visuals_section_header_quads_shapes(
    shapes: &mut Vec<Shape>,
    spec: HeaderQuadSpec,
    colors: &VisualsHudColors,
    ppp: f32,
    inv_ppp: f32,
) {
    if !spec.visible {
        return;
    }
    let (bar_rect, lead_rect, rest_rect, _, _) =
        header_quads_inv(spec.raw_rect, spec.galley_w, ppp, inv_ppp);
    shapes.push(Shape::rect_filled(
        bar_rect,
        CornerRadius::ZERO,
        colors.accent,
    ));
    if let Some(lr) = lead_rect {
        shapes.push(Shape::rect_filled(lr, CornerRadius::ZERO, colors.accent));
    }
    if let Some(rr) = rest_rect {
        shapes.push(Shape::rect_filled(rr, CornerRadius::ZERO, colors.border));
    }
}

/// Allocates section header space and prepares the cached galley shape without locking `Painter`.
/// When `cached_spec` matches the allocated `raw_rect`, skips all `snap_px` calls completely.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn fast_prepare_visuals_header_text_cached(
    ui: &mut Ui,
    galley: &Arc<egui::Galley>,
    colors: &VisualsHudColors,
    a11y: bool,
    ppp: f32,
    inv_ppp: f32,
    cached_pos: Option<(HeaderQuadSpec, egui::Pos2, f32)>,
    out_shapes: &mut Vec<Shape>,
) -> (HeaderQuadSpec, egui::Pos2, f32) {
    let text_h = galley.size().y.clamp(12.0, 28.0);
    let row_h = (text_h + 4.0).ceil();
    let min_w = (galley.size().x + 24.0).max(80.0);
    let avail_w = if ui.available_width().is_finite() {
        ui.available_width().max(min_w)
    } else {
        min_w
    };
    let (_, raw_rect) = ui.allocate_space(Vec2::new(avail_w, row_h));
    let visible = ui.is_rect_visible(raw_rect);
    let (text_pos, max_text_w) = if let Some((prev_spec, prev_pos, prev_max_w)) = cached_pos
        && prev_spec.raw_rect == raw_rect
        && (prev_spec.galley_w - galley.size().x).abs() <= f32::EPSILON
    {
        (prev_pos, prev_max_w)
    } else {
        let rect_x0 = snap_px_inv(raw_rect.min.x, ppp, inv_ppp);
        let bar_x = snap_px_inv(rect_x0 + 1.0, ppp, inv_ppp);
        let bar_max_x = snap_px_inv(bar_x + 3.0, ppp, inv_ppp);
        let text_x = snap_px_inv(bar_max_x + 6.0, ppp, inv_ppp);
        let text_y = snap_px_inv(raw_rect.center().y - galley.size().y * 0.5, ppp, inv_ppp);
        let rect_max_x = snap_px_inv(raw_rect.max.x, ppp, inv_ppp);
        let max_text_w = (rect_max_x - text_x - 4.0).max(0.0);
        (egui::Pos2::new(text_x, text_y), max_text_w)
    };
    if visible && !galley.is_empty() {
        if galley.size().x <= max_text_w {
            out_shapes.push(Shape::galley(
                text_pos,
                Arc::clone(galley),
                colors.text_primary,
            ));
        } else {
            let text_clip = Rect::from_min_max(
                egui::pos2(text_pos.x, raw_rect.min.y),
                egui::pos2(text_pos.x + max_text_w, raw_rect.max.y),
            );
            let painter = ui.painter();
            painter
                .with_clip_rect(painter.clip_rect().intersect(text_clip))
                .galley(text_pos, Arc::clone(galley), colors.text_primary);
        }
    }
    if a11y {
        let lbl_id = ui.scope_id().with(("extra_fast_cyber_hdr", galley.text()));
        let label_rect = Rect::from_min_size(
            text_pos,
            Vec2::new(galley.size().x.min(max_text_w), galley.size().y),
        );
        ui.interact(label_rect, lbl_id, Sense::hover())
            .widget_info(|| WidgetInfo::labeled(Role::Label, true, galley.text()));
    }
    (
        HeaderQuadSpec {
            raw_rect,
            galley_w: galley.size().x,
            visible,
        },
        text_pos,
        max_text_w,
    )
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
            painter.rect_filled(bar_rect, CornerRadius::ZERO, colors.accent);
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
        } else {
            painter.rect_filled(bar_rect, CornerRadius::ZERO, colors.accent);
        }
    }
    if a11y {
        let lbl_id = ui.scope_id().with(("extra_fast_cyber_hdr", galley.text()));
        let label_rect = Rect::from_min_size(
            egui::pos2(text_x, text_y),
            Vec2::new(galley.size().x.min(max_text_w), galley.size().y),
        );
        ui.interact(label_rect, lbl_id, Sense::hover())
            .widget_info(|| WidgetInfo::labeled(Role::Label, true, galley.text()));
        lbl_id
    } else {
        egui::Id::NULL
    }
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

#[cfg(test)]
mod hud_tests {
    use super::{
        blend_color, fast_paint_visuals_section_header, fast_prepare_visuals_header_text_cached,
        hud_colors_from_visuals,
    };
    use egui::{Color32, TextStyle};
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

    #[test]
    fn n27_equal_length_section_titles_have_distinct_accesskit_ids() {
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_fast_font_definitions());
        let mut ids = (egui::Id::NULL, egui::Id::NULL);
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let colors = hud_colors_from_visuals(ui.visuals());
            let font = TextStyle::Body.resolve(ui.style());
            let g1 = ui.fonts_mut(|f| {
                f.layout_no_wrap("Alpha".to_owned(), font.clone(), colors.text_primary)
            });
            let g2 =
                ui.fonts_mut(|f| f.layout_no_wrap("Omega".to_owned(), font, colors.text_primary));
            ids.0 = fast_paint_visuals_section_header(ui, &g1, &colors, true);
            ids.1 = fast_paint_visuals_section_header(ui, &g2, &colors, true);
            let mut shapes = Vec::new();
            let _ = fast_prepare_visuals_header_text_cached(
                ui,
                &g1,
                &colors,
                true,
                1.0,
                1.0,
                None,
                &mut shapes,
            );
            let _ = fast_prepare_visuals_header_text_cached(
                ui,
                &g2,
                &colors,
                true,
                1.0,
                1.0,
                None,
                &mut shapes,
            );
        });
        out.textures_delta.clear();
        assert_ne!(
            ids.0, ids.1,
            "equal-length titles must not collide in egui::Id"
        );
    }
}
