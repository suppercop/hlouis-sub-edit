//! Shared Accel World 4-tier Cyber-HUD chrome, physical-pixel snapping, and critically
//! damped iOS spring transitions (`W18-UI-01`, `W18-UI-02`) for `ui-dialogs`.

use egui::{Color32, CornerRadius, Frame, Id, Margin, Rect, Shape, Stroke, TextStyle, Ui, Vec2};
use std::sync::Arc;
use theme::Palette;
use ui_theme::{
    eval_modal_open_spring, fast_paint_cyber_section_header_in_rect, paint_cyber_elevation_edges,
    paint_cyber_section_header, rgba, snap_px, snap_rect_px,
};

#[derive(Clone, Copy)]
pub(crate) struct VisualsHudColors {
    pub dialog_bg: Color32,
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
        dialog_bg,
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

/// Evaluates the iOS critically damped modal open spring (`0.0..=1.0`, settled = `1.0` with `0`
/// steady-state allocations or repaints) and paints a brief Cyber-HUD accent reveal line only
/// while `t < 0.999`.
#[inline]
pub(crate) fn eval_and_paint_modal_reveal(ui: &Ui, id: Id, palette: &Palette) -> f32 {
    let t = eval_modal_open_spring(ui.ctx(), id, true);
    if t < 0.999 {
        let clip = ui.clip_rect();
        if clip.is_finite() && clip.width() > 8.0 {
            let ppp = ui.ctx().pixels_per_point().clamp(0.5, 16.0);
            let y = snap_px(clip.top() + 1.0, ppp);
            let x0 = snap_px(clip.left() + 4.0, ppp);
            let span = (clip.width() - 8.0).max(0.0) * t.clamp(0.0, 1.0);
            let x1 = snap_px(x0 + span, ppp);
            if x1 > x0 {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let a = ((1.0 - t * 0.45) * 220.0).round().clamp(40.0, 220.0) as u8;
                let c = palette.cyber_header_accent;
                let col = Color32::from_rgba_unmultiplied(c.r, c.g, c.b, a);
                ui.painter().line_segment(
                    [egui::pos2(x0, y), egui::pos2(x1, y)],
                    Stroke::new(1.5 / ppp, col),
                );
            }
        }
    }
    t
}

/// Tier 2 raised Cyber-HUD card with Accel World chamfered section header and crisp `1 px` rim edges.
pub(crate) fn cyber_card<R>(
    ui: &mut Ui,
    palette: &Palette,
    title: &str,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    cyber_card_with_margin(ui, palette, title, Margin::symmetric(10, 8), add_contents)
}

/// Compact-margin variant of [`cyber_card`] for dense layouts like `Select` and `Find / Replace`.
pub(crate) fn cyber_card_tight<R>(
    ui: &mut Ui,
    palette: &Palette,
    title: &str,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    cyber_card_with_margin(ui, palette, title, Margin::symmetric(8, 5), add_contents)
}

fn cyber_card_with_margin<R>(
    ui: &mut Ui,
    palette: &Palette,
    title: &str,
    margin: Margin,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    let mut frame = ui_theme::cyber_card_frame(palette);
    frame.inner_margin = margin;
    let resp = frame.show(ui, |ui| {
        ui.vertical(|ui| {
            ui.set_min_width(ui.available_width());
            if !title.is_empty() {
                paint_cyber_section_header(ui, palette, title);
                ui.add_space(3.0);
            }
            add_contents(ui)
        })
        .inner
    });
    let ppp = ui.ctx().pixels_per_point();
    paint_cyber_elevation_edges(
        ui.painter(),
        snap_rect_px(resp.response.rect, ppp),
        palette,
        2,
        4.0,
    );
    resp.inner
}

/// Tier 0 recessed Cyber-HUD well for lists, previews, tables, and log panes.
pub(crate) fn cyber_well<R>(
    ui: &mut Ui,
    palette: &Palette,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    let resp = ui_theme::cyber_well_frame(palette).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        add_contents(ui)
    });
    let ppp = ui.ctx().pixels_per_point();
    paint_cyber_elevation_edges(
        ui.painter(),
        snap_rect_px(resp.response.rect, ppp),
        palette,
        0,
        3.0,
    );
    resp.inner
}

/// Paints Tier 2 / Tier 0 Cyber-HUD elevation edges using only [`VisualsHudColors`].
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

pub(crate) fn paint_visuals_section_header(ui: &mut Ui, colors: &VisualsHudColors, title: &str) {
    let ppp = ui.ctx().pixels_per_point().clamp(0.5, 16.0);
    let one_px = 1.0 / ppp;
    let font = TextStyle::Body.resolve(ui.style());
    let galley = ui.fonts_mut(|f| f.layout_no_wrap(title.to_owned(), font, colors.text_primary));
    let text_h = galley.size().y.clamp(12.0, 28.0);
    let row_h = (text_h + 6.0).ceil();
    let min_w = (galley.size().x + 24.0).max(80.0);
    let avail_w = if ui.available_width().is_finite() {
        ui.available_width().max(min_w)
    } else {
        min_w
    };
    let (_, raw_rect) = ui.allocate_space(Vec2::new(avail_w, row_h));
    if !ui.is_rect_visible(raw_rect) {
        return;
    }
    let rect = snap_rect_px(raw_rect, ppp);
    let painter = ui.painter();
    let bar_x = snap_px(rect.min.x + 1.0, ppp);
    let bar_top = snap_px(rect.min.y + 3.0, ppp);
    let bar_bot = snap_px(rect.max.y - 3.0, ppp);
    let bar_rect = Rect::from_min_max(
        egui::pos2(bar_x, bar_top),
        egui::pos2(snap_px(bar_x + 3.0, ppp), bar_bot),
    );
    painter.rect_filled(bar_rect, CornerRadius::ZERO, colors.accent);

    let text_x = snap_px(bar_rect.max.x + 6.0, ppp);
    let text_y = snap_px(rect.center().y - galley.size().y * 0.5, ppp);
    let max_text_w = (rect.max.x - text_x - 4.0).max(0.0);
    if galley.size().x <= max_text_w {
        painter.galley(
            egui::Pos2::new(text_x, text_y),
            Arc::clone(&galley),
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
                Arc::clone(&galley),
                colors.text_primary,
            );
    }
    if cfg!(debug_assertions) || ui.ctx().has_accesskit_node(egui::accesskit_root_id()) {
        let label_rect = Rect::from_min_size(
            egui::pos2(text_x, text_y),
            Vec2::new(galley.size().x.min(max_text_w), galley.size().y),
        );
        ui.interact(
            label_rect,
            ui.scope_id().with(("cyber_vis_section_header", title)),
            egui::Sense::hover(),
        )
        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, title));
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

/// Visuals-based Tier 2 Cyber-HUD card for standalone widgets lacking `&Palette`.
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

/// Visuals-based Tier 0 recessed Cyber-HUD well for standalone widgets lacking `&Palette`.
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

#[allow(clippy::too_many_arguments)]
fn paint_fast_cached_card_shell(
    ui: &mut Ui,
    outer: Rect,
    hdr_rect: Rect,
    ppp: f32,
    one_px: f32,
    palette: &Palette,
    title_galley: &Arc<egui::Galley>,
    a11y: bool,
    shapes_buf: &mut Vec<Shape>,
) {
    shapes_buf.clear();
    shapes_buf.push(Shape::Rect(egui::epaint::RectShape::new(
        outer,
        CornerRadius::same(4),
        rgba(palette.elevated_card_bg),
        Stroke::new(one_px, rgba(palette.border)),
        egui::StrokeKind::Inside,
    )));
    ui_theme::push_cyber_elevation_edges_ppp(shapes_buf, outer, ppp, palette, 2, 4.0);
    let hdr_pushed = ui_theme::push_cyber_section_header_in_rect(
        shapes_buf,
        ui,
        hdr_rect,
        ppp,
        palette,
        title_galley,
        a11y,
    );
    ui.painter().extend(shapes_buf.drain(..));
    if !hdr_pushed {
        fast_paint_cyber_section_header_in_rect(ui, hdr_rect, ppp, palette, title_galley, a11y);
    }
}

/// Zero-allocation painter card wrapper used in Criterion-sensitive hot dialogs (TPP).
/// On steady frames where `height_slot` matches `layout_sig`, draws the Tier 2 fill, stroke,
/// elevation rims, and section header in ONE batched `painter.extend` call (`1` `Graphics` lock,
/// `0` `Shape::Noop` slots, `0` heap allocations).
#[allow(clippy::too_many_arguments)]
pub(crate) fn fast_inline_cyber_card_cached<R>(
    ui: &mut Ui,
    ppp: f32,
    palette: &Palette,
    outer_left: f32,
    card_w: f32,
    title_galley: &Arc<egui::Galley>,
    a11y: bool,
    shapes_buf: &mut Vec<Shape>,
    height_slot: &mut Option<(u64, f32)>,
    layout_sig: u64,
    body: impl FnOnce(&mut Ui) -> R,
) -> (Rect, R) {
    let ppp = if ppp.is_finite() {
        ppp.clamp(0.5, 16.0)
    } else {
        1.0
    };
    let one_px = 1.0 / ppp;
    let y_top = snap_px(ui.cursor().top(), ppp);
    let text_h = title_galley.size().y.clamp(12.0, 28.0);
    let hdr_h = (text_h + 6.0).ceil();
    let inner_min_x = ui.cursor().left();
    let avail_w = if ui.available_width().is_finite() {
        ui.available_width()
            .max((title_galley.size().x + 24.0).max(80.0))
    } else {
        (title_galley.size().x + 24.0).max(80.0)
    };
    let hdr_top = ui.cursor().top() + 5.0;
    let hdr_rect = Rect::from_min_size(egui::pos2(inner_min_x, hdr_top), Vec2::new(avail_w, hdr_h));

    if let Some((cached_sig, cached_h)) = *height_slot
        && cached_sig == layout_sig
        && cached_h >= 28.0
    {
        let outer_bottom = snap_px(y_top + cached_h, ppp);
        let outer = snap_rect_px(
            Rect::from_min_max(
                egui::pos2(outer_left, y_top),
                egui::pos2(outer_left + card_w, outer_bottom),
            ),
            ppp,
        );
        paint_fast_cached_card_shell(
            ui,
            outer,
            hdr_rect,
            ppp,
            one_px,
            palette,
            title_galley,
            a11y,
            shapes_buf,
        );

        ui.add_space(5.0 + hdr_h + 3.0);
        let inner = body(ui);
        let actual_bottom = snap_px((ui.min_rect().max.y + 7.0).max(y_top + 28.0), ppp);
        if (actual_bottom - outer_bottom).abs() > 0.5 {
            *height_slot = Some((layout_sig, actual_bottom - y_top));
            ui.ctx().request_repaint();
        }
        let final_bottom = actual_bottom.max(outer_bottom);
        let dy = (final_bottom - ui.cursor().top()).max(0.0);
        if dy > 0.0 {
            ui.add_space(dy);
        }
        return (outer, inner);
    }

    let bg_slot = ui.painter().add(Shape::Noop);
    ui.add_space(5.0 + hdr_h + 3.0);
    let inner = body(ui);
    let outer_bottom = snap_px((ui.min_rect().max.y + 7.0).max(y_top + 28.0), ppp);
    *height_slot = Some((layout_sig, outer_bottom - y_top));
    let outer = snap_rect_px(
        Rect::from_min_max(
            egui::pos2(outer_left, y_top),
            egui::pos2(outer_left + card_w, outer_bottom),
        ),
        ppp,
    );
    shapes_buf.clear();
    let hdr_pushed = ui_theme::push_cyber_section_header_in_rect(
        shapes_buf,
        ui,
        hdr_rect,
        ppp,
        palette,
        title_galley,
        a11y,
    );
    ui_theme::push_cyber_elevation_edges_ppp(shapes_buf, outer, ppp, palette, 2, 4.0);
    let painter = ui.painter();
    painter.set(
        bg_slot,
        Shape::Rect(egui::epaint::RectShape::new(
            outer,
            CornerRadius::same(4),
            rgba(palette.elevated_card_bg),
            Stroke::new(one_px, rgba(palette.border)),
            egui::StrokeKind::Inside,
        )),
    );
    if !shapes_buf.is_empty() {
        painter.extend(shapes_buf.drain(..));
    }
    if !hdr_pushed {
        fast_paint_cyber_section_header_in_rect(ui, hdr_rect, ppp, palette, title_galley, a11y);
    }
    let dy = (outer_bottom - ui.cursor().top()).max(0.0);
    if dy > 0.0 {
        ui.add_space(dy);
    }
    (outer, inner)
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
