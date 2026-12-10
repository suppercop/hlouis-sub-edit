//! Zero-allocation iOS-style fluid spring physics & frosted-glass hover pill helpers shared
//! across Main Toolbar, Video Toolbars, and Audio Bottom Toolbar (`0` steady-frame heap
//! allocations and strictly `0` idle repaints once settled).

use crate::{mix_rgb_color, rgba};
use egui::{
    Color32, CornerRadius, Id, Image, Painter, Pos2, Rect, Response, Role, Sense, Shape, Stroke,
    TextureId, Ui, Vec2, WidgetInfo,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use theme::Palette;

/// Number of currently stored non-resting spring states across active UI contexts.
/// When `0` and a button is resting (`!enabled || (!hovered && !pressed)`), `step_spring_button`
/// skips `Context::data` (`RwLock` + `IdTypeMap` hash lookup) entirely (`0` locks, `0` allocs).
static ACTIVE_SPRING_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Spring stiffness (`N/m`-like gain) for iOS-style fluid hover/press bounce.
pub const SPRING_STIFFNESS: f32 = 380.0;
/// Spring damping ratio coefficient (`~0.67` damping ratio for crisp subtle iOS bounce).
pub const SPRING_DAMPING: f32 = 26.0;
/// Target scale when hovered (`1.15x`).
pub const SPRING_HOVER_SCALE: f32 = 1.15;
/// Target scale when pressed (`0.93x`).
pub const SPRING_PRESS_SCALE: f32 = 0.93;
/// Vertical press depression in logical pixels at full press (`+1.0 px`).
pub const SPRING_PRESS_SINK_PX: f32 = 1.0;
/// Opacity applied to disabled icons without magnification.
pub const SPRING_DISABLED_OPACITY: f32 = 0.38;
/// Settling position tolerance (`|scale - target| <= 0.002`).
pub const SPRING_SETTLE_POS_EPS: f32 = 0.002;
/// Settling velocity tolerance (`|vel| <= 0.005`).
pub const SPRING_SETTLE_VEL_EPS: f32 = 0.005;

#[derive(Debug, Clone, Copy, PartialEq)]
struct SpringButtonState {
    scale: f32,
    vel: f32,
    hover_t: f32,
}

impl Default for SpringButtonState {
    fn default() -> Self {
        Self {
            scale: 1.0,
            vel: 0.0,
            hover_t: 0.0,
        }
    }
}

/// Output visual parameters for one spring-animated button frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpringVisuals {
    /// Current icon scale multiplier (`0.93..=1.15`, or slightly under/over during bounce).
    pub scale: f32,
    /// Vertical depression offset in logical pixels (`0.0..=1.0`).
    pub press_sink_y: f32,
    /// Normalized hover glow weight (`0.0..=1.0`, always `0.0` when disabled).
    pub hover_t: f32,
    /// Icon opacity (`1.0` when enabled, `0.38` when disabled).
    pub opacity: f32,
    /// True only while the spring is actively moving and requested a repaint.
    pub animating: bool,
}

impl Default for SpringVisuals {
    fn default() -> Self {
        Self {
            scale: 1.0,
            press_sink_y: 0.0,
            hover_t: 0.0,
            opacity: 1.0,
            animating: false,
        }
    }
}

#[inline]
fn remove_spring_entry(ui: &Ui, id: Id) {
    let removed = ui
        .ctx()
        .data_mut(|d| d.remove_temp::<SpringButtonState>(id));
    if removed.is_some() {
        let _ = ACTIVE_SPRING_COUNT.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            Some(n.saturating_sub(1))
        });
    }
}

/// Steps the spring state stored in `ui.ctx().data_mut` keyed by `id`.
///
/// Calls `ui.ctx().request_repaint()` **only** while `(scale - target).abs() > 0.002 || vel.abs() > 0.005`,
/// keeping idle CPU and idle repaints strictly `0`.
#[must_use]
pub fn step_spring_button(
    ui: &Ui,
    id: Id,
    enabled: bool,
    hovered: bool,
    pressed: bool,
) -> SpringVisuals {
    let target = if !enabled {
        1.0
    } else if pressed {
        SPRING_PRESS_SCALE
    } else if hovered {
        SPRING_HOVER_SCALE
    } else {
        1.0
    };
    let target_hover = if enabled && (hovered || pressed) {
        1.0
    } else {
        0.0
    };
    let opacity = if enabled {
        1.0
    } else {
        SPRING_DISABLED_OPACITY
    };

    // Ultra-fast zero-lock path when no spring is currently active anywhere and this button is at rest.
    if (!enabled || (!hovered && !pressed)) && ACTIVE_SPRING_COUNT.load(Ordering::Relaxed) == 0 {
        return SpringVisuals {
            scale: 1.0,
            press_sink_y: 0.0,
            hover_t: 0.0,
            opacity,
            animating: false,
        };
    }

    let existing = ui.ctx().data(|d| d.get_temp::<SpringButtonState>(id));
    let Some(mut state) = existing else {
        // Fast path for untouched resting / disabled buttons: 0 ctx writes, 0 repaints.
        if (target - 1.0).abs() <= f32::EPSILON && target_hover <= 0.0 {
            return SpringVisuals {
                scale: 1.0,
                press_sink_y: 0.0,
                hover_t: 0.0,
                opacity,
                animating: false,
            };
        }
        let mut init = SpringButtonState::default();
        return advance_and_store_spring(
            ui,
            id,
            &mut init,
            false,
            target,
            target_hover,
            enabled,
            opacity,
        );
    };

    // Fast settle check when already at equilibrium.
    let at_pos = (state.scale - target).abs() <= SPRING_SETTLE_POS_EPS;
    let at_vel = state.vel.abs() <= SPRING_SETTLE_VEL_EPS;
    let at_hover = (state.hover_t - target_hover).abs() <= 0.01;
    if at_pos && at_vel && at_hover {
        let is_resting_target =
            !enabled || ((target - 1.0).abs() <= f32::EPSILON && target_hover <= 0.0);
        if is_resting_target {
            remove_spring_entry(ui, id);
            return SpringVisuals {
                scale: 1.0,
                press_sink_y: 0.0,
                hover_t: 0.0,
                opacity,
                animating: false,
            };
        }
        if (state.scale - target).abs() > 1e-6
            || state.vel.abs() > 1e-6
            || (state.hover_t - target_hover).abs() > 1e-6
        {
            state.scale = target;
            state.vel = 0.0;
            state.hover_t = target_hover;
            ui.ctx().data_mut(|d| d.insert_temp(id, state));
        }
        return SpringVisuals {
            scale: state.scale,
            press_sink_y: press_sink_px(true, state.scale),
            hover_t: state.hover_t,
            opacity,
            animating: false,
        };
    }

    advance_and_store_spring(
        ui,
        id,
        &mut state,
        true,
        target,
        target_hover,
        enabled,
        opacity,
    )
}

#[inline]
fn press_sink_px(enabled: bool, scale: f32) -> f32 {
    if !enabled || scale >= 1.0 {
        return 0.0;
    }
    let denom = (1.0 - SPRING_PRESS_SCALE).max(0.01);
    ((1.0 - scale) / denom).clamp(0.0, 1.0) * SPRING_PRESS_SINK_PX
}

#[allow(clippy::too_many_arguments)]
fn advance_and_store_spring(
    ui: &Ui,
    id: Id,
    state: &mut SpringButtonState,
    was_present: bool,
    target: f32,
    target_hover: f32,
    enabled: bool,
    opacity: f32,
) -> SpringVisuals {
    if !enabled {
        // Disabled controls never magnify; evict residual spring entry immediately.
        if was_present {
            remove_spring_entry(ui, id);
        }
        return SpringVisuals {
            scale: 1.0,
            press_sink_y: 0.0,
            hover_t: 0.0,
            opacity,
            animating: false,
        };
    }

    let raw_dt = ui.input(|i| i.stable_dt);
    let dt = if raw_dt.is_finite() && raw_dt > 0.0 {
        raw_dt.min(0.05)
    } else {
        0.0
    };

    if dt > 0.0 {
        // Sub-step above ~60 Hz so k=380 remains numerically rock-solid up to dt=0.05s.
        let sub_steps = if dt > 0.017 { 3 } else { 1 };
        #[allow(clippy::cast_precision_loss)]
        let sub_dt = dt / (sub_steps as f32);
        for _ in 0..sub_steps {
            let accel = SPRING_STIFFNESS * (target - state.scale) - SPRING_DAMPING * state.vel;
            state.vel += accel * sub_dt;
            state.scale = (state.scale + state.vel * sub_dt).clamp(0.85, 1.25);
        }
        let hover_step = (dt * 18.0).min(1.0);
        state.hover_t += (target_hover - state.hover_t) * hover_step;
    }

    let still_moving = (state.scale - target).abs() > SPRING_SETTLE_POS_EPS
        || state.vel.abs() > SPRING_SETTLE_VEL_EPS;
    if still_moving {
        ui.ctx().request_repaint();
    } else {
        state.scale = target;
        state.vel = 0.0;
        state.hover_t = target_hover;
    }

    let settled_at_rest =
        !still_moving && (target - 1.0).abs() <= f32::EPSILON && target_hover <= 0.0;
    if settled_at_rest {
        if was_present {
            remove_spring_entry(ui, id);
        }
    } else {
        ui.ctx().data_mut(|d| d.insert_temp(id, *state));
        if !was_present {
            ACTIVE_SPRING_COUNT.fetch_add(1, Ordering::Relaxed);
        }
    }

    SpringVisuals {
        scale: state.scale,
        press_sink_y: press_sink_px(true, state.scale),
        hover_t: state.hover_t.clamp(0.0, 1.0),
        opacity,
        animating: still_moving,
    }
}

/// Returns the scaled, center-aligned, press-sunk icon rectangle inside `hit_rect`.
#[inline]
#[must_use]
pub fn spring_icon_rect(hit_rect: Rect, base_icon_size: Vec2, sv: SpringVisuals) -> Rect {
    let center = Pos2::new(hit_rect.center().x, hit_rect.center().y + sv.press_sink_y);
    Rect::from_center_size(center, base_icon_size * sv.scale)
}

/// Appends a subtle rounded frosted-glass pill + soft accent border glow into `shapes`
/// (derived strictly from `pal` tokens, zero per-button painter lock acquisitions).
pub fn paint_spring_pill_shapes(
    shapes: &mut Vec<Shape>,
    rect: Rect,
    rounding: f32,
    pal: &Palette,
    hover_t: f32,
    active: bool,
    enabled: bool,
) {
    let glow = if enabled {
        hover_t.clamp(0.0, 1.0)
    } else {
        0.0
    };
    if !active && glow <= 0.02 {
        return;
    }

    let is_dark =
        u16::from(pal.panel_bg.r) + u16::from(pal.panel_bg.g) + u16::from(pal.panel_bg.b) < 384;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let cr = CornerRadius::same(rounding.round().clamp(0.0, 12.0) as u8);

    // Frosted glass pill interior blended between surface/hover and theme focus accent.
    let frost_base = if is_dark {
        mix_rgb_color(pal.hover, pal.text_primary, 1, 8)
    } else {
        mix_rgb_color(pal.toolbar_bg, pal.text_primary, 1, 20)
    };
    let accent = rgba(pal.focus_ring);
    #[allow(clippy::cast_possible_truncation)]
    let glass_rgb = Color32::from_rgb(
        ((u16::from(frost_base.r()) * 4 + u16::from(accent.r())) / 5) as u8,
        ((u16::from(frost_base.g()) * 4 + u16::from(accent.g())) / 5) as u8,
        ((u16::from(frost_base.b()) * 4 + u16::from(accent.b())) / 5) as u8,
    );

    let alpha_scale = if enabled {
        1.0
    } else {
        SPRING_DISABLED_OPACITY
    };
    let fill = if active && glow <= 0.02 {
        // Light palettes whose text-selection fill is dark (e.g. Aqua Splash `#227E84`)
        // must paint a light tinted active pill behind dark toolbar icons.
        let sel_rgb = if !is_dark
            && (u16::from(pal.selection_bg.r)
                + u16::from(pal.selection_bg.g)
                + u16::from(pal.selection_bg.b))
                < 480
        {
            pal.grid_selected_bg
        } else {
            pal.selection_bg
        };
        let sel = rgba(sel_rgb);
        if enabled {
            sel
        } else {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let sel_a = (f32::from(sel_rgb.a) * alpha_scale)
                .round()
                .clamp(0.0, 255.0) as u8;
            Color32::from_rgba_unmultiplied(sel_rgb.r, sel_rgb.g, sel_rgb.b, sel_a)
        }
    } else {
        let fill_base: f32 = if active {
            if is_dark { 112.0 } else { 96.0 }
        } else {
            0.0
        };
        let fill_a_f = fill_base.max(glow * if is_dark { 96.0 } else { 84.0 }) * alpha_scale;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let fill_a = fill_a_f.round().clamp(0.0, 220.0) as u8;
        Color32::from_rgba_unmultiplied(glass_rgb.r(), glass_rgb.g(), glass_rgb.b(), fill_a)
    };
    shapes.push(Shape::rect_filled(rect, cr, fill));

    // Soft outer accent border glow + crisp 1.0 px inner pill ring.
    let halo_a_f =
        (glow * if is_dark { 52.0 } else { 42.0 } + if active { 28.0 } else { 0.0 }) * alpha_scale;
    if halo_a_f > 3.0 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let halo_a = halo_a_f.round().clamp(0.0, 140.0) as u8;
        let halo_col = Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), halo_a);
        shapes.push(Shape::rect_stroke(
            rect.expand(0.5),
            cr,
            Stroke::new(2.0, halo_col),
            egui::StrokeKind::Middle,
        ));
    }

    let border_rgb = if active || glow > 0.05 {
        accent
    } else {
        rgba(pal.border)
    };
    let border_base: f32 = if active { 185.0 } else { 0.0 };
    let border_a_f = border_base.max(glow * 168.0) * alpha_scale;
    if border_a_f > 2.0 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let border_a = border_a_f.round().clamp(0.0, 240.0) as u8;
        let border_col = Color32::from_rgba_unmultiplied(
            border_rgb.r(),
            border_rgb.g(),
            border_rgb.b(),
            border_a,
        );
        shapes.push(Shape::rect_stroke(
            rect,
            cr,
            Stroke::new(1.0, border_col),
            egui::StrokeKind::Inside,
        ));
    }
}

/// Paints a subtle rounded frosted-glass pill + soft accent border glow derived strictly from
/// `pal` tokens (zero hard-coded colors).
pub fn paint_spring_pill(
    painter: &Painter,
    rect: Rect,
    rounding: f32,
    pal: &Palette,
    hover_t: f32,
    active: bool,
    enabled: bool,
) {
    let glow = if enabled {
        hover_t.clamp(0.0, 1.0)
    } else {
        0.0
    };
    if !active && glow <= 0.02 {
        return;
    }
    let mut buf = Vec::with_capacity(3);
    paint_spring_pill_shapes(&mut buf, rect, rounding, pal, hover_t, active, enabled);
    painter.extend(buf);
}

/// Allocates and paints a spring-animated atlas icon button with frosted-glass hover pill,
/// UV-inset sprite rendering, disabled `0.38` opacity without magnification, and tooltip.
#[allow(clippy::too_many_arguments)]
pub fn show_spring_atlas_button(
    ui: &mut Ui,
    id: Id,
    hit_size: Vec2,
    icon_size: Vec2,
    tex_id: TextureId,
    uv: Rect,
    tooltip: &str,
    a11y_label: Option<&str>,
    active: bool,
    enabled: bool,
    pal: &Palette,
) -> Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (hit_rect, mut resp) = ui.allocate_exact_size(hit_size, sense);
    if !tooltip.is_empty() {
        resp = resp.on_hover_text(tooltip);
    }
    if let Some(label) = a11y_label {
        resp.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, label));
    }

    if ui.is_rect_visible(hit_rect) {
        let hovered = resp.hovered();
        let pressed = enabled && resp.is_pointer_button_down_on();
        let sv = step_spring_button(ui, id, enabled, hovered, pressed);
        paint_spring_pill(
            ui.painter(),
            hit_rect,
            5.0,
            pal,
            sv.hover_t,
            active,
            enabled,
        );
        let draw_rect = spring_icon_rect(hit_rect, icon_size, sv);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let alpha = (sv.opacity * 255.0).round().clamp(0.0, 255.0) as u8;
        let tint = Color32::from_rgba_unmultiplied(255, 255, 255, alpha);
        Image::from_texture((tex_id, draw_rect.size()))
            .uv(uv)
            .tint(tint)
            .paint_at(ui, draw_rect);
    }

    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{CentralPanel, Context, Event, PointerButton, Pos2, RawInput, ViewportId};
    use theme::ThemeSpec;

    fn test_id(tag: &str) -> Id {
        Id::from(ViewportId::from_hash_of(tag))
    }

    fn run_frame(
        ctx: &Context,
        pointer_move: Option<Pos2>,
        mouse_button: Option<(Pos2, bool)>,
        dt: f32,
    ) -> (bool, SpringVisuals) {
        let mut sv_out = SpringVisuals::default();
        let mut events = Vec::new();
        if let Some(p) = pointer_move {
            events.push(Event::PointerMoved(p));
        }
        if let Some((p, pressed)) = mouse_button {
            events.push(Event::PointerButton {
                pos: p,
                button: PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            });
        }
        let mut out = ctx.run_ui(
            RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 100.0))),
                predicted_dt: dt,
                events,
                ..Default::default()
            },
            |ui| {
                CentralPanel::default().show(ui, |ui| {
                    let (_r, resp) = ui.allocate_exact_size(Vec2::new(24.0, 24.0), Sense::click());
                    sv_out = step_spring_button(
                        ui,
                        test_id("spring_test_btn"),
                        true,
                        resp.hovered(),
                        resp.is_pointer_button_down_on(),
                    );
                });
            },
        );
        out.textures_delta.clear();
        let repaint = out
            .viewport_output
            .values()
            .any(|v| v.repaint_delay.is_zero());
        (repaint, sv_out)
    }

    fn warmup_ctx(ctx: &Context) {
        for _ in 0..3 {
            let mut out = ctx.run_ui(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 100.0))),
                    predicted_dt: 1.0 / 60.0,
                    ..Default::default()
                },
                |ui| {
                    CentralPanel::default().show(ui, |_ui| {});
                },
            );
            out.textures_delta.clear();
        }
    }

    #[test]
    fn spring_idle_frame_requests_zero_repaints_and_zero_state_churn() {
        let ctx = Context::default();
        warmup_ctx(&ctx);
        let id = test_id("idle_btn_test");
        let mut out = ctx.run_ui(
            RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 100.0))),
                predicted_dt: 1.0 / 60.0,
                ..Default::default()
            },
            |ui| {
                let sv = step_spring_button(ui, id, true, false, false);
                assert!((sv.scale - 1.0).abs() < f32::EPSILON);
                assert_eq!(sv.press_sink_y, 0.0);
                assert_eq!(sv.hover_t, 0.0);
                assert_eq!(sv.opacity, 1.0);
                assert!(!sv.animating);
            },
        );
        out.textures_delta.clear();
        // Untouched button must never insert temp state into ctx data or request repaints.
        assert!(ctx.data(|d| d.get_temp::<SpringButtonState>(id)).is_none());
        let mut out2 = ctx.run_ui(
            RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 100.0))),
                predicted_dt: 1.0 / 60.0,
                ..Default::default()
            },
            |ui| {
                let sv = step_spring_button(ui, id, true, false, false);
                assert!(!sv.animating);
            },
        );
        out2.textures_delta.clear();
        assert!(
            !out2
                .viewport_output
                .values()
                .any(|v| v.repaint_delay.is_zero()),
            "resting spring button must trigger 0 idle repaints"
        );
    }

    #[test]
    fn spring_hover_and_press_converge_to_targets_and_settle_cleanly() {
        let ctx = Context::default();
        warmup_ctx(&ctx);
        let mut center = Pos2::new(20.0, 20.0);
        let mut init_out = ctx.run_ui(
            RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 100.0))),
                predicted_dt: 1.0 / 60.0,
                ..Default::default()
            },
            |ui| {
                CentralPanel::default().show(ui, |ui| {
                    let (r, _) = ui.allocate_exact_size(Vec2::new(24.0, 24.0), Sense::click());
                    center = r.center();
                });
            },
        );
        init_out.textures_delta.clear();

        let mut max_hover_scale = 1.0_f32;
        let mut settled_repaint = true;
        let mut final_hover = SpringVisuals::default();
        for i in 0..45 {
            let mv = (i == 0).then_some(center);
            let (rep, sv) = run_frame(&ctx, mv, None, 1.0 / 60.0);
            max_hover_scale = max_hover_scale.max(sv.scale);
            settled_repaint = rep;
            final_hover = sv;
        }
        assert!(
            max_hover_scale >= 1.14,
            "must reach ~1.15x hover scale, max={max_hover_scale}"
        );
        assert!((final_hover.scale - SPRING_HOVER_SCALE).abs() <= SPRING_SETTLE_POS_EPS);
        assert!(
            !settled_repaint,
            "hover spring must stop requesting repaints after settling"
        );
        assert!(!final_hover.animating);

        let mut final_press = SpringVisuals::default();
        for i in 0..45 {
            let btn = (i == 0).then_some((center, true));
            let (_rep, sv) = run_frame(&ctx, None, btn, 1.0 / 60.0);
            final_press = sv;
        }
        assert!(
            (final_press.scale - SPRING_PRESS_SCALE).abs() <= SPRING_SETTLE_POS_EPS,
            "pressed scale {} must settle to 0.93",
            final_press.scale
        );
        assert!(
            (final_press.press_sink_y - 1.0).abs() <= 0.05,
            "full press must apply +1.0px Y sink, got {}",
            final_press.press_sink_y
        );
    }

    #[test]
    fn disabled_spring_uses_038_opacity_and_never_magnifies() {
        let ctx = Context::default();
        warmup_ctx(&ctx);
        let id = test_id("disabled_btn_test");
        for _ in 0..5 {
            let mut out = ctx.run_ui(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 100.0))),
                    predicted_dt: 1.0 / 60.0,
                    ..Default::default()
                },
                |ui| {
                    let sv = step_spring_button(ui, id, false, true, true);
                    assert!((sv.scale - 1.0).abs() < f32::EPSILON);
                    assert_eq!(sv.press_sink_y, 0.0);
                    assert_eq!(sv.hover_t, 0.0);
                    assert!((sv.opacity - 0.38).abs() < 1e-6);
                    assert!(!sv.animating);
                },
            );
            out.textures_delta.clear();
            assert!(
                !out.viewport_output
                    .values()
                    .any(|v| v.repaint_delay.is_zero())
            );
        }
    }

    #[test]
    fn spring_pill_paints_cleanly_across_all_theme_palettes() {
        let ctx = Context::default();
        for spec in [
            ThemeSpec::Light,
            ThemeSpec::Dark,
            ThemeSpec::AquaSplash,
            ThemeSpec::EyeComfort {
                base: theme::BaseTheme::Light,
                strength: 65,
            },
            ThemeSpec::EyeComfort {
                base: theme::BaseTheme::Dark,
                strength: 65,
            },
        ] {
            let pal = theme::palette(spec);
            let mut out = ctx.run_ui(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(100.0, 60.0))),
                    ..Default::default()
                },
                |ui| {
                    paint_spring_pill(
                        ui.painter(),
                        Rect::from_min_size(Pos2::new(8.0, 8.0), Vec2::new(24.0, 24.0)),
                        5.0,
                        &pal,
                        1.0,
                        true,
                        true,
                    );
                },
            );
            out.textures_delta.clear();
            assert_ne!(out.shapes.len(), 0);
        }
    }

    #[test]
    fn bug_s1_3_aqua_splash_resting_active_pill_uses_light_high_contrast_fill() {
        let pal = theme::palette(ThemeSpec::AquaSplash);
        let mut shapes = Vec::new();
        paint_spring_pill_shapes(
            &mut shapes,
            Rect::from_min_size(Pos2::new(8.0, 8.0), Vec2::new(24.0, 24.0)),
            5.0,
            &pal,
            0.0,
            true,
            true,
        );
        let fill_col = shapes
            .iter()
            .find_map(|s| match s {
                Shape::Rect(r) if r.fill != Color32::TRANSPARENT => Some(r.fill),
                _ => None,
            })
            .expect("resting active pill must emit filled rect");
        let sum = u16::from(fill_col.r()) + u16::from(fill_col.g()) + u16::from(fill_col.b());
        assert!(
            sum > 600,
            "Aqua Splash active pill must use sunlit light fill for dark icons, got {fill_col:?}"
        );
        assert_eq!(fill_col, rgba(pal.grid_selected_bg));
    }
}
