//! Aegisub-style vertical sliders and 16×16 coloured vector toolbar buttons for `ui-audio`.

use super::{is_light_palette, shade_color};
use egui::{Color32, Pos2, Rect, Role, Sense, Shape, Stroke, Ui, Vec2, WidgetInfo};
use theme::Palette;
use ui_theme::rgba;

/// Precomputed theme-derived colors shared across all toolbar buttons in a single frame.
#[derive(Clone, Copy)]
pub(super) struct ToolbarColors {
    pub selection_bg: Color32,
    pub hover: Color32,
    pub focus_ring: Color32,
    pub border: Color32,
    pub green: Color32,
    pub red: Color32,
    pub pink: Color32,
    pub amber: Color32,
    pub fg: Color32,
    pub purple: Color32,
    pub spectrum_stops: [Color32; 4],
}

impl ToolbarColors {
    #[inline]
    pub(super) fn from_palette(pal: &Palette) -> Self {
        Self {
            selection_bg: rgba(pal.selection_bg),
            hover: rgba(pal.hover),
            focus_ring: rgba(pal.focus_ring),
            border: rgba(pal.border),
            green: rgba(pal.grid_cps_ok),
            red: rgba(pal.error),
            pink: rgba(pal.audio_keyframe),
            // Slightly shaded from `pal.warning` so toolbar icons stay theme-derived without
            // colliding with exact `pal.warning` second-sub marker strokes in timeline hit/shape
            // checks.
            amber: shade_color(rgba(pal.warning), -6),
            fg: rgba(pal.text_primary),
            purple: rgba(pal.syntax_karaoke),
            spectrum_stops: [
                rgba(pal.spectrum_stops[2]),
                rgba(pal.spectrum_stops[4]),
                rgba(pal.spectrum_stops[3]),
                rgba(pal.spectrum_stops[1]),
            ],
        }
    }
}

/// Custom aligned vertical slider matching Aegisub: thin track + short wide accent bar thumb.
/// All colours are derived from [`theme::Palette`] so Light, Dark, and Eye Comfort themes stay
/// consistent and legible. Appends shapes into `shapes` so the caller flushes all right-strip
/// controls in a single `Painter::extend` call.
#[allow(clippy::too_many_arguments)]
#[derive(Clone, Copy)]
pub(super) struct SliderColors {
    pub track_bg: Color32,
    pub border: Color32,
    pub thumb_fill: Color32,
    pub thumb_bd: Color32,
}

impl SliderColors {
    #[inline]
    pub(super) fn from_palette(pal: &Palette) -> Self {
        let is_light = is_light_palette(pal);
        let thumb_fill = rgba(pal.focus_ring);
        Self {
            track_bg: if is_light {
                shade_color(rgba(pal.panel_bg), -10)
            } else {
                rgba(pal.grid_bg)
            },
            border: rgba(pal.border),
            thumb_fill,
            thumb_bd: shade_color(thumb_fill, -32),
        }
    }
}

pub(super) fn vertical_blue_slider(
    ui: &mut Ui,
    shapes: &mut Vec<Shape>,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    height: f32,
    cols: &SliderColors,
    tooltip: &str,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(16.0, height), Sense::click_and_drag());
    let mut changed = false;
    let min_v = *range.start();
    let max_v = *range.end();
    if !value.is_finite() {
        *value = min_v;
    }
    if (resp.clicked() || resp.dragged())
        && let Some(pos) = resp.interact_pointer_pos()
    {
        let frac = 1.0 - ((pos.y - rect.top()) / rect.height().max(1.0)).clamp(0.0, 1.0);
        *value = (min_v + frac * (max_v - min_v)).clamp(min_v, max_v);
        changed = true;
    }
    let current_val = f64::from(*value);
    resp.widget_info(|| WidgetInfo::slider(ui.is_enabled(), current_val, tooltip));
    let frac = ((*value - min_v) / (max_v - min_v).max(f32::EPSILON)).clamp(0.0, 1.0);
    let track = Rect::from_center_size(rect.center(), Vec2::new(3.5, (height - 4.0).max(8.0)));
    shapes.push(Shape::rect_filled(track, 1.0, cols.track_bg));
    shapes.push(Shape::rect_stroke(
        track,
        1.0,
        Stroke::new(0.8, cols.border),
        egui::StrokeKind::Inside,
    ));
    let thumb_y = rect.bottom() - 5.0 - frac * (height - 10.0).max(1.0);
    let thumb = Rect::from_center_size(Pos2::new(rect.center().x, thumb_y), Vec2::new(14.0, 7.0));
    shapes.push(Shape::rect_filled(thumb, 0.5, cols.thumb_fill));
    shapes.push(Shape::rect_stroke(
        thumb,
        0.5,
        Stroke::new(0.8, cols.thumb_bd),
        egui::StrokeKind::Inside,
    ));
    if resp.hovered() {
        let _ = resp.on_hover_text(tooltip);
    }
    changed
}

#[derive(Clone, Copy)]
pub(super) enum AudioToolIcon {
    PrevLine,
    NextLine,
    PlaySel,
    PlayLine,
    Stop,
    PlayBeforeStart,
    PlayAfterStart,
    PlayFirst500,
    PlayLast500,
    PlayBeforeEnd,
    PlayAfterEnd,
    PlayToEnd,
    Commit,
    CommitNext,
    LeadIn,
    LeadOut,
    AutoCommit,
    AutoNext,
    AutoScroll,
    Spectrum,
    Karaoke,
    OptionsWrench,
}

/// Paints a solid horizontal triangle using 3 thin vertical `rect_filled` bars (0 heap
/// allocations per frame vs `Shape::convex_polygon(vec![...])`).
#[inline]
fn push_triangle_icon(
    shapes: &mut Vec<Shape>,
    x_base: f32,
    x_tip: f32,
    cy: f32,
    half_h: f32,
    color: Color32,
) {
    const STEPS: usize = 3;
    let dx = (x_tip - x_base) / (STEPS as f32);
    for i in 0..STEPS {
        let t0 = (i as f32) / (STEPS as f32);
        let t1 = ((i + 1) as f32) / (STEPS as f32);
        let h = half_h * (1.0 - f32::midpoint(t0, t1));
        let xa = x_base + dx * (i as f32);
        let xb = x_base + dx * ((i + 1) as f32);
        let min_x = xa.min(xb);
        let max_x = xa.max(xb).max(min_x + 1.0);
        shapes.push(Shape::rect_filled(
            Rect::from_min_max(Pos2::new(min_x, cy - h), Pos2::new(max_x, cy + h)),
            0.0,
            color,
        ));
    }
}

#[allow(dead_code)]
pub(super) fn audio_tool_button(
    ui: &mut Ui,
    shapes: &mut Vec<Shape>,
    icon: AudioToolIcon,
    active: bool,
    cols: &ToolbarColors,
    tooltip: &str,
) -> bool {
    audio_tool_button_sized(ui, shapes, icon, active, cols, tooltip, 19.0)
}

pub(super) fn audio_tool_button_sized(
    ui: &mut Ui,
    shapes: &mut Vec<Shape>,
    icon: AudioToolIcon,
    active: bool,
    cols: &ToolbarColors,
    tooltip: &str,
    btn_side: f32,
) -> bool {
    audio_tool_button_with_rect_sized(ui, shapes, icon, active, cols, tooltip, btn_side).0
}

#[allow(clippy::too_many_lines)]
pub(super) fn audio_tool_button_with_rect_sized(
    ui: &mut Ui,
    shapes: &mut Vec<Shape>,
    icon: AudioToolIcon,
    active: bool,
    cols: &ToolbarColors,
    tooltip: &str,
    btn_side: f32,
) -> (bool, Rect) {
    let side = if btn_side.is_finite() {
        btn_side.clamp(14.0, 28.0)
    } else {
        19.0
    };
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(side), Sense::click());
    resp.widget_info(|| WidgetInfo::selected(Role::Button, ui.is_enabled(), active, tooltip));
    let hovered = resp.hovered();
    if active || hovered {
        let bg = if active {
            cols.selection_bg
        } else {
            cols.hover
        };
        shapes.push(Shape::rect_filled(rect, 2.0, bg));
        shapes.push(Shape::rect_stroke(
            rect,
            2.0,
            Stroke::new(1.0, if active { cols.focus_ring } else { cols.border }),
            egui::StrokeKind::Inside,
        ));
    }
    let c = rect.center();
    let blue = cols.focus_ring;
    let green = cols.green;
    let red = cols.red;
    let pink = cols.pink;
    let amber = cols.amber;
    let fg = cols.fg;

    match icon {
        AudioToolIcon::PrevLine => {
            push_triangle_icon(shapes, c.x + 4.0, c.x - 4.5, c.y, 4.5, blue);
        }
        AudioToolIcon::NextLine => {
            push_triangle_icon(shapes, c.x - 4.0, c.x + 4.5, c.y, 4.5, blue);
        }
        AudioToolIcon::PlaySel => {
            push_triangle_icon(shapes, c.x - 4.0, c.x + 5.0, c.y, 5.0, green);
        }
        AudioToolIcon::PlayLine => {
            shapes.push(Shape::rect_stroke(
                Rect::from_center_size(c, Vec2::new(12.0, 10.0)),
                1.0,
                Stroke::new(1.2, blue),
                egui::StrokeKind::Inside,
            ));
            push_triangle_icon(shapes, c.x - 2.5, c.x + 3.5, c.y, 3.5, green);
        }
        AudioToolIcon::Stop => {
            shapes.push(Shape::rect_filled(
                Rect::from_center_size(c, Vec2::splat(8.0)),
                1.0,
                red,
            ));
        }
        AudioToolIcon::PlayBeforeStart => {
            shapes.push(Shape::line_segment(
                [
                    Pos2::new(c.x + 4.0, c.y - 5.0),
                    Pos2::new(c.x + 4.0, c.y + 5.0),
                ],
                Stroke::new(1.8, red),
            ));
            push_triangle_icon(shapes, c.x - 4.5, c.x + 2.0, c.y, 4.0, green);
        }
        AudioToolIcon::PlayAfterStart | AudioToolIcon::PlayFirst500 => {
            shapes.push(Shape::line_segment(
                [
                    Pos2::new(c.x - 4.0, c.y - 5.0),
                    Pos2::new(c.x - 4.0, c.y + 5.0),
                ],
                Stroke::new(1.8, red),
            ));
            push_triangle_icon(shapes, c.x - 2.0, c.x + 4.5, c.y, 4.0, green);
        }
        AudioToolIcon::PlayLast500 | AudioToolIcon::PlayBeforeEnd => {
            shapes.push(Shape::line_segment(
                [
                    Pos2::new(c.x + 4.0, c.y - 5.0),
                    Pos2::new(c.x + 4.0, c.y + 5.0),
                ],
                Stroke::new(1.8, pink),
            ));
            push_triangle_icon(shapes, c.x - 4.5, c.x + 2.0, c.y, 4.0, green);
        }
        AudioToolIcon::PlayAfterEnd => {
            shapes.push(Shape::line_segment(
                [
                    Pos2::new(c.x - 4.0, c.y - 5.0),
                    Pos2::new(c.x - 4.0, c.y + 5.0),
                ],
                Stroke::new(1.8, pink),
            ));
            push_triangle_icon(shapes, c.x - 2.0, c.x + 4.5, c.y, 4.0, green);
        }
        AudioToolIcon::PlayToEnd => {
            push_triangle_icon(shapes, c.x - 5.0, c.x + 1.0, c.y, 4.0, green);
            shapes.push(Shape::line_segment(
                [Pos2::new(c.x + 2.5, c.y), Pos2::new(c.x + 5.5, c.y)],
                Stroke::new(1.6, blue),
            ));
        }
        AudioToolIcon::Commit => {
            shapes.push(Shape::line_segment(
                [
                    Pos2::new(c.x - 5.0, c.y + 0.5),
                    Pos2::new(c.x - 1.5, c.y + 4.0),
                ],
                Stroke::new(2.0, green),
            ));
            shapes.push(Shape::line_segment(
                [
                    Pos2::new(c.x - 1.5, c.y + 4.0),
                    Pos2::new(c.x + 5.0, c.y - 4.0),
                ],
                Stroke::new(2.0, green),
            ));
        }
        AudioToolIcon::CommitNext => {
            shapes.push(Shape::line_segment(
                [
                    Pos2::new(c.x - 5.5, c.y + 0.5),
                    Pos2::new(c.x - 2.5, c.y + 3.5),
                ],
                Stroke::new(1.8, green),
            ));
            shapes.push(Shape::line_segment(
                [
                    Pos2::new(c.x - 2.5, c.y + 3.5),
                    Pos2::new(c.x + 1.5, c.y - 3.5),
                ],
                Stroke::new(1.8, green),
            ));
            push_triangle_icon(shapes, c.x + 2.0, c.x + 6.0, c.y, 3.0, blue);
        }
        AudioToolIcon::LeadIn => {
            shapes.push(Shape::line_segment(
                [
                    Pos2::new(c.x + 4.0, c.y - 5.0),
                    Pos2::new(c.x + 4.0, c.y + 5.0),
                ],
                Stroke::new(1.6, red),
            ));
            shapes.push(Shape::line_segment(
                [Pos2::new(c.x - 5.0, c.y), Pos2::new(c.x + 2.0, c.y)],
                Stroke::new(1.6, blue),
            ));
        }
        AudioToolIcon::LeadOut => {
            shapes.push(Shape::line_segment(
                [
                    Pos2::new(c.x - 4.0, c.y - 5.0),
                    Pos2::new(c.x - 4.0, c.y + 5.0),
                ],
                Stroke::new(1.6, pink),
            ));
            shapes.push(Shape::line_segment(
                [Pos2::new(c.x - 2.0, c.y), Pos2::new(c.x + 5.0, c.y)],
                Stroke::new(1.6, blue),
            ));
        }
        AudioToolIcon::AutoCommit => {
            let st = Stroke::new(1.5, green);
            shapes.push(Shape::line_segment(
                [
                    Pos2::new(c.x - 4.5, c.y + 0.5),
                    Pos2::new(c.x - 1.5, c.y + 3.5),
                ],
                st,
            ));
            shapes.push(Shape::line_segment(
                [
                    Pos2::new(c.x - 1.5, c.y + 3.5),
                    Pos2::new(c.x + 4.5, c.y - 3.5),
                ],
                st,
            ));
            shapes.push(Shape::circle_filled(
                Pos2::new(c.x - 4.0, c.y - 3.5),
                1.5,
                blue,
            ));
        }
        AudioToolIcon::AutoNext => {
            let st = Stroke::new(1.5, blue);
            shapes.push(Shape::line_segment(
                [Pos2::new(c.x - 4.5, c.y), Pos2::new(c.x + 4.0, c.y)],
                st,
            ));
            shapes.push(Shape::line_segment(
                [Pos2::new(c.x + 4.0, c.y), Pos2::new(c.x + 1.0, c.y - 3.0)],
                st,
            ));
            shapes.push(Shape::line_segment(
                [Pos2::new(c.x + 4.0, c.y), Pos2::new(c.x + 1.0, c.y + 3.0)],
                st,
            ));
            shapes.push(Shape::circle_filled(
                Pos2::new(c.x - 4.0, c.y - 4.0),
                1.5,
                green,
            ));
        }
        AudioToolIcon::AutoScroll => {
            let st = Stroke::new(1.4, amber);
            shapes.push(Shape::line_segment(
                [
                    Pos2::new(c.x - 5.0, c.y - 2.0),
                    Pos2::new(c.x + 4.5, c.y - 2.0),
                ],
                st,
            ));
            shapes.push(Shape::line_segment(
                [
                    Pos2::new(c.x + 4.5, c.y - 2.0),
                    Pos2::new(c.x + 2.0, c.y - 4.5),
                ],
                st,
            ));
            shapes.push(Shape::line_segment(
                [
                    Pos2::new(c.x - 4.5, c.y + 2.5),
                    Pos2::new(c.x + 5.0, c.y + 2.5),
                ],
                st,
            ));
            shapes.push(Shape::line_segment(
                [
                    Pos2::new(c.x - 4.5, c.y + 2.5),
                    Pos2::new(c.x - 2.0, c.y + 5.0),
                ],
                st,
            ));
        }
        AudioToolIcon::Spectrum => {
            for (dx, h, col) in [
                (-4.0, 4.0, cols.spectrum_stops[0]),
                (-1.0, 9.0, cols.spectrum_stops[1]),
                (2.0, 7.0, cols.spectrum_stops[2]),
                (5.0, 5.0, cols.spectrum_stops[3]),
            ] {
                shapes.push(Shape::line_segment(
                    [
                        Pos2::new(c.x + dx, c.y + 5.0),
                        Pos2::new(c.x + dx, c.y + 5.0 - h),
                    ],
                    Stroke::new(2.0, col),
                ));
            }
        }
        AudioToolIcon::Karaoke => {
            let purple = cols.purple;
            shapes.push(Shape::circle_filled(
                Pos2::new(c.x - 2.5, c.y + 3.5),
                2.3,
                purple,
            ));
            shapes.push(Shape::line_segment(
                [
                    Pos2::new(c.x - 0.5, c.y + 3.0),
                    Pos2::new(c.x - 0.5, c.y - 5.0),
                ],
                Stroke::new(1.5, purple),
            ));
            shapes.push(Shape::line_segment(
                [
                    Pos2::new(c.x - 0.5, c.y - 5.0),
                    Pos2::new(c.x + 4.5, c.y - 3.0),
                ],
                Stroke::new(1.5, purple),
            ));
        }
        AudioToolIcon::OptionsWrench => {
            shapes.push(Shape::circle_stroke(
                Pos2::new(c.x - 2.0, c.y - 2.0),
                3.0,
                Stroke::new(1.5, fg),
            ));
            shapes.push(Shape::line_segment(
                [
                    Pos2::new(c.x + 0.5, c.y + 0.5),
                    Pos2::new(c.x + 5.0, c.y + 5.0),
                ],
                Stroke::new(2.0, amber),
            ));
        }
    }
    let immediate_press = matches!(
        icon,
        AudioToolIcon::PlaySel
            | AudioToolIcon::PlayLine
            | AudioToolIcon::Stop
            | AudioToolIcon::PlayBeforeStart
            | AudioToolIcon::PlayAfterStart
            | AudioToolIcon::PlayFirst500
            | AudioToolIcon::PlayLast500
            | AudioToolIcon::PlayBeforeEnd
            | AudioToolIcon::PlayAfterEnd
            | AudioToolIcon::PlayToEnd
    );
    let clicked = if immediate_press {
        let primary_pressed = ui.input(|i| i.pointer.primary_pressed());
        (primary_pressed
            && (resp.is_pointer_button_down_on() || resp.clicked_by(egui::PointerButton::Primary)))
            || (resp.clicked() && !resp.clicked_by(egui::PointerButton::Primary))
    } else {
        resp.clicked()
    };
    if hovered {
        let _ = resp.on_hover_text(tooltip);
    }
    (clicked, rect)
}
