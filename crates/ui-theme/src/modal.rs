//! Reusable Windows 11 / Aegisub-style modal dialog window frame, sunken list container,
//! and right-aligned footer action buttons (`[OK] [Cancel] [Help]`).

use crate::{rgba, snap_px, snap_rect_px};
use egui::{
    Align, Color32, CornerRadius, Frame, Id, Layout, Margin, Order, Pos2, Rect, Response, Role,
    Sense, Stroke, TextStyle, Ui, Vec2, WidgetInfo,
};
use std::cell::Cell;
use std::sync::Arc;
use theme::Palette;

const MODAL_BODY_SPACING: Vec2 = Vec2::new(6.0, 5.0);

/// Guard dialog shortcuts against stacked Help and child popups. Capture the popup
/// state *before* drawing the dialog: egui may close it without consuming Escape.
/// A disabled dialog must leave input untouched for the overlay above it.
#[must_use]
pub fn consume_dialog_key(ui: &Ui, popup_was_open: bool, key: egui::Key) -> bool {
    if !ui.is_enabled() || egui::Popup::is_any_open(ui.ctx()) {
        return false;
    }
    let pressed = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, key));
    pressed && !popup_was_open
}

#[derive(Clone, Copy)]
struct ModalPosState {
    last_pass: u64,
    open_frames: u32,
    pos: Pos2,
    size: Vec2,
    /// Body scrolls along x / y: set when the window outgrew the client area (W22).
    scroll: [bool; 2],
    /// Client area the position was computed for, and whether the user moved the dialog.
    screen: Rect,
    moved: bool,
    /// Height of the footer row (separator + buttons) measured last frame; while the body
    /// scrolls the footer is pinned under the scrolled part, so this is reserved for it (W22).
    footer_h: f32,
    /// Scrolled body content size of the last frame (lays out a body that scrolls on x only).
    body_content: Vec2,
    /// The body scroll area was shown during this opening (its offset is reset once per opening).
    scroll_shown: bool,
}

/// Per-modal footer hand-off between [`show_modal_with_colors`] and the footer helpers
/// ([`dialog_footer_buttons`], [`dialog_footer_right`], [`fast_dialog_footer_buttons_a11y`],
/// [`fast_dialog_footer_right`]). While a modal body scrolls, `slot` is the strip under the
/// scrolled part where the first footer of the body is drawn, so OK / Cancel / Help stay visible
/// and never scroll away (W22). Every footer helper reports its height in `measured_h`.
#[derive(Clone, Copy)]
struct ModalFooterCtx {
    slot: Option<Rect>,
    /// Clip of the modal window content: the pinned footer is drawn outside the scroll clip.
    clip: Rect,
    measured_h: f32,
    taken: bool,
}

thread_local! {
    /// Active modal's footer hand-off on the UI thread (zero heap allocations, zero locks).
    static MODAL_FOOTER: Cell<Option<ModalFooterCtx>> = const { Cell::new(None) };
}

/// Restores the enclosing modal's footer hand-off on drop (panic-safe for stacked sub-modals).
struct FooterCtxGuard {
    outer: Option<ModalFooterCtx>,
}

impl FooterCtxGuard {
    fn enter() -> Self {
        let outer = MODAL_FOOTER.replace(Some(ModalFooterCtx {
            slot: None,
            clip: Rect::EVERYTHING,
            measured_h: 0.0,
            taken: false,
        }));
        Self { outer }
    }

    fn measured_h() -> f32 {
        MODAL_FOOTER
            .get()
            .filter(|f| f.taken)
            .map_or(0.0, |f| f.measured_h)
    }
}

impl Drop for FooterCtxGuard {
    fn drop(&mut self) {
        MODAL_FOOTER.set(self.outer);
    }
}

/// Runs a footer helper's body: pinned into the modal's footer slot while the modal body
/// scrolls, inline otherwise. Either way the footer height is reported to the modal.
#[inline]
pub fn modal_footer<R>(ui: &mut Ui, add_footer: impl FnOnce(&mut Ui) -> R) -> R {
    let Some(mut fctx) = MODAL_FOOTER.get() else {
        return add_footer(ui);
    };
    if fctx.taken {
        return add_footer(ui);
    }
    fctx.taken = true;
    MODAL_FOOTER.set(Some(fctx));
    let out = if let Some(slot) = fctx.slot {
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(slot)
                .layout(Layout::top_down(Align::Min)),
        );
        child.set_clip_rect(fctx.clip);
        let out = add_footer(&mut child);
        fctx.measured_h = (child.min_rect().bottom() - slot.top()).max(0.0);
        out
    } else {
        let top = ui.cursor().top();
        let out = add_footer(ui);
        fctx.measured_h = (ui.min_rect().bottom() - top).max(0.0);
        out
    };
    MODAL_FOOTER.set(Some(fctx));
    out
}

/// Turns body scrolling on along an axis when the window outgrew `max_win` on it, and off
/// again once the scrolled content fits the body (e.g. the app window was enlarged).
/// `footer_h` is the pinned footer's height: while the body scrolls the content must fit
/// `body_max` less the footer (on y) before scrolling turns off again.
fn next_body_scroll(
    scroll: [bool; 2],
    win_size: Vec2,
    max_win: Vec2,
    body_content: Option<Vec2>,
    body_max: Vec2,
    footer_h: f32,
    bar: f32,
) -> [bool; 2] {
    let mut next = scroll;
    let room = Vec2::new(body_max.x, (body_max.y - footer_h).max(1.0));
    for d in 0..2 {
        if win_size[d] > max_win[d] + 0.5 {
            next[d] = true;
        } else if let Some(content) = body_content
            && scroll[d]
            && content[d] + 0.5 < room[d]
        {
            next[d] = false;
        }
    }
    // An x-only scroll area adds a horizontal scrollbar of height `bar`: if content + bar no
    // longer fits `room.y`, enable vertical scrolling too instead of clipping the bottom.
    if next[0]
        && !next[1]
        && let Some(content) = body_content
        && content.y + bar > room.y + 0.5
    {
        next[1] = true;
    }
    next
}

fn client_rect_id() -> Id {
    Id::unique("hlouis_modal_client_rect")
}

/// Records the part of the window that floating dialogs and menus may use: the area under the
/// app's own caption bar (W22 K2). The shell calls this once per frame before any dialog shows.
/// Without a record (tests, other hosts) [`client_rect`] falls back to the whole content rect.
pub fn set_client_rect(ctx: &egui::Context, rect: Rect) {
    let id = client_rect_id();
    ctx.data_mut(|d| {
        if d.get_temp::<Rect>(id) != Some(rect) {
            d.insert_temp(id, rect);
        }
    });
}

/// The rect floating dialogs and menus must stay inside: the window content area minus the
/// app's own caption bar (see [`set_client_rect`]). Dialog X buttons, footers and menus placed
/// here never land on the caption bar, whose min / max / close buttons take the click natively.
#[must_use]
pub fn client_rect(ctx: &egui::Context) -> Rect {
    let content = ctx.content_rect();
    match ctx.data(|d| d.get_temp::<Rect>(client_rect_id())) {
        Some(r) if r.is_finite() => {
            let r = r.intersect(content);
            if r.width() > 0.0 && r.height() > 0.0 {
                r
            } else {
                content
            }
        }
        _ => content,
    }
}

/// Clamps a floating window's top-left corner within `screen`.
#[inline]
#[must_use]
pub fn clamp_window_pos(screen: Rect, pos: Pos2, size: Vec2) -> Pos2 {
    if !screen.is_finite() || screen.width() <= 0.0 || screen.height() <= 0.0 {
        return Pos2::new(60.0, 60.0);
    }
    let max_x = (screen.max.x - size.x.min(screen.width())).max(screen.min.x);
    let clamped_h = if size.y.is_finite() {
        size.y.max(60.0).min(screen.height())
    } else {
        screen.height()
    };
    let max_y = (screen.max.y - clamped_h).max(screen.min.y);
    let x = if pos.x.is_finite() {
        pos.x.clamp(screen.min.x, max_x)
    } else {
        screen.min.x
    };
    let y = if pos.y.is_finite() {
        pos.y.clamp(screen.min.y, max_y)
    } else {
        screen.min.y
    };
    Pos2::new(x, y)
}

/// Renders a reusable centered modal dialog window with:
/// - Full-viewport backdrop shield (`Order::Middle`) blocking clicks behind the modal
/// - `egui` modal layer registration (`set_modal_layer`) keeping `Tab` focus inside the modal
/// - Custom `30 px` Windows-style caption bar with localized title and flush `46 x 30 px` `[X]`
///   close button that turns Windows Close Red (`#C42B1C` / `#B12316`) with white `✕` on hover/press
/// - Scoped dialog control padding inside the body without disturbing main-window compact geometry
///
/// Returns `(inner_result, close_x_clicked)`.
#[allow(clippy::too_many_arguments)]
pub fn show_modal_dialog_window<R>(
    ctx: &egui::Context,
    id: Id,
    title: &str,
    close_label: &str,
    def_size: Vec2,
    resizable: bool,
    pal: &Palette,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> (Option<R>, bool) {
    show_modal_dialog_window_with_min(
        ctx,
        id,
        title,
        close_label,
        def_size,
        Vec2::ZERO,
        resizable,
        pal,
        add_contents,
    )
}

/// Variant of [`show_modal_dialog_window`] enforcing a minimum window size (clamped to viewport).
///
/// Returns `(inner_result, close_x_clicked)`.
#[allow(clippy::too_many_arguments)]
pub fn show_modal_dialog_window_with_min<R>(
    ctx: &egui::Context,
    id: Id,
    title: &str,
    close_label: &str,
    def_size: Vec2,
    min_size: Vec2,
    resizable: bool,
    pal: &Palette,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> (Option<R>, bool) {
    show_modal_with_colors(
        ctx,
        id,
        title,
        close_label,
        def_size,
        min_size,
        resizable,
        pal.dialog_bg.r > 128,
        rgba(pal.dialog_bg),
        rgba(pal.elevated_card_bg),
        rgba(pal.border),
        rgba(pal.text_primary),
        rgba(pal.elevated_top_highlight),
        rgba(pal.cyber_header_accent),
        add_contents,
    )
}

/// Variant of [`show_modal_dialog_window`] for child modals that infer theme colours from `ui.visuals()`.
#[allow(clippy::too_many_arguments)]
pub fn show_submodal_dialog_window<R>(
    ui: &Ui,
    id: Id,
    title: &str,
    close_label: &str,
    def_size: Vec2,
    resizable: bool,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> (Option<R>, bool) {
    let visuals = ui.visuals();
    let is_light = visuals.window_fill.r() > 128;
    let top_highlight = Color32::from_rgba_unmultiplied(
        visuals.strong_text_color().r(),
        visuals.strong_text_color().g(),
        visuals.strong_text_color().b(),
        if is_light { 24 } else { 36 },
    );
    show_modal_with_colors(
        ui.ctx(),
        id,
        title,
        close_label,
        def_size,
        Vec2::ZERO,
        resizable,
        is_light,
        visuals.window_fill,
        visuals.faint_bg_color,
        visuals.widgets.noninteractive.bg_stroke.color,
        visuals.strong_text_color(),
        top_highlight,
        visuals.hyperlink_color,
        add_contents,
    )
}

/// Computes the maximum modal window size constrained inside `screen`.
#[inline]
#[must_use]
pub fn clamped_modal_max_size(screen: Rect) -> Vec2 {
    if screen.is_finite() && screen.width() > 0.0 && screen.height() > 0.0 {
        Vec2::new(
            (screen.width() - 8.0).clamp(1.0, screen.width().max(1.0)),
            (screen.height() - 8.0).clamp(1.0, screen.height().max(1.0)),
        )
    } else {
        Vec2::new(1280.0, 720.0)
    }
}

fn paint_modal_close_button(
    painter: &egui::Painter,
    close_rect: Rect,
    text_primary: Color32,
    x_hovered: bool,
    x_pressed: bool,
) {
    let x_color = if x_pressed || x_hovered {
        let fill = if x_pressed {
            Color32::from_rgb(177, 35, 22)
        } else {
            Color32::from_rgb(196, 43, 28)
        };
        painter.rect_filled(
            close_rect,
            CornerRadius {
                nw: 0,
                ne: 6,
                sw: 0,
                se: 0,
            },
            fill,
        );
        Color32::WHITE
    } else {
        text_primary
    };
    let cx = close_rect.center();
    let half = 5.0;
    let x_stroke = Stroke::new(if x_hovered || x_pressed { 1.5 } else { 1.3 }, x_color);
    painter.line_segment(
        [
            Pos2::new(cx.x - half, cx.y - half),
            Pos2::new(cx.x + half, cx.y + half),
        ],
        x_stroke,
    );
    painter.line_segment(
        [
            Pos2::new(cx.x + half, cx.y - half),
            Pos2::new(cx.x - half, cx.y + half),
        ],
        x_stroke,
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_modal_title_bar(
    ui: &mut Ui,
    id: Id,
    title: &str,
    close_label: &str,
    def_width: f32,
    min_bar_width: f32,
    clamp_to_def: bool,
    header_bg: Color32,
    border_col: Color32,
    text_primary: Color32,
    top_highlight: Color32,
    header_accent: Color32,
) -> (bool, Vec2) {
    let ppp = ui.ctx().pixels_per_point();
    let one_px = 1.0 / ppp.clamp(0.5, 16.0);
    // `clamp_to_def` covers the opening frames (including egui's first auto-size pass).
    // After that, egui only runs a sizing pass when the user starts a resize drag, to learn
    // the narrowest width the content needs: reporting the default width there made it the
    // drag minimum, so a resizable modal could grow but never shrink below its default size.
    let bar_w = if clamp_to_def {
        def_width
    } else if ui.is_sizing_pass() {
        min_bar_width
    } else {
        ui.available_width().max(min_bar_width)
    };
    let (raw_bar_rect, _) = ui.allocate_exact_size(Vec2::new(bar_w, 30.0), Sense::hover());
    let bar_rect = snap_rect_px(raw_bar_rect, ppp);

    let close_rect = snap_rect_px(
        Rect::from_min_size(
            Pos2::new(bar_rect.max.x - 46.0, bar_rect.min.y),
            Vec2::new(46.0, 30.0),
        ),
        ppp,
    );
    let close_resp = ui.interact(close_rect, id.with("close_x"), Sense::click());
    close_resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, close_label));
    let closed_x = close_resp.clicked();
    let x_pressed = close_resp.is_pointer_button_down_on();
    let x_hovered = close_resp.hovered();

    let title_font = TextStyle::Body.resolve(ui.style());
    let title_galley =
        ui.fonts_mut(|f| f.layout_no_wrap(title.to_owned(), title_font, text_primary));

    {
        let painter = ui.painter();
        painter.rect_filled(
            bar_rect,
            CornerRadius {
                nw: 6,
                ne: 6,
                sw: 0,
                se: 0,
            },
            header_bg,
        );
        // Tier 3 top glass highlight + Accel World chamfered header accent trim.
        let hi_y = snap_px(bar_rect.min.y + one_px * 1.5, ppp);
        painter.line_segment(
            [
                Pos2::new(bar_rect.min.x + 5.0, hi_y),
                Pos2::new((close_rect.min.x - 2.0).max(bar_rect.min.x + 5.0), hi_y),
            ],
            Stroke::new(one_px, top_highlight),
        );
        let accent_bar_x = snap_px(bar_rect.min.x + 4.0, ppp);
        let accent_rect = Rect::from_min_max(
            Pos2::new(accent_bar_x, snap_px(bar_rect.min.y + 7.0, ppp)),
            Pos2::new(
                snap_px(accent_bar_x + 2.5, ppp),
                snap_px(bar_rect.max.y - 7.0, ppp),
            ),
        );
        painter.rect_filled(accent_rect, CornerRadius::same(1), header_accent);

        let sep_y = snap_px(bar_rect.max.y, ppp);
        painter.line_segment(
            [
                Pos2::new(bar_rect.min.x, sep_y),
                Pos2::new(bar_rect.max.x, sep_y),
            ],
            Stroke::new(one_px, border_col),
        );

        paint_modal_close_button(painter, close_rect, text_primary, x_hovered, x_pressed);

        let title_clip = Rect::from_min_max(
            Pos2::new(snap_px(bar_rect.min.x + 12.0, ppp), bar_rect.min.y),
            Pos2::new(
                snap_px((close_rect.min.x - 8.0).max(bar_rect.min.x + 12.0), ppp),
                bar_rect.max.y,
            ),
        );
        let text_y = snap_px(bar_rect.center().y - title_galley.size().y * 0.5, ppp);
        painter.with_clip_rect(title_clip).galley(
            Pos2::new(title_clip.min.x, text_y),
            title_galley,
            text_primary,
        );
    }

    let drag_rect = Rect::from_min_max(
        bar_rect.min,
        Pos2::new(close_rect.min.x.max(bar_rect.min.x), bar_rect.max.y),
    );
    let drag_resp = ui.interact(drag_rect, id.with("title_drag"), Sense::drag());
    let drag_delta = if drag_resp.dragged() {
        drag_resp.drag_delta()
    } else {
        Vec2::ZERO
    };
    (closed_x, drag_delta)
}

fn paint_modal_backdrop(ctx: &egui::Context, id: Id, screen: egui::Rect, is_light: bool) {
    egui::Area::new(id.with("backdrop"))
        .order(Order::Middle)
        .fixed_pos(screen.min)
        .interactable(true)
        .show(ctx, |ui| {
            let _ = ui.allocate_exact_size(screen.size(), Sense::click_and_drag());
            let dim = if is_light {
                Color32::from_rgba_unmultiplied(0, 0, 0, 22)
            } else {
                Color32::from_rgba_unmultiplied(0, 0, 0, 48)
            };
            ui.painter().rect_filled(screen, 0.0, dim);
        });
}

fn build_modal_window_frame(
    ctx: &egui::Context,
    is_light: bool,
    dialog_bg: Color32,
    border_col: Color32,
) -> Frame {
    Frame::window(ctx.global_style().as_ref())
        .fill(dialog_bg)
        .stroke(Stroke::new(1.0, border_col))
        .corner_radius(CornerRadius::same(6))
        .shadow(egui::Shadow {
            offset: [0, 6],
            blur: 16,
            spread: 0,
            color: Color32::from_black_alpha(if is_light { 36 } else { 80 }),
        })
        .inner_margin(Margin::ZERO)
}

fn load_modal_pos_state(
    ctx: &egui::Context,
    pos_id: Id,
    cur_pass: u64,
    clamped_default: Pos2,
    init_size: Vec2,
) -> ModalPosState {
    let stored = ctx.data(|d| d.get_temp::<ModalPosState>(pos_id));
    let is_new_open = stored.is_none_or(|s| cur_pass.saturating_sub(s.last_pass) > 1);
    let mut pos_state = stored.unwrap_or(ModalPosState {
        last_pass: cur_pass,
        open_frames: 0,
        pos: clamped_default,
        size: init_size,
        scroll: [false; 2],
        screen: Rect::NOTHING,
        moved: false,
        footer_h: 0.0,
        body_content: Vec2::ZERO,
        scroll_shown: false,
    });
    if is_new_open {
        pos_state.open_frames = 0;
        pos_state.pos = clamped_default;
        pos_state.size = init_size;
        pos_state.scroll = [false; 2];
        pos_state.moved = false;
        pos_state.footer_h = 0.0;
        pos_state.body_content = Vec2::ZERO;
        pos_state.scroll_shown = false;
    } else {
        pos_state.open_frames = pos_state.open_frames.saturating_add(1);
    }
    pos_state
}

fn compute_modal_layout(
    screen: egui::Rect,
    has_screen: bool,
    def_size: Vec2,
    min_size: Vec2,
) -> (Vec2, Vec2, Vec2, Pos2) {
    let max_win = if has_screen {
        clamped_modal_max_size(screen)
    } else {
        Vec2::new(1280.0, 720.0)
    };
    let eff_min = min_size.min(max_win);
    let init_size = def_size.max(eff_min).min(max_win);
    let default_raw = if has_screen {
        screen.center() - init_size * 0.5
    } else {
        Pos2::new(60.0, 60.0)
    };
    let clamped_default = clamp_window_pos(screen, default_raw, init_size);
    (max_win, eff_min, init_size, clamped_default)
}

/// Modal body with the shared spacing. A body taller or wider than the client area scrolls
/// instead of running off the window, so no control is ever out of reach (W22). Only a body
/// that overflowed scrolls; one that fits lays out exactly as before. While it scrolls:
/// - the footer row (OK / Cancel / Help) is pinned under the scrolled part, never scrolled away;
/// - the scroll bar is a solid bar beside the content, so it never covers a control;
/// - the offset starts at the top on each opening (`reset_offset`).
///
/// Returns the body result and, when it scrolled, the scrolled content size.
fn show_modal_body<R>(
    ui: &mut Ui,
    scroll: [bool; 2],
    body_max: Vec2,
    pos_state: &mut ModalPosState,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> (R, Option<Vec2>) {
    Frame::NONE
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            let spacing = ui.spacing_mut();
            spacing.button_padding = Vec2::new(10.0, 4.0);
            spacing.item_spacing = MODAL_BODY_SPACING;
            spacing.interact_size = Vec2::new(26.0, 22.0);
            let top_left = ui.cursor().min;
            if !(scroll[0] || scroll[1]) {
                let out = add_contents(ui);
                let measured_footer = MODAL_FOOTER
                    .get()
                    .filter(|f| f.taken)
                    .map_or(0.0, |f| f.measured_h);
                let used = (ui.min_rect().max - top_left).max(Vec2::ZERO);
                // Seed `body_content` before scrolling starts so an x-only scroll area does not
                // collapse `view_h` to 0 on its first frame and draw the footer over the top row.
                pos_state.body_content = Vec2::new(used.x, (used.y - measured_footer).max(0.0));
                return (out, None);
            }
            let footer_gap = if pos_state.footer_h > 0.0 {
                ui.spacing().item_spacing.y
            } else {
                0.0
            };
            let footer_h = pos_state.footer_h;
            let scroll_room = (body_max.y - footer_h - footer_gap).max(1.0);
            let view_w = ui.available_width().min(body_max.x).max(1.0);
            let inner_style = ui.spacing().scroll;
            let solid = egui::style::ScrollStyle::solid();
            let bar = solid.allocated_width();
            let view_h = if scroll[1] {
                scroll_room
            } else {
                // Scrolls on x only: as tall as the content (and the bar) last frame.
                (pos_state.body_content.y + bar).min(scroll_room).max(1.0)
            };
            let slot = Rect::from_min_size(
                Pos2::new(top_left.x, top_left.y + view_h + footer_gap),
                Vec2::new(view_w, footer_h.max(1.0)),
            );
            let clip = ui.clip_rect();
            MODAL_FOOTER.set(Some(ModalFooterCtx {
                slot: Some(slot),
                clip,
                measured_h: 0.0,
                taken: false,
            }));
            ui.spacing_mut().scroll = solid;
            let mut area = egui::ScrollArea::new(scroll)
                .id_salt("hlouis_modal_body")
                .auto_shrink([false, false])
                .min_scrolled_width(view_w)
                .max_width(view_w)
                .min_scrolled_height(view_h)
                .max_height(view_h);
            if !pos_state.scroll_shown {
                area = area.scroll_offset(Vec2::ZERO);
                pos_state.scroll_shown = true;
            }
            let out = area.show(ui, |ui| {
                // Nested scroll areas keep the app's own scroll style.
                ui.spacing_mut().scroll = inner_style;
                add_contents(ui)
            });
            ui.spacing_mut().scroll = inner_style;
            // Reserve the pinned footer's strip in the window (drawn into `slot` above).
            let measured = MODAL_FOOTER
                .get()
                .filter(|f| f.taken)
                .map_or(0.0, |f| f.measured_h);
            if measured > 0.0 {
                // ScrollArea can settle to less than its reserved viewport. Include the footer at its actual position, not relative to the settled scroll area.
                ui.advance_cursor_after_rect(Rect::from_min_size(
                    slot.min,
                    Vec2::new(view_w, measured),
                ));
            }
            (out.inner, Some(out.content_size))
        })
        .inner
}

impl ModalPosState {
    fn record_body_layout(
        &mut self,
        actual_size: Vec2,
        max_win: Vec2,
        body_max: Vec2,
        body_content: Option<Vec2>,
        footer_h: f32,
    ) -> bool {
        let mut repaint = false;
        // Ignore egui's opening auto-size pass, before the initial width is clamped.
        if self.open_frames >= 1 {
            let footer_reserve = if footer_h > 0.0 {
                footer_h + MODAL_BODY_SPACING.y
            } else {
                0.0
            };
            let next_scroll = next_body_scroll(
                self.scroll,
                actual_size,
                max_win,
                body_content,
                body_max,
                footer_reserve,
                egui::style::ScrollStyle::solid().allocated_width(),
            );
            repaint = next_scroll != self.scroll;
            self.scroll = next_scroll;
        }
        if (self.footer_h - footer_h).abs() > 0.25 {
            self.footer_h = footer_h;
            repaint = true;
        }
        if let Some(content) = body_content {
            self.body_content = content;
        }
        repaint
    }
}

fn initial_modal_position(
    state: &mut ModalPosState,
    screen: Rect,
    has_screen: bool,
    min_size: Vec2,
    max_size: Vec2,
    ppp: f32,
) -> (Pos2, Vec2) {
    let size = state.size.max(min_size).min(max_size);
    if has_screen {
        // Keep a moved dialog in place; recenter untouched dialogs on maximise/restore.
        if !state.moved && state.open_frames > 0 && state.screen != screen {
            state.pos = screen.center() - size * 0.5;
        }
        // A minimised client is empty; retain the last real client until restore.
        state.screen = screen;
    }
    let pos = clamp_window_pos(screen, state.pos, size);
    (Pos2::new(snap_px(pos.x, ppp), snap_px(pos.y, ppp)), size)
}

#[allow(clippy::too_many_arguments)]
fn show_modal_with_colors<R>(
    ctx: &egui::Context,
    id: Id,
    title: &str,
    close_label: &str,
    def_size: Vec2,
    min_size: Vec2,
    resizable: bool,
    is_light: bool,
    dialog_bg: Color32,
    header_bg: Color32,
    border_col: Color32,
    text_primary: Color32,
    top_highlight: Color32,
    header_accent: Color32,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> (Option<R>, bool) {
    // The backdrop shields the whole window; the dialog itself stays under the caption bar.
    let full = ctx.content_rect();
    if full.is_finite() && full.width() > 0.0 && full.height() > 0.0 {
        paint_modal_backdrop(ctx, id, full, is_light);
    }
    let screen = client_rect(ctx);
    let has_screen = screen.is_finite() && screen.width() > 0.0 && screen.height() > 0.0;

    let ppp = ctx.pixels_per_point();
    let (max_win, eff_min, init_size, clamped_default) =
        compute_modal_layout(screen, has_screen, def_size, min_size);
    let cur_pass = ctx.cumulative_pass_nr();
    let pos_id = id.with("modal_pos");
    let mut pos_state = load_modal_pos_state(ctx, pos_id, cur_pass, clamped_default, init_size);
    let (win_pos, clamp_size) =
        initial_modal_position(&mut pos_state, screen, has_screen, eff_min, max_win, ppp);

    let frame = build_modal_window_frame(ctx, is_light, dialog_bg, border_col);
    // egui's Resize bounds are for the area inside the window frame. Geometry checks
    // below use the outer frame, so account for the stroke on both sides.
    let chrome = Vec2::splat(frame.stroke.width * 2.0);
    let init_inner = (init_size - chrome).max(Vec2::splat(1.0));

    let mut closed_x = false;
    let mut drag_delta = Vec2::ZERO;
    let clamp_initial_width = !resizable || pos_state.open_frames <= 1;
    let min_bar_width = eff_min.x.max(180.0_f32.min(init_size.x));
    let mut body_max = Vec2::ZERO;
    let scroll = pos_state.scroll;
    let mut body_content: Option<Vec2> = None;
    // Footer hand-off for this modal; a modal shown inside another modal's body (a stacked
    // sub-dialog) saves and restores the outer one's via RAII drop guard.
    let footer_guard = FooterCtxGuard::enter();

    let mut win = egui::Window::new(title)
        .id(id)
        .title_bar(false)
        .collapsible(false)
        .resizable(resizable)
        .movable(false)
        .order(Order::Foreground)
        .current_pos(win_pos)
        .default_size(init_inner)
        .max_size((max_win - chrome).max(Vec2::splat(1.0)))
        .frame(frame);
    if has_screen {
        win = win.constrain_to(screen);
    }
    if eff_min.x > 0.0 || eff_min.y > 0.0 {
        win = win.min_size((eff_min - chrome).max(Vec2::ZERO));
    }
    let win_resp = win.show(ctx, |ui| {
        ui.ctx().memory_mut(|m| m.set_modal_layer(ui.layer_id()));
        // Opening frames only (they include egui's first auto-size pass). A later sizing pass is
        // egui measuring the narrowest content when a resize drag starts: widening it to the
        // default width made fill-width content report that width as its minimum.
        if clamp_initial_width {
            ui.set_max_width(init_inner.x);
        }

        let (x_hit, bar_drag) = paint_modal_title_bar(
            ui,
            id,
            title,
            close_label,
            init_inner.x,
            min_bar_width,
            clamp_initial_width,
            header_bg,
            border_col,
            text_primary,
            top_highlight,
            header_accent,
        );
        closed_x = x_hit;
        drag_delta = bar_drag;

        // The cursor includes title-to-body spacing, unlike the painted title height.
        // Subtract it as well as the body margins and window stroke before sizing the scroll area.
        let title_chrome = ui.cursor().top() - ui.min_rect().top();
        body_max = (max_win - Vec2::new(22.0, title_chrome + 22.0)).max(Vec2::splat(1.0));
        let (out, content) = show_modal_body(ui, scroll, body_max, &mut pos_state, add_contents);
        body_content = content;
        out
    });
    let footer_h = FooterCtxGuard::measured_h();
    drop(footer_guard);

    if closed_x {
        ctx.data_mut(|d| d.remove::<ModalPosState>(pos_id));
    } else {
        let actual_size = win_resp
            .as_ref()
            .map_or(clamp_size, |r| r.response.rect.size().max(Vec2::splat(1.0)));
        pos_state.last_pass = cur_pass;
        if pos_state.record_body_layout(actual_size, max_win, body_max, body_content, footer_h) {
            ctx.request_repaint();
        }
        if has_screen {
            pos_state.size = actual_size;
            pos_state.pos = clamp_window_pos(screen, win_pos + drag_delta, actual_size);
        }
        pos_state.moved |= drag_delta != Vec2::ZERO;
        ctx.data_mut(|d| d.insert_temp(pos_id, pos_state));
    }

    (win_resp.and_then(|inner| inner.inner), closed_x)
}

#[inline]
fn paint_primary_default_border(ui: &Ui, resp: &Response, is_primary: bool) {
    if is_primary
        && resp.enabled()
        && !resp.hovered()
        && !resp.is_pointer_button_down_on()
        && ui.is_rect_visible(resp.rect)
    {
        let col = ui.visuals().hyperlink_color;
        ui.painter().rect_stroke(
            resp.rect,
            CornerRadius::same(3),
            Stroke::new(1.15, col),
            egui::StrokeKind::Inside,
        );
    }
}

/// Renders a Windows/Aegisub-style dialog button (`>= 78 x 25` logical px).
pub fn dialog_button(ui: &mut Ui, label: &str, is_primary: bool) -> Response {
    let resp = ui.add(egui::Button::new(label).min_size(Vec2::new(78.0, 25.0)));
    paint_primary_default_border(ui, &resp, is_primary);
    resp
}

/// Enabled/disabled variant of [`dialog_button`] preserving disabled visuals.
pub fn dialog_button_enabled(
    ui: &mut Ui,
    enabled: bool,
    label: &str,
    is_primary: bool,
) -> Response {
    let resp = ui.add_enabled(
        enabled,
        egui::Button::new(label).min_size(Vec2::new(78.0, 25.0)),
    );
    paint_primary_default_border(ui, &resp, is_primary);
    resp
}

#[inline]
fn fast_dialog_button_in_rect(
    ui: &mut Ui,
    rect: Rect,
    id: egui::Id,
    enabled: bool,
    galley: &Arc<egui::Galley>,
    is_primary: bool,
    a11y: bool,
) -> Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let resp = ui.interact(rect, id, sense);
    if a11y || resp.clicked() || resp.gained_focus() {
        resp.widget_info(|| WidgetInfo::labeled(egui::Role::Button, enabled, galley.text()));
    }
    if ui.is_rect_visible(rect) {
        let visuals = if enabled {
            ui.style().interact(&resp)
        } else {
            &ui.visuals().widgets.noninteractive
        };
        let painter = ui.painter();
        painter.rect(
            rect,
            visuals.corner_radius,
            visuals.weak_bg_fill,
            visuals.bg_stroke,
            egui::StrokeKind::Inside,
        );
        let text_pos = Pos2::new(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(text_pos, Arc::clone(galley), visuals.text_color());
    }
    paint_primary_default_border(ui, &resp, is_primary);
    resp
}

/// Zero-shaping cached-`Galley` variant of [`dialog_button_enabled`] for Criterion-guarded dialogs.
#[inline]
pub fn fast_dialog_button(
    ui: &mut Ui,
    enabled: bool,
    galley: &Arc<egui::Galley>,
    is_primary: bool,
) -> Response {
    let pad = ui.spacing().button_padding;
    let size = Vec2::new(
        (galley.size().x + pad.x * 2.0).max(78.0),
        (galley.size().y + pad.y * 2.0).max(25.0),
    );
    let (id, rect) = ui.allocate_space(size);
    let a11y = cfg!(debug_assertions) || ui.ctx().has_accesskit_node(egui::accesskit_root_id());
    fast_dialog_button_in_rect(ui, rect, id, enabled, galley, is_primary, a11y)
}

/// Renders a horizontal separator followed by a bottom-right aligned horizontal button strip
/// (`[OK] [Cancel] [Help]` left-to-right anchored at the dialog's right edge).
pub fn dialog_footer_right<R>(ui: &mut Ui, add_buttons: impl FnOnce(&mut Ui) -> R) -> R {
    modal_footer(ui, |ui| {
        ui.add_space(6.0);
        ui.separator();
        ui.add_space(6.0);
        let avail = ui.available_width().max(180.0);
        let cache_id = ui.scope_id().with("dlg_footer_strip_w");
        let cached_w = ui.ctx().data(|d| d.get_temp::<f32>(cache_id));
        let strip_w = cached_w
            .unwrap_or_else(|| (avail * 0.4).clamp(78.0, 220.0))
            .min(avail);
        let row_w = if ui.is_sizing_pass() { strip_w } else { avail };
        let outer = ui.allocate_ui_with_layout(
            Vec2::new(row_w, 27.0),
            Layout::top_down(Align::Max),
            |ui| {
                ui.allocate_ui_with_layout(
                    Vec2::new(strip_w, 27.0),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        let ret = add_buttons(ui);
                        (ret, ui.min_rect().width().max(78.0))
                    },
                )
                .inner
            },
        );
        let (ret, actual_w) = outer.inner;
        if cached_w.is_none_or(|prev| (prev - actual_w).abs() > 0.5) {
            ui.ctx().data_mut(|d| d.insert_temp(cache_id, actual_w));
            ui.ctx().request_repaint();
        }
        ret
    })
}

#[derive(Clone, Copy)]
struct CachedFooterStrip {
    sig: u64,
    strip_w: f32,
}

#[inline]
fn footer_buttons_sig<const N: usize>(
    buttons: &[(&str, bool, bool); N],
    ppp: f32,
    font: &egui::FontId,
    pad_x: f32,
    gap: f32,
) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= u64::from(b);
            *h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        *h ^= 0xff;
        *h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    mix(&mut h, &ppp.to_bits().to_le_bytes());
    mix(&mut h, &font.size.to_bits().to_le_bytes());
    mix(&mut h, &pad_x.to_bits().to_le_bytes());
    mix(&mut h, &gap.to_bits().to_le_bytes());
    match &font.family {
        egui::FontFamily::Proportional => mix(&mut h, b"P"),
        egui::FontFamily::Monospace => mix(&mut h, b"M"),
        egui::FontFamily::Name(name) => {
            mix(&mut h, b"N");
            mix(&mut h, name.as_bytes());
        }
    }
    for (label, _, _) in buttons {
        mix(&mut h, label.as_bytes());
    }
    h
}

/// Renders a right-aligned `[label...]` footer row with Frame-1 exact width (`[clicked...]`),
/// preserving left-to-right button order (`[OK] [Cancel] [Help]`).
pub fn dialog_footer_buttons<const N: usize>(
    ui: &mut Ui,
    buttons: [(&str, bool, bool); N],
) -> [bool; N] {
    modal_footer(ui, |ui| {
        ui.add_space(6.0);
        ui.separator();
        ui.add_space(6.0);
        let avail = ui.available_width().max(78.0);
        let font = TextStyle::Button.resolve(ui.style());
        let pad_x = ui.spacing().button_padding.x * 2.0;
        let gap = ui.spacing().item_spacing.x;
        let sig = footer_buttons_sig(&buttons, ui.ctx().pixels_per_point(), &font, pad_x, gap);
        let cache_id = ui.scope_id().with("dlg_footer_btn_w");
        let strip_w = if let Some(cached) =
            ui.ctx().data(|d| d.get_temp::<CachedFooterStrip>(cache_id))
            && cached.sig == sig
        {
            cached.strip_w
        } else {
            let mut measured = 0.0_f32;
            ui.fonts_mut(|f| {
                for (idx, (label, _, _)) in buttons.iter().enumerate() {
                    if idx > 0 {
                        measured += gap;
                    }
                    let text_w = f
                        .layout_no_wrap((*label).to_owned(), font.clone(), Color32::WHITE)
                        .size()
                        .x;
                    measured += (text_w + pad_x).max(78.0);
                }
            });
            ui.ctx().data_mut(|d| {
                d.insert_temp(
                    cache_id,
                    CachedFooterStrip {
                        sig,
                        strip_w: measured,
                    },
                );
            });
            measured
        };
        // Keep a single right-aligned row when it fits, otherwise wrap instead of
        // letting trailing actions (notably VI mismatch) spill outside the dialog.
        let wrap = strip_w > avail;
        let strip_w = strip_w.min(avail);
        let row_w = if ui.is_sizing_pass() { strip_w } else { avail };
        let mut clicked = [false; N];
        ui.allocate_ui_with_layout(Vec2::new(row_w, 27.0), Layout::top_down(Align::Max), |ui| {
            ui.allocate_ui_with_layout(
                Vec2::new(strip_w, 27.0),
                Layout::left_to_right(Align::Center).with_main_wrap(wrap),
                |ui| {
                    for (idx, (label, enabled, is_primary)) in buttons.iter().enumerate() {
                        clicked[idx] =
                            dialog_button_enabled(ui, *enabled, label, *is_primary).clicked();
                    }
                },
            );
        });
        clicked
    })
}

/// Zero-child-`Ui` right-aligned footer strip for Criterion-guarded dialogs (`[galley, enabled, primary]`).
#[inline]
pub fn fast_dialog_footer_buttons_a11y<const N: usize>(
    ui: &mut Ui,
    a11y: bool,
    buttons: [(&Arc<egui::Galley>, bool, bool); N],
) -> [bool; N] {
    modal_footer(ui, |ui| {
        ui.add_space(6.0);
        ui.separator();
        ui.add_space(6.0);
        let pad = ui.spacing().button_padding;
        let pad_x = pad.x * 2.0;
        let pad_y = pad.y * 2.0;
        let gap = ui.spacing().item_spacing.x;
        let mut widths = [0.0_f32; N];
        let mut strip_w = 0.0_f32;
        let mut btn_h = 25.0_f32;
        for (idx, (galley, _, _)) in buttons.iter().enumerate() {
            if idx > 0 {
                strip_w += gap;
            }
            let bw = (galley.size().x + pad_x).max(78.0);
            widths[idx] = bw;
            strip_w += bw;
            btn_h = btn_h.max(galley.size().y + pad_y);
        }
        let row_h = btn_h.max(27.0);
        let avail = if ui.is_sizing_pass() {
            strip_w
        } else {
            ui.available_width().max(strip_w)
        };
        let (_, strip) = ui.allocate_space(Vec2::new(avail, row_h));
        let mut x = (strip.right() - strip_w).max(strip.left());
        let top = strip.center().y - btn_h * 0.5;
        let mut clicked = [false; N];
        for (idx, (galley, enabled, is_primary)) in buttons.iter().enumerate() {
            let bw = widths[idx];
            let btn_rect = Rect::from_min_size(Pos2::new(x, top), Vec2::new(bw, btn_h));
            let id = ui.auto_id_with(idx);
            clicked[idx] =
                fast_dialog_button_in_rect(ui, btn_rect, id, *enabled, galley, *is_primary, a11y)
                    .clicked();
            x += bw + gap;
        }
        clicked
    })
}

/// Zero-allocation right-aligned footer for Criterion-guarded dialogs whose button labels are
/// already laid out as cached `Arc<Galley>`s (`[Start!] [Cancel] [Help]`).
#[inline]
pub fn fast_dialog_footer_right<R>(
    ui: &mut Ui,
    galleys: &[&Arc<egui::Galley>],
    add_buttons: impl FnOnce(&mut Ui) -> R,
) -> R {
    modal_footer(ui, |ui| {
        ui.add_space(6.0);
        ui.separator();
        ui.add_space(6.0);
        let pad_x = ui.spacing().button_padding.x * 2.0;
        let gap = ui.spacing().item_spacing.x;
        let mut strip_w = 0.0_f32;
        for (idx, galley) in galleys.iter().enumerate() {
            if idx > 0 {
                strip_w += gap;
            }
            strip_w += (galley.size().x + pad_x).max(78.0);
        }
        let avail = if ui.is_sizing_pass() {
            strip_w
        } else {
            ui.available_width()
        };
        ui.horizontal(|ui| {
            let lead = (avail - strip_w).max(0.0);
            if lead > 0.0 {
                ui.add_space(lead);
            }
            add_buttons(ui)
        })
        .inner
    })
}

/// Sunken bordered list/description/log box matching Aegisub 3.5.1 / Windows 11 inset panels.
#[inline]
pub fn sunken_list_frame(ui: &Ui) -> Frame {
    let v = ui.visuals();
    Frame::NONE
        .fill(v.extreme_bg_color)
        .stroke(v.widgets.noninteractive.bg_stroke)
        .corner_radius(CornerRadius::same(2))
        .inner_margin(Margin::same(4))
}

/// Paints the 1-px rounded border and cutout title for a group box at `outer`.
#[inline]
pub fn paint_titled_group_frame(
    ui: &Ui,
    outer: Rect,
    galley: &Arc<egui::Galley>,
    text_col: Color32,
    a11y: bool,
) {
    if !ui.is_rect_visible(outer) {
        return;
    }
    let title_w = galley.size().x;
    let title_h = galley.size().y.clamp(12.0, 32.0);
    let border_top = outer.top() + (title_h * 0.5).round();
    let border_rect = Rect::from_min_max(Pos2::new(outer.left(), border_top), outer.max);
    let v = ui.visuals();
    ui.painter().rect_stroke(
        border_rect,
        CornerRadius::same(3),
        v.widgets.noninteractive.bg_stroke,
        egui::StrokeKind::Inside,
    );
    if !galley.text().is_empty() {
        let max_title_w = (border_rect.width() - 18.0).max(0.0);
        let draw_w = title_w.min(max_title_w);
        let title_x = border_rect.left() + 10.0;
        let title_y = border_top - (title_h * 0.5);
        let bg_rect = Rect::from_min_max(
            Pos2::new(title_x - 3.0, border_top - 2.0),
            Pos2::new(title_x + draw_w + 3.0, border_top + 2.0),
        );
        ui.painter()
            .rect_filled(bg_rect, CornerRadius::ZERO, v.window_fill);
        if a11y {
            let title_a11y_rect =
                Rect::from_min_size(Pos2::new(title_x, title_y), Vec2::new(draw_w, title_h));
            let title_text = galley.text();
            ui.interact(
                title_a11y_rect,
                ui.scope_id().with(("titled_group_box", title_text)),
                egui::Sense::hover(),
            )
            .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, title_text));
        }
        if title_w <= max_title_w {
            ui.painter()
                .galley(Pos2::new(title_x, title_y), Arc::clone(galley), text_col);
        } else {
            let title_clip = Rect::from_min_max(
                Pos2::new(title_x - 1.0, border_top - title_h),
                Pos2::new(title_x + draw_w + 1.0, border_top + title_h),
            );
            ui.painter()
                .with_clip_rect(ui.painter().clip_rect().intersect(title_clip))
                .galley(Pos2::new(title_x, title_y), Arc::clone(galley), text_col);
        }
    }
}

fn titled_group_box_with_galley<R>(
    ui: &mut Ui,
    galley: &Arc<egui::Galley>,
    text_col: Color32,
    a11y: bool,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    let title_w = galley.size().x;
    let title_h = galley.size().y.clamp(12.0, 32.0);
    let top_pad = (title_h + 4.0).ceil();

    let avail = ui.available_rect_before_wrap();
    let inner_min = Pos2::new(avail.left() + 8.0, avail.top() + top_pad);
    let inner_max = Pos2::new(
        (avail.right() - 8.0).max(inner_min.x),
        (avail.bottom() - 8.0).max(inner_min.y),
    );
    let mut child_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(Rect::from_min_max(inner_min, inner_max))
            .layout(*ui.layout()),
    );
    let min_w = title_w + 16.0;
    if child_ui.available_width() >= min_w {
        child_ui.set_min_width(min_w);
    }
    let result = add_contents(&mut child_ui);
    let used = child_ui.min_rect();
    let outer_w = if ui.layout().cross_justify() && avail.right().is_finite() {
        avail.width().max(used.width() + 16.0)
    } else {
        used.width() + 16.0
    };
    let outer_size = Vec2::new(outer_w, used.height() + top_pad + 8.0);
    let (_, outer) = ui.allocate_space(outer_size);
    paint_titled_group_frame(ui, outer, galley, text_col, a11y);
    result
}

/// Renders a classic Win32-style group box with a 1-px rounded border and title label
/// interrupting the top border line using current theme visuals.
pub fn titled_group_box<R>(ui: &mut Ui, title: &str, add_contents: impl FnOnce(&mut Ui) -> R) -> R {
    let text_col = ui.visuals().text_color();
    let galley =
        ui.painter()
            .layout_no_wrap(title.to_owned(), egui::FontId::proportional(11.5), text_col);
    let a11y = cfg!(debug_assertions) || ui.ctx().has_accesskit_node(egui::accesskit_root_id());
    titled_group_box_with_galley(ui, &galley, text_col, a11y, add_contents)
}

/// Zero-shaping variant of [`titled_group_box`] accepting a pre-laid-out `Arc<Galley>`.
#[inline]
pub fn fast_titled_group_box<R>(
    ui: &mut Ui,
    title: &Arc<egui::Galley>,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    let text_col = ui.visuals().text_color();
    let a11y = cfg!(debug_assertions) || ui.ctx().has_accesskit_node(egui::accesskit_root_id());
    titled_group_box_with_galley(ui, title, text_col, a11y, add_contents)
}

/// Zero-shaping variant of [`titled_group_box`] with caller-supplied `a11y` flag to avoid
/// repeated AccessKit checks inside multi-group dialogs.
#[inline]
pub fn fast_titled_group_box_a11y<R>(
    ui: &mut Ui,
    title: &Arc<egui::Galley>,
    a11y: bool,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    let text_col = ui.visuals().text_color();
    titled_group_box_with_galley(ui, title, text_col, a11y, add_contents)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiny_viewport_max_modal_size_never_overflows_screen() {
        let tiny = Rect::from_min_size(Pos2::ZERO, Vec2::new(100.0, 80.0));
        let max_win = clamped_modal_max_size(tiny);
        assert!(max_win.x <= tiny.width());
        assert!(max_win.y <= tiny.height());
        assert!(max_win.x >= 1.0 && max_win.y >= 1.0);
    }

    #[test]
    fn resizable_modal_keeps_default_width_against_expanding_children() {
        let pal = theme::palette(theme::ThemeSpec::Light);
        let win_id = Id::unique("test_resizable_modal_compact");
        let rect_cell = std::rc::Rc::new(std::cell::Cell::new(Rect::NOTHING));
        let rect_ui = std::rc::Rc::clone(&rect_cell);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(Vec2::new(1440.0, 900.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                show_modal_dialog_window_with_min(
                    ui.ctx(),
                    win_id,
                    "Style Editor",
                    "Close",
                    Vec2::new(700.0, 445.0),
                    Vec2::new(420.0, 320.0),
                    true,
                    &pal,
                    |body| {
                        body.columns(2, |cols| {
                            cols[0].set_min_width(cols[0].available_width());
                            cols[0].label("Left pane");
                            cols[1].set_min_width(cols[1].available_width());
                            cols[1].label("Right pane");
                        });
                    },
                );
                if let Some(r) = ui.ctx().memory(|m| m.area_rect(win_id)) {
                    rect_ui.set(r);
                }
            });
        harness.run_steps(10);
        let r = rect_cell.get();
        assert!(
            r.width() <= 708.0 && r.width() >= 680.0,
            "resizable modal stretched past default width: rect={r:?}"
        );
    }

    /// W21 GUI QA L1: after opening at its default width, a resizable modal must shrink when
    /// its corner is dragged inward, down to its minimum width, even with fill-width content
    /// (before: the resize sizing pass measured the default width, so it could only grow).
    #[test]
    fn w21_resizable_modal_shrinks_to_min_width_when_corner_dragged() {
        let pal = theme::palette(theme::ThemeSpec::Light);
        let ctx = egui::Context::default();
        let win_id = Id::unique("test_resizable_modal_shrink");
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1300.0, 800.0));
        let min = Vec2::new(420.0, 320.0);
        let frame = |events: Vec<egui::Event>| {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let _ = show_modal_dialog_window_with_min(
                        ui.ctx(),
                        win_id,
                        "Style Editor",
                        "Close",
                        Vec2::new(700.0, 445.0),
                        min,
                        true,
                        &pal,
                        |body| {
                            body.columns(2, |cols| {
                                cols[0].set_min_width(cols[0].available_width());
                                cols[0].label("Left pane");
                                cols[1].set_min_width(cols[1].available_width());
                                cols[1].label("Right pane");
                            });
                        },
                    );
                },
            );
            out.textures_delta.clear();
        };
        for _ in 0..4 {
            frame(Vec::new());
        }
        let rect = || ctx.memory(|m| m.area_rect(win_id)).expect("modal rect");
        let start = rect();
        let grip = start.max - Vec2::splat(3.0);
        frame(vec![egui::Event::PointerMoved(grip)]);
        frame(vec![egui::Event::PointerButton {
            pos: grip,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }]);
        for step in 1..=6_u8 {
            let t = f32::from(step) / 6.0;
            frame(vec![egui::Event::PointerMoved(
                grip + Vec2::new(-500.0, 0.0) * t,
            )]);
        }
        frame(vec![egui::Event::PointerButton {
            pos: grip - Vec2::new(500.0, 0.0),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        for _ in 0..3 {
            frame(Vec::new());
        }
        let end = rect();
        assert!(
            end.width() <= min.x + 4.0,
            "modal did not shrink: {:?} -> {:?}",
            start.size(),
            end.size()
        );
    }

    #[test]
    fn n19_clamp_window_pos_keeps_modal_and_footer_inside_screen() {
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 480.0));

        // Modal smaller than screen, previously positioned near bottom on a larger display:
        let p = clamp_window_pos(screen, Pos2::new(100.0, 420.0), Vec2::new(400.0, 320.0));
        assert_eq!(p.x, 100.0, "x behaviour must remain unchanged");
        assert!(
            p.y >= screen.min.y && p.y + 320.0 <= screen.max.y,
            "whole modal must stay inside screen, got y={} (bottom={})",
            p.y,
            p.y + 320.0
        );

        // Modal taller than screen: top must stay visible at screen.min.y.
        let tall = clamp_window_pos(screen, Pos2::new(50.0, 300.0), Vec2::new(400.0, 700.0));
        assert_eq!(tall, Pos2::new(50.0, 0.0));

        // Modal wider than screen, shorter than screen: x clamped to min.x, y keeps bottom inside.
        let wide = clamp_window_pos(screen, Pos2::new(200.0, 250.0), Vec2::new(900.0, 300.0));
        assert_eq!(wide, Pos2::new(0.0, 180.0));

        // Non-zero origin screen:
        let shifted = Rect::from_min_max(Pos2::new(100.0, 50.0), Pos2::new(740.0, 530.0));
        let s = clamp_window_pos(shifted, Pos2::new(900.0, 900.0), Vec2::new(300.0, 200.0));
        assert_eq!(s, Pos2::new(440.0, 330.0));

        // Tiny screen smaller than modal:
        let tiny = Rect::from_min_size(Pos2::ZERO, Vec2::new(30.0, 30.0));
        assert_eq!(
            clamp_window_pos(tiny, Pos2::new(50.0, 50.0), Vec2::new(200.0, 150.0)),
            Pos2::ZERO
        );

        // NaN / empty screens fall back cleanly:
        let nan_screen = Rect::from_min_max(Pos2::new(f32::NAN, 0.0), Pos2::new(800.0, 600.0));
        assert_eq!(
            clamp_window_pos(nan_screen, Pos2::new(10.0, 10.0), Vec2::new(200.0, 200.0)),
            Pos2::new(60.0, 60.0)
        );
        let empty_screen = Rect::from_min_size(Pos2::ZERO, Vec2::ZERO);
        assert_eq!(
            clamp_window_pos(empty_screen, Pos2::new(10.0, 10.0), Vec2::new(200.0, 200.0)),
            Pos2::new(60.0, 60.0)
        );

        // Non-finite pos/size on valid screen stay finite and inside screen:
        let nf = clamp_window_pos(
            screen,
            Pos2::new(f32::NAN, f32::INFINITY),
            Vec2::new(200.0, f32::NAN),
        );
        assert!(nf.is_finite());
        assert!(nf.x >= screen.min.x && nf.x <= screen.max.x);
        assert!(nf.y >= screen.min.y && nf.y <= screen.max.y);
    }
}
