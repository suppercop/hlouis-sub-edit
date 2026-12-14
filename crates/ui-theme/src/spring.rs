//! Zero-allocation iOS-style fluid spring physics & frosted-glass hover pill helpers shared
//! across Main Toolbar, Video Toolbars, and Audio Bottom Toolbar (`0` steady-frame heap
//! allocations and strictly `0` idle repaints once settled).

use crate::{mix_rgb_color, rgba};
use egui::{
    Color32, CornerRadius, Id, Image, Painter, Pos2, Rect, Response, Role, Sense, Shape, Stroke,
    TextureId, Ui, Vec2, WidgetInfo,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use theme::Palette;

/// Number of currently stored non-resting spring states across active UI contexts.
/// When `0` and a button is resting (`!enabled || (!hovered && !pressed)`), `step_spring_button`
/// skips `Context::data` (`RwLock` + `IdTypeMap` hash lookup) entirely (`0` locks, `0` allocs).
static ACTIVE_SPRING_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Number of frame passes with zero active spring touches before stale entries from
/// vanished widgets or closed viewports/contexts are reaped back to the lock-free fast path.
const SPRING_STALE_FRAME_LIMIT: u64 = 4;
/// Monotonic generation bumped whenever stale active spring counts are reaped to `0`.
static ACTIVE_SPRING_GEN: AtomicU64 = AtomicU64::new(1);
/// Monotonic frame tick advanced once per observed `egui::Context::cumulative_pass_nr()` change.
static SPRING_FRAME_TICK: AtomicU64 = AtomicU64::new(0);
/// Last observed `cumulative_pass_nr()` used to coalesce multiple buttons within one pass.
static SPRING_LAST_PASS: AtomicU64 = AtomicU64::new(u64::MAX);
/// Frame tick of the most recent active (non-resting) `step_spring_button` touch.
static SPRING_LAST_ACTIVE_TICK: AtomicU64 = AtomicU64::new(0);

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

/// Critically damped spring damping ratio (`zeta = 1.0`, zero overshoot — `W18-UI-02`).
pub const CRIT_SPRING_DAMPING_RATIO: f32 = 1.0;
/// Natural angular frequency (`rad/s`) for critically damped UI transitions (`settles < 160 ms`).
pub const CRIT_SPRING_OMEGA_N: f32 = 62.0;
/// Settling position threshold for normalized `0..=1` / unit critically damped transitions.
const CRIT_SETTLE_POS_EPS: f32 = 0.0025;
/// Settling normalized velocity threshold (`|vel| / omega_n <= 0.0025`).
const CRIT_SETTLE_VEL_NORM_EPS: f32 = 0.0025;

#[derive(Debug, Clone, Copy, PartialEq)]
struct SpringButtonState {
    scale: f32,
    vel: f32,
    hover_t: f32,
    epoch: u64,
    last_pass: u64,
}

impl Default for SpringButtonState {
    fn default() -> Self {
        Self {
            scale: 1.0,
            vel: 0.0,
            hover_t: 0.0,
            epoch: 0,
            last_pass: 0,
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
fn current_spring_frame_tick(ctx: &egui::Context) -> u64 {
    let pass = ctx.cumulative_pass_nr();
    let prev = SPRING_LAST_PASS.load(Ordering::Relaxed);
    if prev != pass
        && SPRING_LAST_PASS
            .compare_exchange(prev, pass, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        return SPRING_FRAME_TICK.fetch_add(1, Ordering::Relaxed) + 1;
    }
    SPRING_FRAME_TICK.load(Ordering::Relaxed)
}

#[inline]
fn mark_active_spring_tick(ctx: &egui::Context) {
    let tick = current_spring_frame_tick(ctx);
    SPRING_LAST_ACTIVE_TICK.store(tick, Ordering::Relaxed);
}

#[inline]
fn try_reap_stale_spring_count(ctx: &egui::Context) -> bool {
    let tick = current_spring_frame_tick(ctx);
    let last_active = SPRING_LAST_ACTIVE_TICK.load(Ordering::Relaxed);
    if tick.saturating_sub(last_active) >= SPRING_STALE_FRAME_LIMIT
        && SPRING_LAST_ACTIVE_TICK
            .compare_exchange(last_active, tick, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    {
        ACTIVE_SPRING_GEN.fetch_add(1, Ordering::AcqRel);
        ACTIVE_SPRING_COUNT.store(0, Ordering::Release);
        return true;
    }
    false
}

#[inline]
fn remove_spring_entry(ui: &Ui, id: Id) {
    let removed = ui
        .ctx()
        .data_mut(|d| d.remove_temp::<SpringButtonState>(id));
    if let Some(prev) = removed
        && prev.epoch == ACTIVE_SPRING_GEN.load(Ordering::Acquire)
    {
        let _ = ACTIVE_SPRING_COUNT.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            Some(n.saturating_sub(1))
        });
    }
}

#[inline]
const fn resting_spring_visuals(opacity: f32) -> SpringVisuals {
    SpringVisuals {
        scale: 1.0,
        press_sink_y: 0.0,
        hover_t: 0.0,
        opacity,
        animating: false,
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
    if (!enabled || (!hovered && !pressed))
        && (ACTIVE_SPRING_COUNT.load(Ordering::Relaxed) == 0
            || try_reap_stale_spring_count(ui.ctx()))
    {
        return resting_spring_visuals(opacity);
    }

    let existing = ui.ctx().data(|d| d.get_temp::<SpringButtonState>(id));
    let Some(mut state) = existing else {
        // Fast path for untouched resting / disabled buttons: 0 ctx writes, 0 repaints.
        if (target - 1.0).abs() <= f32::EPSILON && target_hover <= 0.0 {
            return resting_spring_visuals(opacity);
        }
        let mut init = SpringButtonState::default();
        return advance_and_store_spring(
            ui,
            id,
            &mut init,
            false,
            false,
            target,
            target_hover,
            enabled,
            opacity,
        );
    };

    let cur_gen = ACTIVE_SPRING_GEN.load(Ordering::Acquire);
    let cur_pass = ui.ctx().cumulative_pass_nr();
    let was_counted = state.epoch == cur_gen;
    if !was_counted && cur_pass.saturating_sub(state.last_pass) > 2 {
        let is_resting_target =
            !enabled || ((target - 1.0).abs() <= f32::EPSILON && target_hover <= 0.0);
        if is_resting_target {
            remove_spring_entry(ui, id);
            return resting_spring_visuals(opacity);
        }
        state = SpringButtonState::default();
    }

    // Fast settle check when already at equilibrium.
    let at_pos = (state.scale - target).abs() <= SPRING_SETTLE_POS_EPS;
    let at_vel = state.vel.abs() <= SPRING_SETTLE_VEL_EPS;
    let at_hover = (state.hover_t - target_hover).abs() <= 0.01;
    if at_pos && at_vel && at_hover {
        let is_resting_target =
            !enabled || ((target - 1.0).abs() <= f32::EPSILON && target_hover <= 0.0);
        if is_resting_target {
            remove_spring_entry(ui, id);
            return resting_spring_visuals(opacity);
        }
        mark_active_spring_tick(ui.ctx());
        if !was_counted
            || (state.scale - target).abs() > 1e-6
            || state.vel.abs() > 1e-6
            || (state.hover_t - target_hover).abs() > 1e-6
        {
            state.scale = target;
            state.vel = 0.0;
            state.hover_t = target_hover;
            state.epoch = cur_gen;
            state.last_pass = cur_pass;
            ui.ctx().data_mut(|d| d.insert_temp(id, state));
            if !was_counted {
                ACTIVE_SPRING_COUNT.fetch_add(1, Ordering::Relaxed);
            }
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
        was_counted,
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
    was_counted: bool,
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
        state.epoch = ACTIVE_SPRING_GEN.load(Ordering::Acquire);
        state.last_pass = ui.ctx().cumulative_pass_nr();
        mark_active_spring_tick(ui.ctx());
        ui.ctx().data_mut(|d| d.insert_temp(id, *state));
        if !was_counted {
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

// ---------------------------------------------------------------------------
// W18-UI-02: Critically Damped iOS Transitions (zeta = 1.0, settles < 160 ms)
// ---------------------------------------------------------------------------

#[inline]
fn sanitize_spring_dt(ctx: &egui::Context) -> f32 {
    let raw_dt = ctx.input(|i| i.stable_dt);
    if raw_dt.is_finite() && raw_dt > 0.0 {
        raw_dt.min(0.05)
    } else {
        0.0
    }
}

/// Exact analytical step for a critically damped (`zeta = 1.0`) harmonic oscillator.
/// Guaranteed zero overshoot across arbitrary positive time steps.
#[inline]
fn step_critically_damped(value: &mut f32, vel: &mut f32, target: f32, dt: f32) -> bool {
    if dt > 0.0 {
        let omega = CRIT_SPRING_OMEGA_N;
        let y0 = *value - target;
        let c = *vel + omega * y0;
        let e = (-omega * dt).exp();
        let y1 = e * (y0 + c * dt);
        let v1 = e * (*vel - omega * c * dt);
        // Guard against tiny floating-point sign flip near zero.
        if (y0 < 0.0 && y1 > 0.0) || (y0 > 0.0 && y1 < 0.0) {
            *value = target;
            *vel = 0.0;
            return false;
        }
        *value = target + y1;
        *vel = v1;
    }

    let pos_err = (*value - target).abs();
    let vel_norm = vel.abs() / CRIT_SPRING_OMEGA_N;
    let still_moving = pos_err > CRIT_SETTLE_POS_EPS || vel_norm > CRIT_SETTLE_VEL_NORM_EPS;
    if !still_moving {
        *value = target;
        *vel = 0.0;
    }
    still_moving
}

#[derive(Debug)]
struct CritOpenShared {
    value_bits: AtomicU32,
    vel_bits: AtomicU32,
    last_pass: AtomicU64,
    target_open: AtomicBool,
    settled: AtomicBool,
}

#[derive(Debug, Clone)]
struct CritOpenSlot(Arc<CritOpenShared>);

impl CritOpenShared {
    fn new(is_open: bool, pass: u64) -> Self {
        Self {
            value_bits: AtomicU32::new(0.0_f32.to_bits()),
            vel_bits: AtomicU32::new(0.0_f32.to_bits()),
            last_pass: AtomicU64::new(pass),
            target_open: AtomicBool::new(is_open),
            settled: AtomicBool::new(!is_open),
        }
    }
}

fn eval_open_close_spring(ctx: &egui::Context, slot_id: Id, is_open: bool) -> f32 {
    let cur_pass = ctx.cumulative_pass_nr();
    let existing = ctx.data(|d| d.get_temp::<CritOpenSlot>(slot_id));

    let Some(slot) = existing else {
        if !is_open {
            return 0.0;
        }
        let shared = Arc::new(CritOpenShared::new(true, cur_pass));
        let dt = sanitize_spring_dt(ctx);
        let mut val = 0.0_f32;
        let mut vel = 0.0_f32;
        let moving = step_critically_damped(&mut val, &mut vel, 1.0, dt);
        val = val.clamp(0.0, 1.0);
        shared.value_bits.store(val.to_bits(), Ordering::Relaxed);
        shared.vel_bits.store(vel.to_bits(), Ordering::Relaxed);
        shared.settled.store(!moving, Ordering::Relaxed);
        if moving {
            ctx.request_repaint();
        }
        ctx.data_mut(|d| d.insert_temp(slot_id, CritOpenSlot(shared)));
        return val;
    };

    let s = &slot.0;
    let prev_pass = s.last_pass.load(Ordering::Relaxed);
    let was_target_open = s.target_open.load(Ordering::Relaxed);
    let was_settled = s.settled.load(Ordering::Relaxed);
    let is_new_open = is_open && cur_pass.saturating_sub(prev_pass) > 1;

    // Fast path when settled in the requested polarity (0 write locks, 0 repaints, 0 allocs).
    if !is_new_open && was_settled && was_target_open == is_open {
        s.last_pass.store(cur_pass, Ordering::Relaxed);
        if !is_open {
            ctx.data_mut(|d| {
                d.remove::<CritOpenSlot>(slot_id);
            });
            return 0.0;
        }
        return 1.0;
    }

    // Same-pass duplicate query with unchanged polarity: return cached value without double-step.
    if !is_new_open && cur_pass > 0 && prev_pass == cur_pass && was_target_open == is_open {
        return f32::from_bits(s.value_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0);
    }

    let (mut val, mut vel) = if is_new_open {
        (0.0_f32, 0.0_f32)
    } else {
        (
            f32::from_bits(s.value_bits.load(Ordering::Relaxed)),
            f32::from_bits(s.vel_bits.load(Ordering::Relaxed)),
        )
    };
    let target = if is_open { 1.0_f32 } else { 0.0_f32 };
    let dt = sanitize_spring_dt(ctx);
    let moving = step_critically_damped(&mut val, &mut vel, target, dt);
    val = val.clamp(0.0, 1.0);

    s.last_pass.store(cur_pass, Ordering::Relaxed);
    s.target_open.store(is_open, Ordering::Relaxed);
    s.value_bits.store(val.to_bits(), Ordering::Relaxed);
    s.vel_bits.store(vel.to_bits(), Ordering::Relaxed);
    s.settled.store(!moving, Ordering::Relaxed);

    if moving {
        ctx.request_repaint();
    } else if !is_open {
        ctx.data_mut(|d| {
            d.remove::<CritOpenSlot>(slot_id);
        });
        return 0.0;
    }
    val
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct CritTargetState {
    value: f32,
    vel: f32,
    target: f32,
    last_pass: u64,
    settled: bool,
}

fn eval_persistent_target_spring(ctx: &egui::Context, slot_id: Id, target: f32) -> f32 {
    let cur_pass = ctx.cumulative_pass_nr();
    let existing = ctx.data(|d| d.get_temp::<CritTargetState>(slot_id));

    let Some(mut state) = existing else {
        let init = CritTargetState {
            value: target,
            vel: 0.0,
            target,
            last_pass: cur_pass,
            settled: true,
        };
        ctx.data_mut(|d| d.insert_temp(slot_id, init));
        return target;
    };

    if state.settled && (state.target - target).abs() <= f32::EPSILON {
        return state.target;
    }
    if cur_pass > 0 && state.last_pass == cur_pass && (state.target - target).abs() <= f32::EPSILON
    {
        return state.value;
    }

    state.target = target;
    state.last_pass = cur_pass;
    let dt = sanitize_spring_dt(ctx);
    let moving = step_critically_damped(&mut state.value, &mut state.vel, target, dt);
    state.settled = !moving;
    if moving {
        ctx.request_repaint();
    }
    ctx.data_mut(|d| d.insert_temp(slot_id, state));
    state.value
}

/// Evaluates a zero-alloc critically damped spring (`zeta = 1.0`, settles `< 160 ms`) for
/// modal open/close transitions (`0.0..=1.0`, returning exact `1.0` when settled open for
/// `0.96 -> 1.0` scale and backdrop fade, and `0.0` with zero repaints at rest).
#[must_use]
pub fn eval_modal_open_spring(ctx: &egui::Context, id: egui::Id, is_open: bool) -> f32 {
    eval_open_close_spring(ctx, id.with("__w18_modal_open"), is_open)
}

/// Evaluates a zero-alloc critically damped spring (`zeta = 1.0`, settles `< 160 ms`) for
/// dropdown / context menu / `ComboBox` popup transitions (`0.0..=1.0` for `4.0 dp -> 0.0` slide
/// and fade, snapping cleanly with `0` repaints at rest).
#[must_use]
pub fn eval_popup_open_spring(ctx: &egui::Context, id: egui::Id, is_open: bool) -> f32 {
    eval_open_close_spring(ctx, id.with("__w18_popup_open"), is_open)
}

/// Evaluates a zero-alloc critically damped spring (`zeta = 1.0`, settles `< 160 ms`) smoothly
/// tracking the active tab index as `f32`, snapping cleanly to `active_idx as f32` with `0`
/// repaints at rest.
#[must_use]
pub fn eval_tab_transition_spring(ctx: &egui::Context, id: egui::Id, active_idx: usize) -> f32 {
    #[allow(clippy::cast_precision_loss)]
    let target = active_idx.min(1_000_000) as f32;
    eval_persistent_target_spring(ctx, id.with("__w18_tab_idx"), target).max(0.0)
}

/// Evaluates a zero-alloc critically damped spring (`zeta = 1.0`, settles `< 160 ms`) for
/// switches, checkboxes, and segmented pills (`0.0..=1.0`), snapping cleanly to exact `0.0`/`1.0`
/// with `0` idle repaints.
#[must_use]
pub fn eval_toggle_spring(ctx: &egui::Context, id: egui::Id, on: bool) -> f32 {
    let target = if on { 1.0 } else { 0.0 };
    eval_persistent_target_spring(ctx, id.with("__w18_toggle"), target).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{CentralPanel, Context, Event, PointerButton, Pos2, RawInput, ViewportId};
    use std::sync::{Mutex, PoisonError};
    use theme::ThemeSpec;

    static SPRING_TEST_LOCK: Mutex<()> = Mutex::new(());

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
        let _guard = SPRING_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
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
        let _guard = SPRING_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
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
        let _guard = SPRING_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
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
        // W22 Aqua Splash redesign: the text-selection fill is itself a calm light teal tint, so
        // the pill uses it directly (the dark-selection fallback to `grid_selected_bg` is not hit).
        assert_eq!(fill_col, rgba(pal.selection_bg));
    }

    #[test]
    fn w18_critically_damped_springs_settle_under_160ms_with_zero_overshoot_and_zero_idle_repaints()
    {
        let ctx = Context::default();
        warmup_ctx(&ctx);

        let modal_id = test_id("w18_modal_open");
        let popup_id = test_id("w18_popup_open");
        let tab_id = test_id("w18_tab_spring");
        let toggle_id = test_id("w18_toggle_spring");
        let dt = 1.0_f32 / 60.0;

        // Initialize tab at 0 and toggle at false -> immediately settled, 0 repaints.
        let mut init_out = ctx.run_ui(
            RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 100.0))),
                predicted_dt: dt,
                ..Default::default()
            },
            |ui| {
                assert_eq!(eval_tab_transition_spring(ui.ctx(), tab_id, 0), 0.0);
                assert_eq!(eval_toggle_spring(ui.ctx(), toggle_id, false), 0.0);
            },
        );
        init_out.textures_delta.clear();
        assert!(!ctx.has_requested_repaint());

        // Trigger all 4 transitions and verify < 160 ms settle (<= 9 frames = 150 ms) & 0 overshoot.
        let mut prev = [0.0_f32; 4];
        let mut settled_at_150ms = false;
        for frame in 0..12 {
            let mut vals = [0.0_f32; 4];
            let mut out = ctx.run_ui(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 100.0))),
                    predicted_dt: dt,
                    ..Default::default()
                },
                |ui| {
                    vals = [
                        eval_modal_open_spring(ui.ctx(), modal_id, true),
                        eval_popup_open_spring(ui.ctx(), popup_id, true),
                        eval_tab_transition_spring(ui.ctx(), tab_id, 1),
                        eval_toggle_spring(ui.ctx(), toggle_id, true),
                    ];
                },
            );
            out.textures_delta.clear();
            for i in 0..4 {
                assert!(
                    (0.0..=1.0).contains(&vals[i]) && vals[i] >= prev[i],
                    "overshoot/regression spring[{i}] frame {frame}: {} < {}",
                    vals[i],
                    prev[i]
                );
            }
            prev = vals;
            if frame == 8 {
                assert!(vals.iter().all(|&v| (v - 1.0).abs() < f32::EPSILON));
                settled_at_150ms = !out
                    .viewport_output
                    .values()
                    .any(|v| v.repaint_delay.is_zero());
            }
        }
        assert!(settled_at_150ms);

        // Resting frame requests 0 repaints and stays at exact 1.0.
        let mut rest_out = ctx.run_ui(
            RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 100.0))),
                predicted_dt: dt,
                ..Default::default()
            },
            |ui| {
                assert_eq!(eval_modal_open_spring(ui.ctx(), modal_id, true), 1.0);
                assert_eq!(eval_popup_open_spring(ui.ctx(), popup_id, true), 1.0);
                assert_eq!(eval_tab_transition_spring(ui.ctx(), tab_id, 1), 1.0);
                assert_eq!(eval_toggle_spring(ui.ctx(), toggle_id, true), 1.0);
            },
        );
        rest_out.textures_delta.clear();
        assert!(!ctx.has_requested_repaint());
    }

    #[test]
    fn w18_modal_reopen_after_gap_and_toggle_off_snap_cleanly() {
        let ctx = Context::default();
        warmup_ctx(&ctx);
        let modal_id = test_id("w18_modal_reopen");
        let toggle_id = test_id("w18_toggle_off");
        let dt = 1.0_f32 / 60.0;
        let run_step = |f: &mut dyn FnMut(&mut Ui)| {
            let mut out = ctx.run_ui(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 100.0))),
                    predicted_dt: dt,
                    ..Default::default()
                },
                f,
            );
            out.textures_delta.clear();
        };

        for _ in 0..10 {
            run_step(&mut |ui| {
                let _ = eval_modal_open_spring(ui.ctx(), modal_id, true);
                let _ = eval_toggle_spring(ui.ctx(), toggle_id, true);
            });
        }
        for _ in 0..2 {
            run_step(&mut |_| {});
        }
        let mut reopen_m = 1.0_f32;
        run_step(&mut |ui| {
            reopen_m = eval_modal_open_spring(ui.ctx(), modal_id, true);
        });
        assert!(reopen_m > 0.0 && reopen_m < 0.9, "got {reopen_m}");

        let mut off_prev = 1.0_f32;
        for frame in 0..10 {
            let mut tg = 1.0_f32;
            run_step(&mut |ui| {
                tg = eval_toggle_spring(ui.ctx(), toggle_id, false);
            });
            assert!((0.0..=1.0).contains(&tg) && tg <= off_prev);
            off_prev = tg;
            if frame == 8 {
                assert_eq!(tg, 0.0);
                assert!(
                    !ctx.has_requested_repaint(),
                    "toggle-off spring must clear all egui repaints by 150 ms (< 160 ms)"
                );
            }
        }
    }

    #[test]
    fn n20_disappeared_spring_widget_recovers_fast_path_across_contexts() {
        let _guard = SPRING_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let dt = 1.0_f32 / 60.0;
        let run_frame = |ctx: &Context, f: &mut dyn FnMut(&mut Ui)| {
            let mut out = ctx.run_ui(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 100.0))),
                    predicted_dt: dt,
                    ..Default::default()
                },
                f,
            );
            out.textures_delta.clear();
        };

        // 1. Single context: widget starts animating, then disappears mid-animation.
        let ctx1 = Context::default();
        warmup_ctx(&ctx1);
        let vanishing_id = test_id("n20_vanishing_btn");
        let resting_id = test_id("n20_resting_btn");

        run_frame(&ctx1, &mut |ui| {
            let sv = step_spring_button(ui, vanishing_id, true, true, false);
            assert!(sv.animating, "hovered button must start animating");
        });
        assert!(
            ACTIVE_SPRING_COUNT.load(Ordering::Relaxed) > 0,
            "active spring count must be > 0 while animating"
        );

        // Stop drawing `vanishing_id`; draw only a resting button for a few frames.
        for _ in 0..6 {
            run_frame(&ctx1, &mut |ui| {
                let sv = step_spring_button(ui, resting_id, true, false, false);
                assert!(!sv.animating);
                assert!((sv.scale - 1.0).abs() < f32::EPSILON);
            });
        }
        assert_eq!(
            ACTIVE_SPRING_COUNT.load(Ordering::Relaxed),
            0,
            "ACTIVE_SPRING_COUNT must return to 0 after animating widget disappears"
        );
        assert!(
            !ctx1.has_requested_repaint(),
            "recovering fast path must not request idle repaints"
        );

        // 2. Multiple contexts: ctx_a starts animating and is dropped while ctx_b runs idle frames.
        let ctx_a = Context::default();
        warmup_ctx(&ctx_a);
        let ctx_b = Context::default();
        warmup_ctx(&ctx_b);
        let id_a = test_id("n20_ctx_a_btn");
        let id_b = test_id("n20_ctx_b_rest");

        run_frame(&ctx_a, &mut |ui| {
            let sv = step_spring_button(ui, id_a, true, true, false);
            assert!(sv.animating);
        });
        assert!(ACTIVE_SPRING_COUNT.load(Ordering::Relaxed) > 0);
        drop(ctx_a);

        for _ in 0..6 {
            run_frame(&ctx_b, &mut |ui| {
                let sv = step_spring_button(ui, id_b, true, false, false);
                assert!(!sv.animating);
                assert!((sv.scale - 1.0).abs() < f32::EPSILON);
            });
        }
        assert_eq!(
            ACTIVE_SPRING_COUNT.load(Ordering::Relaxed),
            0,
            "ACTIVE_SPRING_COUNT must return to 0 after animating context is dropped"
        );
        assert!(
            !ctx_b.has_requested_repaint(),
            "ctx_b must have 0 idle repaints after recovering fast path"
        );
    }
}
