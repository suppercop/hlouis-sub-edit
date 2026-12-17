//! Subtitle Edit Box widget (`egui 0.37`) mirroring Aegisub 3.2.2 / 3.5.1 `src/subs_edit_box.cpp`.
//!
//! Layout matches Aegisub 3.5.1 (3.2.2-style config):
//! - Row 1: `Comment` checkbox, `Style` combo, `Edit` button, `Actor` editable combo, `Effect`
//!   editable combo, and max line length number only (e.g. `23`).
//! - Row 2: `Layer` spin box (up/down arrows, no `L:` prefix), `Start`, `End`, `Duration`, and
//!   margins L / R / V as three plain number boxes (no `L:`/`R:`/`V:` prefixes).
//! - Row 3: `B`, `I`, `U`, `S`, `fn`, four coloured `"AB"` buttons (primary, secondary, outline,
//!   shadow colour pickers), green commit check `✓`, `Time` / `Frame` radios, and `Show Original`
//!   checkbox (full label).
//! - Row 4: White text area in Light mode (`palette.grid_bg` in Dark/Eye Comfort), proportional
//!   UI font by default (optional monospace), `\N` shown in subtle grey inline, syntax-highlighted
//!   multiline `TextEdit` filling the remaining pane height.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

mod a11y;
pub mod color_dialog;
pub mod font_dialog;

use ass_core::{AssEvent, AssTime, EditCommand, EventKind, EventTimeChange, ScriptFile};
use document::{CommitType, DocumentController};
use edit_box_ops::{
    ShiftEnterAction, TextSelection, default_fallback_timecodes, effective_colour_slices_at,
    handle_shift_enter, insert_hard_space, parse_time_or_frame, set_color_with_styles, toggle_bold,
    toggle_italic, toggle_strikeout, toggle_underline,
};
pub use edit_box_ops::{ShiftEnterMode, effective_biu_flags_at};
use egui::text::{ByteIndex, CCursor, CCursorRange, LayoutJob, LayoutSection, TextFormat};
use egui::{
    Color32, CornerRadius, FontFamily, FontId, Galley, Key, Modifiers, Pos2, Rect, RichText, Sense,
    Stroke, TextEdit, Ui, Vec2,
};
use i18n_catalog::{Catalog, Locale};
use keyframes::{TimeType, Timecodes};
use std::fmt::Write as _;
use std::sync::Arc;
use syntax_highlight::{IncrementalTokenizer, TokenKind, TokenSpan};
use theme::Palette;
use ui_theme::rgba;

/// A misspelled word span inside `EditBoxState::text_buf` with precomputed suggestions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpellErrorInfo {
    pub start: usize,
    pub end: usize,
    pub word: String,
    pub suggestions: Vec<String>,
    /// `true` for the soft "other Vietnamese tone-mark style" warning (thin amber underline,
    /// converted word offered first); `false` for a real spelling error (red underline).
    pub soft: bool,
}

/// Context-menu dictionary action emitted by the edit box for `app-core` to persist/apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpellContextAction {
    AddToDictionary(String),
    IgnoreInScript(String),
}

/// Edit-box text galley kept across frames; valid only for the [`ui_theme::GalleyEpoch`]
/// generation it was laid out in.
#[derive(Clone)]
struct CachedEditGalley {
    text: String,
    wrap_width_bits: u32,
    font_bits: u32,
    use_monospace: bool,
    enable_syntax_highlighting: bool,
    pal_sig: [u32; 9],
    generation: u64,
    spell_sig: u64,
    galley: Arc<Galley>,
}

/// Fast FNV-1a hash of text used to key `spell_errors` against the exact line buffer.
#[must_use]
#[inline]
pub fn spell_text_hash(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in s.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

#[inline]
fn spell_errors_sig(errors: &[SpellErrorInfo]) -> u64 {
    if errors.is_empty() {
        return 0;
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for e in errors {
        h ^= e.start as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
        h ^= e.end as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
        h ^= u64::from(e.soft);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

impl std::fmt::Debug for CachedEditGalley {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedEditGalley")
            .field("len", &self.text.len())
            .field("wrap_width_bits", &self.wrap_width_bits)
            .field("font_bits", &self.font_bits)
            .finish_non_exhaustive()
    }
}

/// "AB" colour-button galley kept across frames (same generation rule).
#[derive(Clone)]
struct CachedAbGalley {
    color: Color32,
    generation: u64,
    galley: Arc<Galley>,
}

impl std::fmt::Debug for CachedAbGalley {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedAbGalley")
            .field("color", &self.color)
            .finish_non_exhaustive()
    }
}

#[inline]
const fn rgba_u32(c: theme::Rgba8) -> u32 {
    u32::from_le_bytes([c.r, c.g, c.b, c.a])
}

#[inline]
pub(crate) const fn is_light_palette(pal: &Palette) -> bool {
    pal.grid_bg.r as u16 + pal.grid_bg.g as u16 + pal.grid_bg.b as u16 > 384
}

#[inline]
fn shade_color(c: Color32, delta: i16) -> Color32 {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let ch = |v: u8| -> u8 { (i16::from(v) + delta).clamp(0, 255) as u8 };
    Color32::from_rgba_unmultiplied(ch(c.r()), ch(c.g()), ch(c.b()), c.a())
}

/// Computes a non-overlapping top-left screen position for a floating `EditBox` helper dialog
/// (`Font` or `Select Color`).
///
/// Primary placement: strictly left of `panel_rect.left() - 10.0` (over the video pane),
/// vertically clamped inside `viewport`.
/// Narrow / `SubsOnly` fallback: strictly above or below `text_rect` so the dialog never covers
/// the subtitle text input box whenever `viewport` height allows.
#[must_use]
pub fn compute_non_overlapping_pos(
    viewport: Rect,
    panel_rect: Rect,
    text_rect: Rect,
    dlg_size: Vec2,
) -> Pos2 {
    let min_x = viewport.left() + 8.0;
    let max_x = (viewport.right() - dlg_size.x - 8.0).max(min_x);
    let min_y = viewport.top() + 8.0;
    let max_y = (viewport.bottom() - dlg_size.y - 8.0).max(min_y);

    let left_space = panel_rect.left() - viewport.left();
    if left_space >= dlg_size.x + 16.0 {
        let x = (panel_rect.left() - dlg_size.x - 10.0).clamp(min_x, max_x);
        let y = (panel_rect.top() - 8.0).clamp(min_y, max_y);
        return Pos2::new(x, y);
    }

    if panel_rect.left() > viewport.left() + 48.0 {
        if panel_rect.bottom() + 8.0 + dlg_size.y <= viewport.bottom() - 4.0 {
            return Pos2::new(min_x, panel_rect.bottom() + 8.0);
        }
        if text_rect.bottom() + 8.0 + dlg_size.y <= viewport.bottom() - 4.0 {
            return Pos2::new(min_x, text_rect.bottom() + 8.0);
        }
        if text_rect.top() - 8.0 - dlg_size.y >= viewport.top() + 4.0 {
            return Pos2::new(min_x, text_rect.top() - dlg_size.y - 8.0);
        }
    }

    let x_centered = (panel_rect.center().x - dlg_size.x * 0.5).clamp(min_x, max_x);
    let above_space = text_rect.top() - viewport.top();
    let below_space = viewport.bottom() - text_rect.bottom();

    if above_space >= dlg_size.y + 12.0 {
        let y = (text_rect.top() - dlg_size.y - 8.0).clamp(min_y, max_y);
        return Pos2::new(x_centered, y);
    }
    if below_space >= dlg_size.y + 12.0 {
        let y = (text_rect.bottom() + 8.0).clamp(min_y, max_y);
        return Pos2::new(x_centered, y);
    }

    let right_space = viewport.right() - panel_rect.right();
    if right_space >= dlg_size.x + 16.0 {
        let x = (panel_rect.right() + 10.0).clamp(min_x, max_x);
        let y = panel_rect.top().clamp(min_y, max_y);
        return Pos2::new(x, y);
    }

    let y = if above_space >= below_space {
        min_y
    } else {
        (text_rect.bottom() + 8.0).clamp(min_y, max_y)
    };
    Pos2::new(x_centered, y)
}

fn paint_floating_close_x(
    painter: &egui::Painter,
    close_rect: Rect,
    x_hovered: bool,
    x_pressed: bool,
    text_primary: Color32,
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
                ne: 5,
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
    let half = 4.5_f32;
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

/// Renders a clean `28 px` floating-dialog caption bar matching `ui_theme::modal`, with a
/// localized `[✕]` close button (`WidgetInfo::labeled(Role::Button, true, close_label)`) and
/// a draggable title strip returning `(closed_x, drag_delta)`.
pub(crate) fn show_floating_caption_bar(
    ui: &mut Ui,
    id: egui::Id,
    title: &str,
    close_label: &str,
    width: f32,
    palette: &Palette,
) -> (bool, Vec2) {
    let bar_h = 28.0_f32;
    let (bar_rect, _) = ui.allocate_exact_size(Vec2::new(width, bar_h), Sense::hover());
    let close_rect = Rect::from_min_size(
        Pos2::new(bar_rect.max.x - 40.0, bar_rect.min.y),
        Vec2::new(40.0, bar_h),
    );
    let close_resp = ui.interact(close_rect, id.with("close_x"), Sense::click());
    close_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, close_label));
    let closed_x = close_resp.clicked();
    let x_pressed = close_resp.is_pointer_button_down_on();
    let x_hovered = close_resp.hovered();

    let ppp = ui.ctx().pixels_per_point();
    let hdr_bg = rgba(palette.elevated_card_bg);
    let accent_col = rgba(palette.cyber_header_accent);
    let border_col = rgba(palette.border);
    let text_primary = rgba(palette.text_primary);
    let title_font = egui::TextStyle::Body.resolve(ui.style());
    let title_galley =
        ui.fonts_mut(|f| f.layout_no_wrap(title.to_owned(), title_font, text_primary));

    {
        let painter = ui.painter();
        let snapped_bar = ui_theme::snap_rect_px(bar_rect, ppp);
        painter.rect_filled(
            snapped_bar,
            CornerRadius {
                nw: 5,
                ne: 5,
                sw: 0,
                se: 0,
            },
            hdr_bg,
        );
        ui_theme::paint_cyber_elevation_edges(painter, snapped_bar, palette, 3, 5.0);
        let accent_bar = ui_theme::snap_rect_px(
            Rect::from_min_max(
                Pos2::new(snapped_bar.min.x + 1.0, snapped_bar.min.y + 6.0),
                Pos2::new(snapped_bar.min.x + 4.0, snapped_bar.max.y - 6.0),
            ),
            ppp,
        );
        painter.rect_filled(accent_bar, CornerRadius::ZERO, accent_col);
        painter.line_segment(
            [
                Pos2::new(snapped_bar.min.x, snapped_bar.max.y),
                Pos2::new(snapped_bar.max.x, snapped_bar.max.y),
            ],
            Stroke::new(1.0, border_col),
        );

        paint_floating_close_x(painter, close_rect, x_hovered, x_pressed, text_primary);

        let title_clip = Rect::from_min_max(
            Pos2::new(snapped_bar.min.x + 12.0, snapped_bar.min.y),
            Pos2::new(
                (close_rect.min.x - 6.0).max(snapped_bar.min.x + 12.0),
                snapped_bar.max.y,
            ),
        );
        let text_y = ui_theme::snap_px(snapped_bar.center().y - title_galley.size().y * 0.5, ppp);
        painter.with_clip_rect(title_clip).galley(
            Pos2::new(ui_theme::snap_px(title_clip.min.x, ppp), text_y),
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

/// Renders a Tier 2 Cyber-HUD grouped card with subtle top elevation rim and accented section
/// heading inside floating `EditBox` helper dialogs (`W18-UI-01`).
pub(crate) fn cyber_group_card<R>(
    ui: &mut Ui,
    palette: &Palette,
    title: &str,
    inner_w: f32,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    let ppp = ui.ctx().pixels_per_point();
    let outer_w = inner_w + 16.0;
    let avail = ui.available_rect_before_wrap();
    let card_max = Rect::from_min_max(avail.min, Pos2::new(avail.min.x + outer_w, avail.max.y));
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(card_max)
            .layout(egui::Layout::top_down(egui::Align::Min)),
        |ui| {
            let frame_resp = ui_theme::cyber_card_frame(palette)
                .inner_margin(egui::Margin::symmetric(8, 5))
                .show(ui, |ui| {
                    ui.set_width(inner_w);
                    ui.set_max_width(inner_w);
                    ui_theme::paint_cyber_section_header(ui, palette, title);
                    ui.add_space(2.0);
                    add_contents(ui)
                });
            let card_rect = ui_theme::snap_rect_px(frame_resp.response.rect, ppp);
            ui_theme::paint_cyber_elevation_edges(ui.painter(), card_rect, palette, 2, 4.0);
            frame_resp.inner
        },
    )
    .inner
}

#[inline]
const fn palette_syntax_sig(p: &Palette) -> [u32; 9] {
    [
        rgba_u32(p.syntax_plain),
        rgba_u32(p.syntax_brace),
        rgba_u32(p.syntax_tag_name),
        rgba_u32(p.syntax_tag_value),
        rgba_u32(p.syntax_karaoke),
        rgba_u32(p.syntax_escape),
        rgba_u32(p.syntax_comment),
        rgba_u32(p.syntax_drawing),
        rgba_u32(p.syntax_error),
    ]
}

#[inline]
const fn token_kind_index(kind: TokenKind) -> usize {
    match kind {
        TokenKind::PlainText => 0,
        TokenKind::OverrideBrace => 1,
        TokenKind::TagName => 2,
        TokenKind::TagValue => 3,
        TokenKind::KaraokeTag => 4,
        TokenKind::Escape => 5,
        TokenKind::Comment => 6,
        TokenKind::DrawingCommand => 7,
        TokenKind::Error => 8,
    }
}

#[inline]
fn char_to_byte_idx(text: &str, char_idx: usize) -> usize {
    if text.is_ascii() {
        char_idx.min(text.len())
    } else {
        text.char_indices()
            .nth(char_idx)
            .map_or(text.len(), |(b, _)| b)
    }
}

#[inline]
fn byte_to_char_idx(text: &str, byte_idx: usize) -> usize {
    let clamped = byte_idx.min(text.len());
    if text.is_ascii() {
        clamped
    } else {
        let mut b = clamped;
        while b > 0 && !text.is_char_boundary(b) {
            b -= 1;
        }
        text[..b].chars().count()
    }
}

/// Replaces raw `\r\n`, `\r`, and `\n` with `\N` and shifts `(primary_char, secondary_char)` by
/// `+1` for each single-character `\r` or `\n` replaced before that cursor position.
fn normalize_newlines_and_shift_cursors(
    text: &str,
    primary_char: usize,
    secondary_char: usize,
) -> (String, usize, usize) {
    let mut out = String::with_capacity(text.len() + 4);
    let mut p_delta = 0usize;
    let mut s_delta = 0usize;
    let mut chars = text.chars().enumerate().peekable();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '\r' => {
                if let Some(&(_, '\n')) = chars.peek() {
                    let _ = chars.next();
                    out.push_str(r"\N");
                    // `\r\n` (2 chars) -> `\N` (2 chars); only if cursor was strictly between `\r`
                    // and `\n` (`idx + 1`) does it move past `\N`.
                    if primary_char == idx + 1 {
                        p_delta += 1;
                    }
                    if secondary_char == idx + 1 {
                        s_delta += 1;
                    }
                } else {
                    out.push_str(r"\N");
                    if idx < primary_char {
                        p_delta += 1;
                    }
                    if idx < secondary_char {
                        s_delta += 1;
                    }
                }
            }
            '\n' => {
                out.push_str(r"\N");
                if idx < primary_char {
                    p_delta += 1;
                }
                if idx < secondary_char {
                    s_delta += 1;
                }
            }
            _ => out.push(ch),
        }
    }
    (out, primary_char + p_delta, secondary_char + s_delta)
}

#[inline]
fn active_spell_errors(
    enabled: bool,
    errors: &[SpellErrorInfo],
    key: Option<(usize, u64)>,
    line_idx: usize,
    text_hash: u64,
) -> &[SpellErrorInfo] {
    if enabled && !errors.is_empty() && key == Some((line_idx, text_hash)) {
        errors
    } else {
        &[]
    }
}

pub const EDITBOX_ROW_GAP_Y: f32 = 6.0;

/// W22 D6: narrowest Style combo (only when even Comment + Style + Edit barely fit).
const EDITBOX_STYLE_MIN_W: f32 = 64.0;
/// W22 D6: Style width Row 1 keeps before Actor / Effect move to the next line.
const EDITBOX_STYLE_KEEP_W: f32 = 100.0;
/// W22 D6: narrowest Actor / Effect text field before they move to a second line.
const EDITBOX_COMBO_MIN_W: f32 = 44.0;
/// Actor / Effect drop-down arrow width before the first frame measured it.
const EDITBOX_COMBO_ARROW_W: f32 = 34.0;
/// W22 D6: narrowest Start / End / Duration box (the widest value still fits, see
/// `time_box_min_w`).
const EDITBOX_TIME_W: f32 = 82.0;

/// Narrowest Start / End / Duration box that still shows `"0:00:00.00"` whole (W22 D6). One
/// text layout per galley epoch / font size, a field compare on every other frame.
fn time_box_min_w(ui: &Ui, state: &mut EditBoxState, bar_h: f32, generation: u64) -> f32 {
    let font_sz = (bar_h - 8.5).clamp(10.0, 12.5);
    let bits = font_sz.to_bits();
    if let Some((g, b, w)) = state.row_fit.time_text
        && g == generation
        && b == bits
    {
        return w;
    }
    let text_w = ui
        .ctx()
        .fonts_mut(|f| {
            f.layout_no_wrap(
                "0:00:00.00".to_owned(),
                FontId::proportional(font_sz),
                Color32::WHITE,
            )
        })
        .size()
        .x;
    // TextEdit margin (2 + 2) plus room for the caret.
    let w = (text_w + 6.0).ceil().min(EDITBOX_TIME_W);
    state.row_fit.time_text = Some((generation, bits, w));
    w
}

/// Stores a control size measured this frame for next frame's row fitting (W22 D6), asking
/// for one more frame only when it changed, so a steady panel never repaints on its own.
#[inline]
fn note_size(ui: &Ui, slot: &mut f32, w: f32) {
    if (*slot - w).abs() > 0.5 {
        *slot = w;
        ui.ctx().request_repaint();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EditBoxChangeKind {
    #[default]
    None,
    /// Only the active line's text string changed (`amend_text` / tag insert / spell replace).
    ActiveTextOnly,
    /// Timing, metadata, multi-row selection edit, or line-switch commit occurred.
    FullOrMultiRow,
}

#[derive(Debug, Clone, Copy)]
struct VisCpsCache {
    doc_instance_id: u64,
    target_doc_slot: u8,
    line_idx: usize,
    doc_rev: u64,
    dur_cs: u32,
    ignore_ws: bool,
    ignore_punct: bool,
    max_len: usize,
    cps: u32,
}

#[derive(Debug, Clone, Default)]
struct CachedStyles {
    doc_instance_id: u64,
    non_text_rev: u64,
    initialized: bool,
    styles: Vec<ass_core::AssStyle>,
}

impl CachedStyles {
    #[inline]
    fn as_slice(
        &mut self,
        script: &ScriptFile,
        doc_instance_id: u64,
        non_text_rev: u64,
    ) -> &[ass_core::AssStyle] {
        if !self.initialized
            || self.doc_instance_id != doc_instance_id
            || self.non_text_rev != non_text_rev
        {
            self.styles.clear();
            self.styles.extend(script.styles().cloned());
            self.doc_instance_id = doc_instance_id;
            self.non_text_rev = non_text_rev;
            self.initialized = true;
        }
        &self.styles
    }
}

/// W22 D6/D7: sizes measured on the last frame, used to fit the toolbar rows to the panel and
/// reported to the host (`0.0` / `None` until measured).
#[derive(Debug, Clone, Default)]
struct RowFit {
    /// Edit button width (Row 1).
    edit_btn: f32,
    /// Drop-down arrow width of the Actor / Effect combos (Row 1).
    combo_arrow: f32,
    /// Time + Frame radios width (Row 3).
    time_frame: f32,
    /// Show Original check box width (Row 3).
    show_orig: f32,
    /// `(galley epoch, font size bits, width)` of the widest Start / End / Duration text.
    time_text: Option<(u64, u32, f32)>,
    /// Narrowest panel that keeps Rows 1 and 2 on one line each (D6).
    min_panel_w: f32,
    /// Height the control rows (wrapped to the panel width) plus two text lines need (D7).
    min_panel_h: f32,
}

/// Persistent UI state for the subtitle edit box.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct EditBoxState {
    pub active_line: Option<usize>,
    pub text_buf: String,
    pub original_snapshot: String,
    pub show_original: bool,
    pub frame_mode: bool,
    pub use_monospace: bool,
    pub shift_enter_mode: ShiftEnterMode,
    pub start_buf: String,
    pub end_buf: String,
    pub dur_buf: String,
    pub layer_buf: String,
    pub margin_l_buf: String,
    pub margin_r_buf: String,
    pub margin_v_buf: String,
    /// Height (in logical points) of the 3 control rows above the multiline text editor (`1.0 * H`).
    pub bar_row_height: f32,
    /// W22 D6/D7: last frame's measured sizes (see [`EditBoxState::min_panel_size`]).
    row_fit: RowFit,
    pub style_buf: String,
    pub actor_buf: String,
    pub effect_buf: String,
    pub tokenizer: IncrementalTokenizer,
    pub last_cursor_byte: usize,
    pub last_sel_start_byte: usize,
    pub last_sel_end_byte: usize,
    cursor_char_index: Option<usize>,
    pub cps_warn_threshold: u32,
    pub cps_error_threshold: u32,
    /// Maximum visible line characters before Row 1's square counter tints warning/error.
    pub max_chars_per_line: u32,
    /// Show non-focus-stealing ASS tag call-tip popup when focused inside `{...\tag...}`.
    pub enable_call_tips: bool,
    /// Use Aegisub mask-overwrite editing inside Start/End/Duration time boxes.
    pub overwrite_time_boxes: bool,
    /// Render syntax colors inside the multiline ASS text editor (`false` renders plain text).
    pub enable_syntax_highlighting: bool,
    /// Exclude whitespace characters (`' '`, `\h`, etc.) from the Row 1 char counter / CPS.
    pub ignore_whitespace: bool,
    /// Exclude punctuation characters from the Row 1 char counter / CPS.
    pub ignore_punctuation: bool,
    /// Set to `true` when the user clicks the `Edit` button beside the Style combo.
    pub edit_style_requested: bool,
    /// Last manual time edit committed by `commit_time_field`: `(line_idx, changed_start, changed_end)`.
    pub last_committed_time_edit: Option<(usize, bool, bool)>,
    /// Set to `true` to focus the subtitle text field on the next frame (e.g. after insert).
    pub request_focus: bool,
    /// 4 active ASS colour swatches (Primary, Secondary, Outline, Shadow) rendered as `"AB"`.
    pub colour_swatches: [Color32; 4],
    /// Whether spell-check underlines and right-click suggestions are active.
    pub spellcheck_enabled: bool,
    /// Cached misspelled word spans for the active line (populated off-UI-thread by `app-core`).
    pub spell_errors: Vec<SpellErrorInfo>,
    /// Key `(line_idx, text_hash)` that `spell_errors` were computed for; prevents painting stale
    /// byte offsets after switching lines or editing text.
    pub spell_errors_key: Option<(usize, u64)>,
    /// Pending right-click dictionary action (add to user dict / ignore for this script).
    pub pending_spell_action: Option<SpellContextAction>,
    /// Clipboard paste text supplied by host when user selects `Paste` from right-click menu.
    pub pending_paste_text: Option<String>,
    /// Set to `true` when user clicks `Paste` in the `EditBox` context menu.
    pub request_paste: bool,
    /// Set by `app-core` so native host windowing (`main.rs`) supplies OS clipboard text on next frame.
    pub needs_host_clipboard: bool,
    /// Granularity of the mutation emitted during the most recent `show_edit_box` call (`E-15`).
    pub last_edit_kind: EditBoxChangeKind,
    /// If a buffered time or numeric field on a previous active line was auto-committed on row switch
    /// (`E-04`), holds that row index so `ui-shell` syncs its grid row too.
    pub pending_dirty_time_commit_idx: Option<usize>,
    /// When `true`, `Shift+Enter` (`CommitAndAdvance`) uses `next_visible_row_hint` from host grid.
    pub use_visible_row_hint: bool,
    /// Next visible row index computed by the host grid (`GridModel::next_visible_row`) for `E-07`.
    pub next_visible_row_hint: Option<usize>,
    /// Set when `Shift+Enter` (`CommitAndAdvance`) runs so host can sync selection & scroll.
    pub commit_advance_requested: bool,
    /// Set when `Shift+Enter` (`CommitAndAdvance`) runs on the last visible row so host can
    /// execute `grid/line/next/create` cleanly (`Opus #33`).
    pub commit_create_next_requested: bool,
    /// Whether the multiline subtitle `TextEdit` currently holds keyboard focus (`E-05`).
    pub text_has_focus: bool,
    /// Active UI locale (synced from `AppShell`).
    pub locale: Locale,
    /// Right edge X coordinate (in logical points) of the `Comment` checkbox + label,
    /// updated each frame so docked `Recent` submenus can align cleanly to it.
    pub comment_label_right_x: Option<f32>,
    /// Target document slot (`0` = Main subtitle, `1` = Second subtitle) used to keep widget IDs
    /// and cached sync state isolated when switching documents.
    pub target_doc_slot: u8,
    /// Optional headless test override short-circuiting the `Select Color` dialog when clicking
    /// an `"AB"` channel button. `None` opens the full `Select Color` window.
    pub color_picker_override: Option<Color32>,
    /// Last rendered screen rectangle of the 4-corner enclosed `EditBox` text input frame.
    pub last_text_edit_rect: Option<Rect>,
    /// Last rendered outer panel rectangle of the `EditBox`.
    pub last_panel_rect: Option<Rect>,
    /// Set by host (`app-core`) when an external Help modal is currently stacked over the UI so
    /// floating `EditBox` helper dialogs ignore `Escape`/`Enter`.
    pub external_help_open: bool,
    /// Set to `true` when the user clicks `[Help]` inside `Select Color`.
    pub open_help_requested: bool,
    /// True when the active target slot (`Second`) has no paired row in the secondary
    /// subtitle (`#E1`), rendering the edit box cleared and disabled.
    pub target_row_unmapped: bool,
    /// Shared 32-slot recent/preset palette grid for `Select Color`.
    pub recent_color_palette: [Color32; 32],
    font_dialog: font_dialog::FontDialogState,
    color_dialog: color_dialog::ColorDialogState,
    advance_focus_next_frame: bool,
    scroll_line_key: Option<(u64, u8, usize, u64)>,
    dirty_time_field: Option<TimeFieldKind>,
    focus_baseline_times: Option<(AssTime, AssTime)>,
    secondary_click_byte: Option<(usize, usize)>,
    pending_paste_span: Option<(usize, usize)>,
    pending_external_cursor_sync: bool,
    pending_original_refresh: bool,
    cached_event: Option<AssEvent>,
    cached_event_key: Option<(u64, usize)>,
    cached_doc_rev: Option<u64>,
    cached_commit_id: Option<u64>,
    cached_undo_len: usize,
    cached_has_redo: bool,
    // The shell reuses inline storage when it installs a new document.
    cached_doc_instance_id: Option<u64>,
    cached_tc_sig: Option<u64>,
    layer_edited_since_focus: bool,
    margin_l_edited_since_focus: bool,
    margin_r_edited_since_focus: bool,
    margin_v_edited_since_focus: bool,
    event_cache_refreshes: u64,
    event_lookups: u64,
    max_len_buf: String,
    last_max_len: Option<usize>,
    tokenizer_text: String,
    editbox_font_family: FontFamily,
    galley_epoch: ui_theme::GalleyEpoch,
    styles_cache: CachedStyles,
    render_caches: EditBoxRenderCaches,
}

const DEFAULT_COLOUR_SWATCHES: [Color32; 4] = [
    Color32::from_rgb(20, 90, 210),
    Color32::from_rgb(210, 120, 16),
    Color32::from_rgb(40, 150, 60),
    Color32::from_rgb(90, 60, 140),
];

#[derive(Debug, Clone, Default)]
struct EditBoxRenderCaches {
    max_len_galley: Option<(usize, u64, Color32, Arc<Galley>)>,
    custom_font_avail: Option<(u64, bool)>,
    galley: Option<CachedEditGalley>,
    ab_galleys: [Option<CachedAbGalley>; 4],
    biu: Option<BiuCacheEntry>,
    colours: Option<ColourCacheEntry>,
    vis_cps: Option<VisCpsCache>,
    actor_suggestions: ComboSuggestionCache,
    effect_suggestions: ComboSuggestionCache,
}

type BiuCacheEntry = ((u64, u8, u64, usize, usize), [bool; 4]);
type ColourCacheEntry = ((u64, u8, u64, usize, usize), [Color32; 4]);

#[derive(Debug, Clone, Default)]
struct ComboSuggestionCache {
    doc_instance_id: u64,
    non_text_rev: u64,
    valid: bool,
    /// Distinct non-empty values sorted by descending frequency then lexicographically:
    /// `(original, lowercased, freq)`.
    entries: Vec<(String, String, usize)>,
    /// All distinct non-empty values sorted deduplicated alphabetically for full dropdown (`#E4`).
    sorted_names: Vec<String>,
    #[cfg(test)]
    last_query: String,
    #[cfg(test)]
    last_query_valid: bool,
    #[cfg(test)]
    query_lower_buf: String,
    #[cfg(test)]
    filtered: Vec<String>,
}

impl EditBoxState {
    /// W22 D6/D7: smallest panel `(width, height)` in logical points that keeps toolbar Rows 1
    /// and 2 on one line each and two lines of subtitle text visible, measured on the last
    /// frame (`0.0` until the first frame with an active line). Below it the rows wrap and the
    /// host grows the edit box up to this when it can.
    #[must_use]
    pub fn min_panel_size(&self) -> (f32, f32) {
        (self.row_fit.min_panel_w, self.row_fit.min_panel_h)
    }
}

/// Owned input for applying a pending field edit to a disposable document on any thread.
pub struct PendingRecoveryFields {
    active_line: Option<usize>,
    frame_mode: bool,
    field: Option<TimeFieldKind>,
    baseline: Option<(AssTime, AssTime)>,
    time_text: [String; 3],
    pending_clears: [bool; 4],
    cached_event: Option<AssEvent>,
}

impl PendingRecoveryFields {
    /// Uses the same parsing, clamping and multi-row semantics as confirming the live edit.
    pub fn commit(self, doc: &mut DocumentController, timecodes: Option<&Timecodes>) {
        let [start_buf, end_buf, dur_buf] = self.time_text;
        let [clear_layer, clear_left, clear_right, clear_vertical] = self.pending_clears;
        let mut state = EditBoxState {
            active_line: self.active_line,
            frame_mode: self.frame_mode,
            dirty_time_field: self.field,
            focus_baseline_times: self.baseline,
            start_buf,
            end_buf,
            dur_buf,
            layer_edited_since_focus: clear_layer,
            margin_l_edited_since_focus: clear_left,
            margin_r_edited_since_focus: clear_right,
            margin_v_edited_since_focus: clear_vertical,
            cached_event: self.cached_event,
            ..EditBoxState::default()
        };
        // The input to a numeric clear is an empty field. Non-pending fields have edited=false.
        state.layer_buf.clear();
        state.margin_l_buf.clear();
        state.margin_r_buf.clear();
        state.margin_v_buf.clear();
        let _ = state.commit_pending_time_field(doc, timecodes);
    }
}

impl Default for EditBoxState {
    fn default() -> Self {
        Self {
            active_line: None,
            text_buf: String::with_capacity(512),
            original_snapshot: String::with_capacity(512),
            show_original: false,
            frame_mode: false,
            use_monospace: false,
            shift_enter_mode: ShiftEnterMode::InsertHardNewline,
            start_buf: String::with_capacity(16),
            end_buf: String::with_capacity(16),
            dur_buf: String::with_capacity(16),
            layer_buf: String::with_capacity(8),
            margin_l_buf: String::with_capacity(8),
            margin_r_buf: String::with_capacity(8),
            margin_v_buf: String::with_capacity(8),
            bar_row_height: 24.0,
            row_fit: RowFit::default(),
            style_buf: String::with_capacity(64),
            actor_buf: String::with_capacity(64),
            effect_buf: String::with_capacity(64),
            tokenizer: IncrementalTokenizer::new(),
            last_cursor_byte: 0,
            last_sel_start_byte: 0,
            last_sel_end_byte: 0,
            cursor_char_index: None,
            cps_warn_threshold: 20,
            cps_error_threshold: 30,
            max_chars_per_line: 40,
            enable_call_tips: true,
            overwrite_time_boxes: true,
            enable_syntax_highlighting: true,
            ignore_whitespace: true,
            ignore_punctuation: true,
            edit_style_requested: false,
            last_committed_time_edit: None,
            request_focus: false,
            colour_swatches: DEFAULT_COLOUR_SWATCHES,
            spellcheck_enabled: true,
            spell_errors: Vec::new(),
            spell_errors_key: None,
            pending_spell_action: None,
            pending_paste_text: None,
            request_paste: false,
            needs_host_clipboard: false,
            last_edit_kind: EditBoxChangeKind::None,
            pending_dirty_time_commit_idx: None,
            use_visible_row_hint: false,
            next_visible_row_hint: None,
            commit_advance_requested: false,
            commit_create_next_requested: false,
            text_has_focus: false,
            locale: Locale::En,
            comment_label_right_x: None,
            target_doc_slot: 0,
            color_picker_override: None,
            last_text_edit_rect: None,
            last_panel_rect: None,
            external_help_open: false,
            open_help_requested: false,
            target_row_unmapped: false,
            recent_color_palette: color_dialog::DEFAULT_RECENT_COLOR_PALETTE,
            font_dialog: font_dialog::FontDialogState::default(),
            color_dialog: color_dialog::ColorDialogState::default(),
            advance_focus_next_frame: false,
            scroll_line_key: None,
            dirty_time_field: None,
            focus_baseline_times: None,
            secondary_click_byte: None,
            pending_paste_span: None,
            pending_external_cursor_sync: false,
            pending_original_refresh: false,
            cached_event: None,
            cached_event_key: None,
            cached_doc_rev: None,
            cached_commit_id: None,
            cached_undo_len: 0,
            cached_has_redo: false,
            cached_doc_instance_id: None,
            cached_tc_sig: None,
            layer_edited_since_focus: false,
            margin_l_edited_since_focus: false,
            margin_r_edited_since_focus: false,
            margin_v_edited_since_focus: false,
            event_cache_refreshes: 0,
            event_lookups: 0,
            max_len_buf: String::with_capacity(12),
            last_max_len: None,
            tokenizer_text: String::with_capacity(512),
            editbox_font_family: FontFamily::Name(Arc::from(ui_theme::EDIT_BOX_FONT_FAMILY_NAME)),
            galley_epoch: ui_theme::GalleyEpoch::default(),
            styles_cache: CachedStyles::default(),
            render_caches: EditBoxRenderCaches::default(),
        }
    }
}

impl EditBoxState {
    /// Updates the edit box's cached locale flag.
    pub const fn set_locale(&mut self, locale: Locale) {
        self.locale = locale;
    }

    /// Sets the target document slot (`0` = Main subtitle, `1` = Second subtitle).
    pub const fn set_target_doc_slot(&mut self, slot: u8) {
        self.target_doc_slot = slot;
    }

    /// Returns `true` when the floating `Font` or `Select Color` dialog is open.
    #[must_use]
    pub const fn has_open_helper_dialog(&self) -> bool {
        self.font_dialog.open || self.color_dialog.open
    }

    /// Returns the last screen rectangle of the floating `Font` dialog if open & rendered.
    #[must_use]
    pub const fn font_dialog_rect(&self) -> Option<Rect> {
        if self.font_dialog.open {
            self.font_dialog.last_dlg_rect
        } else {
            None
        }
    }

    /// Returns the last screen rectangle of the floating `Select Color` dialog if open & rendered.
    #[must_use]
    pub const fn color_dialog_rect(&self) -> Option<Rect> {
        if self.color_dialog.open {
            self.color_dialog.last_dlg_rect
        } else {
            None
        }
    }

    /// Returns `true` while `Select Color` is open with its Video Eyedropper mode armed.
    #[must_use]
    pub const fn color_dialog_eyedropper_active(&self) -> bool {
        self.color_dialog.open && self.color_dialog.eyedropper_active
    }

    /// Updates `Select Color`'s eyedropper toggle flag (e.g. synced from host video toolbar).
    pub const fn set_color_dialog_eyedropper_active(&mut self, active: bool) {
        if self.color_dialog.open {
            self.color_dialog.eyedropper_active = active;
        }
    }

    /// Consumes a pending `[Help]` button request from `Select Color`.
    pub const fn take_open_help_request(&mut self) -> bool {
        let was = self.open_help_requested;
        self.open_help_requested = false;
        was
    }

    /// Applies an `[r, g, b]` sample picked from the Video pane into `Select Color` and updates the
    /// live subtitle preview cleanly as part of the open dialog's reversible amend.
    pub fn apply_color_dialog_eyedropper_rgba(
        &mut self,
        rgb: [u8; 3],
        doc: &mut DocumentController,
    ) -> bool {
        if !self.color_dialog.open {
            return false;
        }
        let Some(line_idx) = self.color_dialog.line_idx else {
            return false;
        };
        self.color_dialog.eyedropper_active = false;
        self.color_dialog.set_from_rgb_u8(rgb, 0);
        let doc_id = doc.instance_id();
        let mut cache = std::mem::take(&mut self.styles_cache);
        let preview = {
            let styles = cache.as_slice(doc.script(), doc_id, doc.non_text_revision());
            self.color_dialog.build_preview_text(styles)
        };
        self.styles_cache = cache;
        if let Some((new_text, selection)) = preview {
            if let Ok(cid) = doc.amend_text(line_idx, "colour_pick", &new_text) {
                self.color_dialog.last_preview_commit_id = Some(cid);
            }
            if self.active_line == Some(line_idx) {
                self.text_buf = new_text;
                self.last_sel_start_byte = selection.start;
                self.last_sel_end_byte = selection.end;
                self.last_cursor_byte = selection.end;
                self.cursor_char_index = Some(byte_to_char_idx(&self.text_buf, selection.end));
                self.set_tokenizer_for_text_buf();
                self.pending_external_cursor_sync = true;
            }
            return true;
        }
        false
    }

    /// Invalidates any stale `rollback_text` / closes floating helper dialogs when an external
    /// commit (such as `Ctrl+Z` / `Ctrl+Y` or host command) modified `doc` behind the open dialog.
    /// Also clears stale pending time/numeric drafts (`[C4]`) and marks `Show Original` snapshot
    /// for refresh when external undo/revert replaced the active line's text (`#E3`).
    /// Returns `true` if a helper dialog was closed.
    pub fn invalidate_if_external_commit(&mut self, doc: &DocumentController) -> bool {
        let mut closed = false;
        let doc_id = doc.instance_id();
        let cur_commit = doc.commit_id();
        if self.color_dialog.open && self.color_dialog.doc_instance_id == doc_id {
            let expected = self
                .color_dialog
                .last_preview_commit_id
                .unwrap_or(self.color_dialog.base_commit_id);
            if cur_commit != expected {
                self.color_dialog.stale_rollback = true;
                self.color_dialog.close();
                closed = true;
            }
        }
        if self.font_dialog.open
            && self.font_dialog.doc_instance_id == doc_id
            && cur_commit != self.font_dialog.base_commit_id
        {
            self.font_dialog.close();
            closed = true;
        }
        let ext_doc_commit_changed = self.cached_doc_instance_id == Some(doc_id)
            && self.cached_commit_id.is_some_and(|c| c != cur_commit);
        if closed || ext_doc_commit_changed {
            self.clear_pending_input_flags();
            let cur_undo_len = doc.undo_len();
            let cur_has_redo = doc.has_redo_entries();
            let is_undo_redo_or_revert = closed
                || cur_has_redo
                || cur_undo_len < self.cached_undo_len
                || (cur_undo_len == 0 && doc.amended_text_line().is_none())
                || self.cached_has_redo;
            let text_replaced = closed
                || self.active_line.is_some_and(|idx| {
                    doc.effective_event_text(idx) != Some(self.text_buf.as_str())
                });
            if is_undo_redo_or_revert && text_replaced {
                self.pending_original_refresh = true;
            }
        }
        closed
    }

    /// Rolls back an open `Select Color` dialog's uncommitted live preview strictly on `doc` (the
    /// document matching `color_dialog.doc_instance_id`) and closes it. Returns `true` if `doc`'s
    /// active preview line actually reverted to a different string.
    pub fn rollback_color_dialog_on(&mut self, doc: &mut DocumentController) -> bool {
        if !self.color_dialog.open || self.color_dialog.doc_instance_id != doc.instance_id() {
            return false;
        }
        let expected = self
            .color_dialog
            .last_preview_commit_id
            .unwrap_or(self.color_dialog.base_commit_id);
        if self.color_dialog.stale_rollback || doc.commit_id() != expected {
            self.color_dialog.close();
            return false;
        }
        let mut reverted = false;
        if let Some(line_idx) = self.color_dialog.line_idx {
            let rollback = self.color_dialog.rollback_text.clone();
            reverted = doc.effective_event_text(line_idx) != Some(rollback.as_str());
            let sel = self.color_dialog.rollback_sel;
            if doc
                .amended_text_line()
                .is_some_and(|(idx, _)| idx == line_idx)
                && doc.undo_description() == Some("colour_pick")
            {
                let _ = doc.discard_amend();
            } else if reverted {
                let _ = doc.amend_text(line_idx, "colour_pick", &rollback);
                let _ = doc.commit_colour_preview();
            }
            if self.active_line == Some(line_idx) {
                self.text_buf = rollback;
                self.last_sel_start_byte = sel.start;
                self.last_sel_end_byte = sel.end;
                self.last_cursor_byte = sel.end;
                self.cursor_char_index = Some(byte_to_char_idx(&self.text_buf, sel.end));
                self.set_tokenizer_for_text_buf();
                self.pending_external_cursor_sync = true;
            }
        }
        self.color_dialog.close();
        reverted
    }

    /// Rolls back an open `Select Color` dialog's uncommitted live preview cleanly and closes it.
    pub fn rollback_color_dialog(&mut self, doc: &mut DocumentController) {
        let _ = self.rollback_color_dialog_on(doc);
    }

    /// Returns the line index if `Select Color` is currently open for `doc` and `doc_slot`.
    #[must_use]
    pub fn open_color_dialog_line_for(
        &self,
        doc: &DocumentController,
        doc_slot: u8,
    ) -> Option<usize> {
        (self.color_dialog.open
            && self.color_dialog.doc_instance_id == doc.instance_id()
            && self.color_dialog.doc_slot == doc_slot)
            .then_some(self.color_dialog.line_idx)
            .flatten()
    }

    /// Closes an open `Font` dialog bound to `doc` cleanly without mutating `doc`.
    pub fn rollback_font_dialog_on(&mut self, doc: &mut DocumentController) -> bool {
        if self.font_dialog.open && self.font_dialog.doc_instance_id == doc.instance_id() {
            self.font_dialog.close();
            true
        } else {
            false
        }
    }

    /// Commits an open `Select Color` dialog's live preview on `doc` cleanly and closes it.
    pub fn commit_color_dialog_on(&mut self, doc: &mut DocumentController) -> bool {
        if self.color_dialog.open && self.color_dialog.doc_instance_id == doc.instance_id() {
            let _ = doc.flush_amend();
            self.color_dialog.close();
            true
        } else {
            false
        }
    }

    /// Opens the floating `Font` picker dialog for `doc`'s active line (`"edit/font"` command).
    pub fn open_font_dialog_for_doc(&mut self, doc: &mut DocumentController) {
        self.sync_active_line(doc, None);
        let Some(line_idx) = self.active_line else {
            return;
        };
        self.open_font_dialog_internal(doc, line_idx);
    }

    /// Opens the floating `Select Color` dialog for `doc`'s active line and channel (`1..=4`,
    /// `"edit/color/*"` commands).
    pub fn open_color_dialog_for_doc(&mut self, doc: &mut DocumentController, channel: u8) {
        self.sync_active_line(doc, None);
        let Some(line_idx) = self.active_line else {
            return;
        };
        self.open_color_dialog_internal(doc, line_idx, channel);
    }

    fn open_font_dialog_internal(&mut self, doc: &mut DocumentController, line_idx: usize) {
        let _ = self.rollback_color_dialog_on(doc);
        let _ = doc.flush_amend();
        let style_name = doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(line_idx))
            .map_or_else(|| self.style_buf.clone(), |ev| ev.style().to_owned());
        let sel = TextSelection::clamped(
            self.last_sel_start_byte,
            self.last_sel_end_byte,
            &self.text_buf,
        );
        let doc_id = doc.instance_id();
        let commit_id = doc.commit_id();
        let non_text_rev = doc.non_text_revision();
        let mut cache = std::mem::take(&mut self.styles_cache);
        let styles = cache.as_slice(doc.script(), doc_id, non_text_rev);
        self.font_dialog.open_for_line(
            styles,
            doc_id,
            commit_id,
            line_idx,
            self.target_doc_slot,
            &self.text_buf,
            &style_name,
            sel,
        );
        self.styles_cache = cache;
    }

    fn open_color_dialog_internal(
        &mut self,
        doc: &mut DocumentController,
        line_idx: usize,
        channel: u8,
    ) {
        if self.color_dialog.open {
            let _ = self.rollback_color_dialog_on(doc);
        }
        self.font_dialog.close();
        let _ = doc.flush_amend();
        let style_name = doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(line_idx))
            .map_or_else(|| self.style_buf.clone(), |ev| ev.style().to_owned());
        let sel = TextSelection::clamped(
            self.last_sel_start_byte,
            self.last_sel_end_byte,
            &self.text_buf,
        );
        let doc_id = doc.instance_id();
        let commit_id = doc.commit_id();
        let non_text_rev = doc.non_text_revision();
        let mut cache = std::mem::take(&mut self.styles_cache);
        let styles = cache.as_slice(doc.script(), doc_id, non_text_rev);
        self.color_dialog.open_for_line(
            styles,
            (doc_id, commit_id, line_idx, self.target_doc_slot, channel),
            &self.text_buf,
            &style_name,
            sel,
        );
        self.styles_cache = cache;
    }

    /// Whether a time edit or an explicitly cleared Layer/Margin still needs committing.
    /// Merely focusing a zero-valued field also blanks it, but is not an edit.
    #[inline]
    #[must_use]
    pub const fn has_pending_time_edit(&self) -> bool {
        self.dirty_time_field.is_some()
            || pending_zero(self.layer_buf.as_str(), self.layer_edited_since_focus)
            || pending_zero(self.margin_l_buf.as_str(), self.margin_l_edited_since_focus)
            || pending_zero(self.margin_r_buf.as_str(), self.margin_r_edited_since_focus)
            || pending_zero(self.margin_v_buf.as_str(), self.margin_v_edited_since_focus)
    }

    /// Allocation-free identity of the buffered field values used for a recovery snapshot.
    #[must_use]
    pub fn pending_recovery_field_key(&self, timecodes: Option<&Timecodes>) -> Option<u64> {
        use std::hash::{DefaultHasher, Hash, Hasher};

        if !self.has_pending_time_edit() {
            return None;
        }
        let mut h = DefaultHasher::new();
        self.active_line.hash(&mut h);
        self.pending_recovery_numeric_clears().hash(&mut h);
        if let Some(field) = self.dirty_time_field {
            std::mem::discriminant(&field).hash(&mut h);
            match field {
                TimeFieldKind::Start => &self.start_buf,
                TimeFieldKind::End => &self.end_buf,
                TimeFieldKind::Duration => &self.dur_buf,
            }
            .hash(&mut h);
            self.frame_mode.hash(&mut h);
            if self.frame_mode {
                timecodes_sig(timecodes).hash(&mut h);
            }
            self.focus_baseline_times
                .map(|(start, end)| (start.as_cs(), end.as_cs()))
                .hash(&mut h);
        }
        Some(h.finish())
    }

    /// Copies values, not native dialogs, rendering caches, or editor focus state.
    #[must_use]
    pub fn capture_pending_recovery_fields(&self) -> Option<PendingRecoveryFields> {
        self.has_pending_time_edit().then(|| PendingRecoveryFields {
            active_line: self.active_line,
            frame_mode: self.frame_mode,
            field: self.dirty_time_field,
            baseline: self.focus_baseline_times,
            time_text: [
                self.start_buf.clone(),
                self.end_buf.clone(),
                self.dur_buf.clone(),
            ],
            pending_clears: self.pending_recovery_numeric_clears(),
            cached_event: self.cached_event.clone(),
        })
    }

    fn pending_recovery_numeric_clears(&self) -> [bool; 4] {
        [
            pending_zero(&self.layer_buf, self.layer_edited_since_focus),
            pending_zero(&self.margin_l_buf, self.margin_l_edited_since_focus),
            pending_zero(&self.margin_r_buf, self.margin_r_edited_since_focus),
            pending_zero(&self.margin_v_buf, self.margin_v_edited_since_focus),
        ]
    }

    fn commit_pending_numeric_clears(&mut self, doc: &mut DocumentController, idx: usize) -> bool {
        let rev = doc.revision();
        for ((desc, set), buf, edited) in [
            (
                LAYER,
                &mut self.layer_buf,
                &mut self.layer_edited_since_focus,
            ),
            (
                MARGIN_L,
                &mut self.margin_l_buf,
                &mut self.margin_l_edited_since_focus,
            ),
            (
                MARGIN_R,
                &mut self.margin_r_buf,
                &mut self.margin_r_edited_since_focus,
            ),
            (
                MARGIN_V,
                &mut self.margin_v_buf,
                &mut self.margin_v_edited_since_focus,
            ),
        ] {
            if pending_zero(buf, *edited)
                && commit_field_for_selection_impl(doc, idx, desc, true, |row| set(row, 0))
            {
                doc.break_coalescing();
                sync_numeric_buf(buf, 0);
                *edited = false;
            }
        }
        doc.revision() != rev
    }

    /// Flushes buffered numeric and timing fields for save, recovery or a target change.
    /// Only timing changes update the audio timing provenance.
    pub fn commit_pending_time_field(
        &mut self,
        doc: &mut DocumentController,
        timecodes: Option<&Timecodes>,
    ) -> bool {
        if !self.has_pending_time_edit() {
            return false;
        }
        let Some(line_idx) = self.active_line.or_else(|| doc.active_line()) else {
            self.dirty_time_field = None;
            self.focus_baseline_times = None;
            self.reset_numeric_focus_flags();
            return false;
        };
        let cleared = self.commit_pending_numeric_clears(doc, line_idx);
        let Some(field) = self.dirty_time_field else {
            return cleared;
        };
        let Some(ev_snapshot) = doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(line_idx))
            .cloned()
            .or_else(|| self.cached_event.clone())
        else {
            self.dirty_time_field = None;
            self.focus_baseline_times = None;
            return cleared;
        };
        let active_line_only = self.active_line.is_some()
            && doc.active_line().is_some()
            && self.active_line != doc.active_line();
        let committed = commit_time_field_inner(
            doc,
            self,
            line_idx,
            &ev_snapshot,
            field,
            timecodes,
            active_line_only,
        );
        let _ = doc.flush_amend();
        self.dirty_time_field = None;
        self.focus_baseline_times = None;
        committed || cleared
    }

    /// Clears any stale pending time/numeric focus flags (`dirty_time_field`,
    /// `focus_baseline_times`, and numeric focus flags) so external Undo/Redo/Revert never
    /// re-commits stale drafts (`[C4]`).
    pub fn clear_pending_input_flags(&mut self) {
        self.dirty_time_field = None;
        self.focus_baseline_times = None;
        self.reset_numeric_focus_flags();
    }

    /// Refreshes the `Show Original` baseline snapshot to `text` (used after external Undo/Revert
    /// on the same active line, `#E3`).
    pub fn refresh_original_snapshot(&mut self, text: &str) {
        self.original_snapshot.clear();
        self.original_snapshot.push_str(text);
        self.pending_original_refresh = false;
    }

    /// Invalidates cached revision/event keys so the next [`Self::sync_active_line`] refreshes
    /// from `doc`, WITHOUT clearing `active_line`, cursor/selection offsets, or `original_snapshot`.
    pub fn invalidate_cache(&mut self) {
        self.cached_doc_rev = None;
        self.cached_event_key = None;
        self.cached_tc_sig = None;
        self.render_caches.biu = None;
        self.render_caches.colours = None;
        self.render_caches.vis_cps = None;
        self.clear_pending_input_flags();
        self.pending_external_cursor_sync = true;
    }

    #[inline]
    const fn reset_numeric_focus_flags(&mut self) {
        self.layer_edited_since_focus = false;
        self.margin_l_edited_since_focus = false;
        self.margin_r_edited_since_focus = false;
        self.margin_v_edited_since_focus = false;
    }

    /// Returns `true` when both `cached_doc_rev` and `cached_event_key` are currently populated.
    #[must_use]
    pub const fn is_cache_valid(&self) -> bool {
        self.cached_doc_rev.is_some() && self.cached_event_key.is_some()
    }

    /// Returns the last known cursor character index in `text_buf` for the active line
    /// (preserved across focus loss so menu actions like "Split at cursor" work, and reset when
    /// the active line changes).
    #[must_use]
    pub const fn cursor_char_index(&self) -> Option<usize> {
        self.cursor_char_index
    }

    /// Sets the cursor character index (used by tests and keyboard navigation).
    pub const fn set_cursor_char_index(&mut self, index: Option<usize>) {
        self.cursor_char_index = index;
    }

    fn set_tokenizer_for_text_buf(&mut self) {
        self.tokenizer.set_text(&self.text_buf);
        self.tokenizer_text.clear();
        self.tokenizer_text.push_str(&self.text_buf);
    }

    fn clear_for_no_active_line(&mut self, doc: &DocumentController, tc_sig: u64) {
        self.active_line = None;
        self.cursor_char_index = None;
        self.reset_selection_bytes();
        self.dirty_time_field = None;
        self.focus_baseline_times = None;
        self.reset_numeric_focus_flags();
        self.cached_event = None;
        self.cached_event_key = None;
        self.cached_doc_rev = Some(doc.revision());
        self.sync_doc_commit_stamp(doc);
        self.cached_doc_instance_id = Some(doc.instance_id());
        self.cached_tc_sig = Some(tc_sig);
        self.pending_external_cursor_sync = false;
        self.pending_original_refresh = false;
        self.colour_swatches = DEFAULT_COLOUR_SWATCHES;
        self.clear_line_buffers();
    }

    #[inline]
    fn sync_doc_commit_stamp(&mut self, doc: &DocumentController) {
        self.cached_commit_id = Some(doc.commit_id());
        self.cached_undo_len = doc.undo_len();
        self.cached_has_redo = doc.has_redo_entries();
    }

    fn clear_line_buffers(&mut self) {
        self.text_buf.clear();
        self.original_snapshot.clear();
        self.layer_buf.clear();
        self.margin_l_buf.clear();
        self.margin_r_buf.clear();
        self.margin_v_buf.clear();
        self.style_buf.clear();
        self.actor_buf.clear();
        self.effect_buf.clear();
        self.tokenizer_text.clear();
    }

    /// Fast path: same document, same active line, and only an in-place `amend_text` bumped
    /// `doc_rev` or the active video/external timecodes changed (`Opus #35`).
    #[allow(clippy::too_many_arguments)]
    fn try_sync_active_line_fast_path(
        &mut self,
        doc: &DocumentController,
        timecodes: Option<&Timecodes>,
        idx: usize,
        doc_rev: u64,
        non_text_rev: u64,
        doc_instance_id: u64,
        tc_sig: u64,
    ) -> bool {
        if self.active_line != Some(idx)
            || self.cached_doc_instance_id != Some(doc_instance_id)
            || self.cached_event_key != Some((non_text_rev, idx))
            || self.cached_event.is_none()
        {
            return false;
        }
        let text_changed = self.cached_doc_rev != Some(doc_rev);
        if text_changed && let Some(text) = doc.effective_event_text(idx) {
            if self.text_buf != text {
                self.text_buf.clear();
                self.text_buf.push_str(text);
                self.clamp_selection_bytes();
                self.set_tokenizer_for_text_buf();
            }
            if self.pending_original_refresh {
                self.original_snapshot.clear();
                self.original_snapshot.push_str(text);
                self.pending_original_refresh = false;
            }
            if let Some(ref mut ce) = self.cached_event
                && ce.text() != text
            {
                ce.set_text_str(text);
            }
        }
        if self.pending_original_refresh
            && let Some(text) = doc.effective_event_text(idx)
        {
            self.original_snapshot.clear();
            self.original_snapshot.push_str(text);
            self.pending_original_refresh = false;
        }
        if self.cached_tc_sig != Some(tc_sig)
            && let Some((ev_start, ev_end)) =
                self.cached_event.as_ref().map(|ce| (ce.start(), ce.end()))
        {
            sync_time_buffers_except(self, ev_start, ev_end, timecodes, self.dirty_time_field);
        }
        self.cached_doc_rev = Some(doc_rev);
        self.sync_doc_commit_stamp(doc);
        self.cached_tc_sig = Some(tc_sig);
        if text_changed {
            self.event_cache_refreshes = self.event_cache_refreshes.saturating_add(1);
        }
        true
    }

    /// Synchronizes buffers when the active line, document identity, or revision changes, reusing
    /// the cached [`AssEvent`] snapshot on idle frames and during in-place same-line text amends.
    pub fn sync_active_line(&mut self, doc: &DocumentController, timecodes: Option<&Timecodes>) {
        let active = doc.active_line();
        let doc_rev = doc.revision();
        let non_text_rev = doc.non_text_revision();
        let doc_instance_id = doc.instance_id();
        let tc_sig = timecodes_sig(timecodes);

        if self.active_line == active
            && self.cached_doc_rev == Some(doc_rev)
            && self.cached_doc_instance_id == Some(doc_instance_id)
            && self.cached_tc_sig == Some(tc_sig)
        {
            return;
        }

        let Some(idx) = active else {
            self.clear_for_no_active_line(doc, tc_sig);
            return;
        };

        if self.try_sync_active_line_fast_path(
            doc,
            timecodes,
            idx,
            doc_rev,
            non_text_rev,
            doc_instance_id,
            tc_sig,
        ) {
            return;
        }

        let doc_changed = self
            .cached_doc_instance_id
            .is_some_and(|id| id != doc_instance_id);
        let line_changed = self.active_line != Some(idx) || doc_changed;
        self.active_line = Some(idx);
        self.cached_doc_rev = Some(doc_rev);
        self.cached_doc_instance_id = Some(doc_instance_id);
        self.cached_tc_sig = Some(tc_sig);
        self.text_buf.clear();
        if line_changed {
            self.cursor_char_index = None;
            self.reset_selection_bytes();
            self.original_snapshot.clear();
            self.dirty_time_field = None;
            self.focus_baseline_times = None;
            self.reset_numeric_focus_flags();
            self.secondary_click_byte = None;
            self.pending_paste_span = None;
            self.pending_external_cursor_sync = false;
        }
        self.style_buf.clear();
        self.actor_buf.clear();
        self.effect_buf.clear();

        self.event_lookups = self.event_lookups.saturating_add(1);
        if let Some(ev) = doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(idx))
            .cloned()
        {
            let text = doc.effective_event_text(idx).unwrap_or(ev.text());
            self.text_buf.push_str(text);
            if !line_changed {
                self.clamp_selection_bytes();
            }
            if line_changed || self.pending_original_refresh {
                self.original_snapshot.clear();
                self.original_snapshot.push_str(text);
                self.pending_original_refresh = false;
            }
            self.style_buf.push_str(ev.style());
            self.actor_buf.push_str(ev.name());
            self.effect_buf.push_str(ev.effect());
            sync_numeric_buf(&mut self.layer_buf, ev.layer());
            sync_numeric_buf(&mut self.margin_l_buf, ev.margin_l());
            sync_numeric_buf(&mut self.margin_r_buf, ev.margin_r());
            sync_numeric_buf(&mut self.margin_v_buf, ev.margin_v());
            sync_time_buffers(self, ev.start(), ev.end(), timecodes);
            self.set_tokenizer_for_text_buf();
            self.sync_colour_swatches(doc.script(), ev.style());
            self.cached_event = Some(ev);
            self.cached_event_key = Some((non_text_rev, idx));
            self.sync_doc_commit_stamp(doc);
            self.event_cache_refreshes = self.event_cache_refreshes.saturating_add(1);
        } else {
            self.colour_swatches = DEFAULT_COLOUR_SWATCHES;
            self.cached_event = None;
            self.cached_event_key = None;
            self.sync_doc_commit_stamp(doc);
        }
    }

    fn sync_colour_swatches(&mut self, script: &ScriptFile, style_name: &str) {
        let sel_pos = self.last_sel_start_byte.min(self.text_buf.len());
        let style_opt = script
            .styles()
            .find(|st| st.name().eq_ignore_ascii_case(style_name))
            .or_else(|| script.styles().next());
        let effective_style_name = style_opt.map_or(style_name, |st| st.name());
        let slices = {
            let doc_id = self.cached_doc_instance_id.unwrap_or(0);
            let non_text_rev = self.cached_event_key.map_or(0, |(r, _)| r);
            self.styles_cache.as_slice(script, doc_id, non_text_rev);
            effective_colour_slices_at(
                &self.text_buf,
                effective_style_name,
                &self.styles_cache.styles,
                sel_pos,
            )
        };
        if let Some(st) = style_opt {
            let fallbacks = [
                parse_ass_colour_rgb(st.primary_colour()).unwrap_or(DEFAULT_COLOUR_SWATCHES[0]),
                parse_ass_colour_rgb(st.secondary_colour()).unwrap_or(DEFAULT_COLOUR_SWATCHES[1]),
                parse_ass_colour_rgb(st.outline_colour()).unwrap_or(DEFAULT_COLOUR_SWATCHES[2]),
                parse_ass_colour_rgb(st.back_colour()).unwrap_or(DEFAULT_COLOUR_SWATCHES[3]),
            ];
            self.colour_swatches = [
                parse_ass_colour_rgb(slices[0]).unwrap_or(fallbacks[0]),
                parse_ass_colour_rgb(slices[1]).unwrap_or(fallbacks[1]),
                parse_ass_colour_rgb(slices[2]).unwrap_or(fallbacks[2]),
                parse_ass_colour_rgb(slices[3]).unwrap_or(fallbacks[3]),
            ];
        } else if self.text_buf.contains('\\') {
            let no_style = effective_colour_slices_at("", "", &[], 0);
            self.colour_swatches = std::array::from_fn(|i| {
                if slices[i] == no_style[i] {
                    DEFAULT_COLOUR_SWATCHES[i]
                } else {
                    parse_ass_colour_rgb(slices[i]).unwrap_or(DEFAULT_COLOUR_SWATCHES[i])
                }
            });
        } else {
            self.colour_swatches = DEFAULT_COLOUR_SWATCHES;
        }
    }

    /// Number of times the edit-box active-line cache was refreshed (including fast-path amends).
    #[must_use]
    pub const fn event_cache_refreshes(&self) -> u64 {
        self.event_cache_refreshes
    }

    /// Number of times the edit box called `EventsSection::get_event` to load the active line.
    #[must_use]
    pub const fn event_lookups(&self) -> u64 {
        self.event_lookups
    }

    #[inline]
    fn reset_selection_bytes(&mut self) {
        self.last_cursor_byte = 0;
        self.last_sel_start_byte = 0;
        self.last_sel_end_byte = 0;
    }

    #[inline]
    fn clamp_selection_bytes(&mut self) {
        let len = self.text_buf.len();
        let clamp_boundary = |b: usize| -> usize {
            let mut idx = b.min(len);
            while idx > 0 && !self.text_buf.is_char_boundary(idx) {
                idx -= 1;
            }
            idx
        };
        self.last_cursor_byte = clamp_boundary(self.last_cursor_byte);
        self.last_sel_start_byte = clamp_boundary(self.last_sel_start_byte);
        self.last_sel_end_byte =
            clamp_boundary(self.last_sel_end_byte).max(self.last_sel_start_byte);
    }
}

/// Maps a [`syntax_highlight::TokenKind`] to its [`theme::Palette`] colour.
#[inline]
#[must_use]
pub fn token_color(kind: TokenKind, palette: &Palette) -> Color32 {
    let c = match kind {
        TokenKind::PlainText => palette.syntax_plain,
        TokenKind::OverrideBrace => palette.syntax_brace,
        TokenKind::TagName => palette.syntax_tag_name,
        TokenKind::TagValue => palette.syntax_tag_value,
        TokenKind::KaraokeTag => palette.syntax_karaoke,
        TokenKind::Escape => palette.syntax_escape,
        TokenKind::Comment => palette.syntax_comment,
        TokenKind::DrawingCommand => palette.syntax_drawing,
        TokenKind::Error => palette.syntax_error,
    };
    rgba(c)
}

#[inline]
fn fast_clone_font_id(font_id: &FontId) -> FontId {
    match &font_id.family {
        FontFamily::Proportional => FontId::proportional(font_id.size),
        FontFamily::Monospace => FontId::monospace(font_id.size),
        FontFamily::Name(name) => FontId::new(font_id.size, FontFamily::Name(Arc::clone(name))),
    }
}

const FONT_PROPORTIONAL: u8 = 0;
const FONT_MONOSPACE: u8 = 1;
const FONT_NAMED: u8 = 2;

#[inline(always)]
#[allow(clippy::inline_always)]
fn make_font_id<const FONT_KIND: u8>(font_id: &FontId, font_size: f32) -> FontId {
    match FONT_KIND {
        FONT_PROPORTIONAL => FontId::proportional(font_size),
        FONT_MONOSPACE => FontId::monospace(font_size),
        _ => fast_clone_font_id(font_id),
    }
}

struct SectionSink<'a, const FONT_KIND: u8> {
    sections: Vec<LayoutSection>,
    font_id: &'a FontId,
    font_size: f32,
    cur_start: usize,
    cur_end: usize,
    cur_col: Color32,
    cur_underline: Stroke,
}

impl<'a, const FONT_KIND: u8> SectionSink<'a, FONT_KIND> {
    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn new(cap: usize, font_id: &'a FontId) -> Self {
        Self {
            sections: Vec::with_capacity(cap),
            font_id,
            font_size: font_id.size,
            cur_start: 0,
            cur_end: usize::MAX,
            cur_col: Color32::TRANSPARENT,
            cur_underline: Stroke::NONE,
        }
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn flush_cur(&mut self) {
        let mut format = TextFormat::simple(
            make_font_id::<FONT_KIND>(self.font_id, self.font_size),
            self.cur_col,
        );
        format.underline = self.cur_underline;
        self.sections.push(LayoutSection {
            leading_space: 0.0,
            wrap_indent: 0.0,
            byte_range: ByteIndex(self.cur_start)..ByteIndex(self.cur_end),
            format,
        });
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn into_sections(mut self) -> Vec<LayoutSection> {
        if self.cur_end != usize::MAX {
            self.flush_cur();
        }
        self.sections
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn push(&mut self, start: usize, end: usize, color: Color32, underline: Stroke) {
        if end <= start {
            return;
        }
        self.push_non_empty(start, end, color, underline);
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn push_plain_non_empty(&mut self, start: usize, end: usize, color: Color32) {
        if self.cur_col == color && self.cur_end == start && self.cur_underline == Stroke::NONE {
            self.cur_end = end;
            return;
        }
        if self.cur_end != usize::MAX {
            self.flush_cur();
        }
        self.cur_start = start;
        self.cur_end = end;
        self.cur_col = color;
        self.cur_underline = Stroke::NONE;
    }

    #[inline]
    fn push_non_empty(&mut self, start: usize, end: usize, color: Color32, underline: Stroke) {
        if self.cur_col == color && self.cur_end == start && self.cur_underline == underline {
            self.cur_end = end;
            return;
        }
        if self.cur_end != usize::MAX {
            self.flush_cur();
        }
        self.cur_start = start;
        self.cur_end = end;
        self.cur_col = color;
        self.cur_underline = underline;
    }
}

#[inline]
fn is_valid_spell_err<const IS_ASCII: bool>(
    err: &SpellErrorInfo,
    text: &str,
    text_len: usize,
) -> bool {
    err.start < err.end
        && err.end <= text_len
        && (IS_ASCII || (text.is_char_boundary(err.start) && text.is_char_boundary(err.end)))
}

#[inline]
fn advance_valid_spell_err<const IS_ASCII: bool>(
    spell_errors: &[SpellErrorInfo],
    err_idx: &mut usize,
    min_end: usize,
    text: &str,
    text_len: usize,
) -> usize {
    let n_errs = spell_errors.len();
    while *err_idx < n_errs {
        let err = &spell_errors[*err_idx];
        if err.end <= min_end || !is_valid_spell_err::<IS_ASCII>(err, text, text_len) {
            *err_idx += 1;
        } else {
            return err.start;
        }
    }
    usize::MAX
}

#[inline]
fn floor_char_boundary(text: &str, byte_idx: usize) -> usize {
    let mut b = byte_idx.min(text.len());
    while b > 0 && !text.is_char_boundary(b) {
        b -= 1;
    }
    b
}

#[inline]
fn ceil_char_boundary(text: &str, byte_idx: usize) -> usize {
    let len = text.len();
    let mut b = byte_idx.min(len);
    while b < len && !text.is_char_boundary(b) {
        b += 1;
    }
    b
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn push_slow_span_no_spell<const IS_ASCII: bool, const FONT_KIND: u8>(
    sink: &mut SectionSink<'_, FONT_KIND>,
    text: &str,
    text_len: usize,
    span: &TokenSpan,
    colors: &[Color32; 9],
    plain_col: Color32,
    cursor: &mut usize,
) {
    let mut start = span.start.min(text_len).max(*cursor);
    let mut end = span.end.min(text_len);
    if !IS_ASCII {
        start = ceil_char_boundary(text, start).min(text_len).max(*cursor);
        end = floor_char_boundary(text, end).max(start);
    }
    if start > *cursor {
        sink.push_plain_non_empty(*cursor, start, plain_col);
        *cursor = start;
    }
    if end > start {
        let col = colors[token_kind_index(span.kind)];
        sink.push_plain_non_empty(start, end, col);
        *cursor = end;
    }
}

#[inline]
fn fill_sections_no_spell<const IS_ASCII: bool, const FONT_KIND: u8>(
    sink: &mut SectionSink<'_, FONT_KIND>,
    text: &str,
    text_len: usize,
    spans: &[TokenSpan],
    colors: &[Color32; 9],
) {
    let plain_col = colors[0];
    let mut cursor = 0usize;
    for span in spans {
        if IS_ASCII && span.start == cursor && span.end > cursor && span.end <= text_len {
            let col = colors[token_kind_index(span.kind)];
            sink.push_plain_non_empty(span.start, span.end, col);
            cursor = span.end;
        } else {
            push_slow_span_no_spell::<IS_ASCII, FONT_KIND>(
                sink,
                text,
                text_len,
                span,
                colors,
                plain_col,
                &mut cursor,
            );
        }
    }
    if cursor < text_len {
        sink.push_plain_non_empty(cursor, text_len, plain_col);
    }
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn push_seg_with_spell_overlap<const IS_ASCII: bool, const FONT_KIND: u8>(
    sink: &mut SectionSink<'_, FONT_KIND>,
    text: &str,
    text_len: usize,
    seg_s: usize,
    seg_e: usize,
    col: Color32,
    spell_errors: &[SpellErrorInfo],
    err_idx: &mut usize,
    next_err_start: &mut usize,
    hard_stroke: Stroke,
    soft_stroke: Stroke,
) {
    let n_errs = spell_errors.len();
    let mut pos = seg_s;

    while *err_idx < n_errs {
        let err = &spell_errors[*err_idx];
        if err.end <= pos || !is_valid_spell_err::<IS_ASCII>(err, text, text_len) {
            *err_idx += 1;
            continue;
        }
        if err.start >= seg_e {
            *next_err_start = err.start;
            if pos < seg_e {
                sink.push(pos, seg_e, col, Stroke::NONE);
            }
            return;
        }
        let ov_s = err.start.max(pos);
        let ov_e = err.end.min(seg_e);
        if ov_s > pos {
            sink.push(pos, ov_s, col, Stroke::NONE);
        }
        if ov_e > ov_s {
            let stroke = if err.soft { soft_stroke } else { hard_stroke };
            sink.push(ov_s, ov_e, col, stroke);
            pos = ov_e;
        }
        if err.end <= seg_e {
            *err_idx += 1;
        } else {
            *next_err_start = err.start;
            if pos < seg_e {
                sink.push(pos, seg_e, col, Stroke::NONE);
            }
            return;
        }
    }
    *next_err_start = usize::MAX;
    if pos < seg_e {
        sink.push(pos, seg_e, col, Stroke::NONE);
    }
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn push_slow_span_with_spell<const IS_ASCII: bool, const FONT_KIND: u8>(
    sink: &mut SectionSink<'_, FONT_KIND>,
    text: &str,
    text_len: usize,
    span: &TokenSpan,
    spell_errors: &[SpellErrorInfo],
    colors: &[Color32; 9],
    plain_col: Color32,
    cursor: &mut usize,
    err_idx: &mut usize,
    next_err_start: &mut usize,
    hard_stroke: Stroke,
    soft_stroke: Stroke,
) {
    let mut start = span.start.min(text_len).max(*cursor);
    let mut end = span.end.min(text_len);
    if !IS_ASCII {
        start = ceil_char_boundary(text, start).min(text_len).max(*cursor);
        end = floor_char_boundary(text, end).max(start);
    }
    if start > *cursor {
        if start <= *next_err_start {
            sink.push_plain_non_empty(*cursor, start, plain_col);
        } else {
            push_seg_with_spell_overlap::<IS_ASCII, FONT_KIND>(
                sink,
                text,
                text_len,
                *cursor,
                start,
                plain_col,
                spell_errors,
                err_idx,
                next_err_start,
                hard_stroke,
                soft_stroke,
            );
        }
        *cursor = start;
    }
    if end > start {
        let col = colors[token_kind_index(span.kind)];
        if end <= *next_err_start {
            sink.push_plain_non_empty(start, end, col);
        } else {
            push_seg_with_spell_overlap::<IS_ASCII, FONT_KIND>(
                sink,
                text,
                text_len,
                start,
                end,
                col,
                spell_errors,
                err_idx,
                next_err_start,
                hard_stroke,
                soft_stroke,
            );
        }
        *cursor = end;
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn fill_sections_with_spell<const IS_ASCII: bool, const FONT_KIND: u8>(
    sink: &mut SectionSink<'_, FONT_KIND>,
    text: &str,
    text_len: usize,
    spans: &[TokenSpan],
    spell_errors: &[SpellErrorInfo],
    colors: &[Color32; 9],
    hard_stroke: Stroke,
    soft_stroke: Stroke,
) {
    let plain_col = colors[0];
    let mut err_idx = 0usize;
    let mut next_err_start =
        advance_valid_spell_err::<IS_ASCII>(spell_errors, &mut err_idx, 0, text, text_len);
    let mut cursor = 0usize;

    for span in spans {
        if IS_ASCII && span.start == cursor && span.end > cursor && span.end <= text_len {
            let col = colors[token_kind_index(span.kind)];
            if span.end <= next_err_start {
                sink.push_plain_non_empty(span.start, span.end, col);
            } else if let Some(err) = spell_errors.get(err_idx)
                && err.start >= span.start
                && err.end <= span.end
                && err.start < err.end
                && spell_errors.get(err_idx + 1).is_none_or(|next| {
                    next.start >= span.end && next.start < next.end && next.end <= text_len
                })
            {
                if err.start > span.start {
                    sink.push_plain_non_empty(span.start, err.start, col);
                }
                let stroke = if err.soft { soft_stroke } else { hard_stroke };
                sink.push_non_empty(err.start, err.end, col, stroke);
                if err.end < span.end {
                    sink.push_plain_non_empty(err.end, span.end, col);
                }
                err_idx += 1;
                next_err_start = spell_errors
                    .get(err_idx)
                    .map_or(usize::MAX, |next| next.start);
            } else {
                push_seg_with_spell_overlap::<IS_ASCII, FONT_KIND>(
                    sink,
                    text,
                    text_len,
                    span.start,
                    span.end,
                    col,
                    spell_errors,
                    &mut err_idx,
                    &mut next_err_start,
                    hard_stroke,
                    soft_stroke,
                );
            }
            cursor = span.end;
        } else {
            push_slow_span_with_spell::<IS_ASCII, FONT_KIND>(
                sink,
                text,
                text_len,
                span,
                spell_errors,
                colors,
                plain_col,
                &mut cursor,
                &mut err_idx,
                &mut next_err_start,
                hard_stroke,
                soft_stroke,
            );
        }
    }
    if cursor < text_len {
        if text_len <= next_err_start {
            sink.push_plain_non_empty(cursor, text_len, plain_col);
        } else {
            push_seg_with_spell_overlap::<IS_ASCII, FONT_KIND>(
                sink,
                text,
                text_len,
                cursor,
                text_len,
                plain_col,
                spell_errors,
                &mut err_idx,
                &mut next_err_start,
                hard_stroke,
                soft_stroke,
            );
        }
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn dispatch_fill_sections<const IS_ASCII: bool, const FONT_KIND: u8>(
    cap: usize,
    text: &str,
    text_len: usize,
    spans: &[TokenSpan],
    spell_errors: &[SpellErrorInfo],
    colors: &[Color32; 9],
    palette: &Palette,
    font_id: &FontId,
) -> Vec<LayoutSection> {
    if IS_ASCII && spell_errors.is_empty() && !spans.is_empty() {
        let mut cursor = 0usize;
        let mut prev_col: Option<Color32> = None;
        let mut all_fast = true;
        for span in spans {
            let col = colors[token_kind_index(span.kind)];
            if span.start != cursor || span.end <= cursor || prev_col == Some(col) {
                all_fast = false;
                break;
            }
            cursor = span.end;
            prev_col = Some(col);
        }
        if all_fast && cursor == text_len {
            let font_size = font_id.size;
            return spans
                .iter()
                .map(|span| LayoutSection {
                    leading_space: 0.0,
                    wrap_indent: 0.0,
                    byte_range: ByteIndex(span.start)..ByteIndex(span.end),
                    format: TextFormat::simple(
                        make_font_id::<FONT_KIND>(font_id, font_size),
                        colors[token_kind_index(span.kind)],
                    ),
                })
                .collect();
        }
    }

    let mut sink = SectionSink::<FONT_KIND>::new(cap, font_id);
    if spell_errors.is_empty() {
        fill_sections_no_spell::<IS_ASCII, FONT_KIND>(&mut sink, text, text_len, spans, colors);
    } else {
        let hard_stroke = Stroke::new(1.5, rgba(palette.error));
        let soft_stroke = Stroke::new(1.0, rgba(palette.warning));
        fill_sections_with_spell::<IS_ASCII, FONT_KIND>(
            &mut sink,
            text,
            text_len,
            spans,
            spell_errors,
            colors,
            hard_stroke,
            soft_stroke,
        );
    }
    sink.into_sections()
}

/// Builds an [`egui::text::LayoutJob`] from pre-tokenized ASS spans (fast single pass).
#[must_use]
pub fn build_highlighted_layout_job(
    text: &str,
    spans: &[TokenSpan],
    palette: &Palette,
    font_id: &FontId,
    wrap_width: f32,
) -> LayoutJob {
    build_highlighted_layout_job_with_spell(text, spans, &[], palette, font_id, wrap_width)
}

/// Builds an [`egui::text::LayoutJob`] from pre-tokenized ASS spans and optional spell-check
/// error spans (zero-overhead fast path when `spell_errors` is empty, `O(T + E)` two-pointer
/// merge when spell errors are present, with adjacent identical-style sections merged).
#[must_use]
pub fn build_highlighted_layout_job_with_spell(
    text: &str,
    spans: &[TokenSpan],
    spell_errors: &[SpellErrorInfo],
    palette: &Palette,
    font_id: &FontId,
    wrap_width: f32,
) -> LayoutJob {
    let text_len = text.len();
    let cap = spans
        .len()
        .min(text_len)
        .saturating_add(spell_errors.len().saturating_mul(2))
        .saturating_add(1);
    let mut job = LayoutJob {
        text: text.to_owned(),
        sections: Vec::new(),
        ..LayoutJob::default()
    };
    job.wrap.max_width = wrap_width;
    if text_len == 0 {
        return job;
    }

    let colors: [Color32; 9] = [
        rgba(palette.syntax_plain),
        rgba(palette.syntax_brace),
        rgba(palette.syntax_tag_name),
        rgba(palette.syntax_tag_value),
        rgba(palette.syntax_karaoke),
        rgba(palette.syntax_escape),
        rgba(palette.syntax_comment),
        rgba(palette.syntax_drawing),
        rgba(palette.syntax_error),
    ];
    let is_ascii = text.is_ascii();

    job.sections = match (is_ascii, &font_id.family) {
        (true, FontFamily::Monospace) => dispatch_fill_sections::<true, FONT_MONOSPACE>(
            cap,
            text,
            text_len,
            spans,
            spell_errors,
            &colors,
            palette,
            font_id,
        ),
        (true, FontFamily::Proportional) => dispatch_fill_sections::<true, FONT_PROPORTIONAL>(
            cap,
            text,
            text_len,
            spans,
            spell_errors,
            &colors,
            palette,
            font_id,
        ),
        (true, FontFamily::Name(_)) => dispatch_fill_sections::<true, FONT_NAMED>(
            cap,
            text,
            text_len,
            spans,
            spell_errors,
            &colors,
            palette,
            font_id,
        ),
        (false, FontFamily::Monospace) => dispatch_fill_sections::<false, FONT_MONOSPACE>(
            cap,
            text,
            text_len,
            spans,
            spell_errors,
            &colors,
            palette,
            font_id,
        ),
        (false, FontFamily::Proportional) => dispatch_fill_sections::<false, FONT_PROPORTIONAL>(
            cap,
            text,
            text_len,
            spans,
            spell_errors,
            &colors,
            palette,
            font_id,
        ),
        (false, FontFamily::Name(_)) => dispatch_fill_sections::<false, FONT_NAMED>(
            cap,
            text,
            text_len,
            spans,
            spell_errors,
            &colors,
            palette,
            font_id,
        ),
    };
    job
}

/// Formats `AssTime` as `H:MM:SS.cc` or frame number into `out` (using default 23.976 fps
/// fallback timecodes when `frame_mode` is true and no video is loaded).
pub fn format_time_field(
    t: AssTime,
    frame_mode: bool,
    timecodes: Option<&Timecodes>,
    out: &mut String,
) {
    format_time_field_typed(t, frame_mode, TimeType::Exact, timecodes, out);
}

/// Formats `AssTime` as `H:MM:SS.cc` or frame number with explicit `TimeType`.
pub fn format_time_field_typed(
    t: AssTime,
    frame_mode: bool,
    time_type: TimeType,
    timecodes: Option<&Timecodes>,
    out: &mut String,
) {
    out.clear();
    if frame_mode {
        let fallback;
        let tc = if let Some(tc) = timecodes {
            tc
        } else {
            fallback = default_fallback_timecodes();
            &fallback
        };
        let f = tc.time_cs_to_frame(t.as_cs(), time_type);
        let _ = write!(out, "{f}");
        return;
    }
    let total_cs = t.as_cs();
    let centis = total_cs % 100;
    let total_secs = total_cs / 100;
    let secs = total_secs % 60;
    let total_mins = total_secs / 60;
    let mins = total_mins % 60;
    let hours = total_mins / 60;
    let _ = write!(out, "{hours}:{mins:02}:{secs:02}.{centis:02}");
}

/// Formats duration between `start` and `end` as `H:MM:SS.cc` in Time mode or frame count in Frame
/// mode into `out`.
pub fn format_duration_field(
    start: AssTime,
    end: AssTime,
    frame_mode: bool,
    timecodes: Option<&Timecodes>,
    out: &mut String,
) {
    out.clear();
    if frame_mode {
        if end <= start {
            out.push('0');
            return;
        }
        let fallback;
        let tc = if let Some(tc) = timecodes {
            tc
        } else {
            fallback = default_fallback_timecodes();
            &fallback
        };
        let sf = tc.time_cs_to_frame(start.as_cs(), TimeType::Start);
        let ef = tc.time_cs_to_frame(end.as_cs(), TimeType::End);
        let _ = write!(out, "{}", (ef + 1).saturating_sub(sf));
        return;
    }
    let dur = AssTime::from_cs(end.as_cs().saturating_sub(start.as_cs()));
    format_time_field_typed(dur, false, TimeType::Exact, None, out);
}

fn timecodes_sig(tc: Option<&Timecodes>) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |acc: &mut u64, v: u64| {
        *acc ^= v;
        *acc = acc.wrapping_mul(0x0100_0000_01b3);
    };
    match tc {
        None => mix(&mut h, 0),
        Some(Timecodes::Cfr { num, den, .. }) => {
            mix(&mut h, 1);
            mix(&mut h, *num);
            mix(&mut h, *den);
        }
        Some(Timecodes::Vfr {
            timestamps_ms,
            default_num,
            default_den,
            ..
        }) => {
            mix(&mut h, 2);
            mix(&mut h, timestamps_ms.len() as u64);
            mix(&mut h, *default_num);
            mix(&mut h, *default_den);
            mix(&mut h, timestamps_ms.as_ptr().addr() as u64);
            if let Some(&first) = timestamps_ms.first() {
                mix(&mut h, first.cast_unsigned());
            }
            if let Some(&mid) = timestamps_ms.get(timestamps_ms.len() / 2) {
                mix(&mut h, mid.cast_unsigned());
            }
            if let Some(&last) = timestamps_ms.last() {
                mix(&mut h, last.cast_unsigned());
            }
        }
    }
    h
}

#[inline]
fn frame_clamped_end(
    start: AssTime,
    start_frame: u32,
    cur_end: AssTime,
    tc: &Timecodes,
) -> AssTime {
    let cur_end_frame = tc.time_cs_to_frame(cur_end.as_cs(), TimeType::End);
    if cur_end <= start || start_frame > cur_end_frame {
        AssTime::from_cs(tc.frame_to_time_cs(start_frame, TimeType::End)).max(start)
    } else {
        cur_end
    }
}

#[inline]
fn frame_clamped_start(
    cur_start: AssTime,
    end: AssTime,
    end_frame: u32,
    tc: &Timecodes,
) -> AssTime {
    let cur_start_frame = tc.time_cs_to_frame(cur_start.as_cs(), TimeType::Start);
    if cur_start > end || end_frame < cur_start_frame {
        AssTime::from_cs(tc.frame_to_time_cs(end_frame, TimeType::Start)).min(end)
    } else {
        cur_start
    }
}

fn sync_numeric_buf(out: &mut String, val: i32) {
    out.clear();
    let _ = write!(out, "{}", val.clamp(0, 9999));
}

/// Refreshes Start, End, and Duration text buffers from `start` / `end`, optionally preserving
/// the field currently being typed so active caret position is never overwritten.
fn sync_time_buffers_except(
    state: &mut EditBoxState,
    start: AssTime,
    end: AssTime,
    timecodes: Option<&Timecodes>,
    preserve: Option<TimeFieldKind>,
) {
    if preserve != Some(TimeFieldKind::Start) {
        format_time_field_typed(
            start,
            state.frame_mode,
            TimeType::Start,
            timecodes,
            &mut state.start_buf,
        );
    }
    if preserve != Some(TimeFieldKind::End) {
        format_time_field_typed(
            end,
            state.frame_mode,
            TimeType::End,
            timecodes,
            &mut state.end_buf,
        );
    }
    if preserve != Some(TimeFieldKind::Duration) {
        format_duration_field(start, end, state.frame_mode, timecodes, &mut state.dur_buf);
    }
}

/// Refreshes Start, End, and Duration text buffers from `start` / `end`.
fn sync_time_buffers(
    state: &mut EditBoxState,
    start: AssTime,
    end: AssTime,
    timecodes: Option<&Timecodes>,
) {
    sync_time_buffers_except(state, start, end, timecodes, None);
}

/// Live-commits a time field while typing in `Time` mode (`!state.frame_mode`). Uses zero-alloc
/// `DocumentController::amend_time` when single-line monotonic and `ModifyEventTime(s)` otherwise,
/// leaving the active field's text buffer intact so typing stays smooth.
fn commit_time_field_live(
    doc: &mut DocumentController,
    state: &mut EditBoxState,
    line_idx: usize,
    ev_snapshot: &AssEvent,
    field: TimeFieldKind,
    timecodes: Option<&Timecodes>,
) -> bool {
    if state.frame_mode {
        return false;
    }
    let live_ev = doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(line_idx))
        .cloned()
        .unwrap_or_else(|| ev_snapshot.clone());
    let (live_start, live_end) = (live_ev.start(), live_ev.end());
    let (base_start, base_end) = state.focus_baseline_times.unwrap_or((live_start, live_end));
    let parsed: Option<(AssTime, AssTime, bool, &'static str)> = match field {
        TimeFieldKind::Start => {
            parse_time_or_frame(&state.start_buf, false, TimeType::Start, timecodes)
                .ok()
                .map(|new_start| {
                    let new_end = base_end.max(new_start);
                    (new_start, new_end, new_end == live_end, "edit start time")
                })
        }
        TimeFieldKind::End => parse_time_or_frame(&state.end_buf, false, TimeType::End, timecodes)
            .ok()
            .map(|new_end| {
                let new_start = base_start.min(new_end);
                (new_start, new_end, new_start == live_start, "edit end time")
            }),
        TimeFieldKind::Duration => AssTime::parse_ass(state.dur_buf.trim()).map(|dur| {
            let new_end = AssTime::from_cs(live_start.as_cs().saturating_add(dur.as_cs()));
            (live_start, new_end, true, "edit duration")
        }),
    };
    let Some((new_start, new_end, single_field_monotonic, desc)) = parsed else {
        return false;
    };
    if new_start == live_start && new_end == live_end {
        state.dirty_time_field = None;
        sync_time_buffers_except(state, live_start, live_end, timecodes, Some(field));
        return false;
    }

    let is_single_sel = doc.selection().len() <= 1;
    if is_single_sel && single_field_monotonic {
        let (is_end, val) = match field {
            TimeFieldKind::Start => (false, new_start),
            TimeFieldKind::End | TimeFieldKind::Duration => (true, new_end),
        };
        if doc.amend_time(line_idx, is_end, desc, val).is_ok() {
            state.dirty_time_field = None;
            state.last_committed_time_edit =
                Some((line_idx, new_start != live_start, new_end != live_end));
            state.cached_event = doc
                .script()
                .events_section()
                .and_then(|s| s.get_event(line_idx))
                .cloned();
            if state.active_line == Some(line_idx) {
                state.cached_event_key = Some((doc.non_text_revision(), line_idx));
                state.cached_doc_rev = Some(doc.revision());
                state.cached_doc_instance_id = Some(doc.instance_id());
            }
            sync_time_buffers_except(state, new_start, new_end, timecodes, Some(field));
            return true;
        }
        return false;
    }

    // Fallback when multiple lines are selected or Start>End / End<Start clamped the bound.
    let saved_buf = match field {
        TimeFieldKind::Start => state.start_buf.clone(),
        TimeFieldKind::End => state.end_buf.clone(),
        TimeFieldKind::Duration => state.dur_buf.clone(),
    };
    let committed =
        commit_time_field_inner(doc, state, line_idx, &live_ev, field, timecodes, false);
    match field {
        TimeFieldKind::Start => state.start_buf = saved_buf,
        TimeFieldKind::End => state.end_buf = saved_buf,
        TimeFieldKind::Duration => state.dur_buf = saved_buf,
    }
    committed
}

/// Parses and applies an edited Start, End, or Duration field, committing via `doc.commit`
/// (`CommitType::TIMES`) when valid and reverting the buffer on invalid input.
#[allow(clippy::too_many_lines)]
pub fn commit_time_field(
    doc: &mut DocumentController,
    state: &mut EditBoxState,
    line_idx: usize,
    ev_snapshot: &AssEvent,
    field: TimeFieldKind,
    timecodes: Option<&Timecodes>,
) -> bool {
    commit_time_field_inner(doc, state, line_idx, ev_snapshot, field, timecodes, false)
}

fn commit_single_line_time_field(
    doc: &mut DocumentController,
    state: &mut EditBoxState,
    line_idx: usize,
    ev_snapshot: &AssEvent,
    field: TimeFieldKind,
    timecodes: Option<&Timecodes>,
) -> bool {
    commit_time_field_inner(doc, state, line_idx, ev_snapshot, field, timecodes, true)
}

#[allow(clippy::too_many_lines)]
fn commit_time_field_inner(
    doc: &mut DocumentController,
    state: &mut EditBoxState,
    line_idx: usize,
    ev_snapshot: &AssEvent,
    field: TimeFieldKind,
    timecodes: Option<&Timecodes>,
    active_line_only: bool,
) -> bool {
    // Read the live event from `doc.script()` so Row 1/2 edits committed earlier in the same
    // frame (e.g. Style/Actor/Layer before time focus loss) are preserved cleanly.
    let live_ev = doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(line_idx))
        .cloned()
        .unwrap_or_else(|| ev_snapshot.clone());
    let mut after = live_ev.clone();
    let mut duration_frames: Option<u32> = None;
    let fallback_tc;
    let active_tc = if state.frame_mode {
        Some(if let Some(tc) = timecodes {
            tc
        } else {
            fallback_tc = default_fallback_timecodes();
            &fallback_tc
        })
    } else {
        None
    };
    let mut parsed_frame_bound: Option<u32> = None;
    if state.frame_mode && state.dirty_time_field != Some(field) {
        let mut expected = String::with_capacity(16);
        let unchanged = match field {
            TimeFieldKind::Start => {
                format_time_field_typed(
                    live_ev.start(),
                    true,
                    TimeType::Start,
                    timecodes,
                    &mut expected,
                );
                state.start_buf.trim() == expected
            }
            TimeFieldKind::End => {
                format_time_field_typed(
                    live_ev.end(),
                    true,
                    TimeType::End,
                    timecodes,
                    &mut expected,
                );
                state.end_buf.trim() == expected
            }
            TimeFieldKind::Duration => {
                format_duration_field(
                    live_ev.start(),
                    live_ev.end(),
                    true,
                    timecodes,
                    &mut expected,
                );
                state.dur_buf.trim() == expected
            }
        };
        if unchanged {
            if state.dirty_time_field == Some(field) {
                state.dirty_time_field = None;
            }
            return false;
        }
    }
    let desc = match field {
        TimeFieldKind::Start => {
            let Ok(new_start) = parse_time_or_frame(
                &state.start_buf,
                state.frame_mode,
                TimeType::Start,
                timecodes,
            ) else {
                sync_time_buffers(state, live_ev.start(), live_ev.end(), timecodes);
                if state.dirty_time_field == Some(field) {
                    state.dirty_time_field = None;
                }
                return false;
            };
            let new_end = if let Some(tc) = active_tc {
                let sf = state
                    .start_buf
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .unwrap_or_else(|| tc.time_cs_to_frame(new_start.as_cs(), TimeType::Start));
                parsed_frame_bound = Some(sf);
                frame_clamped_end(new_start, sf, live_ev.end(), tc)
            } else {
                let base_end = state
                    .focus_baseline_times
                    .map_or_else(|| live_ev.end(), |(_, be)| be);
                base_end.max(new_start)
            };
            if new_start == live_ev.start() && new_end == live_ev.end() {
                sync_time_buffers(state, live_ev.start(), live_ev.end(), timecodes);
                if state.dirty_time_field == Some(field) {
                    state.dirty_time_field = None;
                }
                return false;
            }
            after.set_start(new_start);
            after.set_end(new_end);
            "edit start time"
        }
        TimeFieldKind::End => {
            let Ok(new_end) =
                parse_time_or_frame(&state.end_buf, state.frame_mode, TimeType::End, timecodes)
            else {
                sync_time_buffers(state, live_ev.start(), live_ev.end(), timecodes);
                if state.dirty_time_field == Some(field) {
                    state.dirty_time_field = None;
                }
                return false;
            };
            let new_start = if let Some(tc) = active_tc {
                let ef = state
                    .end_buf
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .unwrap_or_else(|| tc.time_cs_to_frame(new_end.as_cs(), TimeType::End));
                parsed_frame_bound = Some(ef);
                frame_clamped_start(live_ev.start(), new_end, ef, tc)
            } else {
                let base_start = state
                    .focus_baseline_times
                    .map_or_else(|| live_ev.start(), |(bs, _)| bs);
                base_start.min(new_end)
            };
            if new_end == live_ev.end() && new_start == live_ev.start() {
                sync_time_buffers(state, live_ev.start(), live_ev.end(), timecodes);
                if state.dirty_time_field == Some(field) {
                    state.dirty_time_field = None;
                }
                return false;
            }
            after.set_end(new_end);
            after.set_start(new_start);
            "edit end time"
        }
        TimeFieldKind::Duration => {
            let parsed_end = if state.frame_mode {
                state.dur_buf.trim().parse::<u32>().ok().map(|frames| {
                    duration_frames = Some(frames);
                    if frames == 0 {
                        live_ev.start()
                    } else {
                        let fallback;
                        let tc = if let Some(tc) = timecodes {
                            tc
                        } else {
                            fallback = default_fallback_timecodes();
                            &fallback
                        };
                        let sf = tc.time_cs_to_frame(live_ev.start().as_cs(), TimeType::Start);
                        let target_end_frame = sf.saturating_add(frames - 1);
                        AssTime::from_cs(tc.frame_to_time_cs(target_end_frame, TimeType::End))
                    }
                })
            } else {
                AssTime::parse_ass(state.dur_buf.trim()).map(|dur| {
                    AssTime::from_cs(live_ev.start().as_cs().saturating_add(dur.as_cs()))
                })
            };
            let Some(new_end) = parsed_end else {
                sync_time_buffers(state, live_ev.start(), live_ev.end(), timecodes);
                if state.dirty_time_field == Some(field) {
                    state.dirty_time_field = None;
                }
                return false;
            };
            if new_end == live_ev.end() {
                sync_time_buffers(state, live_ev.start(), live_ev.end(), timecodes);
                if state.dirty_time_field == Some(field) {
                    state.dirty_time_field = None;
                }
                return false;
            }
            after.set_end(new_end);
            "edit duration"
        }
    };

    let (new_start, new_end) = (after.start(), after.end());
    let changed_start = new_start != live_ev.start();
    let changed_end = new_end != live_ev.end();

    let mut targets: Vec<usize> = if active_line_only {
        vec![line_idx]
    } else {
        doc.selection().to_vec()
    };
    targets.push(line_idx);
    targets.sort_unstable();
    targets.dedup();
    let cmd = if targets.len() <= 1 {
        EditCommand::ModifyEventTime(EventTimeChange {
            index: line_idx,
            before_start: live_ev.start(),
            before_end: live_ev.end(),
            after_start: new_start,
            after_end: new_end,
        })
    } else {
        let mut changes = Vec::with_capacity(targets.len());
        let dur_delta = new_end.as_cs().saturating_sub(new_start.as_cs());
        let fallback;
        let frame_tc = if duration_frames.is_some() {
            Some(if let Some(tc) = timecodes {
                tc
            } else {
                fallback = default_fallback_timecodes();
                &fallback
            })
        } else {
            None
        };
        if let Some(ev_sec) = doc.script().events_section() {
            for idx in targets {
                let Some(ev) = ev_sec.get_event(idx) else {
                    continue;
                };
                let before_start = ev.start();
                let before_end = ev.end();
                let (after_start, after_end) = match field {
                    TimeFieldKind::Start => {
                        if idx == line_idx {
                            (new_start, new_end)
                        } else if let (Some(tc), Some(sf)) = (active_tc, parsed_frame_bound) {
                            (new_start, frame_clamped_end(new_start, sf, before_end, tc))
                        } else {
                            (new_start, before_end.max(new_start))
                        }
                    }
                    TimeFieldKind::End => {
                        if idx == line_idx {
                            (new_start, new_end)
                        } else if let (Some(tc), Some(ef)) = (active_tc, parsed_frame_bound) {
                            (frame_clamped_start(before_start, new_end, ef, tc), new_end)
                        } else {
                            (before_start.min(new_end), new_end)
                        }
                    }
                    TimeFieldKind::Duration => {
                        let end_t = if let (Some(frames), Some(tc)) = (duration_frames, frame_tc) {
                            if frames == 0 {
                                before_start
                            } else {
                                let sf = tc.time_cs_to_frame(before_start.as_cs(), TimeType::Start);
                                let target_end_frame = sf.saturating_add(frames - 1);
                                AssTime::from_cs(
                                    tc.frame_to_time_cs(target_end_frame, TimeType::End),
                                )
                            }
                        } else {
                            AssTime::from_cs(before_start.as_cs().saturating_add(dur_delta))
                        };
                        (before_start, end_t)
                    }
                };
                if after_start != before_start || after_end != before_end {
                    changes.push(EventTimeChange {
                        index: idx,
                        before_start,
                        before_end,
                        after_start,
                        after_end,
                    });
                }
            }
        }
        if changes.is_empty() {
            sync_time_buffers(state, live_ev.start(), live_ev.end(), timecodes);
            if state.dirty_time_field == Some(field) {
                state.dirty_time_field = None;
            }
            return false;
        }
        EditCommand::ModifyEventTimes(changes)
    };

    if doc.commit(desc, cmd, CommitType::TIMES).is_ok() {
        state.dirty_time_field = None;
        state.last_committed_time_edit = Some((line_idx, changed_start, changed_end));
        state.cached_event = doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(line_idx))
            .cloned();
        if state.active_line == Some(line_idx) {
            state.cached_event_key = Some((doc.non_text_revision(), line_idx));
            state.cached_doc_rev = Some(doc.revision());
            state.cached_doc_instance_id = Some(doc.instance_id());
        }
        sync_time_buffers(state, new_start, new_end, timecodes);
        true
    } else {
        false
    }
}

/// Flushes deferred time and numeric edits for the previous active line when selection moves
/// away without pressing Enter or Tab (`E-04`).
fn commit_dirty_time_on_line_switch(
    doc: &mut DocumentController,
    state: &mut EditBoxState,
    timecodes: Option<&Timecodes>,
) -> bool {
    let Some(prev_idx) = state.active_line else {
        return false;
    };
    if state
        .cached_doc_instance_id
        .is_some_and(|id| id != doc.instance_id())
    {
        return false;
    }
    if doc.active_line() == Some(prev_idx) {
        return false;
    }
    let Some(prev_ev) = state.cached_event.clone() else {
        return false;
    };
    if doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(prev_idx))
        != Some(&prev_ev)
    {
        return false;
    }

    let mut exp_start = String::new();
    let mut exp_end = String::new();
    let mut exp_dur = String::new();
    format_time_field_typed(
        prev_ev.start(),
        state.frame_mode,
        TimeType::Start,
        timecodes,
        &mut exp_start,
    );
    format_time_field_typed(
        prev_ev.end(),
        state.frame_mode,
        TimeType::End,
        timecodes,
        &mut exp_end,
    );
    format_duration_field(
        prev_ev.start(),
        prev_ev.end(),
        state.frame_mode,
        timecodes,
        &mut exp_dur,
    );

    let kind_opt = match state.dirty_time_field.take() {
        Some(k) => match k {
            TimeFieldKind::Start if state.start_buf != exp_start => Some(k),
            TimeFieldKind::End if state.end_buf != exp_end => Some(k),
            TimeFieldKind::Duration if state.dur_buf != exp_dur => Some(k),
            _ => None,
        },
        None => {
            if state.start_buf != exp_start {
                Some(TimeFieldKind::Start)
            } else if state.end_buf != exp_end {
                Some(TimeFieldKind::End)
            } else if state.dur_buf != exp_dur {
                Some(TimeFieldKind::Duration)
            } else {
                None
            }
        }
    };

    let timed = kind_opt.is_some_and(|kind| {
        commit_single_line_time_field(doc, state, prev_idx, &prev_ev, kind, timecodes)
    });
    let cleared = state.commit_pending_numeric_clears(doc, prev_idx);
    state.focus_baseline_times = None;
    if timed || cleared {
        state.pending_dirty_time_commit_idx = Some(prev_idx);
    }
    timed || cleared
}

/// Which of the three edit-box timing fields is being committed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeFieldKind {
    Start,
    End,
    Duration,
}

#[inline]
const fn is_ass_punctuation(ch: char) -> bool {
    ch.is_ascii_punctuation()
        || matches!(
            ch,
            '—' | '–'
                | '…'
                | '“'
                | '”'
                | '‘'
                | '’'
                | '«'
                | '»'
                | '、'
                | '。'
                | '！'
                | '？'
                | '，'
                | '．'
                | '・'
                | '「'
                | '」'
                | '『'
                | '』'
                | '（'
                | '）'
                | '：'
                | '；'
        )
}

/// Computes the maximum visible character length of any `\N`-separated line plus CPS (0 allocs)
/// while honouring `ignore_whitespace` and `ignore_punctuation`.
#[inline]
fn try_consume_override_block(
    text: &str,
    open_brace: usize,
    drawing_level: &mut u32,
) -> Option<usize> {
    let bytes = text.as_bytes();
    // An unclosed `{` (no later `}`) is plain text in ASS/libass, not an override block.
    bytes
        .get(open_brace + 1..)?
        .iter()
        .position(|&b| b == b'}')?;
    let (next_i, _closed) = ass_core::tags::scan_override_block(text, open_brace + 1, |item| {
        let ass_core::tags::RawOverrideItem::Tag { name, raw_args } = item else {
            return;
        };
        if name == "p" {
            let arg = raw_args.trim();
            if arg.is_empty() {
                *drawing_level = 0;
            } else if let Ok(v) = arg.parse::<i64>() {
                *drawing_level = if v <= 0 {
                    0
                } else {
                    u32::try_from(v).unwrap_or(u32::MAX)
                };
            }
        } else if name == "r" {
            *drawing_level = 0;
        }
    });
    Some(next_i)
}

#[inline]
#[must_use]
pub fn count_visible_chars_and_cps_with_options(
    text: &str,
    dur_cs: u32,
    ignore_whitespace: bool,
    ignore_punctuation: bool,
) -> (usize, u32) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut total_chars = 0usize;
    let mut cur_line_chars = 0usize;
    let mut max_line_chars = 0usize;
    let mut drawing_level = 0u32;
    let mut prev_bs = false;
    while i < len {
        if drawing_level > 0 {
            if bytes[i] == b'{' {
                if let Some(next_i) = try_consume_override_block(text, i, &mut drawing_level) {
                    i = next_i;
                    continue;
                }
                break;
            }
            if let Some(rel) = bytes[i..].iter().position(|&b| b == b'{') {
                i += rel;
            } else {
                break;
            }
            continue;
        }
        let ch = if bytes[i] < 0x80 {
            let c = bytes[i] as char;
            i += 1;
            c
        } else {
            let Some(c) = text[i..].chars().next() else {
                break;
            };
            i += c.len_utf8();
            c
        };
        if prev_bs {
            prev_bs = false;
            if matches!(ch, 'N' | 'n') {
                max_line_chars = max_line_chars.max(cur_line_chars);
                cur_line_chars = 0;
                continue;
            }
            if ch == 'h' {
                if !ignore_whitespace {
                    cur_line_chars += 1;
                    total_chars += 1;
                }
                continue;
            }
            if !ignore_punctuation {
                cur_line_chars += 1;
                total_chars += 1;
            }
        }
        if ch == '{'
            && let Some(next_i) = try_consume_override_block(text, i - 1, &mut drawing_level)
        {
            i = next_i;
            continue;
        }
        if ch == '\\' {
            prev_bs = true;
            continue;
        }
        let skip_ws = ignore_whitespace && ch.is_whitespace();
        let skip_punct = ignore_punctuation && is_ass_punctuation(ch);
        if !skip_ws && !skip_punct {
            cur_line_chars += 1;
            total_chars += 1;
        }
    }
    if prev_bs && !ignore_punctuation {
        cur_line_chars += 1;
        total_chars += 1;
    }
    max_line_chars = max_line_chars.max(cur_line_chars);
    let c32 = u32::try_from(total_chars).unwrap_or(u32::MAX);
    let cps = c32
        .saturating_mul(100)
        .saturating_add(dur_cs / 2)
        .checked_div(dur_cs)
        .unwrap_or(0);
    (max_line_chars, cps)
}

/// Computes the maximum visible character length of any `\N`-separated line (Aegisub edit-box
/// counter) plus CPS (0 allocations).
#[inline]
#[must_use]
pub fn count_visible_chars_and_cps(text: &str, dur_cs: u32) -> (usize, u32) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut total_chars = 0usize;
    let mut cur_line_chars = 0usize;
    let mut max_line_chars = 0usize;
    let mut drawing_level = 0u32;
    let mut prev_bs = false;
    while i < len {
        if drawing_level > 0 {
            if bytes[i] == b'{' {
                if let Some(next_i) = try_consume_override_block(text, i, &mut drawing_level) {
                    i = next_i;
                    continue;
                }
                break;
            }
            if let Some(rel) = bytes[i..].iter().position(|&b| b == b'{') {
                i += rel;
            } else {
                break;
            }
            continue;
        }
        let ch = if bytes[i] < 0x80 {
            let c = bytes[i] as char;
            i += 1;
            c
        } else {
            let Some(c) = text[i..].chars().next() else {
                break;
            };
            i += c.len_utf8();
            c
        };
        if prev_bs {
            prev_bs = false;
            if matches!(ch, 'N' | 'n') {
                max_line_chars = max_line_chars.max(cur_line_chars);
                cur_line_chars = 0;
                continue;
            }
            if ch == 'h' {
                cur_line_chars += 1;
                continue;
            }
            // Literal `\` (not followed by N/n/h) is visible and non-whitespace.
            cur_line_chars += 1;
            total_chars += 1;
        }
        if ch == '{'
            && let Some(next_i) = try_consume_override_block(text, i - 1, &mut drawing_level)
        {
            i = next_i;
            continue;
        }
        if ch == '\\' {
            prev_bs = true;
            continue;
        }
        cur_line_chars += 1;
        if !ch.is_whitespace() {
            total_chars += 1;
        }
    }
    if prev_bs {
        cur_line_chars += 1;
        total_chars += 1;
    }
    max_line_chars = max_line_chars.max(cur_line_chars);
    let c32 = u32::try_from(total_chars).unwrap_or(u32::MAX);
    let cps = c32
        .saturating_mul(100)
        .saturating_add(dur_cs / 2)
        .checked_div(dur_cs)
        .unwrap_or(0);
    (max_line_chars, cps)
}

/// Static ASS override-tag syntax & parameter call-tip lookup table (longest names first to
/// prevent short prefixes like `\b` or `\c` masking `\blur` or `\clip`).
const ASS_CALL_TIPS: &[(&str, &str, &str, &str)] = &[
    (
        "iclip",
        r"\iclip(x1,y1,x2,y2) | \iclip([scale,]drawing)",
        "editbox-calltip-iclip",
        "Inverse clip region",
    ),
    (
        "xbord",
        r"\xbord<width>",
        "editbox-calltip-xbord",
        "Horizontal border width",
    ),
    (
        "ybord",
        r"\ybord<height>",
        "editbox-calltip-ybord",
        "Vertical border height",
    ),
    (
        "xshad",
        r"\xshad<depth>",
        "editbox-calltip-xshad",
        "Horizontal shadow offset",
    ),
    (
        "yshad",
        r"\yshad<depth>",
        "editbox-calltip-yshad",
        "Vertical shadow offset",
    ),
    (
        "alpha",
        r"\alpha&HAA&",
        "editbox-calltip-alpha",
        "Overall alpha transparency (hex 00..FF)",
    ),
    (
        "move",
        r"\move(x1,y1,x2,y2[,t1,t2])",
        "editbox-calltip-move",
        "Interpolated movement across timestamps",
    ),
    (
        "fade",
        r"\fade(a1,a2,a3,t1,t2,t3,t4)",
        "editbox-calltip-fade",
        "Complex 3-alpha / 4-time fade",
    ),
    (
        "clip",
        r"\clip(x1,y1,x2,y2) | \clip([scale,]drawing)",
        "editbox-calltip-clip",
        "Clip region",
    ),
    (
        "blur",
        r"\blur<strength>",
        "editbox-calltip-blur",
        "Gaussian edge blur strength",
    ),
    (
        "bord",
        r"\bord<width>",
        "editbox-calltip-bord",
        "Uniform border width",
    ),
    (
        "shad",
        r"\shad<depth>",
        "editbox-calltip-shad",
        "Uniform shadow depth",
    ),
    (
        "fscx",
        r"\fscx<percent>",
        "editbox-calltip-fscx",
        "Horizontal font scale (%)",
    ),
    (
        "fscy",
        r"\fscy<percent>",
        "editbox-calltip-fscy",
        "Vertical font scale (%)",
    ),
    (
        "pos",
        r"\pos(x,y)",
        "editbox-calltip-pos",
        "Fixed screen position",
    ),
    (
        "org",
        r"\org(x,y)",
        "editbox-calltip-org",
        "Rotation origin point",
    ),
    (
        "fad",
        r"\fad(fadein_ms,fadeout_ms)",
        "editbox-calltip-fad",
        "Simple fade-in / fade-out",
    ),
    (
        "fsp",
        r"\fsp<pixels>",
        "editbox-calltip-fsp",
        "Letter spacing (tracking)",
    ),
    (
        "frz",
        r"\frz<degrees>",
        "editbox-calltip-frz",
        "Z-axis rotation angle",
    ),
    (
        "frx",
        r"\frx<degrees>",
        "editbox-calltip-frx",
        "X-axis 3D tilt angle",
    ),
    (
        "fry",
        r"\fry<degrees>",
        "editbox-calltip-fry",
        "Y-axis 3D tilt angle",
    ),
    (
        "fax",
        r"\fax<factor>",
        "editbox-calltip-fax",
        "Horizontal shear",
    ),
    (
        "fay",
        r"\fay<factor>",
        "editbox-calltip-fay",
        "Vertical shear",
    ),
    (
        "pbo",
        r"\pbo<y>",
        "editbox-calltip-pbo",
        "Vector drawing baseline offset",
    ),
    (
        "be",
        r"\be<strength>",
        "editbox-calltip-be",
        "Box blur edges (integer/strength)",
    ),
    (
        "fn",
        r"\fn<font name>",
        "editbox-calltip-fn",
        "Font family name override",
    ),
    (
        "fs",
        r"\fs<size>",
        "editbox-calltip-fs",
        "Font size override",
    ),
    (
        "an",
        r"\an<1..9>",
        "editbox-calltip-an",
        "Numpad alignment (1=BL .. 5=MC .. 9=TR)",
    ),
    (
        "1c",
        r"\1c&HBBGGRR&",
        "editbox-calltip-1c",
        "Primary fill colour",
    ),
    (
        "2c",
        r"\2c&HBBGGRR&",
        "editbox-calltip-2c",
        "Secondary fill colour (karaoke)",
    ),
    (
        "3c",
        r"\3c&HBBGGRR&",
        "editbox-calltip-3c",
        "Border / outline colour",
    ),
    ("4c", r"\4c&HBBGGRR&", "editbox-calltip-4c", "Shadow colour"),
    (
        "1a",
        r"\1a&HAA&",
        "editbox-calltip-1a",
        "Primary alpha transparency",
    ),
    (
        "2a",
        r"\2a&HAA&",
        "editbox-calltip-2a",
        "Secondary alpha transparency",
    ),
    (
        "3a",
        r"\3a&HAA&",
        "editbox-calltip-3a",
        "Border alpha transparency",
    ),
    (
        "4a",
        r"\4a&HAA&",
        "editbox-calltip-4a",
        "Shadow alpha transparency",
    ),
    (
        "kf",
        r"\kf<cs>",
        "editbox-calltip-kf",
        "Continuous wipe karaoke duration (cs)",
    ),
    (
        "ko",
        r"\ko<cs>",
        "editbox-calltip-ko",
        "Outline-reveal karaoke duration (cs)",
    ),
    (
        "a",
        r"\a<alignment>",
        "editbox-calltip-a",
        "Legacy SSA alignment (1..11)",
    ),
    (
        "c",
        r"\c&HBBGGRR&",
        "editbox-calltip-c",
        "Primary colour shorthand (\\1c)",
    ),
    (
        "t",
        r"\t([t1,t2,][accel,]tags)",
        "editbox-calltip-t",
        "Animated tag transition",
    ),
    (
        "k",
        r"\k<cs>",
        "editbox-calltip-k",
        "Step-fill karaoke duration (cs)",
    ),
    (
        "K",
        r"\K<cs>",
        "editbox-calltip-k-cap",
        "Continuous wipe karaoke duration (cs)",
    ),
    (
        "r",
        r"\r[style]",
        "editbox-calltip-r",
        "Reset overrides to line/named style",
    ),
    (
        "p",
        r"\p<scale>",
        "editbox-calltip-p",
        "Vector drawing mode (0=off, 1..=scale)",
    ),
    (
        "q",
        r"\q<0..3>",
        "editbox-calltip-q",
        "Line wrap mode (0=smart, 1=EOL, 2=none, 3=lower)",
    ),
    (
        "b",
        r"\b<0|1|weight>",
        "editbox-calltip-b",
        "Bold weight override",
    ),
    ("i", r"\i<0|1>", "editbox-calltip-i", "Italic override"),
    ("u", r"\u<0|1>", "editbox-calltip-u", "Underline override"),
    ("s", r"\s<0|1>", "editbox-calltip-s", "Strikeout override"),
];

fn lookup_ass_call_tip_entry(
    text: &str,
    caret_byte: usize,
) -> Option<(&'static str, &'static str, &'static str)> {
    let mut pos = caret_byte.min(text.len());
    while pos > 0 && !text.is_char_boundary(pos) {
        pos -= 1;
    }
    let prefix = &text[..pos];
    let open = prefix.rfind('{')?;
    if prefix[open + 1..].contains('}') {
        return None;
    }
    let block_prefix = &prefix[open + 1..];
    let bs_rel = block_prefix.rfind('\\')?;
    let tag_start = open + 1 + bs_rel + 1;
    // Scan from tag_start forward (extending past caret inside tag name) up to '}' or '\\'.
    let tail = &text[tag_start..];
    let tok_end = tail
        .bytes()
        .position(|b| matches!(b, b'\\' | b'}' | b'('))
        .unwrap_or(tail.len());
    let tok = &tail.as_bytes()[..tok_end];
    for &(name, syntax, key, desc) in ASS_CALL_TIPS {
        if let Some(after) = tail.strip_prefix(name) {
            if name == "r" && edit_box_ops::is_vsfiltermod_rnd(tok) {
                continue;
            }
            if name == "fn" || name == "r" {
                return Some((syntax, key, desc));
            }
            let next_byte = after.as_bytes().first().copied();
            if next_byte.is_none_or(|b| !b.is_ascii_alphabetic()) {
                return Some((syntax, key, desc));
            }
        }
    }
    None
}

/// Looks up `(tag_syntax, description)` if `caret_byte` inside `text` is inside an `{...\tag...}`
/// override block (zero allocations).
#[must_use]
pub fn lookup_ass_call_tip(text: &str, caret_byte: usize) -> Option<(&'static str, &'static str)> {
    let (syntax, _key, desc) = lookup_ass_call_tip_entry(text, caret_byte)?;
    Some((syntax, desc))
}

/// Localized variant of [`lookup_ass_call_tip`] resolving the description via `catalog`.
#[must_use]
pub fn lookup_ass_call_tip_localized<'a>(
    text: &str,
    caret_byte: usize,
    catalog: &'a Catalog,
) -> Option<(&'static str, &'a str)> {
    let (syntax, key, fallback) = lookup_ass_call_tip_entry(text, caret_byte)?;
    let desc = catalog.get(key).unwrap_or(fallback);
    Some((syntax, desc))
}

#[inline]
fn square_num_box_width(text: &str, side: f32) -> f32 {
    let digits = text.trim().chars().count();
    if digits >= 3 {
        #[allow(clippy::cast_precision_loss)]
        {
            side + ((digits - 2) as f32) * 7.5
        }
    } else {
        side
    }
}

/// Parses an ASS `&HAABBGGRR` or `&HBBGGRR` colour string into an opaque [`Color32`].
#[must_use]
pub fn parse_ass_colour_rgb(raw: &str) -> Option<Color32> {
    let trimmed = raw.trim().trim_end_matches('&');
    let hex = trimmed
        .strip_prefix("&H")
        .or_else(|| trimmed.strip_prefix("&h"))
        .unwrap_or(trimmed);
    let val = u32::from_str_radix(hex, 16).ok()?;
    let [r, g, b, _] = val.to_le_bytes();
    Some(Color32::from_rgb(r, g, b))
}

/// Paints a classic Aegisub `"AB"` colour-picker button: bold `"AB"` in the active style's actual
#[inline]
fn wcag_relative_luminance(col: Color32) -> f32 {
    #[inline]
    fn lin(c: u8) -> f32 {
        let u = f32::from(c) / 255.0;
        if u <= 0.04045 {
            u / 12.92
        } else {
            ((u + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * lin(col.r()) + 0.7152 * lin(col.g()) + 0.0722 * lin(col.b())
}

#[inline]
fn wcag_contrast_ratio(l1: f32, l2: f32) -> f32 {
    (l1.max(l2) + 0.05) / (l1.min(l2) + 0.05)
}

/// Picks whichever contrast ink (`DARK_INK` or `LIGHT_INK`, stepping to pure black/white only if
/// neither reaches WCAG AA `4.5:1`) maximizes WCAG 2.1 relative-luminance contrast against `fill`.
#[inline]
fn contrast_ink_for_fill(fill: Color32) -> Color32 {
    const DARK_INK: Color32 = Color32::from_rgb(24, 28, 34);
    const LIGHT_INK: Color32 = Color32::from_rgb(236, 238, 242);
    let l_fill = wcag_relative_luminance(fill);
    let r_dark = wcag_contrast_ratio(wcag_relative_luminance(DARK_INK), l_fill);
    let r_light = wcag_contrast_ratio(wcag_relative_luminance(LIGHT_INK), l_fill);
    if r_dark >= r_light {
        if r_dark >= 4.5 {
            DARK_INK
        } else {
            Color32::BLACK
        }
    } else if r_light >= 4.5 {
        LIGHT_INK
    } else {
        Color32::WHITE
    }
}

/// Paints a small `"AB"` button filled with its active ASS colour swatch (`#E7`) and
/// high-contrast `"AB"` text ink in both Light and Dark themes.
fn paint_ab_colour_button(
    ui: &mut Ui,
    swatch_color: Color32,
    cached: &mut Option<CachedAbGalley>,
    generation: u64,
    pal: &Palette,
    tooltip: &str,
    (a11y_enabled, side_len): (bool, f32),
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(side_len), Sense::click());
    if a11y_enabled {
        a11y::emit_button(ui.ctx(), resp.id, tooltip, rect);
    }
    let ink = contrast_ink_for_fill(swatch_color);
    let galley = match cached {
        Some(entry) if entry.generation == generation && entry.color == ink => {
            Arc::clone(&entry.galley)
        }
        slot => {
            let g = ui
                .fonts_mut(|f| f.layout_no_wrap("AB".to_owned(), FontId::proportional(10.5), ink));
            *slot = Some(CachedAbGalley {
                color: ink,
                generation,
                galley: Arc::clone(&g),
            });
            g
        }
    };
    let p = ui.painter();
    p.rect_filled(rect, 2.0, swatch_color);
    let border_stroke = if resp.hovered() {
        Stroke::new(1.5, rgba(pal.focus_ring))
    } else {
        Stroke::new(1.0, rgba(pal.border))
    };
    p.rect_stroke(rect, 2.0, border_stroke, egui::StrokeKind::Inside);
    let sw_lum = (u32::from(swatch_color.r()) * 299
        + u32::from(swatch_color.g()) * 587
        + u32::from(swatch_color.b()) * 114)
        / 1000;
    let pal_bg = rgba(pal.grid_bg);
    let bg_lum =
        (u32::from(pal_bg.r()) * 299 + u32::from(pal_bg.g()) * 587 + u32::from(pal_bg.b()) * 114)
            / 1000;
    if bg_lum > 128 && sw_lum > 140 {
        // Bright swatches on light themes get a crisp bottom dark contrast accent (`BUG-S2-2`).
        let pad_rect = Rect::from_min_max(
            Pos2::new(rect.min.x + 2.0, rect.max.y - 3.5),
            Pos2::new(rect.max.x - 2.0, rect.max.y - 1.5),
        );
        p.rect_filled(pad_rect, 1.0, Color32::from_rgb(24, 28, 34));
    } else if bg_lum <= 128 && sw_lum < 130 {
        // Dark swatches on dark themes get a crisp bottom light contrast accent (`BUG-S1-2`).
        let pad_rect = Rect::from_min_max(
            Pos2::new(rect.min.x + 2.0, rect.max.y - 3.5),
            Pos2::new(rect.max.x - 2.0, rect.max.y - 1.5),
        );
        p.rect_filled(pad_rect, 1.0, Color32::from_rgb(236, 238, 242));
    }
    let gsize = galley.size();
    p.galley(
        Pos2::new(
            rect.center().x - gsize.x * 0.5,
            rect.center().y - gsize.y * 0.5 - 0.5,
        ),
        galley,
        ink,
    );
    resp.on_hover_text(tooltip).clicked()
}

/// Paints a vector green checkmark commit button (avoids Unicode `"✓"` glyph lookup).
fn paint_commit_check_button(
    ui: &mut Ui,
    pal: &Palette,
    a11y_enabled: bool,
    catalog: &Catalog,
    side_len: f32,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(side_len), Sense::click());
    if a11y_enabled {
        a11y::emit_button(
            ui.ctx(),
            resp.id,
            catalog
                .get("editbox-commit-a11y")
                .unwrap_or("Commit changes"),
            rect,
        );
    }
    let p = ui.painter();
    let bg = if resp.hovered() {
        rgba(pal.hover)
    } else {
        rgba(pal.toolbar_bg)
    };
    p.rect_filled(rect, 2.0, bg);
    p.rect_stroke(
        rect,
        2.0,
        Stroke::new(1.0, rgba(pal.border)),
        egui::StrokeKind::Inside,
    );
    let c = rect.center();
    let st = Stroke::new(1.8, rgba(pal.grid_cps_ok));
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
    resp.on_hover_text(
        catalog
            .get("editbox-commit-tip")
            .unwrap_or("Commit changes and move to next line (Enter)"),
    )
    .clicked()
}

pub(crate) fn paint_spin_arrow_btn(
    ui: &Ui,
    rect: egui::Rect,
    hovered: bool,
    up: bool,
    pal: &Palette,
) {
    let p = ui.painter();
    let arrow_st = Stroke::new(1.2, rgba(pal.text_primary));
    p.rect_filled(
        rect,
        1.0,
        if hovered {
            rgba(pal.hover)
        } else {
            rgba(pal.toolbar_bg)
        },
    );
    p.rect_stroke(
        rect,
        1.0,
        Stroke::new(0.8, rgba(pal.border)),
        egui::StrokeKind::Inside,
    );
    let c = rect.center();
    let tip = if up { -1.5 } else { 1.5 };
    let base = -tip * 0.8;
    p.line_segment(
        [Pos2::new(c.x - 2.5, c.y + base), Pos2::new(c.x, c.y + tip)],
        arrow_st,
    );
    p.line_segment(
        [Pos2::new(c.x, c.y + tip), Pos2::new(c.x + 2.5, c.y + base)],
        arrow_st,
    );
}

fn parse_sanitized_nonneg_digits(buf: &mut String) -> i32 {
    if buf.bytes().any(|b| !b.is_ascii_digit()) {
        buf.retain(|c| c.is_ascii_digit());
    }
    if buf.len() > 4 {
        buf.truncate(4);
    }
    if buf.is_empty() {
        0
    } else {
        buf.parse::<i32>().unwrap_or(0).clamp(0, 9999)
    }
}

// Keep each field's undo key and setter paired for both live typing and deferred clears.
// Setters invalidate the original ASS line, so don't call them for unchanged values.
type NumericField = (&'static str, fn(&mut AssEvent, i32));
const LAYER: NumericField = ("change layer", |row, value| {
    if row.layer() != value {
        row.set_layer(value);
    }
});
const MARGIN_L: NumericField = ("change margin L", |row, value| {
    if row.margin_l() != value {
        row.set_margin_l(value);
    }
});
const MARGIN_R: NumericField = ("change margin R", |row, value| {
    if row.margin_r() != value {
        row.set_margin_r(value);
    }
});
const MARGIN_V: NumericField = ("change margin V", |row, value| {
    if row.margin_v() != value {
        row.set_margin_v(value);
    }
});

const fn pending_zero(buf: &str, edited: bool) -> bool {
    edited && buf.trim_ascii().is_empty()
}

#[derive(Debug, Clone, Copy, Default)]
struct NumericBoxEvent {
    commit: Option<i32>,
    gained_focus: bool,
    coalesce: bool,
    break_coalescing: bool,
}

#[allow(clippy::too_many_arguments)]
fn handle_zero_box_focus_and_restore(
    ui: &Ui,
    resp: &egui::Response,
    buf: &mut String,
    prev_val: i32,
    is_multi_sel: bool,
    enter_pressed: bool,
    edited_since_focus: &mut bool,
    ev: &mut NumericBoxEvent,
) {
    ev.gained_focus = resp.gained_focus();
    if ev.gained_focus && !resp.changed() {
        *edited_since_focus = false;
        if buf.trim() == "0" {
            buf.clear();
            if let Some(mut te_state) = egui::text_edit::TextEditState::load(ui.ctx(), resp.id) {
                te_state
                    .cursor
                    .set_char_range(Some(CCursorRange::one(CCursor::new(0))));
                te_state.store(ui.ctx(), resp.id);
            }
            ui.ctx().request_repaint();
        }
    }
    let commit_trigger = resp.lost_focus() || (resp.has_focus() && enter_pressed);
    if commit_trigger {
        if buf.is_empty() {
            buf.push('0');
            if *edited_since_focus && (prev_val != 0 || is_multi_sel) {
                ev.commit = Some(0);
                ev.coalesce = true;
            }
        }
        *edited_since_focus = false;
        ev.break_coalescing = true;
    }
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn is_destructive_emacs_ctrl_key(ev: &egui::Event) -> bool {
    matches!(
        ev,
        egui::Event::Key {
            key: Key::U | Key::H | Key::K | Key::W,
            modifiers,
            ..
        } if modifiers.ctrl && !modifiers.alt
    )
}

/// Temporarily hides Emacs/readline `Ctrl+{U,H,K,W}` keys from `egui::TextEdit` so they never
/// wipe selected text (`#N1`), restoring them immediately afterward so global shortcuts still see them.
fn with_safe_textedit_events<R>(ui: &mut Ui, f: impl FnOnce(&mut Ui) -> R) -> R {
    if !ui.input(|i| i.events.iter().any(is_destructive_emacs_ctrl_key)) {
        return f(ui);
    }
    let mut stashed: Vec<(usize, egui::Event)> = Vec::new();
    ui.input_mut(|i| {
        let mut idx = 0usize;
        let mut keep = 0usize;
        let total = i.events.len();
        while idx < total {
            if is_destructive_emacs_ctrl_key(&i.events[idx]) {
                let ev = std::mem::replace(&mut i.events[idx], egui::Event::WindowFocused(false));
                stashed.push((idx, ev));
            } else {
                if keep != idx {
                    i.events.swap(keep, idx);
                }
                keep += 1;
            }
            idx += 1;
        }
        i.events.truncate(keep);
    });
    let out = f(ui);
    ui.input_mut(|i| {
        for (orig_idx, ev) in stashed {
            let pos = orig_idx.min(i.events.len());
            i.events.insert(pos, ev);
        }
    });
    out
}

#[allow(clippy::too_many_arguments)]
fn show_margin_text_input(
    ui: &mut Ui,
    buf: &mut String,
    id_salt: (&str, u8),
    label: &str,
    prev_val: i32,
    is_multi_sel: bool,
    edited_since_focus: &mut bool,
    bar_h: f32,
    enter_pressed: bool,
    a11y_enabled: bool,
) -> NumericBoxEvent {
    let box_w = square_num_box_width(buf, bar_h);
    let font_sz = (bar_h - 8.5).clamp(10.0, 12.5);
    let resp = with_safe_textedit_events(ui, |ui| {
        ui.add_sized(
            Vec2::new(box_w, bar_h),
            TextEdit::singleline(buf)
                .desired_width(box_w)
                .min_size(Vec2::new(box_w, bar_h))
                .font(FontId::proportional(font_sz))
                .align(egui::Align2::CENTER_CENTER)
                .margin(egui::Margin::symmetric(1, 1))
                .id_salt(id_salt),
        )
    })
    .on_hover_text(label);
    if a11y_enabled {
        a11y::set_label_and_value(ui.ctx(), resp.id, label, buf.as_str());
    }
    let mut ev = NumericBoxEvent::default();
    if resp.changed() {
        *edited_since_focus = true;
        if !buf.is_empty() {
            let v = parse_sanitized_nonneg_digits(buf);
            if v != prev_val || is_multi_sel {
                ev.commit = Some(v);
                ev.coalesce = true;
            }
        }
    }
    handle_zero_box_focus_and_restore(
        ui,
        &resp,
        buf,
        prev_val,
        is_multi_sel,
        enter_pressed,
        edited_since_focus,
        &mut ev,
    );
    ev
}

/// Paints a text-backed Layer spin box with exact-square numeric input + compact up/down arrows.
#[allow(clippy::too_many_arguments)]
fn layer_spin_box(
    ui: &mut Ui,
    buf: &mut String,
    id_salt: (&str, u8),
    prev_val: i32,
    is_multi_sel: bool,
    edited_since_focus: &mut bool,
    enter_pressed: bool,
    bar_h: f32,
    pal: &Palette,
    a11y_enabled: bool,
    catalog: &Catalog,
) -> NumericBoxEvent {
    let mut ev = NumericBoxEvent::default();
    let layer_lbl = catalog.get("editbox-layer").unwrap_or("Layer");
    let box_w = square_num_box_width(buf, bar_h);
    let font_sz = (bar_h - 8.5).clamp(10.0, 12.5);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 1.0;
        let text_resp = with_safe_textedit_events(ui, |ui| {
            ui.add_sized(
                Vec2::new(box_w, bar_h),
                TextEdit::singleline(buf)
                    .desired_width(box_w)
                    .min_size(Vec2::new(box_w, bar_h))
                    .font(FontId::proportional(font_sz))
                    .align(egui::Align2::CENTER_CENTER)
                    .margin(egui::Margin::symmetric(1, 1))
                    .id_salt(id_salt),
            )
        })
        .on_hover_text(layer_lbl);
        if a11y_enabled {
            a11y::set_label_and_value(ui.ctx(), text_resp.id, layer_lbl, buf.as_str());
        }
        if text_resp.changed() {
            *edited_since_focus = true;
            if !buf.is_empty() {
                let v = parse_sanitized_nonneg_digits(buf);
                if v != prev_val || is_multi_sel {
                    ev.commit = Some(v);
                    ev.coalesce = true;
                }
            }
        }
        handle_zero_box_focus_and_restore(
            ui,
            &text_resp,
            buf,
            prev_val,
            is_multi_sel,
            enter_pressed,
            edited_since_focus,
            &mut ev,
        );
        let arrow_h = (bar_h * 0.5).floor().clamp(8.0, 14.0);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let (up_r, up_resp) = ui.allocate_exact_size(Vec2::new(11.0, arrow_h), Sense::click());
            let (dn_r, dn_resp) = ui.allocate_exact_size(Vec2::new(11.0, arrow_h), Sense::click());
            if a11y_enabled {
                a11y::emit_button(
                    ui.ctx(),
                    up_resp.id,
                    catalog
                        .get("editbox-layer-inc-a11y")
                        .unwrap_or("Increment Layer"),
                    up_r,
                );
                a11y::emit_button(
                    ui.ctx(),
                    dn_resp.id,
                    catalog
                        .get("editbox-layer-dec-a11y")
                        .unwrap_or("Decrement Layer"),
                    dn_r,
                );
            }
            paint_spin_arrow_btn(ui, up_r, up_resp.hovered(), true, pal);
            paint_spin_arrow_btn(ui, dn_r, dn_resp.hovered(), false, pal);
            if up_resp.clicked() {
                let base = if buf.is_empty() {
                    prev_val.clamp(0, 9999)
                } else {
                    parse_sanitized_nonneg_digits(buf)
                };
                let next = (base.saturating_add(1)).min(9999);
                sync_numeric_buf(buf, next);
                *edited_since_focus = false;
                ev.break_coalescing = true;
                if next != prev_val || is_multi_sel {
                    ev.commit = Some(next);
                    ev.coalesce = false;
                }
            }
            if dn_resp.clicked() {
                let base = if buf.is_empty() {
                    prev_val.clamp(0, 9999)
                } else {
                    parse_sanitized_nonneg_digits(buf)
                };
                let next = (base.saturating_sub(1)).max(0);
                sync_numeric_buf(buf, next);
                *edited_since_focus = false;
                ev.break_coalescing = true;
                if next != prev_val || is_multi_sel {
                    ev.commit = Some(next);
                    ev.coalesce = false;
                }
            }
        });
    });
    ev
}

fn apply_numeric_box_event(
    doc: &mut DocumentController,
    state: &mut EditBoxState,
    line_idx: usize,
    (desc, mutate): NumericField,
    ev: NumericBoxEvent,
) -> bool {
    if ev.gained_focus {
        doc.break_coalescing();
    }
    let mut changed = false;
    if ev.coalesce {
        if let Some(val) = ev.commit {
            commit_field_coalesced_and_refresh_state(doc, state, line_idx, desc, |row| {
                mutate(row, val);
            });
            changed = true;
        }
        if ev.break_coalescing {
            doc.break_coalescing();
        }
    } else {
        if ev.break_coalescing {
            doc.break_coalescing();
        }
        if let Some(val) = ev.commit {
            commit_field_and_refresh_state(doc, state, line_idx, desc, |row| {
                mutate(row, val);
            });
            changed = true;
        }
    }
    changed
}

impl ComboSuggestionCache {
    fn refresh_if_needed(
        &mut self,
        script: &ScriptFile,
        doc_instance_id: u64,
        non_text_rev: u64,
        is_actor: bool,
    ) {
        if !self.valid
            || self.doc_instance_id != doc_instance_id
            || self.non_text_rev != non_text_rev
        {
            use std::collections::HashMap;
            let mut counts: HashMap<&str, usize> = HashMap::new();
            for ev in script.events() {
                let val = if is_actor { ev.name() } else { ev.effect() };
                if !val.is_empty() {
                    *counts.entry(val).or_insert(0) += 1;
                }
            }
            self.entries.clear();
            self.entries.reserve(counts.len());
            for (name, freq) in counts {
                self.entries
                    .push((name.to_owned(), name.to_lowercase(), freq));
            }
            self.entries
                .sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));

            self.sorted_names.clear();
            self.sorted_names.reserve(self.entries.len());
            let mut alpha_refs: Vec<(&str, &str)> = self
                .entries
                .iter()
                .map(|(n, l, _)| (n.as_str(), l.as_str()))
                .collect();
            alpha_refs.sort_by(|a, b| a.1.cmp(b.1).then_with(|| a.0.cmp(b.0)));
            for (name, _) in alpha_refs {
                self.sorted_names.push(name.to_owned());
            }

            self.doc_instance_id = doc_instance_id;
            self.non_text_rev = non_text_rev;
            self.valid = true;
            #[cfg(test)]
            {
                self.last_query_valid = false;
            }
        }
    }

    fn all_sorted<'a>(
        &'a mut self,
        script: &ScriptFile,
        doc_instance_id: u64,
        non_text_rev: u64,
        is_actor: bool,
    ) -> &'a [String] {
        self.refresh_if_needed(script, doc_instance_id, non_text_rev, is_actor);
        &self.sorted_names
    }

    #[cfg(test)]
    fn suggestions<'a>(
        &'a mut self,
        script: &ScriptFile,
        doc_instance_id: u64,
        non_text_rev: u64,
        is_actor: bool,
        query: &str,
        limit: usize,
    ) -> &'a [String] {
        self.refresh_if_needed(script, doc_instance_id, non_text_rev, is_actor);
        if !self.last_query_valid || self.last_query != query {
            self.last_query.clear();
            self.last_query.push_str(query);
            self.last_query_valid = true;
            self.query_lower_buf.clear();
            if query.is_ascii() {
                self.query_lower_buf.push_str(query);
                self.query_lower_buf.make_ascii_lowercase();
            } else {
                for ch in query.chars() {
                    for lc in ch.to_lowercase() {
                        self.query_lower_buf.push(lc);
                    }
                }
            }
            let needle = self.query_lower_buf.trim();
            self.filtered.clear();
            if needle.is_empty() {
                for (name, _, _) in self.entries.iter().take(limit) {
                    self.filtered.push(name.clone());
                }
            } else {
                for (name, lower, _) in &self.entries {
                    if self.filtered.len() >= limit {
                        break;
                    }
                    if lower.starts_with(needle) {
                        self.filtered.push(name.clone());
                    }
                }
                if self.filtered.len() < limit {
                    for (name, lower, _) in &self.entries {
                        if self.filtered.len() >= limit {
                            break;
                        }
                        if !lower.starts_with(needle) && lower.contains(needle) {
                            self.filtered.push(name.clone());
                        }
                    }
                }
            }
        }
        &self.filtered
    }
}

/// Renders an editable combo (`TextEdit` + compact dropdown arrow whose suggestions are cached
/// by `non_text_revision`, avoiding 200k-line script scans & `to_lowercase()` allocations per frame).
/// Returns `(changed, gained_focus, break_coalescing)` so typing bursts coalesce cleanly into one undo step.
#[allow(clippy::too_many_arguments)]
fn editable_combo(
    ui: &mut Ui,
    id_salt: (&str, u8),
    buf: &mut String,
    hint: &str,
    none_label: &str,
    width: f32,
    bar_h: f32,
    script: &ScriptFile,
    doc_instance_id: u64,
    non_text_rev: u64,
    is_actor: bool,
    cache: &mut ComboSuggestionCache,
    a11y_enabled: bool,
) -> (bool, bool, bool) {
    let mut changed = false;
    let mut gained_focus = false;
    let mut break_coalescing = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        let resp = with_safe_textedit_events(ui, |ui| {
            ui.add_sized(
                Vec2::new(width, bar_h),
                TextEdit::singleline(buf)
                    .desired_width(width)
                    .min_size(Vec2::new(width, bar_h))
                    .align(egui::Align2::LEFT_CENTER)
                    .hint_text(hint)
                    .id_salt(id_salt),
            )
        });
        if a11y_enabled {
            a11y::set_label_and_value(ui.ctx(), resp.id, hint, buf.as_str());
        }
        gained_focus = resp.gained_focus();
        if resp.changed() {
            changed = true;
        }
        if resp.lost_focus() {
            break_coalescing = true;
        }
        egui::ComboBox::from_id_salt((id_salt, "dd"))
            .width(14.0)
            .selected_text("")
            .show_ui(ui, |ui| {
                let suggestions = cache.all_sorted(script, doc_instance_id, non_text_rev, is_actor);
                if suggestions.is_empty() {
                    ui.weak(none_label);
                } else {
                    for s in suggestions {
                        if ui.selectable_label(buf == s, s).clicked() {
                            buf.clone_from(s);
                            changed = true;
                            break_coalescing = true;
                        }
                    }
                }
            });
    });
    (changed, gained_focus, break_coalescing)
}

/// Commits a field mutation across all currently selected events (or `fallback_line` if
/// selection is empty) as a single undoable command (`ModifyEvent` or `Batch`).
fn commit_field_for_selection(
    doc: &mut DocumentController,
    fallback_line: usize,
    desc: &str,
    mutate: impl FnMut(&mut AssEvent),
) {
    commit_field_for_selection_impl(doc, fallback_line, desc, false, mutate);
}

/// Returns whether the field was accepted (including a no-op). A failed
/// commit must not consume a pending clear.
fn commit_field_for_selection_impl(
    doc: &mut DocumentController,
    fallback_line: usize,
    desc: &str,
    coalesce: bool,
    mut mutate: impl FnMut(&mut AssEvent),
) -> bool {
    // A full-row ModifyEvent must include text that commit() would otherwise
    // settle only *after* the before/after copies were built.
    if doc.amended_text_line().is_some()
        && let Err(err) = doc.flush_amend()
    {
        eprintln!("edit box: could not flush text before {desc}: {err}");
        return false;
    }
    // Selection is already sorted and deduplicated by DocumentController. After a
    // row switch it belongs to the *new* line, not to our buffered edit.
    let indices = if doc.active_line() == Some(fallback_line) && !doc.selection().is_empty() {
        doc.selection()
    } else {
        std::slice::from_ref(&fallback_line)
    };
    let Some(sec) = doc.script().events_section() else {
        return false;
    };
    let keep_batch = coalesce && indices.len() > 1;
    let mut cmds = Vec::new();
    for (pos, &idx) in indices.iter().enumerate() {
        let Some(before) = sec.get_event(idx) else {
            continue;
        };
        let mut after = before.clone();
        mutate(&mut after);
        if (cmds.is_empty() || !keep_batch) && after == *before {
            continue;
        }
        // Coalescing matches the exact row list. Backfill unchanged prefixes
        // only once we know this keystroke is not a no-op for the whole selection.
        if keep_batch && cmds.is_empty() {
            cmds.reserve(indices.len());
            for &index in &indices[..pos] {
                if let Some(row) = sec.get_event(index) {
                    cmds.push(EditCommand::ModifyEvent {
                        index,
                        before: Box::new(row.clone()),
                        after: Box::new(row.clone()),
                    });
                }
            }
        }
        cmds.push(EditCommand::ModifyEvent {
            index: idx,
            before: Box::new(before.clone()),
            after: Box::new(after),
        });
    }
    if cmds.is_empty() {
        return true;
    }
    let cmd = if cmds.len() == 1 {
        cmds.remove(0)
    } else {
        EditCommand::Batch(cmds)
    };
    let result = if coalesce {
        doc.commit_coalesced(desc, cmd, CommitType::TEXT)
    } else {
        doc.commit(desc, cmd, CommitType::TEXT)
    };
    if let Err(err) = result {
        eprintln!("edit box: could not commit {desc}: {err}");
        return false;
    }
    true
}

fn commit_field_and_refresh_state(
    doc: &mut DocumentController,
    state: &mut EditBoxState,
    line_idx: usize,
    desc: &str,
    mutate: impl FnMut(&mut AssEvent),
) {
    commit_field_for_selection(doc, line_idx, desc, mutate);
    if state.active_line == Some(line_idx) {
        state.cached_event = doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(line_idx))
            .cloned();
        if state.cached_event.is_some() {
            state.cached_event_key = Some((doc.non_text_revision(), line_idx));
            state.cached_doc_rev = Some(doc.revision());
            state.sync_doc_commit_stamp(doc);
            state.cached_doc_instance_id = Some(doc.instance_id());
        }
    }
}

fn commit_field_coalesced_and_refresh_state(
    doc: &mut DocumentController,
    state: &mut EditBoxState,
    line_idx: usize,
    desc: &str,
    mutate: impl FnMut(&mut AssEvent),
) {
    commit_field_for_selection_impl(doc, line_idx, desc, true, mutate);
    if state.active_line == Some(line_idx) {
        state.cached_event = doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(line_idx))
            .cloned();
        if state.cached_event.is_some() {
            state.cached_event_key = Some((doc.non_text_revision(), line_idx));
            state.cached_doc_rev = Some(doc.revision());
            state.sync_doc_commit_stamp(doc);
            state.cached_doc_instance_id = Some(doc.instance_id());
        }
    }
}

/// Applies an `edit_box_ops::TextEditResult` to `state`, updating cursor/selection/tokenizer,
/// amending `doc`, and returning the byte selection `(start, end)` to restore on `TextEditState`.
fn apply_edit_result(
    state: &mut EditBoxState,
    doc: &mut DocumentController,
    line_idx: usize,
    desc: &str,
    res: edit_box_ops::TextEditResult,
) -> (usize, usize) {
    state.text_buf = res.text;
    state.last_cursor_byte = res.selection.end;
    state.last_sel_start_byte = res.selection.start;
    state.last_sel_end_byte = res.selection.end;
    state.cursor_char_index = Some(byte_to_char_idx(&state.text_buf, res.selection.end));
    state.pending_external_cursor_sync = true;
    state.set_tokenizer_for_text_buf();
    let _ = doc.amend_text(line_idx, desc, &state.text_buf);
    (res.selection.start, res.selection.end)
}

/// Commits any buffered Row 1/2/4 `EditBox` edits before `[✓]` advances to the next line.
fn commit_pending_editbox_buffers(
    state: &mut EditBoxState,
    doc: &mut DocumentController,
    line_idx: usize,
    timecodes: Option<&Timecodes>,
) -> bool {
    let mut changed = state.commit_pending_time_field(doc, timecodes);
    state.focus_baseline_times = None;

    if state.layer_buf.is_empty() {
        state.layer_buf.push('0');
    }
    if state.margin_l_buf.is_empty() {
        state.margin_l_buf.push('0');
    }
    if state.margin_r_buf.is_empty() {
        state.margin_r_buf.push('0');
    }
    if state.margin_v_buf.is_empty() {
        state.margin_v_buf.push('0');
    }

    let parsed_layer = parse_sanitized_nonneg_digits(&mut state.layer_buf);
    let parsed_ml = parse_sanitized_nonneg_digits(&mut state.margin_l_buf);
    let parsed_mr = parse_sanitized_nonneg_digits(&mut state.margin_r_buf);
    let parsed_mv = parse_sanitized_nonneg_digits(&mut state.margin_v_buf);

    if let Some(cur_ev) = doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(line_idx))
        .cloned()
    {
        let is_multi_sel = doc.selection().len() > 1;
        let diff_style = !state.style_buf.is_empty() && cur_ev.style() != state.style_buf;
        let diff_actor = cur_ev.name() != state.actor_buf;
        let diff_effect = cur_ev.effect() != state.effect_buf;
        let diff_layer =
            cur_ev.layer() != parsed_layer || (is_multi_sel && state.layer_edited_since_focus);
        let changed_margin_l =
            cur_ev.margin_l() != parsed_ml || (is_multi_sel && state.margin_l_edited_since_focus);
        let changed_margin_r =
            cur_ev.margin_r() != parsed_mr || (is_multi_sel && state.margin_r_edited_since_focus);
        let changed_margin_v =
            cur_ev.margin_v() != parsed_mv || (is_multi_sel && state.margin_v_edited_since_focus);

        if diff_style
            || diff_actor
            || diff_effect
            || diff_layer
            || changed_margin_l
            || changed_margin_r
            || changed_margin_v
        {
            doc.break_coalescing();
            let new_style = state.style_buf.clone();
            let new_actor = state.actor_buf.clone();
            let new_effect = state.effect_buf.clone();
            commit_field_and_refresh_state(doc, state, line_idx, "commit editbox", |ev| {
                if diff_style {
                    ev.set_style(new_style.clone());
                }
                if diff_actor {
                    ev.set_name(new_actor.clone());
                }
                if diff_effect {
                    ev.set_effect(new_effect.clone());
                }
                if diff_layer {
                    ev.set_layer(parsed_layer);
                }
                if changed_margin_l {
                    ev.set_margin_l(parsed_ml);
                }
                if changed_margin_r {
                    ev.set_margin_r(parsed_mr);
                }
                if changed_margin_v {
                    ev.set_margin_v(parsed_mv);
                }
            });
            changed = true;
        }
    }
    state.reset_numeric_focus_flags();

    if state.font_dialog.open {
        state.font_dialog.close();
    }
    if state.color_dialog.open {
        state.color_dialog.close();
    }

    if doc.effective_event_text(line_idx) != Some(state.text_buf.as_str()) {
        let _ = doc.amend_text(line_idx, "typing", &state.text_buf);
        changed = true;
    }

    // Shift+Enter / [✓] accept the shown text, including an open `Select Color` preview.
    let _ = doc.commit_colour_preview();
    state.sync_doc_commit_stamp(doc);
    changed
}

/// Renders the full `EditBox` structure in a cleared disabled state when no line is active
/// (`active_line == None`) or when `target_row_unmapped` is `true` (`#E1`).
#[cold]
fn render_disabled_empty_edit_box(
    ui: &mut Ui,
    state: &mut EditBoxState,
    palette: &Palette,
    catalog: &Catalog,
    generation: u64,
) {
    state.clear_line_buffers();
    state.invalidate_cache();
    state.active_line = None;
    state.cached_event = None;
    state.colour_swatches = DEFAULT_COLOUR_SWATCHES;
    let a11y_enabled = ui.ctx().has_accesskit_node(egui::accesskit_root_id());
    let bar_h = state.bar_row_height.clamp(22.0, 40.0);
    let btn_side = (bar_h - 1.0).clamp(20.0, 28.0);
    let panel_top = ui.max_rect().top();

    let panel_resp = egui::Frame::new()
        .fill(rgba(palette.panel_bg))
        .inner_margin(egui::Margin {
            left: 6,
            right: 6,
            top: 5,
            bottom: 6,
        })
        .show(ui, |ui| {
            ui.add_enabled_ui(false, |ui| {
                ui.spacing_mut().item_spacing.y = EDITBOX_ROW_GAP_Y;
                egui::Frame::NONE
                    .fill(rgba(palette.elevated_card_bg))
                    .stroke(Stroke::new(1.0, rgba(palette.border)))
                    .corner_radius(CornerRadius::same(3))
                    .inner_margin(egui::Margin::symmetric(5, 3))
                    .show(ui, |ui| {
                        render_disabled_rows_1_2(
                            ui,
                            state.target_doc_slot,
                            bar_h,
                            btn_side,
                            a11y_enabled,
                            catalog,
                        );
                        render_disabled_row_3(
                            ui,
                            state,
                            bar_h,
                            btn_side,
                            palette,
                            catalog,
                            generation,
                            a11y_enabled,
                        );
                    });

                let inner_h = (ui.available_height() - 12.0).max(36.0);
                let out = egui::Frame::new()
                    .fill(rgba(palette.grid_bg))
                    .corner_radius(CornerRadius::same(2))
                    .inner_margin(egui::Margin::same(6))
                    .stroke(Stroke::new(1.0, rgba(palette.border)))
                    .show(ui, |ui| {
                        let w = ui.available_width().max(64.0);
                        ui.add_sized(
                            Vec2::new(w, inner_h),
                            TextEdit::multiline(&mut state.text_buf)
                                .id(ui.make_persistent_id(("edit_box", state.target_doc_slot)))
                                .frame(egui::Frame::NONE)
                                .min_size(Vec2::new(w, inner_h))
                                .desired_width(f32::INFINITY),
                        )
                    })
                    .inner;
                if a11y_enabled {
                    a11y::set_label_and_value(
                        ui.ctx(),
                        out.id,
                        catalog
                            .get("editbox-subtitle-text")
                            .unwrap_or("Subtitle Text"),
                        "",
                    );
                }
                state.last_text_edit_rect = Some(out.rect);
            });
        });
    state.last_panel_rect = Some(panel_resp.response.rect);
    let _ = panel_top;
}

fn render_disabled_rows_1_2(
    ui: &mut Ui,
    target_doc_slot: u8,
    bar_h: f32,
    btn_side: f32,
    a11y_enabled: bool,
    catalog: &Catalog,
) {
    let mut empty_comment = false;
    let mut empty_str = String::new();
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), bar_h),
        egui::Layout::left_to_right(egui::Align::Center).with_main_wrap(true),
        |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.spacing_mut().interact_size.y = bar_h;
            let _ = ui.checkbox(
                &mut empty_comment,
                catalog.get("panel-edit-comment").unwrap_or("Comment"),
            );
            let style_lbl = catalog.get("grid-col-style").unwrap_or("Style");
            let style_r =
                egui::ComboBox::from_id_salt(("edit_style_combo_disabled", target_doc_slot))
                    .width(100.0)
                    .selected_text("")
                    .show_ui(ui, |_| {})
                    .response;
            if a11y_enabled {
                a11y::set_label_and_value(ui.ctx(), style_r.id, style_lbl, "");
            }
            let edit_r = ui.add_sized(
                Vec2::new(40.0, btn_side),
                egui::Button::new(catalog.get("btn-edit").unwrap_or("Edit")),
            );
            // Disambiguate AccessKit label from the top Menu Bar "Edit" menu while keeping visual text.
            if a11y_enabled {
                a11y::set_label(
                    ui.ctx(),
                    edit_r.id,
                    catalog
                        .get("editbox-edit-style-tip")
                        .unwrap_or("Edit active style"),
                );
            }
            for (id_salt, lbl) in [
                (
                    ("edit_actor_dis", target_doc_slot),
                    catalog.get("grid-col-actor").unwrap_or("Actor"),
                ),
                (
                    ("edit_effect_dis", target_doc_slot),
                    catalog.get("grid-col-effect").unwrap_or("Effect"),
                ),
            ] {
                let r = ui.add_sized(
                    Vec2::new(64.0, bar_h),
                    TextEdit::singleline(&mut empty_str)
                        .desired_width(64.0)
                        .min_size(Vec2::new(64.0, bar_h))
                        .hint_text(lbl)
                        .id_salt(id_salt),
                );
                if a11y_enabled {
                    a11y::set_label_and_value(ui.ctx(), r.id, lbl, "");
                }
            }
        },
    );
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), bar_h),
        egui::Layout::left_to_right(egui::Align::Center).with_main_wrap(true),
        |ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            ui.spacing_mut().interact_size.y = bar_h;
            let time_w = EDITBOX_TIME_W;
            for (id_salt, lbl) in [
                (
                    ("edit_start_dis", target_doc_slot),
                    catalog.get("grid-col-start").unwrap_or("Start"),
                ),
                (
                    ("edit_end_dis", target_doc_slot),
                    catalog.get("grid-col-end").unwrap_or("End"),
                ),
                (
                    ("edit_dur_dis", target_doc_slot),
                    catalog.get("editbox-duration").unwrap_or("Duration"),
                ),
            ] {
                let r = ui.add_sized(
                    Vec2::new(time_w, bar_h),
                    TextEdit::singleline(&mut empty_str)
                        .desired_width(time_w)
                        .min_size(Vec2::new(time_w, bar_h))
                        .id_salt(id_salt),
                );
                if a11y_enabled {
                    a11y::set_label_and_value(ui.ctx(), r.id, lbl, "");
                }
            }
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn render_disabled_row_3(
    ui: &mut Ui,
    state: &mut EditBoxState,
    bar_h: f32,
    btn_side: f32,
    palette: &Palette,
    catalog: &Catalog,
    generation: u64,
    a11y_enabled: bool,
) {
    let mut empty_frame_mode = state.frame_mode;
    let mut empty_show_orig = false;
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), bar_h),
        egui::Layout::left_to_right(egui::Align::Center).with_main_wrap(true),
        |ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            ui.spacing_mut().interact_size.y = bar_h;
            for (glyph, lbl) in [
                (
                    RichText::new("B").strong(),
                    catalog.get("editbox-bold-lbl").unwrap_or("Bold"),
                ),
                (
                    RichText::new("I").italics(),
                    catalog.get("editbox-italic-lbl").unwrap_or("Italic"),
                ),
                (
                    RichText::new("U").underline(),
                    catalog.get("editbox-underline-lbl").unwrap_or("Underline"),
                ),
                (
                    RichText::new("S").strikethrough(),
                    catalog.get("editbox-strike-lbl").unwrap_or("Strikeout"),
                ),
                (
                    RichText::new("fn").italics(),
                    catalog.get("editbox-font-lbl").unwrap_or("Font"),
                ),
            ] {
                let b = ui.add_sized(Vec2::new(24.0, btn_side), egui::Button::new(glyph));
                if a11y_enabled {
                    a11y::set_label(ui.ctx(), b.id, lbl);
                }
            }
            ui.add_space(4.0);
            for (idx, tip) in [
                (
                    0usize,
                    catalog
                        .get("editbox-color-1c")
                        .unwrap_or("Primary colour (\\1c)"),
                ),
                (
                    1usize,
                    catalog
                        .get("editbox-color-2c")
                        .unwrap_or("Secondary colour (\\2c)"),
                ),
                (
                    2usize,
                    catalog
                        .get("editbox-color-3c")
                        .unwrap_or("Outline colour (\\3c)"),
                ),
                (
                    3usize,
                    catalog
                        .get("editbox-color-4c")
                        .unwrap_or("Shadow colour (\\4c)"),
                ),
            ] {
                let _ = paint_ab_colour_button(
                    ui,
                    DEFAULT_COLOUR_SWATCHES[idx],
                    &mut state.render_caches.ab_galleys[idx],
                    generation,
                    palette,
                    tip,
                    (a11y_enabled, btn_side),
                );
            }
            let _ = ui.radio_value(
                &mut empty_frame_mode,
                false,
                catalog.get("editbox-time").unwrap_or("Time"),
            );
            let _ = ui.radio_value(
                &mut empty_frame_mode,
                true,
                catalog.get("editbox-frame").unwrap_or("Frame"),
            );
            let _ = ui.checkbox(
                &mut empty_show_orig,
                catalog
                    .get("editbox-show-original")
                    .unwrap_or("Show Original"),
            );
        },
    );
}

/// Shared commit-and-advance helper used by both `Shift+Enter` (`CommitAndAdvance`) and `[✓]`.
fn commit_and_advance_line(
    state: &mut EditBoxState,
    doc: &mut DocumentController,
    line_idx: usize,
) {
    let _ = doc.flush_amend();
    state.commit_advance_requested = true;
    let total = doc
        .script()
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);
    let next_opt = if state.use_visible_row_hint {
        state.next_visible_row_hint.take().filter(|&n| n < total)
    } else if line_idx + 1 < total {
        Some(line_idx + 1)
    } else {
        None
    };
    if let Some(next_idx) = next_opt {
        doc.set_selection(Some(next_idx), &[next_idx]);
    } else {
        state.commit_create_next_requested = true;
    }
    state.request_focus = true;
    state.advance_focus_next_frame = true;
}

/// Renders the full Aegisub 3.5.1 (3.2.2-style) Edit Box panel into `ui`.
/// Returns `true` if the active line was modified on this frame.
#[allow(clippy::too_many_lines)]
pub fn show_edit_box(
    ui: &mut Ui,
    doc: &mut DocumentController,
    state: &mut EditBoxState,
    timecodes: Option<&Timecodes>,
    palette: &Palette,
    catalog: &Catalog,
) -> bool {
    state.last_edit_kind = EditBoxChangeKind::None;
    state.pending_dirty_time_commit_idx = None;
    state.commit_advance_requested = false;
    state.text_has_focus = false;
    let mut rolled_back_color = false;
    if state.color_dialog.open
        && state.color_dialog.doc_instance_id == doc.instance_id()
        && state.color_dialog.doc_slot == state.target_doc_slot
        && state.color_dialog.line_idx != doc.active_line()
    {
        let expected = state
            .color_dialog
            .last_preview_commit_id
            .unwrap_or(state.color_dialog.base_commit_id);
        if doc.commit_id() == expected {
            rolled_back_color = state.rollback_color_dialog_on(doc);
        } else if state.color_dialog.last_preview_commit_id.is_some()
            && state.color_dialog.line_idx.is_some_and(|idx| {
                doc.effective_event_text(idx) == Some(state.color_dialog.rollback_text.as_str())
            })
        {
            state.color_dialog.close();
            rolled_back_color = true;
        }
    }
    if !state.invalidate_if_external_commit(doc) {
        if state.font_dialog.open
            && (state.font_dialog.doc_instance_id != doc.instance_id()
                || state.font_dialog.line_idx != doc.active_line()
                || state.font_dialog.doc_slot != state.target_doc_slot)
        {
            state.font_dialog.close();
        }
        if state.color_dialog.open
            && (state.color_dialog.doc_instance_id != doc.instance_id()
                || state.color_dialog.line_idx != doc.active_line()
                || state.color_dialog.doc_slot != state.target_doc_slot)
        {
            if state.color_dialog.doc_instance_id == doc.instance_id()
                && state.color_dialog.doc_slot == state.target_doc_slot
            {
                rolled_back_color = state.rollback_color_dialog_on(doc);
            } else {
                // Target slot/document changed before rollback: NEVER overwrite the new doc!
                state.color_dialog.close();
            }
        }
    }
    let pre_switch_time_committed = if state.target_row_unmapped {
        false
    } else {
        commit_dirty_time_on_line_switch(doc, state, timecodes)
    };
    if !state.target_row_unmapped {
        state.sync_active_line(doc, timecodes);
    }
    // Cached galleys are only reused while egui has not invalidated its layouts (atlas reset,
    // new fonts / pixels-per-point); see `GalleyEpoch`.
    let generation = state.galley_epoch.sync(ui.ctx());
    if state.target_row_unmapped || state.active_line.is_none() || state.cached_event.is_none() {
        render_disabled_empty_edit_box(ui, state, palette, catalog, generation);
        if pre_switch_time_committed || rolled_back_color {
            state.sync_doc_commit_stamp(doc);
            state.last_edit_kind = EditBoxChangeKind::FullOrMultiRow;
        }
        return pre_switch_time_committed || rolled_back_color;
    }
    let Some(line_idx) = state.active_line else {
        return pre_switch_time_committed || rolled_back_color;
    };
    let Some(ev_ref) = state.cached_event.as_ref() else {
        return pre_switch_time_committed || rolled_back_color;
    };
    let a11y_enabled = ui.ctx().has_accesskit_node(egui::accesskit_root_id());
    let mut is_comment = ev_ref.kind() == EventKind::Comment;
    let layer = ev_ref.layer();
    let ml = ev_ref.margin_l();
    let mr = ev_ref.margin_r();
    let mv = ev_ref.margin_v();
    let ev_start = ev_ref.start();
    let ev_end = ev_ref.end();
    let ev_stable_id = ev_ref.stable_id();
    let dur_cs = ev_end.as_cs().saturating_sub(ev_start.as_cs());
    let bar_h = state.bar_row_height.clamp(22.0, 40.0);
    let btn_side = (bar_h - 1.0).clamp(20.0, 28.0);
    ui.spacing_mut().item_spacing.y = EDITBOX_ROW_GAP_Y;

    let mut non_text_or_multi_changed = pre_switch_time_committed || rolled_back_color;
    let mut text_only_changed = false;
    let mut pending_cursor_sync: Option<(usize, usize)> = None;
    let doc_id = doc.instance_id();
    let doc_rev = doc.revision();
    let ignore_ws = state.ignore_whitespace;
    let ignore_punct = state.ignore_punctuation;
    let (max_line_len, _cps) = match state.render_caches.vis_cps {
        Some(c)
            if c.doc_instance_id == doc_id
                && c.target_doc_slot == state.target_doc_slot
                && c.line_idx == line_idx
                && c.doc_rev == doc_rev
                && c.dur_cs == dur_cs
                && c.ignore_ws == ignore_ws
                && c.ignore_punct == ignore_punct =>
        {
            (c.max_len, c.cps)
        }
        _ => {
            let (max_len, cps) = count_visible_chars_and_cps_with_options(
                &state.text_buf,
                dur_cs,
                ignore_ws,
                ignore_punct,
            );
            state.render_caches.vis_cps = Some(VisCpsCache {
                doc_instance_id: doc_id,
                target_doc_slot: state.target_doc_slot,
                line_idx,
                doc_rev,
                dur_cs,
                ignore_ws,
                ignore_punct,
                max_len,
                cps,
            });
            (max_len, cps)
        }
    };
    if state.last_max_len != Some(max_line_len) {
        state.max_len_buf.clear();
        let _ = write!(state.max_len_buf, "{max_line_len}");
        state.last_max_len = Some(max_line_len);
    }
    let sel = TextSelection::clamped(
        state.last_sel_start_byte,
        state.last_sel_end_byte,
        &state.text_buf,
    );

    let edit_id = ui.make_persistent_id(("edit_box", state.target_doc_slot));
    let scroll_key = (doc_id, state.target_doc_slot, line_idx, ev_stable_id);
    let prev_scroll_key = state.scroll_line_key;
    let line_switched = prev_scroll_key != Some(scroll_key);
    state.scroll_line_key = Some(scroll_key);
    if line_switched {
        if prev_scroll_key.is_some()
            && !state.request_focus
            && ui.ctx().memory(|m| m.has_focus(edit_id))
        {
            ui.ctx().memory_mut(|m| m.surrender_focus(edit_id));
        }
        if let Some(mut prev_te) = egui::text_edit::TextEditState::load(ui.ctx(), edit_id) {
            let start_char = byte_to_char_idx(&state.text_buf, state.last_sel_start_byte);
            let end_char = byte_to_char_idx(&state.text_buf, state.last_sel_end_byte);
            prev_te.cursor.set_char_range(Some(CCursorRange::two(
                CCursor::new(start_char),
                CCursor::new(end_char),
            )));
            prev_te.clear_undoer();
            prev_te.store(ui.ctx(), edit_id);
        }
    }
    let mut panel_text_changed = false;
    let mut deferred_font_open = false;
    let mut deferred_color_open: Option<u8> = None;
    // The host's edit box top: a second-subtitle panel above the edit box counts too.
    let panel_top = ui.max_rect().top();
    let panel_w = ui.available_width();
    let outer_avail_h = ui.available_height();
    let min_needed_est = if state.row_fit.min_panel_h > 0.0 {
        state.row_fit.min_panel_h
    } else {
        3.0 * bar_h + 2.0 * EDITBOX_ROW_GAP_Y + 56.0
    };
    let tight_height = outer_avail_h < min_needed_est;
    let pin_text_box = tight_height && outer_avail_h >= 72.0;
    let target_doc_slot = state.target_doc_slot;
    let panel_v_margin: i8 = if tight_height { 2 } else { 5 };
    let panel_bot_margin: i8 = if tight_height { 2 } else { 6 };
    let row_gap_y = if tight_height { 2.0 } else { EDITBOX_ROW_GAP_Y };
    let ctrl_v_margin: i8 = if tight_height { 1 } else { 3 };
    let reserved_text_h = (outer_avail_h * 0.44).clamp(42.0, 56.0);
    let ctrl_card_max_h = (outer_avail_h
        - f32::from(panel_v_margin)
        - f32::from(panel_bot_margin)
        - row_gap_y
        - reserved_text_h)
        .max(28.0);
    let mut rows_min_w = [0.0f32; 3];
    let panel_resp = egui::Frame::new()
        .fill(rgba(palette.panel_bg))
        .inner_margin(egui::Margin {
            left: 6,
            right: 6,
            top: panel_v_margin,
            bottom: panel_bot_margin,
        })
        .show(ui, |ui| {
            let mut render_body = |ui: &mut Ui| {
                ui.spacing_mut().item_spacing.y = row_gap_y;
                let ppp = ui.ctx().pixels_per_point();
                let is_multi_sel = doc.selection().len() > 1;
                let mut ctrl_natural_h = 0.0_f32;
                let ctrl_resp = egui::Frame::NONE
                    .fill(rgba(palette.elevated_card_bg))
                    .stroke(Stroke::new(1.0, rgba(palette.border)))
                    .corner_radius(CornerRadius::same(3))
                    .inner_margin(egui::Margin::symmetric(5, ctrl_v_margin))
                    .show(ui, |ui| {
                        if ui.visuals().extreme_bg_color != rgba(palette.grid_bg) {
                            ui.visuals_mut().extreme_bg_color = rgba(palette.grid_bg);
                        }
                        let mut render_ctrl_rows = |ui: &mut Ui| {
                            let row_chrome_w = panel_w - ui.available_width();
                            // ── Row 1 (1.0 * H): Comment | Style combo | Edit | Actor combo | Effect combo | char count
                            // W22 D6: every row wraps (instead of running past the panel's right edge)
                            // when the panel is too narrow even for the shrunk combo widths.
                            ui.allocate_ui_with_layout(
                                Vec2::new(ui.available_width(), bar_h),
                                egui::Layout::left_to_right(egui::Align::Center)
                                    .with_main_wrap(true),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    ui.spacing_mut().interact_size.y = bar_h;
                                    // Wrapping rows move whole controls; labels never break inside.
                                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                                    let comment_resp = ui.checkbox(
                                        &mut is_comment,
                                        catalog.get("panel-edit-comment").unwrap_or("Comment"),
                                    );
                                    if comment_resp.clicked() {
                                        comment_resp.request_focus();
                                    }
                                    state.comment_label_right_x = Some(comment_resp.rect.right());
                                    if comment_resp.changed() {
                                        let kind = if is_comment {
                                            EventKind::Comment
                                        } else {
                                            EventKind::Dialogue
                                        };
                                        commit_field_and_refresh_state(
                                            doc,
                                            state,
                                            line_idx,
                                            "toggle comment",
                                            |ev| {
                                                ev.set_kind(kind);
                                            },
                                        );
                                        non_text_or_multi_changed = true;
                                    }

                                    // W22 D6: the Style combo gives way first so Edit, Actor, Effect
                                    // and the length box still fit (Edit's width is last frame's,
                                    // it grows with the label in Vietnamese).
                                    let len_box_w = square_num_box_width(&state.max_len_buf, bar_h);
                                    let row1_avail = ui.available_size_before_wrap().x;
                                    // Width the Actor / Effect drop-down arrows and the gaps before
                                    // Actor, Effect and the length box take (arrow measured last frame).
                                    let combo_arrow_w = if state.row_fit.combo_arrow > 0.0 {
                                        state.row_fit.combo_arrow
                                    } else {
                                        EDITBOX_COMBO_ARROW_W
                                    };
                                    let combo_chrome_w =
                                        2.0 * combo_arrow_w + 3.0 * ui.spacing().item_spacing.x;
                                    let row1_rest = state.row_fit.edit_btn.max(40.0)
                                        + 2.0 * ui.spacing().item_spacing.x
                                        + len_box_w
                                        + combo_chrome_w
                                        + 2.0 * EDITBOX_COMBO_MIN_W;
                                    // When Style cannot keep EDITBOX_STYLE_KEEP_W beside the narrowest Edit / Actor /
                                    // Effect / length box, Actor and Effect go to the next line and Style
                                    // keeps the room beside Comment and Edit. A name wider than its room
                                    // ends in "…".
                                    let combos_wrap = row1_avail - row1_rest < EDITBOX_STYLE_KEEP_W;
                                    let style_room = if combos_wrap {
                                        row1_avail
                                            - state.row_fit.edit_btn.max(40.0)
                                            - 2.0 * ui.spacing().item_spacing.x
                                    } else {
                                        row1_avail - row1_rest
                                    };
                                    let style_w = (row1_avail * 0.24)
                                        .clamp(100.0, 160.0)
                                        .min(style_room)
                                        .max(EDITBOX_STYLE_MIN_W);
                                    let style_room = style_room.max(style_w);
                                    let mut style_changed = false;
                                    // W22 D6: the combo is at least `style_w` wide and grows with the name
                                    // up to `style_room` (egui's combo width is only a minimum); a longer
                                    // name ends in "…" instead of widening it past the row.
                                    let style_combo_resp = ui
                                        .allocate_ui_with_layout(
                                            Vec2::new(style_room, bar_h),
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                egui::ComboBox::from_id_salt((
                                                    "edit_style_combo",
                                                    state.target_doc_slot,
                                                ))
                                                .width(style_w)
                                                .truncate()
                                                .selected_text(&state.style_buf)
                                                .show_ui(ui, |ui| {
                                                    let mut any_style = false;
                                                    for st in doc.script().styles() {
                                                        any_style = true;
                                                        let name = st.name();
                                                        if ui
                                                            .selectable_label(
                                                                state.style_buf == name,
                                                                name,
                                                            )
                                                            .clicked()
                                                            && state.style_buf != name
                                                        {
                                                            state.style_buf.clear();
                                                            state.style_buf.push_str(name);
                                                            style_changed = true;
                                                        }
                                                    }
                                                    if !any_style
                                                        && ui
                                                            .selectable_label(
                                                                state.style_buf == "Default",
                                                                "Default",
                                                            )
                                                            .clicked()
                                                        && state.style_buf != "Default"
                                                    {
                                                        state.style_buf.clear();
                                                        state.style_buf.push_str("Default");
                                                        style_changed = true;
                                                    }
                                                })
                                                .response
                                            },
                                        )
                                        .inner;
                                    if a11y_enabled {
                                        a11y::set_label_and_value(
                                            ui.ctx(),
                                            style_combo_resp.id,
                                            catalog.get("grid-col-style").unwrap_or("Style"),
                                            &state.style_buf,
                                        );
                                    }
                                    if style_changed {
                                        let new_style = state.style_buf.clone();
                                        commit_field_and_refresh_state(
                                            doc,
                                            state,
                                            line_idx,
                                            "change style",
                                            |ev| {
                                                ev.set_style(new_style.clone());
                                            },
                                        );
                                        state.sync_colour_swatches(doc.script(), &new_style);
                                        non_text_or_multi_changed = true;
                                    }
                                    let edit_btn = ui
                                        .add_sized(
                                            Vec2::new(40.0, btn_side),
                                            egui::Button::new(
                                                catalog.get("btn-edit").unwrap_or("Edit"),
                                            ),
                                        )
                                        .on_hover_text(
                                            catalog
                                                .get("editbox-edit-style-tip")
                                                .unwrap_or("Edit active style"),
                                        );
                                    note_size(
                                        ui,
                                        &mut state.row_fit.edit_btn,
                                        edit_btn.rect.width(),
                                    );
                                    // W22 D6: the narrowest panel that keeps Row 1 on one line.
                                    rows_min_w[0] = row_chrome_w
                                        + comment_resp.rect.width()
                                        + 2.0 * ui.spacing().item_spacing.x
                                        + EDITBOX_STYLE_KEEP_W
                                        + edit_btn.rect.width()
                                        + combo_chrome_w
                                        + 2.0 * EDITBOX_COMBO_MIN_W
                                        + len_box_w
                                        + 4.0;
                                    if edit_btn.clicked() {
                                        state.edit_style_requested = true;
                                    }

                                    // Match Aegisub 3.5.1: balanced Actor & Effect combos with right-aligned square char-count box.
                                    // W22 D6: they shrink to EDITBOX_COMBO_MIN_W, then move to a
                                    // second line together with the length box instead of running
                                    // past the panel edge.
                                    let combos_fit = |ui: &Ui| {
                                        ui.available_size_before_wrap().x
                                            - len_box_w
                                            - combo_chrome_w
                                    };
                                    let mut rem_for_combos = combos_fit(ui);
                                    if combos_wrap
                                        || rem_for_combos < 2.0 * EDITBOX_COMBO_MIN_W - 1.0
                                    {
                                        ui.end_row();
                                        rem_for_combos = combos_fit(ui);
                                    }
                                    let rem_for_combos =
                                        rem_for_combos.max(2.0 * EDITBOX_COMBO_MIN_W);
                                    let actor_w =
                                        (rem_for_combos * 0.46).clamp(EDITBOX_COMBO_MIN_W, 190.0);
                                    let effect_w =
                                        (rem_for_combos - actor_w).max(EDITBOX_COMBO_MIN_W);

                                    let none_lbl = catalog.get("editbox-none").unwrap_or("(none)");
                                    let non_text_rev = doc.non_text_revision();
                                    let actor_x0 = ui.cursor().left();
                                    let (actor_changed, actor_focused, actor_done) = editable_combo(
                                        ui,
                                        ("edit_actor", state.target_doc_slot),
                                        &mut state.actor_buf,
                                        catalog.get("grid-col-actor").unwrap_or("Actor"),
                                        none_lbl,
                                        actor_w,
                                        bar_h,
                                        doc.script(),
                                        doc_id,
                                        non_text_rev,
                                        true,
                                        &mut state.render_caches.actor_suggestions,
                                        a11y_enabled,
                                    );
                                    note_size(
                                        ui,
                                        &mut state.row_fit.combo_arrow,
                                        ui.cursor().left()
                                            - ui.spacing().item_spacing.x
                                            - actor_x0
                                            - actor_w,
                                    );
                                    if actor_focused {
                                        doc.break_coalescing();
                                    }
                                    if actor_changed {
                                        let new_actor = state.actor_buf.clone();
                                        commit_field_coalesced_and_refresh_state(
                                            doc,
                                            state,
                                            line_idx,
                                            "change actor",
                                            |ev| {
                                                if ev.name() != new_actor {
                                                    ev.set_name(new_actor.clone());
                                                }
                                            },
                                        );
                                        non_text_or_multi_changed = true;
                                    }
                                    if actor_done {
                                        doc.break_coalescing();
                                    }

                                    let (effect_changed, effect_focused, effect_done) =
                                        editable_combo(
                                            ui,
                                            ("edit_effect", state.target_doc_slot),
                                            &mut state.effect_buf,
                                            catalog.get("grid-col-effect").unwrap_or("Effect"),
                                            none_lbl,
                                            effect_w,
                                            bar_h,
                                            doc.script(),
                                            doc_id,
                                            non_text_rev,
                                            false,
                                            &mut state.render_caches.effect_suggestions,
                                            a11y_enabled,
                                        );
                                    if effect_focused {
                                        doc.break_coalescing();
                                    }
                                    if effect_changed {
                                        let new_effect = state.effect_buf.clone();
                                        commit_field_coalesced_and_refresh_state(
                                            doc,
                                            state,
                                            line_idx,
                                            "change effect",
                                            |ev| {
                                                if ev.effect() != new_effect {
                                                    ev.set_effect(new_effect.clone());
                                                }
                                            },
                                        );
                                        non_text_or_multi_changed = true;
                                    }
                                    if effect_done {
                                        doc.break_coalescing();
                                    }

                                    // Max line length square readout with full 4-side border & theme warning/error tint.
                                    let (box_rect, box_resp) = ui.allocate_exact_size(
                                        Vec2::new(len_box_w, bar_h),
                                        egui::Sense::hover(),
                                    );
                                    if a11y_enabled {
                                        a11y::emit_readout(
                                            ui.ctx(),
                                            box_resp.id,
                                            catalog
                                                .get("editbox-max-len-a11y")
                                                .unwrap_or("Maximum line length"),
                                            &state.max_len_buf,
                                            box_rect,
                                        );
                                    }
                                    let max_limit = state.max_chars_per_line as usize;
                                    let over_limit = max_line_len > max_limit;
                                    let (box_fill, box_border, cnt_col) = if over_limit {
                                        let accent = if max_line_len > max_limit.saturating_add(15)
                                        {
                                            rgba(palette.error)
                                        } else {
                                            rgba(palette.warning)
                                        };
                                        let bg = rgba(palette.panel_bg);
                                        #[allow(clippy::cast_possible_truncation)]
                                        let tinted = Color32::from_rgb(
                                            ((u16::from(bg.r()) * 184 + u16::from(accent.r()) * 71)
                                                / 255)
                                                as u8,
                                            ((u16::from(bg.g()) * 184 + u16::from(accent.g()) * 71)
                                                / 255)
                                                as u8,
                                            ((u16::from(bg.b()) * 184 + u16::from(accent.b()) * 71)
                                                / 255)
                                                as u8,
                                        );
                                        (tinted, accent, rgba(palette.text_primary))
                                    } else {
                                        (
                                            rgba(palette.grid_bg),
                                            rgba(palette.border),
                                            rgba(palette.text_secondary),
                                        )
                                    };
                                    let bp = ui.painter();
                                    bp.rect_filled(box_rect, 2.0, box_fill);
                                    bp.rect_stroke(
                                        box_rect,
                                        2.0,
                                        Stroke::new(if over_limit { 1.2 } else { 1.0 }, box_border),
                                        egui::StrokeKind::Inside,
                                    );
                                    let cnt_galley = match &state.render_caches.max_len_galley {
                                        Some((n, g, c, gal))
                                            if *n == max_line_len
                                                && *g == generation
                                                && *c == cnt_col =>
                                        {
                                            Arc::clone(gal)
                                        }
                                        _ => {
                                            let gal = ui.ctx().fonts_mut(|f| {
                                                f.layout_no_wrap(
                                                    state.max_len_buf.clone(),
                                                    FontId::proportional(11.5),
                                                    cnt_col,
                                                )
                                            });
                                            state.render_caches.max_len_galley = Some((
                                                max_line_len,
                                                generation,
                                                cnt_col,
                                                Arc::clone(&gal),
                                            ));
                                            gal
                                        }
                                    };
                                    let gsz = cnt_galley.size();
                                    bp.galley(
                                        Pos2::new(
                                            box_rect.center().x - gsz.x * 0.5,
                                            box_rect.center().y - gsz.y * 0.5,
                                        ),
                                        cnt_galley,
                                        cnt_col,
                                    );
                                    let _ = box_resp.on_hover_text(
                                        catalog
                                            .get("editbox-max-len-tip")
                                            .unwrap_or("Maximum line length (characters)"),
                                    );
                                    // (No trailing space: in a wrapping row it would open an empty line.)
                                },
                            );

                            // ── Row 2 (1.0 * H): Layer spin box | Start | End | Duration | Margin L R V
                            let time_min_w = time_box_min_w(ui, state, bar_h, generation);
                            ui.allocate_ui_with_layout(
                                Vec2::new(ui.available_width(), bar_h),
                                egui::Layout::left_to_right(egui::Align::Center)
                                    .with_main_wrap(true),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    ui.spacing_mut().interact_size.y = bar_h;
                                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                                    let enter_pressed = ui.input(|i| i.key_pressed(Key::Enter));
                                    let layer_ev = layer_spin_box(
                                        ui,
                                        &mut state.layer_buf,
                                        ("edit_layer", state.target_doc_slot),
                                        layer,
                                        is_multi_sel,
                                        &mut state.layer_edited_since_focus,
                                        enter_pressed,
                                        bar_h,
                                        palette,
                                        a11y_enabled,
                                        catalog,
                                    );
                                    if apply_numeric_box_event(
                                        doc, state, line_idx, LAYER, layer_ev,
                                    ) {
                                        non_text_or_multi_changed = true;
                                    }
                                    // W22 D6: Start / End / Duration narrow down to their widest value
                                    // before the margin boxes move to a second line.
                                    let gap = ui.spacing().item_spacing.x;
                                    let margins_w =
                                        square_num_box_width(&state.margin_l_buf, bar_h)
                                            + square_num_box_width(&state.margin_r_buf, bar_h)
                                            + square_num_box_width(&state.margin_v_buf, bar_h)
                                            + 2.0 * gap;
                                    rows_min_w[1] = row_chrome_w
                                        + ui.min_rect().width()
                                        + 4.0 * gap
                                        + 3.0 * time_min_w
                                        + margins_w;
                                    let time_w = ((ui.available_size_before_wrap().x
                                        - margins_w
                                        - 3.0 * gap
                                        - 1.0)
                                        / 3.0)
                                        .clamp(time_min_w, EDITBOX_TIME_W);
                                    let start_lbl =
                                        catalog.get("grid-col-start").unwrap_or("Start");
                                    let time_overwrite =
                                        state.overwrite_time_boxes && !state.frame_mode;
                                    let start_resp = show_overwrite_time_edit(
                                        ui,
                                        &mut state.start_buf,
                                        time_w,
                                        bar_h,
                                        ("edit_start", state.target_doc_slot),
                                        time_overwrite,
                                    )
                                    .on_hover_text(start_lbl);
                                    if a11y_enabled {
                                        a11y::set_label_and_value(
                                            ui.ctx(),
                                            start_resp.id,
                                            start_lbl,
                                            &state.start_buf,
                                        );
                                    }
                                    if start_resp.gained_focus()
                                        || (line_switched && start_resp.has_focus())
                                    {
                                        let live_times = doc
                                            .script()
                                            .events_section()
                                            .and_then(|s| s.get_event(line_idx))
                                            .map_or((ev_start, ev_end), |ev| {
                                                (ev.start(), ev.end())
                                            });
                                        state.focus_baseline_times = Some(live_times);
                                    }
                                    if start_resp.changed() {
                                        state.dirty_time_field = Some(TimeFieldKind::Start);
                                        if !state.frame_mode
                                            && let Some(ev_snap) = state.cached_event.clone()
                                            && commit_time_field_live(
                                                doc,
                                                state,
                                                line_idx,
                                                &ev_snap,
                                                TimeFieldKind::Start,
                                                timecodes,
                                            )
                                        {
                                            non_text_or_multi_changed = true;
                                        }
                                    }
                                    if start_resp.lost_focus()
                                        || (start_resp.has_focus() && enter_pressed)
                                    {
                                        if let Some(ev_snap) = state.cached_event.clone()
                                            && commit_time_field(
                                                doc,
                                                state,
                                                line_idx,
                                                &ev_snap,
                                                TimeFieldKind::Start,
                                                timecodes,
                                            )
                                        {
                                            non_text_or_multi_changed = true;
                                        }
                                        let _ = doc.flush_amend();
                                        if state.dirty_time_field == Some(TimeFieldKind::Start) {
                                            state.dirty_time_field = None;
                                        }
                                        state.focus_baseline_times = None;
                                    }
                                    let end_lbl = catalog.get("grid-col-end").unwrap_or("End");
                                    let end_resp = show_overwrite_time_edit(
                                        ui,
                                        &mut state.end_buf,
                                        time_w,
                                        bar_h,
                                        ("edit_end", state.target_doc_slot),
                                        time_overwrite,
                                    )
                                    .on_hover_text(end_lbl);
                                    if a11y_enabled {
                                        a11y::set_label_and_value(
                                            ui.ctx(),
                                            end_resp.id,
                                            end_lbl,
                                            &state.end_buf,
                                        );
                                    }
                                    if end_resp.gained_focus()
                                        || (line_switched && end_resp.has_focus())
                                    {
                                        let live_times = doc
                                            .script()
                                            .events_section()
                                            .and_then(|s| s.get_event(line_idx))
                                            .map_or((ev_start, ev_end), |ev| {
                                                (ev.start(), ev.end())
                                            });
                                        state.focus_baseline_times = Some(live_times);
                                    }
                                    if end_resp.changed() {
                                        state.dirty_time_field = Some(TimeFieldKind::End);
                                        if !state.frame_mode
                                            && let Some(ev_snap) = state.cached_event.clone()
                                            && commit_time_field_live(
                                                doc,
                                                state,
                                                line_idx,
                                                &ev_snap,
                                                TimeFieldKind::End,
                                                timecodes,
                                            )
                                        {
                                            non_text_or_multi_changed = true;
                                        }
                                    }
                                    if end_resp.lost_focus()
                                        || (end_resp.has_focus() && enter_pressed)
                                    {
                                        if let Some(ev_snap) = state.cached_event.clone()
                                            && commit_time_field(
                                                doc,
                                                state,
                                                line_idx,
                                                &ev_snap,
                                                TimeFieldKind::End,
                                                timecodes,
                                            )
                                        {
                                            non_text_or_multi_changed = true;
                                        }
                                        let _ = doc.flush_amend();
                                        if state.dirty_time_field == Some(TimeFieldKind::End) {
                                            state.dirty_time_field = None;
                                        }
                                        state.focus_baseline_times = None;
                                    }
                                    let dur_lbl =
                                        catalog.get("editbox-duration").unwrap_or("Duration");
                                    let dur_resp = show_overwrite_time_edit(
                                        ui,
                                        &mut state.dur_buf,
                                        time_w,
                                        bar_h,
                                        ("edit_dur", state.target_doc_slot),
                                        time_overwrite,
                                    )
                                    .on_hover_text(dur_lbl);
                                    if a11y_enabled {
                                        a11y::set_label_and_value(
                                            ui.ctx(),
                                            dur_resp.id,
                                            dur_lbl,
                                            &state.dur_buf,
                                        );
                                    }
                                    if dur_resp.gained_focus() {
                                        state.focus_baseline_times = None;
                                    }
                                    if dur_resp.changed() {
                                        state.dirty_time_field = Some(TimeFieldKind::Duration);
                                        if !state.frame_mode
                                            && let Some(ev_snap) = state.cached_event.clone()
                                            && commit_time_field_live(
                                                doc,
                                                state,
                                                line_idx,
                                                &ev_snap,
                                                TimeFieldKind::Duration,
                                                timecodes,
                                            )
                                        {
                                            non_text_or_multi_changed = true;
                                        }
                                    }
                                    if dur_resp.lost_focus()
                                        || (dur_resp.has_focus() && enter_pressed)
                                    {
                                        if let Some(ev_snap) = state.cached_event.clone()
                                            && commit_time_field(
                                                doc,
                                                state,
                                                line_idx,
                                                &ev_snap,
                                                TimeFieldKind::Duration,
                                                timecodes,
                                            )
                                        {
                                            non_text_or_multi_changed = true;
                                        }
                                        let _ = doc.flush_amend();
                                        if state.dirty_time_field == Some(TimeFieldKind::Duration) {
                                            state.dirty_time_field = None;
                                        }
                                        state.focus_baseline_times = None;
                                    }

                                    // Plain text-backed margin number boxes (coalesced undo, defer empty->0 until blur/Enter).
                                    let left_lbl =
                                        catalog.get("editbox-margin-left").unwrap_or("Left margin");
                                    let right_lbl = catalog
                                        .get("editbox-margin-right")
                                        .unwrap_or("Right margin");
                                    let vert_lbl = catalog
                                        .get("editbox-margin-vertical")
                                        .unwrap_or("Vertical margin");
                                    if ui.available_size_before_wrap().x + 0.5 < margins_w {
                                        ui.end_row();
                                    }
                                    let left_ev = show_margin_text_input(
                                        ui,
                                        &mut state.margin_l_buf,
                                        ("edit_ml", state.target_doc_slot),
                                        left_lbl,
                                        ml,
                                        is_multi_sel,
                                        &mut state.margin_l_edited_since_focus,
                                        bar_h,
                                        enter_pressed,
                                        a11y_enabled,
                                    );
                                    let right_ev = show_margin_text_input(
                                        ui,
                                        &mut state.margin_r_buf,
                                        ("edit_mr", state.target_doc_slot),
                                        right_lbl,
                                        mr,
                                        is_multi_sel,
                                        &mut state.margin_r_edited_since_focus,
                                        bar_h,
                                        enter_pressed,
                                        a11y_enabled,
                                    );
                                    let vert_ev = show_margin_text_input(
                                        ui,
                                        &mut state.margin_v_buf,
                                        ("edit_mv", state.target_doc_slot),
                                        vert_lbl,
                                        mv,
                                        is_multi_sel,
                                        &mut state.margin_v_edited_since_focus,
                                        bar_h,
                                        enter_pressed,
                                        a11y_enabled,
                                    );
                                    if apply_numeric_box_event(
                                        doc, state, line_idx, MARGIN_L, left_ev,
                                    ) {
                                        non_text_or_multi_changed = true;
                                    }
                                    if apply_numeric_box_event(
                                        doc, state, line_idx, MARGIN_R, right_ev,
                                    ) {
                                        non_text_or_multi_changed = true;
                                    }
                                    if apply_numeric_box_event(
                                        doc, state, line_idx, MARGIN_V, vert_ev,
                                    ) {
                                        non_text_or_multi_changed = true;
                                    }
                                },
                            );

                            // ── Row 3 (1.0 * H): B I U S fn | 4 coloured "AB" buttons | green commit ✓ | Time/Frame | Show Original
                            ui.allocate_ui_with_layout(
                                Vec2::new(ui.available_width(), bar_h),
                                egui::Layout::left_to_right(egui::Align::Center)
                                    .with_main_wrap(true),
                                |ui| {
                                    ui.spacing_mut().item_spacing =
                                        Vec2::new(3.0, EDITBOX_ROW_GAP_Y);
                                    ui.spacing_mut().interact_size.y = bar_h;
                                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                                    let biu_key = (
                                        doc_id,
                                        state.target_doc_slot,
                                        doc.revision(),
                                        line_idx,
                                        sel.start,
                                    );
                                    let eff_flags = if let Some((k, cached)) =
                                        state.render_caches.biu
                                        && k == biu_key
                                    {
                                        cached
                                    } else {
                                        let computed = effective_biu_flags_at(
                                            &state.text_buf,
                                            &state.style_buf,
                                            doc.script(),
                                            sel.start,
                                        );
                                        state.render_caches.biu = Some((biu_key, computed));
                                        computed
                                    };
                                    if tag_toggle_button(
                                        ui,
                                        RichText::new("B").strong(),
                                        eff_flags[0],
                                        palette,
                                        catalog.get("editbox-bold-tip").unwrap_or("Bold (\\b1)"),
                                        catalog.get("editbox-bold-lbl").unwrap_or("Bold"),
                                        a11y_enabled,
                                        btn_side,
                                    ) {
                                        let non_text_rev = doc.non_text_revision();
                                        let mut cache = std::mem::take(&mut state.styles_cache);
                                        let res = toggle_bold(
                                            &state.text_buf,
                                            sel,
                                            &state.style_buf,
                                            cache.as_slice(doc.script(), doc_id, non_text_rev),
                                        );
                                        state.styles_cache = cache;
                                        pending_cursor_sync = Some(apply_edit_result(
                                            state, doc, line_idx, "bold", res,
                                        ));
                                        state.request_focus = true;
                                        text_only_changed = true;
                                    }
                                    if tag_toggle_button(
                                        ui,
                                        RichText::new("I").italics(),
                                        eff_flags[1],
                                        palette,
                                        catalog
                                            .get("editbox-italic-tip")
                                            .unwrap_or("Italic (\\i1)"),
                                        catalog.get("editbox-italic-lbl").unwrap_or("Italic"),
                                        a11y_enabled,
                                        btn_side,
                                    ) {
                                        let non_text_rev = doc.non_text_revision();
                                        let mut cache = std::mem::take(&mut state.styles_cache);
                                        let res = toggle_italic(
                                            &state.text_buf,
                                            sel,
                                            &state.style_buf,
                                            cache.as_slice(doc.script(), doc_id, non_text_rev),
                                        );
                                        state.styles_cache = cache;
                                        pending_cursor_sync = Some(apply_edit_result(
                                            state, doc, line_idx, "italic", res,
                                        ));
                                        state.request_focus = true;
                                        text_only_changed = true;
                                    }
                                    if tag_toggle_button(
                                        ui,
                                        RichText::new("U").underline(),
                                        eff_flags[2],
                                        palette,
                                        catalog
                                            .get("editbox-underline-tip")
                                            .unwrap_or("Underline (\\u1)"),
                                        catalog.get("editbox-underline-lbl").unwrap_or("Underline"),
                                        a11y_enabled,
                                        btn_side,
                                    ) {
                                        let non_text_rev = doc.non_text_revision();
                                        let mut cache = std::mem::take(&mut state.styles_cache);
                                        let res = toggle_underline(
                                            &state.text_buf,
                                            sel,
                                            &state.style_buf,
                                            cache.as_slice(doc.script(), doc_id, non_text_rev),
                                        );
                                        state.styles_cache = cache;
                                        pending_cursor_sync = Some(apply_edit_result(
                                            state,
                                            doc,
                                            line_idx,
                                            "underline",
                                            res,
                                        ));
                                        state.request_focus = true;
                                        text_only_changed = true;
                                    }
                                    if tag_toggle_button(
                                        ui,
                                        RichText::new("S").strikethrough(),
                                        eff_flags[3],
                                        palette,
                                        catalog
                                            .get("editbox-strike-tip")
                                            .unwrap_or("Strikeout (\\s1)"),
                                        catalog.get("editbox-strike-lbl").unwrap_or("Strikeout"),
                                        a11y_enabled,
                                        btn_side,
                                    ) {
                                        let non_text_rev = doc.non_text_revision();
                                        let mut cache = std::mem::take(&mut state.styles_cache);
                                        let res = toggle_strikeout(
                                            &state.text_buf,
                                            sel,
                                            &state.style_buf,
                                            cache.as_slice(doc.script(), doc_id, non_text_rev),
                                        );
                                        state.styles_cache = cache;
                                        pending_cursor_sync = Some(apply_edit_result(
                                            state,
                                            doc,
                                            line_idx,
                                            "strikeout",
                                            res,
                                        ));
                                        state.request_focus = true;
                                        text_only_changed = true;
                                    }
                                    let fn_resp = ui
                                        .add_sized(
                                            Vec2::new(24.0, btn_side),
                                            egui::Button::new(RichText::new("fn").italics()),
                                        )
                                        .on_hover_text(
                                            catalog
                                                .get("editbox-font-tip")
                                                .unwrap_or("Insert font override (\\fn)"),
                                        );
                                    if a11y_enabled {
                                        a11y::set_label(
                                            ui.ctx(),
                                            fn_resp.id,
                                            catalog.get("editbox-font-lbl").unwrap_or("Font"),
                                        );
                                    }
                                    if fn_resp.clicked() {
                                        deferred_font_open = true;
                                    }

                                    ui.add_space(4.0);
                                    let col_key = (
                                        doc_id,
                                        state.target_doc_slot,
                                        doc_rev,
                                        line_idx,
                                        sel.start,
                                    );
                                    if let Some((k, cached_cols)) = state.render_caches.colours
                                        && k == col_key
                                    {
                                        state.colour_swatches = cached_cols;
                                    } else {
                                        let non_text_rev = doc.non_text_revision();
                                        let style_opt = doc
                                            .script()
                                            .styles()
                                            .find(|s| {
                                                s.name().eq_ignore_ascii_case(&state.style_buf)
                                            })
                                            .or_else(|| doc.script().styles().next());
                                        let effective_style_name = style_opt
                                            .map_or(state.style_buf.as_str(), |s| s.name());
                                        let mut cache = std::mem::take(&mut state.styles_cache);
                                        let slices = effective_colour_slices_at(
                                            &state.text_buf,
                                            effective_style_name,
                                            cache.as_slice(doc.script(), doc_id, non_text_rev),
                                            sel.start,
                                        );
                                        let computed = if let Some(st) = style_opt {
                                            let base = [
                                                parse_ass_colour_rgb(st.primary_colour())
                                                    .unwrap_or(DEFAULT_COLOUR_SWATCHES[0]),
                                                parse_ass_colour_rgb(st.secondary_colour())
                                                    .unwrap_or(DEFAULT_COLOUR_SWATCHES[1]),
                                                parse_ass_colour_rgb(st.outline_colour())
                                                    .unwrap_or(DEFAULT_COLOUR_SWATCHES[2]),
                                                parse_ass_colour_rgb(st.back_colour())
                                                    .unwrap_or(DEFAULT_COLOUR_SWATCHES[3]),
                                            ];
                                            [
                                                parse_ass_colour_rgb(slices[0]).unwrap_or(base[0]),
                                                parse_ass_colour_rgb(slices[1]).unwrap_or(base[1]),
                                                parse_ass_colour_rgb(slices[2]).unwrap_or(base[2]),
                                                parse_ass_colour_rgb(slices[3]).unwrap_or(base[3]),
                                            ]
                                        } else if state.text_buf.contains('\\') {
                                            let no_style =
                                                effective_colour_slices_at("", "", &[], 0);
                                            std::array::from_fn(|i| {
                                                if slices[i] == no_style[i] {
                                                    DEFAULT_COLOUR_SWATCHES[i]
                                                } else {
                                                    parse_ass_colour_rgb(slices[i])
                                                        .unwrap_or(DEFAULT_COLOUR_SWATCHES[i])
                                                }
                                            })
                                        } else {
                                            DEFAULT_COLOUR_SWATCHES
                                        };
                                        state.styles_cache = cache;
                                        state.colour_swatches = computed;
                                        state.render_caches.colours = Some((col_key, computed));
                                    }
                                    let ab_channels: [(usize, u8, &str); 4] = [
                                        (
                                            0,
                                            1,
                                            catalog
                                                .get("editbox-color-1c")
                                                .unwrap_or("Primary colour (\\1c)"),
                                        ),
                                        (
                                            1,
                                            2,
                                            catalog
                                                .get("editbox-color-2c")
                                                .unwrap_or("Secondary colour (\\2c)"),
                                        ),
                                        (
                                            2,
                                            3,
                                            catalog
                                                .get("editbox-color-3c")
                                                .unwrap_or("Outline colour (\\3c)"),
                                        ),
                                        (
                                            3,
                                            4,
                                            catalog
                                                .get("editbox-color-4c")
                                                .unwrap_or("Shadow colour (\\4c)"),
                                        ),
                                    ];
                                    for (idx, chan, tip) in ab_channels {
                                        if paint_ab_colour_button(
                                            ui,
                                            state.colour_swatches[idx],
                                            &mut state.render_caches.ab_galleys[idx],
                                            generation,
                                            palette,
                                            tip,
                                            (a11y_enabled, btn_side),
                                        ) {
                                            if let Some(sw) = state.color_picker_override {
                                                let non_text_rev = doc.non_text_revision();
                                                let mut cache =
                                                    std::mem::take(&mut state.styles_cache);
                                                let res_opt = set_color_with_styles(
                                                    &state.text_buf,
                                                    sel,
                                                    chan,
                                                    sw.r(),
                                                    sw.g(),
                                                    sw.b(),
                                                    cache.as_slice(
                                                        doc.script(),
                                                        doc_id,
                                                        non_text_rev,
                                                    ),
                                                );
                                                state.styles_cache = cache;
                                                if let Ok(res) = res_opt {
                                                    pending_cursor_sync = Some(apply_edit_result(
                                                        state, doc, line_idx, "colour", res,
                                                    ));
                                                    state.request_focus = true;
                                                    text_only_changed = true;
                                                }
                                            } else {
                                                deferred_color_open = Some(chan);
                                            }
                                        }
                                    }

                                    ui.add_space(4.0);
                                    if paint_commit_check_button(
                                        ui,
                                        palette,
                                        a11y_enabled,
                                        catalog,
                                        btn_side,
                                    ) {
                                        let _ = commit_pending_editbox_buffers(
                                            state, doc, line_idx, timecodes,
                                        );
                                        commit_and_advance_line(state, doc, line_idx);
                                        non_text_or_multi_changed = true;
                                    }

                                    // W22 D6: Time / Frame (kept together) and Show Original move to
                                    // the next line when the rest of this one cannot hold them.
                                    let gap = ui.spacing().item_spacing.x;
                                    if ui.available_size_before_wrap().x
                                        < 6.0 + gap + state.row_fit.time_frame
                                    {
                                        ui.end_row();
                                    } else {
                                        ui.add_space(6.0);
                                    }
                                    let prev_frame_mode = state.frame_mode;
                                    let time_radio = ui.radio_value(
                                        &mut state.frame_mode,
                                        false,
                                        catalog.get("editbox-time").unwrap_or("Time"),
                                    );
                                    if time_radio.clicked() {
                                        time_radio.request_focus();
                                    }
                                    let frame_radio = ui.radio_value(
                                        &mut state.frame_mode,
                                        true,
                                        catalog.get("editbox-frame").unwrap_or("Frame"),
                                    );
                                    if frame_radio.clicked() {
                                        frame_radio.request_focus();
                                    }
                                    note_size(
                                        ui,
                                        &mut state.row_fit.time_frame,
                                        time_radio.rect.width() + gap + frame_radio.rect.width(),
                                    );
                                    if state.frame_mode != prev_frame_mode {
                                        state.dirty_time_field = None;
                                        state.focus_baseline_times = None;
                                        let (cur_start, cur_end) = state
                                            .cached_event
                                            .as_ref()
                                            .map_or((ev_start, ev_end), |ev| {
                                                (ev.start(), ev.end())
                                            });
                                        sync_time_buffers(state, cur_start, cur_end, timecodes);
                                    }

                                    if ui.available_size_before_wrap().x < state.row_fit.show_orig {
                                        ui.end_row();
                                    }
                                    let show_orig = ui.checkbox(
                                        &mut state.show_original,
                                        catalog
                                            .get("editbox-show-original")
                                            .unwrap_or("Show Original"),
                                    );
                                    if show_orig.clicked() {
                                        show_orig.request_focus();
                                    }
                                    note_size(
                                        ui,
                                        &mut state.row_fit.show_orig,
                                        show_orig.rect.width(),
                                    );
                                    let row3_gap = ui.spacing().item_spacing.x;
                                    rows_min_w[2] = row_chrome_w
                                        + 4.0 * 24.0
                                        + 24.0
                                        + 4.0 * btn_side
                                        + 24.0
                                        + 14.0
                                        + 14.0 * row3_gap
                                        + state.row_fit.time_frame
                                        + state.row_fit.show_orig
                                        + 4.0;
                                },
                            );
                        };
                        if pin_text_box {
                            let inner_max_h =
                                (ctrl_card_max_h - 2.0 * f32::from(ctrl_v_margin) - 2.0).max(24.0);
                            egui::ScrollArea::vertical()
                                .id_salt(("editbox_ctrl_scroll", target_doc_slot))
                                .min_scrolled_height(0.0)
                                .max_height(inner_max_h)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    let top = ui.cursor().top();
                                    render_ctrl_rows(ui);
                                    ctrl_natural_h = (ui.cursor().top() - top).max(0.0);
                                });
                        } else {
                            let top = ui.cursor().top();
                            render_ctrl_rows(ui);
                            ctrl_natural_h = (ui.cursor().top() - top).max(0.0);
                        }
                    });
                let ctrl_rect = ui_theme::snap_rect_px(ctrl_resp.response.rect, ppp);
                let mut ctrl_edges = Vec::new();
                let mut ctrl_buf: [egui::Shape; 2] = [egui::Shape::Noop, egui::Shape::Noop];
                ui_theme::push_cyber_elevation_edges_ppp(
                    &mut ctrl_edges,
                    ctrl_rect,
                    ppp,
                    palette,
                    2,
                    3.0,
                );
                if ctrl_edges.len() == 2 {
                    ctrl_buf[0] = ctrl_edges.swap_remove(0);
                    ctrl_buf[1] = ctrl_edges.swap_remove(0);
                    ui.painter().extend(ctrl_buf);
                } else if !ctrl_edges.is_empty() {
                    ui.painter().extend(ctrl_edges);
                }

                // Optional "Show Original" read-only preview.
                if state.show_original {
                    ui.add_enabled(
                        false,
                        TextEdit::multiline(&mut state.original_snapshot)
                            .desired_rows(2)
                            .desired_width(f32::INFINITY),
                    );
                }

                // ── Row 4: White (in Light mode) proportional UI font syntax-highlighted multiline TextEdit.
                let had_focus = ui.ctx().memory(|m| m.has_focus(edit_id));
                if had_focus {
                    if ui.input_mut(|i| i.consume_key(Modifiers::CTRL, Key::Enter)) {
                        let _ = doc.flush_amend();
                        non_text_or_multi_changed = true;
                    } else if ui.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::Enter)) {
                        let cur_sel = TextSelection::clamped(
                            state.last_sel_start_byte,
                            state.last_sel_end_byte,
                            &state.text_buf,
                        );
                        match handle_shift_enter(&state.text_buf, cur_sel, state.shift_enter_mode) {
                            ShiftEnterAction::TextEdited(res) => {
                                pending_cursor_sync = Some(apply_edit_result(
                                    state,
                                    doc,
                                    line_idx,
                                    "shift enter",
                                    res,
                                ));
                                text_only_changed = true;
                            }
                            ShiftEnterAction::CommitAndAdvance => {
                                let _ =
                                    commit_pending_editbox_buffers(state, doc, line_idx, timecodes);
                                commit_and_advance_line(state, doc, line_idx);
                                non_text_or_multi_changed = true;
                            }
                        }
                    }
                }

                let use_monospace = state.use_monospace;
                let enable_syntax = state.enable_syntax_highlighting;
                let use_custom_editbox_font = if let Some((g, avail)) =
                    state.render_caches.custom_font_avail
                    && g == generation
                {
                    avail
                } else {
                    let avail = ui.ctx().fonts_mut(|f| {
                        f.definitions()
                            .families
                            .contains_key(&state.editbox_font_family)
                    });
                    state.render_caches.custom_font_avail = Some((generation, avail));
                    avail
                };
                let edit_px = ui_theme::edit_box_font_size(ui);
                let edit_px_bits = edit_px.to_bits();
                let edit_font = if use_monospace {
                    FontId::monospace((edit_px - 0.5).max(8.0))
                } else if use_custom_editbox_font {
                    FontId::new(edit_px, state.editbox_font_family.clone())
                } else {
                    FontId::proportional(edit_px)
                };
                // W22 D7: what the panel needs so the text area keeps two whole lines under the
                // (possibly wrapped) control rows: rows + text frame margin (6 + 6) + TextEdit
                // margin (2 + 2) + 2 lines + the panel's bottom margin (6).
                let line_h = ui.fonts_mut(|f| f.row_height(&edit_font));
                let min_text_outer_h = 12.0 + 4.0 + 2.0 * line_h + 6.0;
                let extra_ctrl_h = if pin_text_box {
                    (ctrl_natural_h + 2.0 * f32::from(ctrl_v_margin) + 2.0
                        - ctrl_resp.response.rect.height())
                    .max(0.0)
                } else {
                    0.0
                };
                let need_h = (ui.cursor().top() - panel_top) + extra_ctrl_h + min_text_outer_h;
                note_size(ui, &mut state.row_fit.min_panel_h, need_h.ceil());
                note_size(
                    ui,
                    &mut state.row_fit.min_panel_w,
                    rows_min_w[0].max(rows_min_w[1]).max(rows_min_w[2]).ceil(),
                );
                let text_v_margin: i8 = if pin_text_box { 3 } else { 6 };
                let outer_h = if pin_text_box {
                    ui.available_height().max(32.0)
                } else if tight_height {
                    ui.available_height().max(min_text_outer_h)
                } else {
                    ui.available_height().max(38.0)
                };
                let inner_h = if pin_text_box {
                    (outer_h - 2.0 * f32::from(text_v_margin)).max(24.0)
                } else {
                    (outer_h - 12.0).max(26.0)
                };
                let _outer_w = ui.available_width().max(80.0);
                let bg_fill = rgba(palette.grid_bg);
                let pal_sig = palette_syntax_sig(palette);
                let mut galley_cache = state.render_caches.galley.take();
                let mut tokenizer = std::mem::take(&mut state.tokenizer);
                let mut tokenizer_text = std::mem::take(&mut state.tokenizer_text);
                let spell_needed = state.spellcheck_enabled
                    && !state.spell_errors.is_empty()
                    && state.spell_errors_key.is_some_and(|(li, _)| li == line_idx);
                let initial_text_len = state.text_buf.len();
                let initial_text_hash = if spell_needed {
                    spell_text_hash(&state.text_buf)
                } else {
                    0
                };
                let active_spell = if spell_needed {
                    active_spell_errors(
                        state.spellcheck_enabled,
                        &state.spell_errors,
                        state.spell_errors_key,
                        line_idx,
                        initial_text_hash,
                    )
                } else {
                    &[]
                };
                let spell_sig = spell_errors_sig(active_spell);
                let pre_cursor_sync = pending_cursor_sync.or_else(|| {
                    state
                        .pending_external_cursor_sync
                        .then_some((state.last_sel_start_byte, state.last_sel_end_byte))
                });
                if let Some((sel_start, sel_end)) = pre_cursor_sync {
                    let start_char = byte_to_char_idx(&state.text_buf, sel_start);
                    let end_char = byte_to_char_idx(&state.text_buf, sel_end);
                    let mut pre_te = TextEdit::load_state(ui.ctx(), edit_id).unwrap_or_default();
                    pre_te.cursor.set_char_range(Some(CCursorRange::two(
                        CCursor::new(start_char),
                        CCursor::new(end_char),
                    )));
                    pre_te.store(ui.ctx(), edit_id);
                }
                let pre_te_sel_bytes = TextEdit::load_state(ui.ctx(), edit_id)
                    .and_then(|st| st.cursor.char_range())
                    .and_then(|r| {
                        let p_c: usize = r.primary.index.into();
                        let s_c: usize = r.secondary.index.into();
                        (p_c != s_c).then(|| {
                            let pb = char_to_byte_idx(&state.text_buf, p_c);
                            let sb = char_to_byte_idx(&state.text_buf, s_c);
                            (pb.min(sb), pb.max(sb))
                        })
                    })
                    .or_else(|| {
                        let lo = state.last_sel_start_byte;
                        let hi = state.last_sel_end_byte;
                        (lo < hi
                            && hi <= state.text_buf.len()
                            && state.text_buf.is_char_boundary(lo)
                            && state.text_buf.is_char_boundary(hi))
                        .then_some((lo, hi))
                    });
                let sec_event_this_frame = ui.ctx().input(|i| {
                    i.pointer.button_down(egui::PointerButton::Secondary)
                        || i.pointer.button_pressed(egui::PointerButton::Secondary)
                        || i.pointer.button_released(egui::PointerButton::Secondary)
                        || i.events.iter().any(|ev| {
                            matches!(
                                ev,
                                egui::Event::PointerButton {
                                    button: egui::PointerButton::Secondary,
                                    ..
                                }
                            )
                        })
                });
                let frame_resp = egui::Frame::new()
                    .fill(bg_fill)
                    .corner_radius(CornerRadius::same(2))
                    .inner_margin(egui::Margin::symmetric(6, text_v_margin))
                    .show(ui, |ui| {
                        let inner_w = ui.available_width().max(64.0);
                        let mut layouter =
                            |ui: &Ui, text: &dyn egui::TextBuffer, wrap_width: f32| {
                                let s = text.as_str();
                                let wrap_bits = wrap_width.to_bits();
                                if let Some(ref c) = galley_cache
                                    && c.generation == generation
                                    && c.wrap_width_bits == wrap_bits
                                    && c.font_bits == edit_px_bits
                                    && c.use_monospace == use_monospace
                                    && c.enable_syntax_highlighting == enable_syntax
                                    && c.pal_sig == pal_sig
                                    && c.spell_sig == spell_sig
                                    && c.text == s
                                {
                                    return Arc::clone(&c.galley);
                                }
                                if enable_syntax && tokenizer_text != s {
                                    let (edit_start, old_end, new_end) =
                                        diff_edit_span(&tokenizer_text, s);
                                    tokenizer.re_tokenize_edit(s, edit_start, old_end, new_end);
                                    tokenizer_text.clear();
                                    tokenizer_text.push_str(s);
                                }
                                let (buf_spell, buf_spell_sig) = if spell_needed
                                    && s.len() == initial_text_len
                                    && spell_text_hash(s) == initial_text_hash
                                {
                                    (active_spell, spell_sig)
                                } else {
                                    (&[][..], 0)
                                };
                                let tokens_slice: &[TokenSpan] = if enable_syntax {
                                    tokenizer.tokens()
                                } else {
                                    &[]
                                };
                                let job = build_highlighted_layout_job_with_spell(
                                    s,
                                    tokens_slice,
                                    buf_spell,
                                    palette,
                                    &edit_font,
                                    wrap_width,
                                );
                                let g = ui.fonts_mut(|f| f.layout_job(job));
                                let cached_text = if let Some(mut old) = galley_cache.take() {
                                    old.text.clear();
                                    old.text.push_str(s);
                                    old.wrap_width_bits = wrap_bits;
                                    old.font_bits = edit_px_bits;
                                    old.use_monospace = use_monospace;
                                    old.enable_syntax_highlighting = enable_syntax;
                                    old.pal_sig = pal_sig;
                                    old.generation = generation;
                                    old.spell_sig = buf_spell_sig;
                                    old.galley = Arc::clone(&g);
                                    old
                                } else {
                                    CachedEditGalley {
                                        text: s.to_owned(),
                                        wrap_width_bits: wrap_bits,
                                        font_bits: edit_px_bits,
                                        use_monospace,
                                        enable_syntax_highlighting: enable_syntax,
                                        pal_sig,
                                        generation,
                                        spell_sig: buf_spell_sig,
                                        galley: Arc::clone(&g),
                                    }
                                };
                                galley_cache = Some(cached_text);
                                g
                            };

                        let mut text_scroll = egui::ScrollArea::vertical()
                            .id_salt(("editbox_text_scroll", state.target_doc_slot))
                            .auto_shrink([false, false])
                            .max_height(inner_h);
                        if pin_text_box {
                            text_scroll = text_scroll.min_scrolled_height(inner_h.min(64.0));
                        }
                        if line_switched {
                            text_scroll = text_scroll.vertical_scroll_offset(0.0);
                        }
                        text_scroll
                            .show(ui, |ui| {
                                with_safe_textedit_events(ui, |ui| {
                                    TextEdit::multiline(&mut state.text_buf)
                                        .id(edit_id)
                                        .frame(egui::Frame::NONE)
                                        .background_color(bg_fill)
                                        .desired_rows(if pin_text_box { 1 } else { 4 })
                                        .min_size(Vec2::new(inner_w, inner_h))
                                        .desired_width(f32::INFINITY)
                                        .layouter(&mut layouter)
                                        .show(ui)
                                })
                            })
                            .inner
                    });
                let output = frame_resp.inner;
                let text_box_rect = frame_resp.response.rect;
                state.last_text_edit_rect = Some(text_box_rect);
                state.render_caches.galley = galley_cache;
                state.tokenizer = tokenizer;
                state.tokenizer_text = tokenizer_text;
                state.text_has_focus = output.response.has_focus();

                let border_stroke = if state.text_has_focus || state.request_focus {
                    Stroke::new(1.5, rgba(palette.focus_ring))
                } else if is_light_palette(palette) {
                    Stroke::new(1.0, shade_color(rgba(palette.border), -28))
                } else {
                    Stroke::new(1.0, shade_color(rgba(palette.border), 32))
                };
                let mut text_box_edges = Vec::new();
                ui_theme::push_cyber_elevation_edges_ppp(
                    &mut text_box_edges,
                    text_box_rect,
                    ppp,
                    palette,
                    0,
                    2.0,
                );
                let stroke_shape = egui::Shape::rect_stroke(
                    text_box_rect,
                    CornerRadius::same(2),
                    border_stroke,
                    egui::StrokeKind::Inside,
                );
                if text_box_edges.len() == 2 {
                    let tb_buf = [
                        text_box_edges.swap_remove(0),
                        text_box_edges.swap_remove(0),
                        stroke_shape,
                    ];
                    ui.painter().extend(tb_buf);
                } else {
                    text_box_edges.push(stroke_shape);
                    ui.painter().extend(text_box_edges);
                }

                if a11y_enabled {
                    a11y::set_label_and_value(
                        ui.ctx(),
                        output.response.id,
                        catalog
                            .get("editbox-subtitle-text")
                            .unwrap_or("Subtitle Text"),
                        &state.text_buf,
                    );
                }

                if tight_height && (output.response.gained_focus() || state.request_focus) {
                    ui.scroll_to_rect(text_box_rect, None);
                }
                let focus_handoff_pending = state.request_focus && !output.response.has_focus();
                if state.request_focus {
                    output.response.request_focus();
                    if state.advance_focus_next_frame {
                        state.advance_focus_next_frame = false;
                        ui.ctx().request_repaint();
                    } else {
                        state.request_focus = false;
                    }
                }

                let mut te_state = output.state;
                let mut te_state_dirty = false;

                let cursor_sync = pending_cursor_sync.or_else(|| {
                    state
                        .pending_external_cursor_sync
                        .then_some((state.last_sel_start_byte, state.last_sel_end_byte))
                });
                // Keep pending_external_cursor_sync alive across the single focus-handoff frame so
                // toolbar clicks (B/I/U/S/AB/fn) preserve selection even when TextEdit gains focus
                // on the following frame.
                state.pending_external_cursor_sync = focus_handoff_pending && cursor_sync.is_some();
                let sec_pointer_in_box = sec_event_this_frame
                    && ui.ctx().input(|i| {
                        i.pointer
                            .interact_pos()
                            .or_else(|| i.pointer.latest_pos())
                            .is_none_or(|p| text_box_rect.contains(p))
                    });
                let preserve_sel_on_secondary = !output.response.changed()
                    && (output.response.secondary_clicked() || sec_pointer_in_box)
                    && output
                        .cursor_range
                        .is_some_and(|r| r.primary.index == r.secondary.index);
                if let Some((sel_start, sel_end)) = cursor_sync {
                    let start_char = byte_to_char_idx(&state.text_buf, sel_start);
                    let end_char = byte_to_char_idx(&state.text_buf, sel_end);
                    te_state.cursor.set_char_range(Some(CCursorRange::two(
                        CCursor::new(start_char),
                        CCursor::new(end_char),
                    )));
                    te_state_dirty = true;
                } else if preserve_sel_on_secondary && let Some((pre_lo, pre_hi)) = pre_te_sel_bytes
                {
                    // Right-clicking inside Subtitle Text must keep any active selection intact so
                    // context-menu Cut / Copy stay enabled and the highlight stays visible (`#8`).
                    state.last_sel_start_byte = pre_lo;
                    state.last_sel_end_byte = pre_hi;
                    let start_char = byte_to_char_idx(&state.text_buf, pre_lo);
                    let end_char = byte_to_char_idx(&state.text_buf, pre_hi);
                    te_state.cursor.set_char_range(Some(CCursorRange::two(
                        CCursor::new(start_char),
                        CCursor::new(end_char),
                    )));
                    te_state_dirty = true;
                } else if output.response.has_focus()
                    && let Some(range) = output.cursor_range
                {
                    let p_char: usize = range.primary.index.into();
                    let s_char: usize = range.secondary.index.into();
                    state.cursor_char_index = Some(p_char);
                    let p_byte = char_to_byte_idx(&state.text_buf, p_char);
                    let s_byte = char_to_byte_idx(&state.text_buf, s_char);
                    state.last_cursor_byte = p_byte;
                    state.last_sel_start_byte = p_byte.min(s_byte);
                    state.last_sel_end_byte = p_byte.max(s_byte);
                }

                // Ctrl+Shift+Space inserts `\h` replacing the current selection without interfering with IME.
                if output.response.has_focus()
                    && ui.input(|i| {
                        i.modifiers.ctrl && i.modifiers.shift && i.key_pressed(Key::Space)
                    })
                {
                    let cur_sel = TextSelection::clamped(
                        state.last_sel_start_byte,
                        state.last_sel_end_byte,
                        &state.text_buf,
                    );
                    let res = insert_hard_space(&state.text_buf, cur_sel);
                    let (sel_start, sel_end) =
                        apply_edit_result(state, doc, line_idx, "hard space", res);
                    let start_char = byte_to_char_idx(&state.text_buf, sel_start);
                    let end_char = byte_to_char_idx(&state.text_buf, sel_end);
                    te_state.cursor.set_char_range(Some(CCursorRange::two(
                        CCursor::new(start_char),
                        CCursor::new(end_char),
                    )));
                    te_state_dirty = true;
                    text_only_changed = true;
                }

                // Apply clipboard paste text fulfilled by host for context-menu Paste (`Part A #5`).
                if let Some(raw_paste) = state.pending_paste_text.take() {
                    let mut clean_paste = String::with_capacity(raw_paste.len());
                    let mut chars = raw_paste.chars().peekable();
                    while let Some(c) = chars.next() {
                        match c {
                            '\r' => {
                                if chars.peek() == Some(&'\n') {
                                    let _ = chars.next();
                                }
                                clean_paste.push_str(r"\N");
                            }
                            '\n' => clean_paste.push_str(r"\N"),
                            _ => clean_paste.push(c),
                        }
                    }
                    let (raw_s, raw_e) = state
                        .pending_paste_span
                        .take()
                        .unwrap_or((state.last_sel_start_byte, state.last_sel_end_byte));
                    let mut s = raw_s.min(raw_e).min(state.text_buf.len());
                    let mut e = raw_s.max(raw_e).min(state.text_buf.len());
                    while s > 0 && !state.text_buf.is_char_boundary(s) {
                        s -= 1;
                    }
                    while e < state.text_buf.len() && !state.text_buf.is_char_boundary(e) {
                        e += 1;
                    }
                    state.text_buf.replace_range(s..e, &clean_paste);
                    let new_b = s + clean_paste.len();
                    let new_c = byte_to_char_idx(&state.text_buf, new_b);
                    state.last_cursor_byte = new_b;
                    state.last_sel_start_byte = new_b;
                    state.last_sel_end_byte = new_b;
                    state.cursor_char_index = Some(new_c);
                    te_state
                        .cursor
                        .set_char_range(Some(CCursorRange::one(CCursor::new(new_c))));
                    te_state_dirty = true;
                    state.set_tokenizer_for_text_buf();
                    let _ = doc.amend_text(line_idx, "paste", &state.text_buf);
                    text_only_changed = true;
                }

                if output.response.changed() {
                    // ASS dialogue lines cannot contain raw CR/LF bytes; normalize Enter/paste to `\N`
                    // and shift the TextEdit cursor by +1 per replaced single-char newline.
                    if state.text_buf.contains(['\r', '\n']) {
                        let (p_char, s_char): (usize, usize) = output.cursor_range.map_or_else(
                            || {
                                let c = state.cursor_char_index.unwrap_or(0);
                                (c, c)
                            },
                            |r| (r.primary.index.into(), r.secondary.index.into()),
                        );
                        let (normalized, new_p, new_s) =
                            normalize_newlines_and_shift_cursors(&state.text_buf, p_char, s_char);
                        state.text_buf = normalized;
                        state.cursor_char_index = Some(new_p);
                        let p_byte = char_to_byte_idx(&state.text_buf, new_p);
                        let s_byte = char_to_byte_idx(&state.text_buf, new_s);
                        state.last_cursor_byte = p_byte;
                        state.last_sel_start_byte = p_byte.min(s_byte);
                        state.last_sel_end_byte = p_byte.max(s_byte);
                        te_state.cursor.set_char_range(Some(CCursorRange::two(
                            CCursor::new(new_p),
                            CCursor::new(new_s),
                        )));
                        te_state_dirty = true;
                        state.set_tokenizer_for_text_buf();
                    }
                    let _ = doc.amend_text(line_idx, "typing", &state.text_buf);
                    text_only_changed = true;
                }

                // Hit-test exact pointer right-click location in galley coordinates (`Part A #5`).
                if output.response.secondary_clicked()
                    && let Some(pos) = ui.ctx().input(|i| i.pointer.interact_pos())
                {
                    let local = pos - output.galley_pos;
                    let cursor = output.galley.cursor_from_pos(local);
                    let hit_byte = char_to_byte_idx(&state.text_buf, cursor.index.into());
                    state.secondary_click_byte = Some((line_idx, hit_byte));
                }

                // Right-click context menu: hit-tested spellcheck actions (only when pointer is over a flagged
                // word!) + localized Cut / Copy / Paste / Select All.
                let ctx_spell = if spell_needed {
                    let ctx_text_hash = if output.response.changed() {
                        spell_text_hash(&state.text_buf)
                    } else {
                        initial_text_hash
                    };
                    active_spell_errors(
                        state.spellcheck_enabled,
                        &state.spell_errors,
                        state.spell_errors_key,
                        line_idx,
                        ctx_text_hash,
                    )
                } else {
                    &[]
                };
                let hit_byte = state
                    .secondary_click_byte
                    .and_then(|(li, b)| (li == line_idx).then_some(b))
                    .unwrap_or(state.last_cursor_byte);
                let target_err_idx = ctx_spell
                    .iter()
                    .position(|e| hit_byte >= e.start && hit_byte <= e.end);
                let mut chosen_replacement: Option<(usize, usize, String)> = None;
                let mut pending_act: Option<SpellContextAction> = None;
                let mut ctx_undo = false;
                let mut ctx_redo = false;
                let mut ctx_cut = false;
                let mut ctx_copy = false;
                let mut ctx_paste = false;
                let mut ctx_select_all = false;
                let has_text_sel = state.last_sel_start_byte < state.last_sel_end_byte
                    && state.last_sel_end_byte <= state.text_buf.len()
                    && state.text_buf.is_char_boundary(state.last_sel_start_byte)
                    && state.text_buf.is_char_boundary(state.last_sel_end_byte);
                let has_any_text = !state.text_buf.is_empty();
                let can_ctx_undo = doc.can_undo();
                let can_ctx_redo = doc.can_redo();

                output.response.context_menu(|ui| {
                    if let Some(err) = target_err_idx.and_then(|idx| ctx_spell.get(idx)) {
                        let mut title = String::new();
                        let title_key = if err.soft {
                            "editbox-spell-tone-title"
                        } else {
                            "editbox-spell-title"
                        };
                        if !catalog.format_into(
                            title_key,
                            &[("word", err.word.as_str())],
                            &mut title,
                        ) {
                            if err.soft {
                                title = format!("Tone mark style: {}", err.word);
                            } else {
                                title = format!("Spelling: {}", err.word);
                            }
                        }
                        ui.label(RichText::new(title).strong());
                        ui.separator();
                        if err.suggestions.is_empty() {
                            ui.label(
                                catalog
                                    .get("editbox-spell-no-suggestions")
                                    .unwrap_or("No suggestions"),
                            );
                        } else {
                            for sug in &err.suggestions {
                                if ui.button(sug).clicked() {
                                    chosen_replacement = Some((err.start, err.end, sug.clone()));
                                    ui.close();
                                }
                            }
                        }
                        ui.separator();
                        if !err.soft {
                            let mut add_lbl = String::new();
                            if !catalog.format_into(
                                "editbox-spell-add-dict",
                                &[("word", err.word.as_str())],
                                &mut add_lbl,
                            ) {
                                add_lbl = format!("Add \"{}\" to dictionary", err.word);
                            }
                            if ui.button(add_lbl).clicked() {
                                pending_act =
                                    Some(SpellContextAction::AddToDictionary(err.word.clone()));
                                ui.close();
                            }
                        }
                        let mut ign_lbl = String::new();
                        if !catalog.format_into(
                            "editbox-spell-ignore-all",
                            &[("word", err.word.as_str())],
                            &mut ign_lbl,
                        ) {
                            ign_lbl = format!("Ignore All \"{}\"", err.word);
                        }
                        if ui.button(ign_lbl).clicked() {
                            pending_act =
                                Some(SpellContextAction::IgnoreInScript(err.word.clone()));
                            ui.close();
                        }
                        ui.separator();
                    }
                    if ui
                        .add_enabled(
                            can_ctx_undo,
                            egui::Button::new(catalog.get("menu-edit-undo").unwrap_or("Undo")),
                        )
                        .clicked()
                    {
                        ctx_undo = true;
                        ui.close();
                    }
                    if ui
                        .add_enabled(
                            can_ctx_redo,
                            egui::Button::new(catalog.get("menu-edit-redo").unwrap_or("Redo")),
                        )
                        .clicked()
                    {
                        ctx_redo = true;
                        ui.close();
                    }
                    ui.separator();
                    if ui
                        .add_enabled(
                            has_text_sel,
                            egui::Button::new(catalog.get("editbox-ctx-cut").unwrap_or("Cut")),
                        )
                        .clicked()
                    {
                        ctx_cut = true;
                        ui.close();
                    }
                    if ui
                        .add_enabled(
                            has_text_sel,
                            egui::Button::new(catalog.get("editbox-ctx-copy").unwrap_or("Copy")),
                        )
                        .clicked()
                    {
                        ctx_copy = true;
                        ui.close();
                    }
                    if ui
                        .button(catalog.get("editbox-ctx-paste").unwrap_or("Paste"))
                        .clicked()
                    {
                        ctx_paste = true;
                        ui.close();
                    }
                    if ui
                        .add_enabled(
                            has_any_text,
                            egui::Button::new(
                                catalog
                                    .get("editbox-ctx-select-all")
                                    .unwrap_or("Select All"),
                            ),
                        )
                        .clicked()
                    {
                        ctx_select_all = true;
                        ui.close();
                    }
                });

                if let Some((err_start, err_end, rep)) = chosen_replacement
                    && err_start <= err_end
                    && err_end <= state.text_buf.len()
                    && state.text_buf.is_char_boundary(err_start)
                    && state.text_buf.is_char_boundary(err_end)
                {
                    doc.break_coalescing();
                    state.text_buf.replace_range(err_start..err_end, &rep);
                    let new_cursor_b = err_start + rep.len();
                    let new_cursor_c = byte_to_char_idx(&state.text_buf, new_cursor_b);
                    state.last_cursor_byte = new_cursor_b;
                    state.last_sel_start_byte = new_cursor_b;
                    state.last_sel_end_byte = new_cursor_b;
                    state.cursor_char_index = Some(new_cursor_c);
                    te_state
                        .cursor
                        .set_char_range(Some(CCursorRange::one(CCursor::new(new_cursor_c))));
                    te_state_dirty = true;
                    state.set_tokenizer_for_text_buf();
                    let _ = doc.amend_text(line_idx, "spell replace", &state.text_buf);
                    text_only_changed = true;
                }
                if let Some(act) = pending_act {
                    state.pending_spell_action = Some(act);
                }
                if ctx_undo {
                    let _ = doc.flush_amend();
                    if matches!(doc.undo(), Ok(Some(_))) {
                        state.clear_pending_input_flags();
                        state.invalidate_cache();
                        state.pending_original_refresh = true;
                        state.sync_active_line(doc, timecodes);
                        let new_c = byte_to_char_idx(&state.text_buf, state.last_cursor_byte);
                        te_state
                            .cursor
                            .set_char_range(Some(CCursorRange::one(CCursor::new(new_c))));
                        te_state_dirty = true;
                        non_text_or_multi_changed = true;
                    }
                } else if ctx_redo {
                    let _ = doc.flush_amend();
                    if matches!(doc.redo(), Ok(Some(_))) {
                        state.clear_pending_input_flags();
                        state.invalidate_cache();
                        state.pending_original_refresh = true;
                        state.sync_active_line(doc, timecodes);
                        let new_c = byte_to_char_idx(&state.text_buf, state.last_cursor_byte);
                        te_state
                            .cursor
                            .set_char_range(Some(CCursorRange::one(CCursor::new(new_c))));
                        te_state_dirty = true;
                        non_text_or_multi_changed = true;
                    }
                } else if (ctx_cut || ctx_copy) && has_text_sel {
                    let s = state.last_sel_start_byte;
                    let e = state.last_sel_end_byte;
                    ui.ctx().copy_text(state.text_buf[s..e].to_owned());
                    if ctx_cut {
                        doc.break_coalescing();
                        state.text_buf.replace_range(s..e, "");
                        let new_c = byte_to_char_idx(&state.text_buf, s);
                        state.last_cursor_byte = s;
                        state.last_sel_start_byte = s;
                        state.last_sel_end_byte = s;
                        state.cursor_char_index = Some(new_c);
                        te_state
                            .cursor
                            .set_char_range(Some(CCursorRange::one(CCursor::new(new_c))));
                        te_state_dirty = true;
                        state.set_tokenizer_for_text_buf();
                        let _ = doc.amend_text(line_idx, "cut", &state.text_buf);
                        state.pending_external_cursor_sync = true;
                        state.request_focus = true;
                        text_only_changed = true;
                    }
                } else if ctx_paste {
                    let span = if has_text_sel {
                        (state.last_sel_start_byte, state.last_sel_end_byte)
                    } else {
                        (hit_byte, hit_byte)
                    };
                    state.pending_paste_span = Some(span);
                    state.request_paste = true;
                    state.request_focus = true;
                } else if ctx_select_all {
                    let total_c = state.text_buf.chars().count();
                    state.last_sel_start_byte = 0;
                    state.last_sel_end_byte = state.text_buf.len();
                    state.last_cursor_byte = state.text_buf.len();
                    state.cursor_char_index = Some(total_c);
                    te_state.cursor.set_char_range(Some(CCursorRange::two(
                        CCursor::new(0),
                        CCursor::new(total_c),
                    )));
                    te_state_dirty = true;
                    state.pending_external_cursor_sync = true;
                    state.request_focus = true;
                }

                if te_state_dirty {
                    te_state.store(ui.ctx(), output.response.id);
                }

                // Non-focus-stealing ASS tag call-tip tooltip when focused inside `{...\tag...}`.
                if state.enable_call_tips
                    && output.response.has_focus()
                    && let Some((tag_syntax, tag_desc)) = lookup_ass_call_tip_localized(
                        &state.text_buf,
                        state.last_cursor_byte,
                        catalog,
                    )
                {
                    let tip_pos = if let Some(cr) = output.cursor_range {
                        let local_r = output.galley.pos_from_cursor(cr.primary);
                        let p = output.galley_pos
                            + local_r.left_bottom().to_vec2()
                            + Vec2::new(0.0, 4.0);
                        Pos2::new(p.x, p.y.max(output.response.rect.top() - 28.0))
                    } else {
                        Pos2::new(
                            output.response.rect.left() + 6.0,
                            output.response.rect.top() - 26.0,
                        )
                    };
                    egui::Area::new(edit_id.with("call_tip"))
                        .order(egui::Order::Tooltip)
                        .interactable(false)
                        .fixed_pos(tip_pos)
                        .constrain(true)
                        .show(ui.ctx(), |ui| {
                            egui::Frame::popup(ui.style())
                                .fill(rgba(palette.panel_bg))
                                .stroke(Stroke::new(1.0, rgba(palette.border)))
                                .inner_margin(egui::Margin::symmetric(6, 3))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        ui.label(
                                            RichText::new(tag_syntax)
                                                .strong()
                                                .size(11.5)
                                                .color(rgba(palette.syntax_tag_name)),
                                        );
                                        ui.label(
                                            RichText::new(tag_desc)
                                                .size(11.5)
                                                .color(rgba(palette.text_primary)),
                                        );
                                    });
                                });
                        });
                }
            };
            if tight_height && !pin_text_box {
                egui::ScrollArea::vertical()
                    .id_salt(("editbox_panel_scroll", target_doc_slot))
                    .auto_shrink([false, false])
                    .show(ui, render_body);
            } else {
                render_body(ui);
            }
        });

    let panel_rect = panel_resp.response.rect;
    state.last_panel_rect = Some(panel_rect);
    let text_rect = state.last_text_edit_rect.unwrap_or(panel_rect);

    if deferred_font_open {
        state.open_font_dialog_internal(doc, line_idx);
        ui.ctx().request_repaint();
    } else if let Some(chan) = deferred_color_open {
        state.open_color_dialog_internal(doc, line_idx, chan);
        ui.ctx().request_repaint();
    } else if text_only_changed || non_text_or_multi_changed {
        let cur_sel = TextSelection::clamped(
            state.last_sel_start_byte,
            state.last_sel_end_byte,
            &state.text_buf,
        );
        if state.color_dialog.open
            && state.color_dialog.doc_instance_id == doc.instance_id()
            && state.color_dialog.line_idx == Some(line_idx)
        {
            state.color_dialog.sync_base_after_editbox_mutation(
                doc.instance_id(),
                doc.commit_id(),
                &state.text_buf,
                cur_sel,
            );
        }
        if state.font_dialog.open
            && state.font_dialog.doc_instance_id == doc.instance_id()
            && state.font_dialog.line_idx == Some(line_idx)
        {
            state.font_dialog.base_commit_id = doc.commit_id();
            state.font_dialog.selection = cur_sel;
        }
    }

    if state.font_dialog.open {
        let cur_text = state.text_buf.clone();
        let non_text_rev = doc.non_text_revision();
        let mut cache = std::mem::take(&mut state.styles_cache);
        let font_out = {
            let styles = cache.as_slice(doc.script(), doc_id, non_text_rev);
            state.font_dialog.show(
                ui.ctx(),
                doc,
                styles,
                &cur_text,
                [panel_rect, text_rect],
                (palette, catalog),
                state.external_help_open,
            )
        };
        state.styles_cache = cache;
        match font_out {
            font_dialog::FontDialogOutcome::None => {}
            font_dialog::FontDialogOutcome::Applied {
                doc_slot,
                new_text,
                selection,
                ..
            } => {
                if doc_slot == state.target_doc_slot {
                    state.text_buf = new_text;
                    state.last_sel_start_byte = selection.start;
                    state.last_sel_end_byte = selection.end;
                    state.last_cursor_byte = selection.end;
                    state.cursor_char_index =
                        Some(byte_to_char_idx(&state.text_buf, selection.end));
                    state.set_tokenizer_for_text_buf();
                    state.pending_external_cursor_sync = true;
                }
                state.request_focus = true;
                panel_text_changed = true;
                ui.ctx().request_repaint();
            }
            font_dialog::FontDialogOutcome::Cancelled => {
                state.request_focus = true;
                ui.ctx().request_repaint();
            }
        }
    }

    if state.color_dialog.open {
        let non_text_rev = doc.non_text_revision();
        let mut cache = std::mem::take(&mut state.styles_cache);
        let color_out = {
            let styles = cache.as_slice(doc.script(), doc_id, non_text_rev);
            state.color_dialog.show(
                ui.ctx(),
                doc,
                styles,
                &mut state.recent_color_palette,
                [panel_rect, text_rect],
                (palette, catalog),
                state.external_help_open,
            )
        };
        state.styles_cache = cache;
        match color_out {
            color_dialog::ColorDialogOutcome::None => {}
            color_dialog::ColorDialogOutcome::LivePreview {
                new_text,
                selection,
                ..
            } => {
                state.text_buf = new_text;
                state.last_sel_start_byte = selection.start;
                state.last_sel_end_byte = selection.end;
                state.last_cursor_byte = selection.end;
                state.cursor_char_index = Some(byte_to_char_idx(&state.text_buf, selection.end));
                state.set_tokenizer_for_text_buf();
                state.pending_external_cursor_sync = true;
                panel_text_changed = true;
                ui.ctx().request_repaint();
            }
            color_dialog::ColorDialogOutcome::Committed { line_idx: lidx, .. } => {
                if let Some(eff) = doc.effective_event_text(lidx) {
                    state.text_buf.clear();
                    state.text_buf.push_str(eff);
                    state.clamp_selection_bytes();
                    state.set_tokenizer_for_text_buf();
                }
                state.pending_external_cursor_sync = true;
                state.request_focus = true;
                panel_text_changed = true;
                ui.ctx().request_repaint();
            }
            color_dialog::ColorDialogOutcome::Cancelled {
                rollback_text,
                rollback_sel,
                ..
            } => {
                state.text_buf = rollback_text;
                state.last_sel_start_byte = rollback_sel.start;
                state.last_sel_end_byte = rollback_sel.end;
                state.last_cursor_byte = rollback_sel.end;
                state.cursor_char_index = Some(byte_to_char_idx(&state.text_buf, rollback_sel.end));
                state.set_tokenizer_for_text_buf();
                state.pending_external_cursor_sync = true;
                state.request_focus = true;
                panel_text_changed = true;
                ui.ctx().request_repaint();
            }
            color_dialog::ColorDialogOutcome::HelpRequested => {
                state.open_help_requested = true;
                ui.ctx().request_repaint();
            }
        }
    }

    let text_only_changed = text_only_changed || panel_text_changed;
    let any_changed = non_text_or_multi_changed || text_only_changed;
    if any_changed {
        state.sync_doc_commit_stamp(doc);
    }

    state.last_edit_kind = if non_text_or_multi_changed {
        EditBoxChangeKind::FullOrMultiRow
    } else if text_only_changed {
        EditBoxChangeKind::ActiveTextOnly
    } else {
        EditBoxChangeKind::None
    };

    any_changed
}

/// Applies Aegisub-style overwrite editing to an `H:MM:SS.cc` (10-byte) or `HH:MM:SS.cc`
/// (11-byte) time buffer when a single digit is typed or deleted, keeping the mask intact and
/// returning the next caret char index (skipping over `':'` and `'.'`).
#[must_use]
pub fn apply_time_overwrite_edit(prev: &str, buf: &mut String) -> Option<usize> {
    apply_time_overwrite_edit_with_caret(prev, buf, None)
}

fn apply_time_overwrite_insert(
    prev: &str,
    buf: &mut String,
    prev_caret: Option<usize>,
    tens_min: usize,
    tens_sec: usize,
) -> Option<usize> {
    let pb = prev.as_bytes();
    let cb = buf.as_bytes();
    let n = pb.len();
    let k = if let Some(pc) = prev_caret
        && pc <= n
        && cb[..pc] == pb[..pc]
        && cb[pc + 1..] == pb[pc..]
    {
        pc
    } else {
        let mut k = 0usize;
        while k < n && pb[k] == cb[k] {
            k += 1;
        }
        k
    };
    let inserted = cb[k];
    if cb[..k] != pb[..k] || cb[k + 1..] != pb[k..] {
        return None;
    }
    if !inserted.is_ascii_digit() {
        prev.clone_into(buf);
        return Some(k.min(n));
    }
    let mut slot = k;
    while slot < n && (pb[slot] == b':' || pb[slot] == b'.') {
        slot += 1;
    }
    if slot >= n {
        prev.clone_into(buf);
        return Some(n);
    }
    if (slot == tens_min || slot == tens_sec) && inserted > b'5' {
        prev.clone_into(buf);
        return Some(slot);
    }
    let mut out = [0u8; 11];
    out[..n].copy_from_slice(pb);
    out[slot] = inserted;
    if let Ok(s) = std::str::from_utf8(&out[..n]) {
        s.clone_into(buf);
    }
    let mut next = slot + 1;
    while next < n && (out[next] == b':' || out[next] == b'.') {
        next += 1;
    }
    Some(next)
}

fn apply_time_overwrite_delete(
    prev: &str,
    buf: &mut String,
    prev_caret: Option<usize>,
) -> Option<usize> {
    let pb = prev.as_bytes();
    let cb = buf.as_bytes();
    let n = pb.len();
    let (k, was_forward_delete) = if let Some(pc) = prev_caret
        && pc <= n
    {
        if pc > 0 && cb[..pc - 1] == pb[..pc - 1] && cb[pc - 1..] == pb[pc..] {
            (pc - 1, false)
        } else if pc < n && cb[..pc] == pb[..pc] && cb[pc..] == pb[pc + 1..] {
            (pc, true)
        } else {
            let mut k = 0usize;
            while k < n - 1 && pb[k] == cb[k] {
                k += 1;
            }
            (k, false)
        }
    } else {
        let mut k = 0usize;
        while k < n - 1 && pb[k] == cb[k] {
            k += 1;
        }
        (k, false)
    };
    if cb[..k] != pb[..k] || cb[k..] != pb[k + 1..] {
        return None;
    }
    if pb[k] == b':' || pb[k] == b'.' {
        prev.clone_into(buf);
        return Some(if was_forward_delete {
            (k + 1).min(n)
        } else {
            k
        });
    }
    let mut out = [0u8; 11];
    out[..n].copy_from_slice(pb);
    out[k] = b'0';
    if let Ok(s) = std::str::from_utf8(&out[..n]) {
        s.clone_into(buf);
    }
    Some(if was_forward_delete {
        (k + 1).min(n)
    } else {
        k
    })
}

/// Caret-aware variant of [`apply_time_overwrite_edit`] that uses `prev_caret` (from egui
/// `TextEditState` before the keystroke) to disambiguate repeated digits (e.g. Backspace inside
/// `"0:00:00.00"` or typing `'0'` in the hour field).
#[must_use]
pub fn apply_time_overwrite_edit_with_caret(
    prev: &str,
    buf: &mut String,
    prev_caret: Option<usize>,
) -> Option<usize> {
    apply_time_overwrite_edit_with_selection(prev, buf, prev_caret.map(|c| (c, c)))
}

/// Selection-aware ASS timestamp overwrite helper supporting collapsed carets, `Ctrl+A` + digit,
/// `Ctrl+A` + Backspace/Delete, multi-character selection replacement, and valid pasted timestamps
/// (`[H1]` & `#5`).
#[must_use]
pub fn apply_time_overwrite_edit_with_selection(
    prev: &str,
    buf: &mut String,
    prev_sel: Option<(usize, usize)>,
) -> Option<usize> {
    let pb = prev.as_bytes();
    let n = pb.len();
    if n != 10 && n != 11 {
        return None;
    }
    let hour_digits = n - 9;
    let colon1 = hour_digits;
    let colon2 = hour_digits + 3;
    let dot = hour_digits + 6;
    if !prev.is_ascii() || pb[colon1] != b':' || pb[colon2] != b':' || pb[dot] != b'.' {
        return None;
    }
    let tens_min = colon1 + 1;
    let tens_sec = colon2 + 1;
    if !buf.is_ascii() {
        let cb = buf.as_bytes();
        let mut k = 0usize;
        let limit = cb.len().min(n);
        while k < limit && pb[k] == cb[k] {
            k += 1;
        }
        prev.clone_into(buf);
        return Some(k.min(n));
    }
    let cb_len = buf.len();
    if let Some((p, s)) = prev_sel {
        let sel_lo = p.min(s).min(n);
        let sel_hi = p.max(s).min(n);
        if sel_lo < sel_hi
            && let Some(next_pos) = apply_time_overwrite_selection_replace(
                prev, buf, sel_lo, sel_hi, tens_min, tens_sec,
            )
        {
            return Some(next_pos);
        }
    }
    let prev_caret = prev_sel.and_then(|(p, s)| (p == s).then_some(p));
    if cb_len == n + 1 {
        return apply_time_overwrite_insert(prev, buf, prev_caret, tens_min, tens_sec);
    }
    if cb_len == n - 1 {
        return apply_time_overwrite_delete(prev, buf, prev_caret);
    }
    if (cb_len == 10 || cb_len == 11) && AssTime::parse_ass(buf).is_some() {
        let cb = buf.as_bytes();
        let hd = cb_len - 9;
        if cb[hd] == b':' && cb[hd + 3] == b':' && cb[hd + 6] == b'.' {
            return Some(cb_len);
        }
    }
    None
}

fn apply_time_overwrite_selection_replace(
    prev: &str,
    buf: &mut String,
    sel_lo: usize,
    sel_hi: usize,
    tens_min: usize,
    tens_sec: usize,
) -> Option<usize> {
    let pb = prev.as_bytes();
    let n = pb.len();
    let suffix_len = n - sel_hi;
    let cb = buf.as_bytes();
    if cb.len() < sel_lo + suffix_len
        || cb[..sel_lo] != pb[..sel_lo]
        || cb[cb.len() - suffix_len..] != pb[sel_hi..]
    {
        return None;
    }
    let inserted = &cb[sel_lo..cb.len() - suffix_len];
    if inserted.len() == 1 && !inserted[0].is_ascii_digit() {
        prev.clone_into(buf);
        return Some(sel_lo);
    }
    if inserted.len() > 1
        && let Ok(ins_str) = std::str::from_utf8(inserted)
        && (buf.len() == 10 || buf.len() == 11)
        && AssTime::parse_ass(buf).is_some()
    {
        let b = buf.as_bytes();
        let hd = b.len() - 9;
        if b[hd] == b':' && b[hd + 3] == b':' && b[hd + 6] == b'.' {
            return Some((sel_lo + ins_str.len()).min(buf.len()));
        }
    }
    let mut out = [0u8; 11];
    out[..n].copy_from_slice(pb);
    for b in &mut out[sel_lo..sel_hi] {
        if *b != b':' && *b != b'.' {
            *b = b'0';
        }
    }
    if inserted.is_empty() {
        if let Ok(s_out) = std::str::from_utf8(&out[..n]) {
            s_out.clone_into(buf);
        }
        let mut next = sel_lo;
        if next < n && (out[next] == b':' || out[next] == b'.') {
            next += 1;
        }
        return Some(next.min(n));
    }
    let mut pos = sel_lo;
    let mut any_digit = false;
    for &ch in inserted {
        if !ch.is_ascii_digit() {
            continue;
        }
        while pos < sel_hi && (out[pos] == b':' || out[pos] == b'.') {
            pos += 1;
        }
        if pos >= sel_hi {
            break;
        }
        if (pos == tens_min || pos == tens_sec) && ch > b'5' {
            if !any_digit && inserted.len() == 1 {
                prev.clone_into(buf);
                return Some(pos);
            }
            continue;
        }
        out[pos] = ch;
        any_digit = true;
        pos += 1;
    }
    if !any_digit {
        prev.clone_into(buf);
        return Some(sel_lo);
    }
    if let Ok(s_out) = std::str::from_utf8(&out[..n]) {
        s_out.clone_into(buf);
    }
    while pos < n && (out[pos] == b':' || out[pos] == b'.') {
        pos += 1;
    }
    Some(pos.min(n))
}

fn show_overwrite_time_edit(
    ui: &mut Ui,
    buf: &mut String,
    width: f32,
    bar_h: f32,
    id_salt: (&str, u8),
    overwrite_mode: bool,
) -> egui::Response {
    let field_id = ui.make_persistent_id(id_salt);
    let prev_buf: Option<([u8; 11], usize)> =
        if overwrite_mode && (buf.len() == 10 || buf.len() == 11) && buf.is_ascii() {
            let mut arr = [0u8; 11];
            let len = buf.len();
            arr[..len].copy_from_slice(buf.as_bytes());
            Some((arr, len))
        } else {
            None
        };
    let prev_sel: Option<(usize, usize)> = if prev_buf.is_some() {
        egui::text_edit::TextEditState::load(ui.ctx(), field_id).and_then(|st| {
            st.cursor.char_range().map(|r| {
                let p: usize = r.primary.index.into();
                let s: usize = r.secondary.index.into();
                (p, s)
            })
        })
    } else {
        None
    };
    let font_sz = (bar_h - 8.5).clamp(10.0, 12.5);
    let output = ui
        .allocate_ui_with_layout(
            Vec2::new(width, bar_h),
            egui::Layout::centered_and_justified(egui::Direction::LeftToRight),
            |ui| {
                with_safe_textedit_events(ui, |ui| {
                    TextEdit::singleline(buf)
                        .desired_width(width)
                        .min_size(Vec2::new(width, bar_h))
                        .font(FontId::proportional(font_sz))
                        .align(egui::Align2::CENTER_CENTER)
                        .margin(egui::Margin::symmetric(2, 1))
                        .id(field_id)
                        .show(ui)
                })
            },
        )
        .inner;
    if let Some((ref bytes, len)) = prev_buf
        && output.response.changed()
        && let Ok(prev_str) = std::str::from_utf8(&bytes[..len])
        && let Some(next_char) = apply_time_overwrite_edit_with_selection(prev_str, buf, prev_sel)
    {
        let mut state = output.state;
        let cc = CCursor::new(next_char);
        state.cursor.set_char_range(Some(CCursorRange::one(cc)));
        state.store(ui.ctx(), output.response.id);
    }
    output.response.response
}

#[allow(clippy::too_many_arguments)]
fn tag_toggle_button(
    ui: &mut Ui,
    label: RichText,
    active: bool,
    pal: &Palette,
    tooltip: &str,
    a11y_label: &str,
    a11y_enabled: bool,
    side_len: f32,
) -> bool {
    let mut btn = egui::Button::new(label);
    if active {
        let is_dark =
            (u16::from(pal.panel_bg.r) + u16::from(pal.panel_bg.g) + u16::from(pal.panel_bg.b))
                < 384;
        let active_bg = if !is_dark
            && (u16::from(pal.selection_bg.r)
                + u16::from(pal.selection_bg.g)
                + u16::from(pal.selection_bg.b))
                < 480
        {
            pal.grid_selected_bg
        } else {
            pal.selection_bg
        };
        btn = btn
            .fill(rgba(active_bg))
            .stroke(Stroke::new(1.2, rgba(pal.focus_ring)));
    }
    let resp = ui
        .add_sized(Vec2::new(24.0, side_len), btn)
        .on_hover_text(tooltip);
    if a11y_enabled {
        a11y::set_label(ui.ctx(), resp.id, a11y_label);
    }
    resp.clicked()
}

/// Computes `(edit_start, old_end, new_end)` UTF-8 char-boundary span between `old` and `new`
/// for `IncrementalTokenizer::re_tokenize_edit`.
#[inline]
fn diff_edit_span(old: &str, new: &str) -> (usize, usize, usize) {
    let ob = old.as_bytes();
    let nb = new.as_bytes();
    let min_len = ob.len().min(nb.len());
    let mut prefix = 0usize;
    while prefix < min_len && ob[prefix] == nb[prefix] {
        prefix += 1;
    }
    while prefix > 0 && (!old.is_char_boundary(prefix) || !new.is_char_boundary(prefix)) {
        prefix -= 1;
    }
    let mut suffix = 0usize;
    let max_suffix = min_len - prefix;
    while suffix < max_suffix && ob[ob.len() - 1 - suffix] == nb[nb.len() - 1 - suffix] {
        suffix += 1;
    }
    while suffix > 0
        && (!old.is_char_boundary(ob.len() - suffix) || !new.is_char_boundary(nb.len() - suffix))
    {
        suffix -= 1;
    }
    (prefix, ob.len() - suffix, nb.len() - suffix)
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod w19_g7;

mod second_sub_panel;
pub use second_sub_panel::{
    SecondSubPanelAction, SecondSubPanelState, show_second_sub_panel,
    show_second_sub_panel_localized,
};
