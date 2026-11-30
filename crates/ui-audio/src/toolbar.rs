//! Aegisub-style vertical sliders and 16×16 coloured vector toolbar buttons for `ui-audio`.

use super::is_light_palette;
use egui::{Color32, Pos2, Rect, Sense, Stroke, Ui, Vec2};
use theme::Palette;
use ui_theme::rgba;

/// Custom aligned vertical slider matching Aegisub: thin light track + short wide blue bar thumb.
pub(super) fn vertical_blue_slider(
    ui: &mut Ui,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    height: f32,
    pal: &Palette,
    tooltip: &str,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(16.0, height), Sense::click_and_drag());
    let mut changed = false;
    let min_v = *range.start();
    let max_v = *range.end();
    if (resp.clicked() || resp.dragged())
        && let Some(pos) = resp.interact_pointer_pos()
    {
        let frac = 1.0 - ((pos.y - rect.top()) / rect.height().max(1.0)).clamp(0.0, 1.0);
        *value = (min_v + frac * (max_v - min_v)).clamp(min_v, max_v);
        changed = true;
    }
    let frac = ((*value - min_v) / (max_v - min_v).max(f32::EPSILON)).clamp(0.0, 1.0);
    let is_light = is_light_palette(pal);
    let p = ui.painter();
    let track = Rect::from_center_size(rect.center(), Vec2::new(3.5, (height - 4.0).max(8.0)));
    let track_bg = if is_light {
        Color32::from_rgb(232, 234, 238)
    } else {
        rgba(pal.grid_bg)
    };
    p.rect_filled(track, 1.0, track_bg);
    p.rect_stroke(
        track,
        1.0,
        Stroke::new(0.8, rgba(pal.border)),
        egui::StrokeKind::Inside,
    );
    let thumb_y = rect.bottom() - 5.0 - frac * (height - 10.0).max(1.0);
    let thumb = Rect::from_center_size(Pos2::new(rect.center().x, thumb_y), Vec2::new(14.0, 7.0));
    let thumb_fill = if is_light {
        Color32::from_rgb(0, 120, 215)
    } else {
        Color32::from_rgb(76, 146, 224)
    };
    let thumb_bd = if is_light {
        Color32::from_rgb(0, 90, 168)
    } else {
        Color32::from_rgb(48, 104, 174)
    };
    p.rect_filled(thumb, 0.5, thumb_fill);
    p.rect_stroke(
        thumb,
        0.5,
        Stroke::new(0.8, thumb_bd),
        egui::StrokeKind::Inside,
    );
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
fn paint_triangle_icon(
    p: &egui::Painter,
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
        p.rect_filled(
            Rect::from_min_max(Pos2::new(min_x, cy - h), Pos2::new(max_x, cy + h)),
            0.0,
            color,
        );
    }
}

#[allow(clippy::too_many_lines)]
pub(super) fn audio_tool_button(
    ui: &mut Ui,
    icon: AudioToolIcon,
    active: bool,
    pal: &Palette,
    tooltip: &str,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(19.0), Sense::click());
    let p = ui.painter();
    let hovered = resp.hovered();
    if active || hovered {
        let bg = if active {
            Color32::from_rgb(198, 224, 250)
        } else {
            rgba(pal.hover)
        };
        p.rect_filled(rect, 2.0, bg);
        p.rect_stroke(
            rect,
            2.0,
            Stroke::new(
                1.0,
                if active {
                    Color32::from_rgb(56, 132, 220)
                } else {
                    rgba(pal.border)
                },
            ),
            egui::StrokeKind::Inside,
        );
    }
    let c = rect.center();
    let blue = Color32::from_rgb(42, 120, 214);
    let green = Color32::from_rgb(38, 168, 84);
    let red = Color32::from_rgb(218, 62, 62);
    let pink = Color32::from_rgb(218, 92, 162);
    let amber = Color32::from_rgb(214, 152, 26);
    let fg = rgba(pal.text_primary);

    match icon {
        AudioToolIcon::PrevLine => {
            paint_triangle_icon(p, c.x + 4.0, c.x - 4.5, c.y, 4.5, blue);
        }
        AudioToolIcon::NextLine => {
            paint_triangle_icon(p, c.x - 4.0, c.x + 4.5, c.y, 4.5, blue);
        }
        AudioToolIcon::PlaySel => {
            paint_triangle_icon(p, c.x - 4.0, c.x + 5.0, c.y, 5.0, green);
        }
        AudioToolIcon::PlayLine => {
            p.rect_stroke(
                Rect::from_center_size(c, Vec2::new(12.0, 10.0)),
                1.0,
                Stroke::new(1.2, blue),
                egui::StrokeKind::Inside,
            );
            paint_triangle_icon(p, c.x - 2.5, c.x + 3.5, c.y, 3.5, green);
        }
        AudioToolIcon::Stop => {
            p.rect_filled(Rect::from_center_size(c, Vec2::splat(8.0)), 1.0, red);
        }
        AudioToolIcon::PlayBeforeStart => {
            p.line_segment(
                [
                    Pos2::new(c.x + 4.0, c.y - 5.0),
                    Pos2::new(c.x + 4.0, c.y + 5.0),
                ],
                Stroke::new(1.8, red),
            );
            paint_triangle_icon(p, c.x - 4.5, c.x + 2.0, c.y, 4.0, green);
        }
        AudioToolIcon::PlayAfterStart | AudioToolIcon::PlayFirst500 => {
            p.line_segment(
                [
                    Pos2::new(c.x - 4.0, c.y - 5.0),
                    Pos2::new(c.x - 4.0, c.y + 5.0),
                ],
                Stroke::new(1.8, red),
            );
            paint_triangle_icon(p, c.x - 2.0, c.x + 4.5, c.y, 4.0, green);
        }
        AudioToolIcon::PlayLast500 | AudioToolIcon::PlayBeforeEnd => {
            p.line_segment(
                [
                    Pos2::new(c.x + 4.0, c.y - 5.0),
                    Pos2::new(c.x + 4.0, c.y + 5.0),
                ],
                Stroke::new(1.8, pink),
            );
            paint_triangle_icon(p, c.x - 4.5, c.x + 2.0, c.y, 4.0, green);
        }
        AudioToolIcon::PlayAfterEnd => {
            p.line_segment(
                [
                    Pos2::new(c.x - 4.0, c.y - 5.0),
                    Pos2::new(c.x - 4.0, c.y + 5.0),
                ],
                Stroke::new(1.8, pink),
            );
            paint_triangle_icon(p, c.x - 2.0, c.x + 4.5, c.y, 4.0, green);
        }
        AudioToolIcon::PlayToEnd => {
            paint_triangle_icon(p, c.x - 5.0, c.x + 1.0, c.y, 4.0, green);
            p.line_segment(
                [Pos2::new(c.x + 2.5, c.y), Pos2::new(c.x + 5.5, c.y)],
                Stroke::new(1.6, blue),
            );
        }
        AudioToolIcon::Commit => {
            p.line_segment(
                [
                    Pos2::new(c.x - 5.0, c.y + 0.5),
                    Pos2::new(c.x - 1.5, c.y + 4.0),
                ],
                Stroke::new(2.0, green),
            );
            p.line_segment(
                [
                    Pos2::new(c.x - 1.5, c.y + 4.0),
                    Pos2::new(c.x + 5.0, c.y - 4.0),
                ],
                Stroke::new(2.0, green),
            );
        }
        AudioToolIcon::CommitNext => {
            p.line_segment(
                [
                    Pos2::new(c.x - 5.5, c.y + 0.5),
                    Pos2::new(c.x - 2.5, c.y + 3.5),
                ],
                Stroke::new(1.8, green),
            );
            p.line_segment(
                [
                    Pos2::new(c.x - 2.5, c.y + 3.5),
                    Pos2::new(c.x + 1.5, c.y - 3.5),
                ],
                Stroke::new(1.8, green),
            );
            paint_triangle_icon(p, c.x + 2.0, c.x + 6.0, c.y, 3.0, blue);
        }
        AudioToolIcon::LeadIn => {
            p.line_segment(
                [
                    Pos2::new(c.x + 4.0, c.y - 5.0),
                    Pos2::new(c.x + 4.0, c.y + 5.0),
                ],
                Stroke::new(1.6, red),
            );
            p.line_segment(
                [Pos2::new(c.x - 5.0, c.y), Pos2::new(c.x + 2.0, c.y)],
                Stroke::new(1.6, blue),
            );
        }
        AudioToolIcon::LeadOut => {
            p.line_segment(
                [
                    Pos2::new(c.x - 4.0, c.y - 5.0),
                    Pos2::new(c.x - 4.0, c.y + 5.0),
                ],
                Stroke::new(1.6, pink),
            );
            p.line_segment(
                [Pos2::new(c.x - 2.0, c.y), Pos2::new(c.x + 5.0, c.y)],
                Stroke::new(1.6, blue),
            );
        }
        AudioToolIcon::AutoCommit => {
            let st = Stroke::new(1.5, green);
            p.line_segment(
                [
                    Pos2::new(c.x - 4.5, c.y + 0.5),
                    Pos2::new(c.x - 1.5, c.y + 3.5),
                ],
                st,
            );
            p.line_segment(
                [
                    Pos2::new(c.x - 1.5, c.y + 3.5),
                    Pos2::new(c.x + 4.5, c.y - 3.5),
                ],
                st,
            );
            p.circle_filled(Pos2::new(c.x - 4.0, c.y - 3.5), 1.5, blue);
        }
        AudioToolIcon::AutoNext => {
            let st = Stroke::new(1.5, blue);
            p.line_segment([Pos2::new(c.x - 4.5, c.y), Pos2::new(c.x + 4.0, c.y)], st);
            p.line_segment(
                [Pos2::new(c.x + 4.0, c.y), Pos2::new(c.x + 1.0, c.y - 3.0)],
                st,
            );
            p.line_segment(
                [Pos2::new(c.x + 4.0, c.y), Pos2::new(c.x + 1.0, c.y + 3.0)],
                st,
            );
            p.circle_filled(Pos2::new(c.x - 4.0, c.y - 4.0), 1.5, green);
        }
        AudioToolIcon::AutoScroll => {
            let st = Stroke::new(1.4, amber);
            p.line_segment(
                [
                    Pos2::new(c.x - 5.0, c.y - 2.0),
                    Pos2::new(c.x + 4.5, c.y - 2.0),
                ],
                st,
            );
            p.line_segment(
                [
                    Pos2::new(c.x + 4.5, c.y - 2.0),
                    Pos2::new(c.x + 2.0, c.y - 4.5),
                ],
                st,
            );
            p.line_segment(
                [
                    Pos2::new(c.x - 4.5, c.y + 2.5),
                    Pos2::new(c.x + 5.0, c.y + 2.5),
                ],
                st,
            );
            p.line_segment(
                [
                    Pos2::new(c.x - 4.5, c.y + 2.5),
                    Pos2::new(c.x - 2.0, c.y + 5.0),
                ],
                st,
            );
        }
        AudioToolIcon::Spectrum => {
            for (dx, h, col) in [
                (-4.0, 4.0, Color32::from_rgb(36, 158, 206)),
                (-1.0, 9.0, Color32::from_rgb(132, 232, 245)),
                (2.0, 7.0, Color32::from_rgb(36, 158, 206)),
                (5.0, 5.0, Color32::from_rgb(20, 96, 180)),
            ] {
                p.line_segment(
                    [
                        Pos2::new(c.x + dx, c.y + 5.0),
                        Pos2::new(c.x + dx, c.y + 5.0 - h),
                    ],
                    Stroke::new(2.0, col),
                );
            }
        }
        AudioToolIcon::Karaoke => {
            let purple = Color32::from_rgb(164, 72, 206);
            p.circle_filled(Pos2::new(c.x - 2.5, c.y + 3.5), 2.3, purple);
            p.line_segment(
                [
                    Pos2::new(c.x - 0.5, c.y + 3.0),
                    Pos2::new(c.x - 0.5, c.y - 5.0),
                ],
                Stroke::new(1.5, purple),
            );
            p.line_segment(
                [
                    Pos2::new(c.x - 0.5, c.y - 5.0),
                    Pos2::new(c.x + 4.5, c.y - 3.0),
                ],
                Stroke::new(1.5, purple),
            );
        }
        AudioToolIcon::OptionsWrench => {
            p.circle_stroke(Pos2::new(c.x - 2.0, c.y - 2.0), 3.0, Stroke::new(1.5, fg));
            p.line_segment(
                [
                    Pos2::new(c.x + 0.5, c.y + 0.5),
                    Pos2::new(c.x + 5.0, c.y + 5.0),
                ],
                Stroke::new(2.0, amber),
            );
        }
    }
    let clicked = resp.clicked();
    if hovered {
        let _ = resp.on_hover_text(tooltip);
    }
    clicked
}
