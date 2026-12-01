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

use ass_core::{AssEvent, AssTime, EditCommand, EventKind, ScriptFile};
use document::{CommitType, DocumentController};
use edit_box_ops::{
    ShiftEnterAction, ShiftEnterMode, TextSelection, autocomplete_actors, autocomplete_effects,
    default_fallback_timecodes, handle_shift_enter, insert_hard_space, parse_time_or_frame,
    set_color, set_font_name, toggle_bold, toggle_italic, toggle_strikeout, toggle_underline,
};
use egui::text::{ByteIndex, CCursor, CCursorRange, LayoutJob, LayoutSection, TextFormat};
use egui::{
    Color32, FontFamily, FontId, Galley, Key, Modifiers, Pos2, RichText, Sense, Stroke, TextEdit,
    Ui, Vec2,
};
use i18n_catalog::Catalog;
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
    use_monospace: bool,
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
const fn is_light_palette(pal: &Palette) -> bool {
    pal.grid_bg.r as u16 + pal.grid_bg.g as u16 + pal.grid_bg.b as u16 > 384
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

#[derive(Debug, Clone, Copy)]
struct VisCpsCache {
    line_idx: usize,
    doc_rev: u64,
    dur_cs: u32,
    max_len: usize,
    cps: u32,
}

/// Persistent UI state for the subtitle edit box.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct EditBoxState {
    pub active_line: Option<usize>,
    pub text_buf: String,
    pub original_snapshot: String,
    pub show_original: bool,
    /// Single Auto Save toggle (right of Show Original; persisted in settings).
    pub auto_save: bool,
    pub frame_mode: bool,
    pub use_monospace: bool,
    pub shift_enter_mode: ShiftEnterMode,
    pub start_buf: String,
    pub end_buf: String,
    pub dur_buf: String,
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
    cached_event: Option<AssEvent>,
    cached_event_key: Option<(u64, usize)>,
    cached_doc_rev: Option<u64>,
    event_cache_refreshes: u64,
    event_lookups: u64,
    max_len_buf: String,
    last_max_len: Option<usize>,
    max_len_galley: Option<(usize, u64, Color32, Arc<Galley>)>,
    tokenizer_sig: Option<(usize, u64)>,
    galley_epoch: ui_theme::GalleyEpoch,
    galley_cache: Option<CachedEditGalley>,
    ab_galleys: [Option<CachedAbGalley>; 4],
    biu_cache: Option<((u64, usize, usize), [bool; 4])>,
    vis_cps_cache: Option<VisCpsCache>,
}

impl Default for EditBoxState {
    fn default() -> Self {
        Self {
            active_line: None,
            text_buf: String::with_capacity(512),
            original_snapshot: String::with_capacity(512),
            show_original: false,
            auto_save: true,
            frame_mode: false,
            use_monospace: false,
            shift_enter_mode: ShiftEnterMode::InsertHardNewline,
            start_buf: String::with_capacity(16),
            end_buf: String::with_capacity(16),
            dur_buf: String::with_capacity(16),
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
            edit_style_requested: false,
            last_committed_time_edit: None,
            request_focus: false,
            colour_swatches: [
                Color32::from_rgb(20, 90, 210),
                Color32::from_rgb(210, 120, 16),
                Color32::from_rgb(40, 150, 60),
                Color32::from_rgb(90, 60, 140),
            ],
            spellcheck_enabled: true,
            spell_errors: Vec::new(),
            spell_errors_key: None,
            pending_spell_action: None,
            cached_event: None,
            cached_event_key: None,
            cached_doc_rev: None,
            event_cache_refreshes: 0,
            event_lookups: 0,
            max_len_buf: String::with_capacity(12),
            last_max_len: None,
            max_len_galley: None,
            tokenizer_sig: None,
            galley_epoch: ui_theme::GalleyEpoch::default(),
            galley_cache: None,
            ab_galleys: [None, None, None, None],
            biu_cache: None,
            vis_cps_cache: None,
        }
    }
}

impl EditBoxState {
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
        self.tokenizer_sig = Some((self.text_buf.len(), spell_text_hash(&self.text_buf)));
    }

    /// Synchronizes buffers when the active line or document revision changes, reusing the cached
    /// [`AssEvent`] snapshot on idle frames and during in-place same-line text amends.
    pub fn sync_active_line(&mut self, doc: &DocumentController, timecodes: Option<&Timecodes>) {
        let active = doc.active_line();
        let doc_rev = doc.revision();
        let non_text_rev = doc.non_text_revision();

        if self.active_line == active && self.cached_doc_rev == Some(doc_rev) {
            return;
        }

        let Some(idx) = active else {
            self.active_line = None;
            self.cursor_char_index = None;
            self.cached_event = None;
            self.cached_event_key = None;
            self.cached_doc_rev = Some(doc_rev);
            self.text_buf.clear();
            self.original_snapshot.clear();
            self.style_buf.clear();
            self.actor_buf.clear();
            self.effect_buf.clear();
            self.tokenizer_sig = None;
            return;
        };

        // Fast path: same active line and only an in-place `amend_text` bumped `doc_rev`.
        if self.active_line == Some(idx)
            && self.cached_event_key == Some((non_text_rev, idx))
            && self.cached_event.is_some()
        {
            if let Some(text) = doc.effective_event_text(idx)
                && self.text_buf != text
            {
                self.text_buf.clear();
                self.text_buf.push_str(text);
                self.set_tokenizer_for_text_buf();
            }
            self.cached_doc_rev = Some(doc_rev);
            self.event_cache_refreshes = self.event_cache_refreshes.saturating_add(1);
            return;
        }

        let line_changed = self.active_line != Some(idx);
        self.active_line = Some(idx);
        self.cached_doc_rev = Some(doc_rev);
        self.text_buf.clear();
        if line_changed {
            self.cursor_char_index = None;
            self.original_snapshot.clear();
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
            if line_changed {
                self.original_snapshot.push_str(ev.text());
            }
            self.style_buf.push_str(ev.style());
            self.actor_buf.push_str(ev.name());
            self.effect_buf.push_str(ev.effect());
            sync_time_buffers(self, ev.start(), ev.end(), timecodes);
            self.set_tokenizer_for_text_buf();
            let style_opt = doc
                .script()
                .styles()
                .find(|st| st.name().eq_ignore_ascii_case(ev.style()))
                .or_else(|| doc.script().styles().next());
            if let Some(st) = style_opt {
                self.colour_swatches = [
                    parse_ass_colour_rgb(st.primary_colour()).unwrap_or(Color32::WHITE),
                    parse_ass_colour_rgb(st.secondary_colour())
                        .unwrap_or(Color32::from_rgb(255, 0, 0)),
                    parse_ass_colour_rgb(st.outline_colour()).unwrap_or(Color32::BLACK),
                    parse_ass_colour_rgb(st.back_colour()).unwrap_or(Color32::BLACK),
                ];
            }
            self.cached_event = Some(ev);
            self.cached_event_key = Some((non_text_rev, idx));
            self.event_cache_refreshes = self.event_cache_refreshes.saturating_add(1);
        } else {
            self.cached_event = None;
            self.cached_event_key = None;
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

#[inline]
fn push_layout_section(
    sections: &mut Vec<LayoutSection>,
    start: usize,
    end: usize,
    color: Color32,
    underline: Stroke,
    font_id: &FontId,
) {
    if end <= start {
        return;
    }
    let start_idx = ByteIndex(start);
    let end_idx = ByteIndex(end);
    if let Some(last) = sections.last_mut()
        && last.byte_range.end == start_idx
        && last.format.color == color
        && last.format.underline == underline
    {
        last.byte_range.end = end_idx;
        return;
    }
    let mut format = TextFormat::simple(fast_clone_font_id(font_id), color);
    format.underline = underline;
    sections.push(LayoutSection {
        leading_space: 0.0,
        byte_range: start_idx..end_idx,
        format,
    });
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
#[allow(clippy::too_many_lines)]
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
        sections: Vec::with_capacity(cap),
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
    let plain_col = colors[0];
    let is_ascii = text.is_ascii();

    if spell_errors.is_empty() {
        let mut cursor = 0usize;
        for span in spans {
            let start = span.start.min(text_len);
            let end = span.end.min(text_len);
            if start > cursor
                && (is_ascii || (text.is_char_boundary(cursor) && text.is_char_boundary(start)))
            {
                push_layout_section(
                    &mut job.sections,
                    cursor,
                    start,
                    plain_col,
                    Stroke::NONE,
                    font_id,
                );
            }
            if end > start
                && (is_ascii || (text.is_char_boundary(start) && text.is_char_boundary(end)))
            {
                let col = colors[token_kind_index(span.kind)];
                push_layout_section(&mut job.sections, start, end, col, Stroke::NONE, font_id);
                cursor = end;
            }
        }
        if cursor < text_len && (is_ascii || text.is_char_boundary(cursor)) {
            push_layout_section(
                &mut job.sections,
                cursor,
                text_len,
                plain_col,
                Stroke::NONE,
                font_id,
            );
        }
        return job;
    }

    let hard_stroke = Stroke::new(1.5, Color32::from_rgb(224, 52, 52));
    let soft_stroke = Stroke::new(1.0, rgba(palette.warning));
    let mut err_idx = 0usize;
    while err_idx < spell_errors.len() {
        let err = &spell_errors[err_idx];
        if err.start >= err.end
            || err.end > text_len
            || (!is_ascii && (!text.is_char_boundary(err.start) || !text.is_char_boundary(err.end)))
        {
            err_idx += 1;
        } else {
            break;
        }
    }

    let mut append_seg =
        |sections: &mut Vec<LayoutSection>, seg_s: usize, seg_e: usize, col: Color32| {
            if seg_e <= seg_s
                || (!is_ascii && (!text.is_char_boundary(seg_s) || !text.is_char_boundary(seg_e)))
            {
                return;
            }
            if err_idx >= spell_errors.len() || spell_errors[err_idx].start >= seg_e {
                push_layout_section(sections, seg_s, seg_e, col, Stroke::NONE, font_id);
                return;
            }
            let mut pos = seg_s;
            while err_idx < spell_errors.len() {
                let err = &spell_errors[err_idx];
                if err.end <= pos
                    || err.start >= err.end
                    || err.end > text_len
                    || (!is_ascii
                        && (!text.is_char_boundary(err.start) || !text.is_char_boundary(err.end)))
                {
                    err_idx += 1;
                } else {
                    break;
                }
            }
            let mut k = err_idx;
            while k < spell_errors.len() {
                let err = &spell_errors[k];
                if err.start >= err.end
                    || err.end > text_len
                    || (!is_ascii
                        && (!text.is_char_boundary(err.start) || !text.is_char_boundary(err.end)))
                {
                    if k == err_idx {
                        err_idx += 1;
                    }
                    k += 1;
                    continue;
                }
                if err.end <= pos {
                    if k == err_idx {
                        err_idx += 1;
                    }
                    k += 1;
                    continue;
                }
                if err.start >= seg_e {
                    break;
                }
                let ov_s = err.start.max(pos);
                let ov_e = err.end.min(seg_e);
                if ov_s > pos {
                    push_layout_section(sections, pos, ov_s, col, Stroke::NONE, font_id);
                }
                if ov_e > ov_s {
                    let stroke = if err.soft { soft_stroke } else { hard_stroke };
                    push_layout_section(sections, ov_s, ov_e, col, stroke, font_id);
                    pos = ov_e;
                }
                if err.end <= seg_e {
                    if k == err_idx {
                        err_idx += 1;
                    }
                    k += 1;
                } else {
                    break;
                }
            }
            if pos < seg_e {
                push_layout_section(sections, pos, seg_e, col, Stroke::NONE, font_id);
            }
        };

    let mut cursor = 0usize;
    for span in spans {
        let start = span.start.min(text_len);
        let end = span.end.min(text_len);
        if start > cursor {
            append_seg(&mut job.sections, cursor, start, plain_col);
        }
        if end > start {
            let col = colors[token_kind_index(span.kind)];
            append_seg(&mut job.sections, start, end, col);
            cursor = end;
        }
    }
    if cursor < text_len {
        append_seg(&mut job.sections, cursor, text_len, plain_col);
    }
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
        let fallback;
        let tc = if let Some(tc) = timecodes {
            tc
        } else {
            fallback = default_fallback_timecodes();
            &fallback
        };
        let sf = tc.time_cs_to_frame(start.as_cs(), TimeType::Start);
        let ef = tc.time_cs_to_frame(end.as_cs(), TimeType::End);
        let _ = write!(out, "{}", ef.saturating_sub(sf));
        return;
    }
    let dur = AssTime::from_cs(end.as_cs().saturating_sub(start.as_cs()));
    format_time_field_typed(dur, false, TimeType::Exact, None, out);
}

/// Refreshes Start, End, and Duration text buffers from `start` / `end`.
fn sync_time_buffers(
    state: &mut EditBoxState,
    start: AssTime,
    end: AssTime,
    timecodes: Option<&Timecodes>,
) {
    format_time_field_typed(
        start,
        state.frame_mode,
        TimeType::Start,
        timecodes,
        &mut state.start_buf,
    );
    format_time_field_typed(
        end,
        state.frame_mode,
        TimeType::End,
        timecodes,
        &mut state.end_buf,
    );
    format_duration_field(start, end, state.frame_mode, timecodes, &mut state.dur_buf);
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
    let mut after = ev_snapshot.clone();
    let mut duration_frames: Option<u32> = None;
    let desc = match field {
        TimeFieldKind::Start => {
            let Ok(new_start) = parse_time_or_frame(
                &state.start_buf,
                state.frame_mode,
                TimeType::Start,
                timecodes,
            ) else {
                sync_time_buffers(state, ev_snapshot.start(), ev_snapshot.end(), timecodes);
                return false;
            };
            if new_start == ev_snapshot.start() {
                sync_time_buffers(state, ev_snapshot.start(), ev_snapshot.end(), timecodes);
                return false;
            }
            after.set_start(new_start);
            if after.end() < new_start {
                after.set_end(new_start);
            }
            "edit start time"
        }
        TimeFieldKind::End => {
            let Ok(new_end) =
                parse_time_or_frame(&state.end_buf, state.frame_mode, TimeType::End, timecodes)
            else {
                sync_time_buffers(state, ev_snapshot.start(), ev_snapshot.end(), timecodes);
                return false;
            };
            if new_end == ev_snapshot.end() {
                sync_time_buffers(state, ev_snapshot.start(), ev_snapshot.end(), timecodes);
                return false;
            }
            after.set_end(new_end);
            if after.start() > new_end {
                after.set_start(new_end);
            }
            "edit end time"
        }
        TimeFieldKind::Duration => {
            let parsed_end = if state.frame_mode {
                state.dur_buf.trim().parse::<u32>().ok().map(|frames| {
                    duration_frames = Some(frames);
                    let fallback;
                    let tc = if let Some(tc) = timecodes {
                        tc
                    } else {
                        fallback = default_fallback_timecodes();
                        &fallback
                    };
                    let sf = tc.time_cs_to_frame(ev_snapshot.start().as_cs(), TimeType::Start);
                    AssTime::from_cs(tc.frame_to_time_cs(sf.saturating_add(frames), TimeType::End))
                })
            } else {
                AssTime::parse_ass(state.dur_buf.trim()).map(|dur| {
                    AssTime::from_cs(ev_snapshot.start().as_cs().saturating_add(dur.as_cs()))
                })
            };
            let Some(new_end) = parsed_end else {
                sync_time_buffers(state, ev_snapshot.start(), ev_snapshot.end(), timecodes);
                return false;
            };
            if new_end == ev_snapshot.end() {
                sync_time_buffers(state, ev_snapshot.start(), ev_snapshot.end(), timecodes);
                return false;
            }
            after.set_end(new_end);
            "edit duration"
        }
    };

    let (new_start, new_end) = (after.start(), after.end());
    let changed_start = new_start != ev_snapshot.start();
    let changed_end = new_end != ev_snapshot.end();

    let mut targets: Vec<usize> = doc.selection().to_vec();
    targets.push(line_idx);
    targets.sort_unstable();
    targets.dedup();
    let cmd = if targets.len() <= 1 {
        EditCommand::ModifyEvent {
            index: line_idx,
            before: Box::new(ev_snapshot.clone()),
            after: Box::new(after),
        }
    } else {
        let mut cmds = Vec::with_capacity(targets.len());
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
        for idx in targets {
            let Some(ev) = doc
                .script()
                .events_section()
                .and_then(|s| s.get_event(idx))
                .cloned()
            else {
                continue;
            };
            let mut next = ev.clone();
            match field {
                TimeFieldKind::Start => {
                    next.set_start(new_start);
                    if next.end() < new_start {
                        next.set_end(new_start);
                    }
                }
                TimeFieldKind::End => {
                    next.set_end(new_end);
                    if next.start() > new_end {
                        next.set_start(new_end);
                    }
                }
                TimeFieldKind::Duration => {
                    if let (Some(frames), Some(tc)) = (duration_frames, frame_tc) {
                        let sf = tc.time_cs_to_frame(ev.start().as_cs(), TimeType::Start);
                        next.set_end(AssTime::from_cs(
                            tc.frame_to_time_cs(sf.saturating_add(frames), TimeType::End),
                        ));
                    } else {
                        next.set_end(AssTime::from_cs(
                            ev.start().as_cs().saturating_add(dur_delta),
                        ));
                    }
                }
            }
            if next != ev {
                cmds.push(EditCommand::ModifyEvent {
                    index: idx,
                    before: Box::new(ev),
                    after: Box::new(next),
                });
            }
        }
        EditCommand::Batch(cmds)
    };

    if doc.commit(desc, cmd, CommitType::TIMES).is_ok() {
        state.last_committed_time_edit = Some((line_idx, changed_start, changed_end));
        state.cached_event = doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(line_idx))
            .cloned();
        if state.active_line == Some(line_idx) {
            state.cached_event_key = Some((doc.non_text_revision(), line_idx));
            state.cached_doc_rev = Some(doc.revision());
        }
        sync_time_buffers(state, new_start, new_end, timecodes);
        true
    } else {
        false
    }
}

/// Which of the three edit-box timing fields is being committed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeFieldKind {
    Start,
    End,
    Duration,
}

/// Computes the maximum visible character length of any `\N`-separated line (Aegisub edit-box
/// counter) plus CPS (0 allocations).
#[inline]
#[must_use]
pub fn count_visible_chars_and_cps(text: &str, dur_cs: u32) -> (usize, u32) {
    let mut total_chars = 0usize;
    let mut cur_line_chars = 0usize;
    let mut max_line_chars = 0usize;
    let mut in_tag = false;
    let mut prev_bs = false;
    for ch in text.chars() {
        if in_tag {
            if ch == '}' {
                in_tag = false;
            }
            continue;
        }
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
        if ch == '{' {
            in_tag = true;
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
/// colour (primary, secondary, outline, shadow) on a normal white button.
fn paint_ab_colour_button(
    ui: &mut Ui,
    fg_color: Color32,
    cached: &mut Option<CachedAbGalley>,
    generation: u64,
    pal: &Palette,
    tooltip: &str,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(22.0, 22.0), Sense::click());
    let is_light = is_light_palette(pal);
    let bg = if resp.hovered() {
        if is_light {
            Color32::from_rgb(238, 244, 252)
        } else {
            Color32::from_rgb(224, 228, 236)
        }
    } else if is_light {
        Color32::WHITE
    } else {
        Color32::from_rgb(238, 238, 240)
    };
    let galley = match cached {
        Some(entry) if entry.generation == generation && entry.color == fg_color => {
            Arc::clone(&entry.galley)
        }
        slot => {
            let g = ui.fonts_mut(|f| {
                f.layout_no_wrap("AB".to_owned(), FontId::proportional(10.5), fg_color)
            });
            *slot = Some(CachedAbGalley {
                color: fg_color,
                generation,
                galley: Arc::clone(&g),
            });
            g
        }
    };
    let p = ui.painter();
    p.rect_filled(rect, 2.0, bg);
    p.rect_stroke(
        rect,
        2.0,
        Stroke::new(1.0, rgba(pal.border)),
        egui::StrokeKind::Inside,
    );
    let lum = (u32::from(fg_color.r()) * 299
        + u32::from(fg_color.g()) * 587
        + u32::from(fg_color.b()) * 114)
        / 1000;
    if lum > 200 {
        p.rect_filled(rect.shrink(2.0), 1.5, Color32::from_rgb(76, 82, 92));
    }
    let gsize = galley.size();
    p.galley(
        Pos2::new(
            rect.center().x - gsize.x * 0.5,
            rect.center().y - gsize.y * 0.5,
        ),
        galley,
        fg_color,
    );
    resp.on_hover_text(tooltip).clicked()
}

/// Paints a vector green checkmark commit button (avoids Unicode `"✓"` glyph lookup).
fn paint_commit_check_button(ui: &mut Ui, pal: &Palette) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(22.0, 22.0), Sense::click());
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
    let st = Stroke::new(1.8, Color32::from_rgb(38, 168, 84));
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
    resp.on_hover_text("Commit changes (Ctrl+Enter)").clicked()
}

/// Paints a spin box with compact up/down arrows (no text prefix, matching Aegisub Layer).
fn layer_spin_box(ui: &mut Ui, value: &mut i32, pal: &Palette) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 1.0;
        changed |= ui
            .add(
                egui::DragValue::new(value)
                    .speed(1)
                    .range(0..=9999)
                    .fixed_decimals(0),
            )
            .on_hover_text("Layer")
            .changed();
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let (up_r, up_resp) = ui.allocate_exact_size(Vec2::new(11.0, 11.0), Sense::click());
            let (dn_r, dn_resp) = ui.allocate_exact_size(Vec2::new(11.0, 11.0), Sense::click());
            let p = ui.painter();
            let fg = rgba(pal.text_primary);
            let bd = Stroke::new(0.8, rgba(pal.border));
            let arrow_st = Stroke::new(1.2, fg);
            p.rect_filled(
                up_r,
                1.0,
                if up_resp.hovered() {
                    rgba(pal.hover)
                } else {
                    rgba(pal.toolbar_bg)
                },
            );
            p.rect_stroke(up_r, 1.0, bd, egui::StrokeKind::Inside);
            let uc = up_r.center();
            p.line_segment(
                [
                    Pos2::new(uc.x - 2.5, uc.y + 1.2),
                    Pos2::new(uc.x, uc.y - 1.5),
                ],
                arrow_st,
            );
            p.line_segment(
                [
                    Pos2::new(uc.x, uc.y - 1.5),
                    Pos2::new(uc.x + 2.5, uc.y + 1.2),
                ],
                arrow_st,
            );
            p.rect_filled(
                dn_r,
                1.0,
                if dn_resp.hovered() {
                    rgba(pal.hover)
                } else {
                    rgba(pal.toolbar_bg)
                },
            );
            p.rect_stroke(dn_r, 1.0, bd, egui::StrokeKind::Inside);
            let dc = dn_r.center();
            p.line_segment(
                [
                    Pos2::new(dc.x - 2.5, dc.y - 1.2),
                    Pos2::new(dc.x, dc.y + 1.5),
                ],
                arrow_st,
            );
            p.line_segment(
                [
                    Pos2::new(dc.x, dc.y + 1.5),
                    Pos2::new(dc.x + 2.5, dc.y - 1.2),
                ],
                arrow_st,
            );
            if up_resp.clicked() {
                *value = (*value + 1).min(9999);
                changed = true;
            }
            if dn_resp.clicked() {
                *value = (*value - 1).max(0);
                changed = true;
            }
        });
    });
    changed
}

/// Renders an editable combo (`TextEdit` + compact dropdown arrow whose suggestions are computed
/// lazily ONLY when the popup is open, avoiding 200k-line script scans per frame).
fn editable_combo(
    ui: &mut Ui,
    id_salt: &str,
    buf: &mut String,
    hint: &str,
    width: f32,
    script: &ScriptFile,
    suggest_fn: fn(&ScriptFile, &str, usize) -> Vec<String>,
) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        let resp = ui.add(
            TextEdit::singleline(buf)
                .desired_width(width)
                .hint_text(hint)
                .id_salt(id_salt),
        );
        if resp.changed() {
            changed = true;
        }
        egui::ComboBox::from_id_salt((id_salt, "dd"))
            .width(14.0)
            .selected_text("")
            .show_ui(ui, |ui| {
                let suggestions = suggest_fn(script, buf, 8);
                if suggestions.is_empty() {
                    ui.weak("(none)");
                } else {
                    for s in &suggestions {
                        if ui.selectable_label(buf == s, s).clicked() {
                            buf.clone_from(s);
                            changed = true;
                        }
                    }
                }
            });
    });
    changed
}

/// Commits a field mutation across all currently selected events (or `fallback_line` if
/// selection is empty) as a single undoable command (`ModifyEvent` or `Batch`).
fn commit_field_for_selection(
    doc: &mut DocumentController,
    fallback_line: usize,
    desc: &str,
    mut mutate: impl FnMut(&mut AssEvent),
) {
    let mut indices: Vec<usize> = doc.selection().to_vec();
    if indices.is_empty() {
        indices.push(fallback_line);
    }
    indices.sort_unstable();
    indices.dedup();
    let mut cmds = Vec::with_capacity(indices.len());
    if let Some(sec) = doc.script().events_section() {
        for idx in indices {
            if let Some(before) = sec.get_event(idx) {
                let mut after = before.clone();
                mutate(&mut after);
                if after != *before {
                    cmds.push(EditCommand::ModifyEvent {
                        index: idx,
                        before: Box::new(before.clone()),
                        after: Box::new(after),
                    });
                }
            }
        }
    }
    if cmds.is_empty() {
        return;
    }
    let cmd = if cmds.len() == 1 {
        cmds.remove(0)
    } else {
        EditCommand::Batch(cmds)
    };
    let _ = doc.commit(desc, cmd, CommitType::TEXT);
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
    state.set_tokenizer_for_text_buf();
    let _ = doc.amend_text(line_idx, desc, &state.text_buf);
    (res.selection.start, res.selection.end)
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
    state.sync_active_line(doc, timecodes);
    // Cached galleys are only reused while egui has not invalidated its layouts (atlas reset,
    // new fonts / pixels-per-point); see `GalleyEpoch`.
    let generation = state.galley_epoch.sync(ui.ctx());
    let Some(line_idx) = state.active_line else {
        return false;
    };
    let Some(ev_ref) = state.cached_event.as_ref() else {
        return false;
    };
    let mut is_comment = ev_ref.kind() == EventKind::Comment;
    let mut layer = ev_ref.layer();
    let mut ml = ev_ref.margin_l();
    let mut mr = ev_ref.margin_r();
    let mut mv = ev_ref.margin_v();
    let ev_start = ev_ref.start();
    let ev_end = ev_ref.end();
    let dur_cs = ev_end.as_cs().saturating_sub(ev_start.as_cs());

    let mut changed = false;
    let mut pending_cursor_sync: Option<(usize, usize)> = None;
    let doc_rev = doc.revision();
    let (max_line_len, _cps) = match state.vis_cps_cache {
        Some(c) if c.line_idx == line_idx && c.doc_rev == doc_rev && c.dur_cs == dur_cs => {
            (c.max_len, c.cps)
        }
        _ => {
            let (max_len, cps) = count_visible_chars_and_cps(&state.text_buf, dur_cs);
            state.vis_cps_cache = Some(VisCpsCache {
                line_idx,
                doc_rev,
                dur_cs,
                max_len,
                cps,
            });
            (max_len, cps)
        }
    };
    let sel = TextSelection::clamped(
        state.last_sel_start_byte,
        state.last_sel_end_byte,
        &state.text_buf,
    );

    // ── Row 1 (Aegisub 3.5.1): Comment | Style combo | Edit | Actor combo | Effect combo | char count
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), 22.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if ui
                .checkbox(
                    &mut is_comment,
                    catalog.get("panel-edit-comment").unwrap_or("Comment"),
                )
                .changed()
            {
                let kind = if is_comment {
                    EventKind::Comment
                } else {
                    EventKind::Dialogue
                };
                commit_field_for_selection(doc, line_idx, "toggle comment", |ev| {
                    ev.set_kind(kind);
                });
                changed = true;
            }

            let style_w = (ui.available_width() * 0.24).clamp(100.0, 160.0);
            let mut style_changed = false;
            egui::ComboBox::from_id_salt("edit_style_combo")
                .width(style_w)
                .selected_text(&state.style_buf)
                .show_ui(ui, |ui| {
                    let mut any_style = false;
                    for st in doc.script().styles() {
                        any_style = true;
                        let name = st.name();
                        if ui.selectable_label(state.style_buf == name, name).clicked()
                            && state.style_buf != name
                        {
                            state.style_buf.clear();
                            state.style_buf.push_str(name);
                            style_changed = true;
                        }
                    }
                    if !any_style
                        && ui
                            .selectable_label(state.style_buf == "Default", "Default")
                            .clicked()
                        && state.style_buf != "Default"
                    {
                        state.style_buf.clear();
                        state.style_buf.push_str("Default");
                        style_changed = true;
                    }
                });
            if style_changed {
                let new_style = state.style_buf.clone();
                commit_field_for_selection(doc, line_idx, "change style", |ev| {
                    ev.set_style(new_style.clone());
                });
                changed = true;
            }
            if ui
                .add_sized(
                    Vec2::new(40.0, 22.0),
                    egui::Button::new(catalog.get("btn-edit").unwrap_or("Edit")),
                )
                .on_hover_text("Edit active style")
                .clicked()
            {
                state.edit_style_requested = true;
            }

            // Match Aegisub 3.5.1: balanced Actor & Effect combos with right-aligned char-count box.
            let len_box_w = 34.0;
            let rem_for_combos = (ui.available_width() - len_box_w - 54.0).max(80.0);
            let actor_w = (rem_for_combos * 0.46).clamp(50.0, 190.0);
            let effect_w = (rem_for_combos - actor_w).max(50.0);

            if editable_combo(
                ui,
                "edit_actor",
                &mut state.actor_buf,
                catalog.get("grid-col-actor").unwrap_or("Actor"),
                actor_w,
                doc.script(),
                autocomplete_actors,
            ) {
                let new_actor = state.actor_buf.clone();
                commit_field_for_selection(doc, line_idx, "change actor", |ev| {
                    ev.set_name(new_actor.clone());
                });
                changed = true;
            }

            if editable_combo(
                ui,
                "edit_effect",
                &mut state.effect_buf,
                catalog.get("grid-col-effect").unwrap_or("Effect"),
                effect_w,
                doc.script(),
                autocomplete_effects,
            ) {
                let new_effect = state.effect_buf.clone();
                commit_field_for_selection(doc, line_idx, "change effect", |ev| {
                    ev.set_effect(new_effect.clone());
                });
                changed = true;
            }

            // Max line length readout with full 4-side border and small right margin.
            if state.last_max_len != Some(max_line_len) {
                state.max_len_buf.clear();
                let _ = write!(state.max_len_buf, "{max_line_len}");
                state.last_max_len = Some(max_line_len);
            }
            let (box_rect, box_resp) =
                ui.allocate_exact_size(Vec2::new(len_box_w, 22.0), egui::Sense::hover());
            let bp = ui.painter();
            bp.rect_filled(box_rect, 2.0, rgba(palette.panel_bg));
            bp.rect_stroke(
                box_rect,
                2.0,
                Stroke::new(1.0, rgba(palette.border)),
                egui::StrokeKind::Inside,
            );
            let cnt_col = rgba(palette.text_secondary);
            let cnt_galley = match &state.max_len_galley {
                Some((n, g, c, gal)) if *n == max_line_len && *g == generation && *c == cnt_col => {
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
                    state.max_len_galley =
                        Some((max_line_len, generation, cnt_col, Arc::clone(&gal)));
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
            let _ = box_resp.on_hover_text("Maximum line length (characters)");
            ui.add_space(4.0);
        },
    );

    // ── Row 2 (Aegisub 3.5.1): Layer spin box | Start | End | Duration | Margin L R V
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), 22.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.spacing_mut().interact_size.y = 22.0;
            if layer_spin_box(ui, &mut layer, palette) {
                commit_field_for_selection(doc, line_idx, "change layer", |ev| {
                    ev.set_layer(layer);
                });
                changed = true;
            }
            let enter_pressed = ui.input(|i| i.key_pressed(Key::Enter));
            let start_resp = show_overwrite_time_edit(
                ui,
                &mut state.start_buf,
                82.0,
                ("edit_start", line_idx),
                !state.frame_mode,
            )
            .on_hover_text(catalog.get("grid-col-start").unwrap_or("Start"));
            if (start_resp.lost_focus() || (start_resp.has_focus() && enter_pressed))
                && let Some(ev_snap) = state.cached_event.clone()
                && commit_time_field(
                    doc,
                    state,
                    line_idx,
                    &ev_snap,
                    TimeFieldKind::Start,
                    timecodes,
                )
            {
                changed = true;
            }
            let end_resp = show_overwrite_time_edit(
                ui,
                &mut state.end_buf,
                82.0,
                ("edit_end", line_idx),
                !state.frame_mode,
            )
            .on_hover_text(catalog.get("grid-col-end").unwrap_or("End"));
            if (end_resp.lost_focus() || (end_resp.has_focus() && enter_pressed))
                && let Some(ev_snap) = state.cached_event.clone()
                && commit_time_field(
                    doc,
                    state,
                    line_idx,
                    &ev_snap,
                    TimeFieldKind::End,
                    timecodes,
                )
            {
                changed = true;
            }
            let dur_resp = show_overwrite_time_edit(
                ui,
                &mut state.dur_buf,
                82.0,
                ("edit_dur", line_idx),
                !state.frame_mode,
            )
            .on_hover_text("Duration");
            if (dur_resp.lost_focus() || (dur_resp.has_focus() && enter_pressed))
                && let Some(ev_snap) = state.cached_event.clone()
                && commit_time_field(
                    doc,
                    state,
                    line_idx,
                    &ev_snap,
                    TimeFieldKind::Duration,
                    timecodes,
                )
            {
                changed = true;
            }

            // Plain margin number boxes (no "L:", "R:", "V:" prefixes).
            let left_changed = ui
                .add(egui::DragValue::new(&mut ml).range(0..=9999))
                .on_hover_text("Left margin")
                .changed();
            let right_changed = ui
                .add(egui::DragValue::new(&mut mr).range(0..=9999))
                .on_hover_text("Right margin")
                .changed();
            let vert_changed = ui
                .add(egui::DragValue::new(&mut mv).range(0..=9999))
                .on_hover_text("Vertical margin")
                .changed();
            if left_changed || right_changed || vert_changed {
                commit_field_for_selection(doc, line_idx, "change margins", |ev| {
                    if left_changed {
                        ev.set_margin_l(ml);
                    }
                    if right_changed {
                        ev.set_margin_r(mr);
                    }
                    if vert_changed {
                        ev.set_margin_v(mv);
                    }
                });
                changed = true;
            }
        },
    );

    // ── Row 3: B I U S fn | 4 coloured "AB" buttons | green commit ✓ | Time/Frame | Show Original | Auto Save
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), 22.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            ui.spacing_mut().interact_size.y = 22.0;
            let biu_key = (doc.revision(), line_idx, sel.start);
            let eff_flags = if let Some((k, cached)) = state.biu_cache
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
                state.biu_cache = Some((biu_key, computed));
                computed
            };
            if tag_toggle_button(
                ui,
                RichText::new("B").strong(),
                eff_flags[0],
                palette,
                "Bold (\\b1)",
            ) {
                let styles: Vec<_> = doc.script().styles().cloned().collect();
                let res = toggle_bold(&state.text_buf, sel, &state.style_buf, &styles);
                pending_cursor_sync = Some(apply_edit_result(state, doc, line_idx, "bold", res));
                state.request_focus = true;
                changed = true;
            }
            if tag_toggle_button(
                ui,
                RichText::new("I").italics(),
                eff_flags[1],
                palette,
                "Italic (\\i1)",
            ) {
                let styles: Vec<_> = doc.script().styles().cloned().collect();
                let res = toggle_italic(&state.text_buf, sel, &state.style_buf, &styles);
                pending_cursor_sync = Some(apply_edit_result(state, doc, line_idx, "italic", res));
                state.request_focus = true;
                changed = true;
            }
            if tag_toggle_button(
                ui,
                RichText::new("U").underline(),
                eff_flags[2],
                palette,
                "Underline (\\u1)",
            ) {
                let styles: Vec<_> = doc.script().styles().cloned().collect();
                let res = toggle_underline(&state.text_buf, sel, &state.style_buf, &styles);
                pending_cursor_sync =
                    Some(apply_edit_result(state, doc, line_idx, "underline", res));
                state.request_focus = true;
                changed = true;
            }
            if tag_toggle_button(
                ui,
                RichText::new("S").strikethrough(),
                eff_flags[3],
                palette,
                "Strikeout (\\s1)",
            ) {
                let styles: Vec<_> = doc.script().styles().cloned().collect();
                let res = toggle_strikeout(&state.text_buf, sel, &state.style_buf, &styles);
                pending_cursor_sync =
                    Some(apply_edit_result(state, doc, line_idx, "strikeout", res));
                state.request_focus = true;
                changed = true;
            }
            if ui
                .add_sized(
                    Vec2::new(24.0, 22.0),
                    egui::Button::new(RichText::new("fn").italics()),
                )
                .on_hover_text("Insert font override (\\fn)")
                .clicked()
            {
                let res = set_font_name(&state.text_buf, sel, "Arial");
                pending_cursor_sync = Some(apply_edit_result(state, doc, line_idx, "font", res));
                state.request_focus = true;
                changed = true;
            }

            ui.add_space(4.0);
            let ab_channels: [(usize, u8, &str); 4] = [
                (0, 1, "Primary colour (\\1c)"),
                (1, 2, "Secondary colour (\\2c)"),
                (2, 3, "Outline colour (\\3c)"),
                (3, 4, "Shadow colour (\\4c)"),
            ];
            for (idx, chan, tip) in ab_channels {
                if paint_ab_colour_button(
                    ui,
                    state.colour_swatches[idx],
                    &mut state.ab_galleys[idx],
                    generation,
                    palette,
                    tip,
                ) {
                    let sw = state.colour_swatches[idx];
                    if let Ok(res) = set_color(&state.text_buf, sel, chan, sw.r(), sw.g(), sw.b()) {
                        pending_cursor_sync =
                            Some(apply_edit_result(state, doc, line_idx, "colour", res));
                        state.request_focus = true;
                        changed = true;
                    }
                }
            }

            ui.add_space(4.0);
            if paint_commit_check_button(ui, palette) {
                let _ = doc.flush_amend();
                changed = true;
            }

            ui.add_space(6.0);
            let prev_frame_mode = state.frame_mode;
            ui.radio_value(&mut state.frame_mode, false, "Time");
            ui.radio_value(&mut state.frame_mode, true, "Frame");
            if state.frame_mode != prev_frame_mode {
                sync_time_buffers(state, ev_start, ev_end, timecodes);
            }

            ui.checkbox(&mut state.show_original, "Show Original");
            ui.checkbox(&mut state.auto_save, "Auto Save");
        },
    );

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
    let edit_id = ui.make_persistent_id(("edit_box", line_idx));
    let had_focus = ui.ctx().memory(|m| m.has_focus(edit_id));
    if had_focus {
        if ui.input_mut(|i| i.consume_key(Modifiers::CTRL, Key::Enter)) {
            let _ = doc.flush_amend();
            changed = true;
        } else if ui.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::Enter)) {
            let cur_sel = TextSelection::clamped(
                state.last_sel_start_byte,
                state.last_sel_end_byte,
                &state.text_buf,
            );
            match handle_shift_enter(&state.text_buf, cur_sel, state.shift_enter_mode) {
                ShiftEnterAction::TextEdited(res) => {
                    pending_cursor_sync =
                        Some(apply_edit_result(state, doc, line_idx, "shift enter", res));
                    changed = true;
                }
                ShiftEnterAction::CommitAndAdvance => {
                    let _ = doc.flush_amend();
                    let total = doc
                        .script()
                        .events_section()
                        .map_or(0, ass_core::EventsSection::event_count);
                    if line_idx + 1 < total {
                        let next_idx = line_idx + 1;
                        doc.set_selection(Some(next_idx), &[next_idx]);
                        state.request_focus = true;
                    }
                    changed = true;
                }
            }
        }
    }

    let use_monospace = state.use_monospace;
    let edit_font = if use_monospace {
        FontId::monospace(12.5)
    } else {
        FontId::proportional(13.0)
    };
    let rem_h = ui.available_height().max(38.0);
    let rem_w = ui.available_width().max(80.0);
    let bg_fill = if is_light_palette(palette) {
        Color32::WHITE
    } else {
        rgba(palette.grid_bg)
    };
    let pal_sig = palette_syntax_sig(palette);
    let mut galley_cache = state.galley_cache.take();
    let mut tokenizer = std::mem::take(&mut state.tokenizer);
    let mut tokenizer_sig = state.tokenizer_sig;
    let initial_text_hash = spell_text_hash(&state.text_buf);
    let active_spell = active_spell_errors(
        state.spellcheck_enabled,
        &state.spell_errors,
        state.spell_errors_key,
        line_idx,
        initial_text_hash,
    );
    let spell_sig = spell_errors_sig(active_spell);
    let output = {
        let mut layouter = |ui: &Ui, text: &dyn egui::TextBuffer, wrap_width: f32| {
            let s = text.as_str();
            let wrap_bits = wrap_width.to_bits();
            if let Some(ref c) = galley_cache
                && c.generation == generation
                && c.wrap_width_bits == wrap_bits
                && c.use_monospace == use_monospace
                && c.pal_sig == pal_sig
                && c.spell_sig == spell_sig
                && c.text == s
            {
                return Arc::clone(&c.galley);
            }
            let s_sig = (s.len(), spell_text_hash(s));
            if tokenizer_sig != Some(s_sig) {
                tokenizer.set_text(s);
                tokenizer_sig = Some(s_sig);
            }
            let job = build_highlighted_layout_job_with_spell(
                s,
                tokenizer.tokens(),
                active_spell,
                palette,
                &edit_font,
                wrap_width,
            );
            let g = ui.fonts_mut(|f| f.layout_job(job));
            let cached_text = if let Some(mut old) = galley_cache.take() {
                old.text.clear();
                old.text.push_str(s);
                old.wrap_width_bits = wrap_bits;
                old.use_monospace = use_monospace;
                old.pal_sig = pal_sig;
                old.generation = generation;
                old.spell_sig = spell_sig;
                old.galley = Arc::clone(&g);
                old
            } else {
                CachedEditGalley {
                    text: s.to_owned(),
                    wrap_width_bits: wrap_bits,
                    use_monospace,
                    pal_sig,
                    generation,
                    spell_sig,
                    galley: Arc::clone(&g),
                }
            };
            galley_cache = Some(cached_text);
            g
        };

        TextEdit::multiline(&mut state.text_buf)
            .id(edit_id)
            .background_color(bg_fill)
            .min_size(Vec2::new(rem_w, rem_h))
            .desired_width(f32::INFINITY)
            .layouter(&mut layouter)
            .show(ui)
    };
    state.galley_cache = galley_cache;
    state.tokenizer = tokenizer;
    state.tokenizer_sig = tokenizer_sig;

    if state.request_focus {
        output.response.request_focus();
        state.request_focus = false;
    }

    let mut te_state = output.state;
    let mut te_state_dirty = false;

    if let Some((sel_start, sel_end)) = pending_cursor_sync {
        let start_char = byte_to_char_idx(&state.text_buf, sel_start);
        let end_char = byte_to_char_idx(&state.text_buf, sel_end);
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
        && ui.input(|i| i.modifiers.ctrl && i.modifiers.shift && i.key_pressed(Key::Space))
    {
        let cur_sel = TextSelection::clamped(
            state.last_sel_start_byte,
            state.last_sel_end_byte,
            &state.text_buf,
        );
        let res = insert_hard_space(&state.text_buf, cur_sel);
        let (sel_start, sel_end) = apply_edit_result(state, doc, line_idx, "hard space", res);
        let start_char = byte_to_char_idx(&state.text_buf, sel_start);
        let end_char = byte_to_char_idx(&state.text_buf, sel_end);
        te_state.cursor.set_char_range(Some(CCursorRange::two(
            CCursor::new(start_char),
            CCursor::new(end_char),
        )));
        te_state_dirty = true;
        changed = true;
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
        changed = true;
    }

    if te_state_dirty {
        te_state.store(ui.ctx(), output.response.id);
    }

    // Right-click spell-check context menu gated on active_spell (matching spell_errors_key).
    let ctx_text_hash = spell_text_hash(&state.text_buf);
    let ctx_spell = active_spell_errors(
        state.spellcheck_enabled,
        &state.spell_errors,
        state.spell_errors_key,
        line_idx,
        ctx_text_hash,
    );
    if !ctx_spell.is_empty() {
        let cursor_b = state.last_cursor_byte;
        let target_err = ctx_spell
            .iter()
            .find(|e| cursor_b >= e.start && cursor_b <= e.end)
            .or_else(|| ctx_spell.first())
            .cloned();
        if let Some(err) = target_err {
            let mut chosen_replacement: Option<String> = None;
            let mut pending_act: Option<SpellContextAction> = None;
            output.response.context_menu(|ui| {
                let title = if err.soft {
                    format!("Tone mark style: {}", err.word)
                } else {
                    format!("Spelling: {}", err.word)
                };
                ui.label(RichText::new(title).strong());
                ui.separator();
                if err.suggestions.is_empty() {
                    ui.label("No suggestions");
                } else {
                    for sug in &err.suggestions {
                        if ui.button(sug).clicked() {
                            chosen_replacement = Some(sug.clone());
                            ui.close();
                        }
                    }
                }
                ui.separator();
                if !err.soft
                    && ui
                        .button(format!("Add '{}' to dictionary", err.word))
                        .clicked()
                {
                    pending_act = Some(SpellContextAction::AddToDictionary(err.word.clone()));
                    ui.close();
                }
                if ui
                    .button(format!("Ignore '{}' for this script", err.word))
                    .clicked()
                {
                    pending_act = Some(SpellContextAction::IgnoreInScript(err.word.clone()));
                    ui.close();
                }
            });
            if let Some(rep) = chosen_replacement
                && err.start <= err.end
                && err.end <= state.text_buf.len()
                && state.text_buf.is_char_boundary(err.start)
                && state.text_buf.is_char_boundary(err.end)
            {
                state.text_buf.replace_range(err.start..err.end, &rep);
                state.set_tokenizer_for_text_buf();
                let _ = doc.amend_text(line_idx, "spell replace", &state.text_buf);
                changed = true;
            }
            if let Some(act) = pending_act {
                state.pending_spell_action = Some(act);
            }
        }
    }

    changed
}

/// Applies Aegisub-style overwrite editing to an `H:MM:SS.cc` time buffer when a single digit is
/// typed or deleted, keeping the 10-char mask intact and returning the next caret char index
/// (skipping over `':'` and `'.'`).
#[must_use]
pub fn apply_time_overwrite_edit(prev: &str, buf: &mut String) -> Option<usize> {
    let pb = prev.as_bytes();
    if pb.len() != 10 || pb[1] != b':' || pb[4] != b':' || pb[7] != b'.' {
        return None;
    }
    if !buf.is_ascii() {
        let cb = buf.as_bytes();
        let mut k = 0usize;
        let limit = cb.len().min(10);
        while k < limit && pb[k] == cb[k] {
            k += 1;
        }
        prev.clone_into(buf);
        return Some(k.min(10));
    }
    let cb = buf.as_bytes();
    if cb.len() == 11 {
        let mut k = 0usize;
        while k < 10 && pb[k] == cb[k] {
            k += 1;
        }
        let inserted = cb[k];
        if cb[k + 1..] != pb[k..] {
            return None;
        }
        if !inserted.is_ascii_digit() {
            prev.clone_into(buf);
            return Some(k.min(10));
        }
        let mut slot = k;
        while slot < 10 && (pb[slot] == b':' || pb[slot] == b'.') {
            slot += 1;
        }
        if slot >= 10 {
            prev.clone_into(buf);
            return Some(10);
        }
        if (slot == 2 || slot == 5) && inserted > b'5' {
            prev.clone_into(buf);
            return Some(slot);
        }
        let mut out = [0u8; 10];
        out.copy_from_slice(pb);
        out[slot] = inserted;
        if let Ok(s) = std::str::from_utf8(&out) {
            s.clone_into(buf);
        }
        let mut next = slot + 1;
        while next < 10 && (out[next] == b':' || out[next] == b'.') {
            next += 1;
        }
        return Some(next);
    }
    if cb.len() == 9 {
        let mut k = 0usize;
        while k < 9 && pb[k] == cb[k] {
            k += 1;
        }
        if cb[k..] != pb[k + 1..] {
            return None;
        }
        if pb[k] == b':' || pb[k] == b'.' {
            prev.clone_into(buf);
            return Some(k.saturating_sub(1));
        }
        let mut out = [0u8; 10];
        out.copy_from_slice(pb);
        out[k] = b'0';
        if let Ok(s) = std::str::from_utf8(&out) {
            s.clone_into(buf);
        }
        return Some(k);
    }
    None
}

fn show_overwrite_time_edit(
    ui: &mut Ui,
    buf: &mut String,
    width: f32,
    id_salt: (&str, usize),
    overwrite_mode: bool,
) -> egui::Response {
    let prev_bytes: Option<[u8; 10]> = if overwrite_mode && buf.len() == 10 {
        buf.as_bytes().try_into().ok()
    } else {
        None
    };
    let output = TextEdit::singleline(buf)
        .desired_width(width)
        .id_salt(id_salt)
        .show(ui);
    if let Some(ref bytes) = prev_bytes
        && output.response.changed()
        && let Ok(prev_str) = std::str::from_utf8(bytes)
        && let Some(next_char) = apply_time_overwrite_edit(prev_str, buf)
    {
        let mut state = output.state;
        let cc = CCursor::new(next_char);
        state.cursor.set_char_range(Some(CCursorRange::one(cc)));
        state.store(ui.ctx(), output.response.id);
    }
    output.response.response
}

/// Zero-allocation lookup of effective `[bold, italic, underline, strikeout]` at `byte_pos`.
#[must_use]
pub fn effective_biu_flags_at(
    text: &str,
    style_name: &str,
    script: &ScriptFile,
    byte_pos: usize,
) -> [bool; 4] {
    let base = script
        .styles()
        .find(|s| s.name().eq_ignore_ascii_case(style_name));
    let mut flags = base.map_or([false; 4], |s| {
        [
            s.bold() != 0,
            s.italic() != 0,
            s.underline() != 0,
            s.strike_out() != 0,
        ]
    });
    let mut limit = byte_pos.min(text.len());
    while limit > 0 && !text.is_char_boundary(limit) {
        limit -= 1;
    }
    let bytes = text.as_bytes();
    let mut pos = 0usize;
    while pos < limit {
        let Some(rel_open) = bytes[pos..limit].iter().position(|&b| b == b'{') else {
            break;
        };
        let block_start = pos + rel_open + 1;
        let Some(rel_close) = bytes[block_start..].iter().position(|&b| b == b'}') else {
            break;
        };
        let block_end = block_start + rel_close;
        let scan_end = limit.min(block_end);
        let blk = &bytes[block_start..scan_end];
        let mut i = 0usize;
        while i < blk.len() {
            if blk[i] != b'\\' {
                i += 1;
                continue;
            }
            let ts = i + 1;
            let mut j = ts;
            let mut parens = 0usize;
            while j < blk.len() {
                match blk[j] {
                    b'(' => parens += 1,
                    b')' if parens > 0 => parens -= 1,
                    b'\\' if parens == 0 => break,
                    _ => {}
                }
                j += 1;
            }
            if ts < j && matches!(blk[ts], b'b' | b'i' | b'u' | b's' | b'r') {
                let first = blk[ts];
                let rest = &text[block_start + ts + 1..block_start + j];
                match first {
                    b'b' | b'i' | b'u' | b's'
                        if rest.is_empty()
                            || rest.as_bytes().first().is_some_and(u8::is_ascii_digit) =>
                    {
                        let idx = match first {
                            b'b' => 0,
                            b'i' => 1,
                            b'u' => 2,
                            _ => 3,
                        };
                        if rest.is_empty() {
                            flags[idx] = base.is_some_and(|s| {
                                [
                                    s.bold() != 0,
                                    s.italic() != 0,
                                    s.underline() != 0,
                                    s.strike_out() != 0,
                                ][idx]
                            });
                        } else if let Ok(v) = rest.trim().parse::<i32>() {
                            flags[idx] = v != 0;
                        }
                    }
                    b'r' => {
                        let target = if rest.is_empty() {
                            base
                        } else {
                            script
                                .styles()
                                .find(|s| s.name().eq_ignore_ascii_case(rest))
                                .or(base)
                        };
                        flags = target.map_or([false; 4], |s| {
                            [
                                s.bold() != 0,
                                s.italic() != 0,
                                s.underline() != 0,
                                s.strike_out() != 0,
                            ]
                        });
                    }
                    _ => {}
                }
            }
            i = j;
        }
        pos = block_end + 1;
    }
    flags
}

fn tag_toggle_button(
    ui: &mut Ui,
    label: RichText,
    active: bool,
    pal: &Palette,
    tooltip: &str,
) -> bool {
    let mut btn = egui::Button::new(label);
    if active {
        let fill = if is_light_palette(pal) {
            Color32::from_rgb(194, 222, 250)
        } else {
            rgba(pal.selection_bg)
        };
        btn = btn
            .fill(fill)
            .stroke(Stroke::new(1.2, rgba(pal.focus_ring)));
    }
    ui.add_sized(Vec2::new(24.0, 22.0), btn)
        .on_hover_text(tooltip)
        .clicked()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::ScriptFile;
    use egui_kittest::Harness;
    use i18n_catalog::Locale;
    use syntax_highlight::tokenize;
    use theme::ThemeSpec;

    #[test]
    fn edit_box_renders_with_kittest_and_amends_document() {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().insert_event(
            0,
            AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(250),
                r"{\an5\blur2}Hello\Nworld",
            ),
        );
        let mut doc = DocumentController::new(script);
        let mut state = EditBoxState::default();
        let pal = theme::palette(ThemeSpec::Light);
        let cat = Catalog::for_locale(Locale::En);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut inited = false;

        let builder = Harness::builder().with_accessibility_check(false);
        let mut harness = builder.build_ui(move |ui| {
            if !inited {
                ui.ctx().set_fonts(fonts.clone());
                inited = true;
            }
            let _ = show_edit_box(ui, &mut doc, &mut state, None, &pal, &cat);
        });
        harness.run();
    }

    /// Regression: the edit box (text layouter and the four "AB" colour buttons) must never
    /// paint galleys cached across a font-atlas rebuild.
    #[test]
    fn edit_box_galleys_are_fresh_after_atlas_rebuild() {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().insert_event(
            0,
            AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(250), r"{\an5}Hello\Nworld"),
        );
        let mut doc = DocumentController::new(script);
        let mut state = EditBoxState::default();
        let pal = theme::palette(ThemeSpec::Light);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let frame =
            |ctx: &egui::Context, doc: &mut DocumentController, state: &mut EditBoxState| {
                let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                    let _ = show_edit_box(ui, doc, state, None, &pal, &cat);
                });
                out.textures_delta.clear();
                let galleys = ui_theme::galley_check::text_galleys(&out.shapes);
                assert!(
                    galleys.iter().any(|g| g.job.text == "AB"),
                    "AB buttons must be painted"
                );
                ui_theme::galley_check::count_stale(ctx, &out.shapes)
            };
        assert_eq!(frame(&ctx, &mut doc, &mut state), 0);
        assert_eq!(frame(&ctx, &mut doc, &mut state), 0);
        let _ = doc.amend_text(0, "test", "Tiếng Việt ắặẳẵ ứừửữự 日本語の字幕");
        state.sync_active_line(&doc, None);
        assert_eq!(frame(&ctx, &mut doc, &mut state), 0);
        ctx.set_pixels_per_point(1.5);
        assert_eq!(frame(&ctx, &mut doc, &mut state), 0);
        assert_eq!(frame(&ctx, &mut doc, &mut state), 0);
        // Rebuilt fonts (new atlas) invalidate every galley, including the cached AB buttons.
        ctx.set_fonts(egui::FontDefinitions::default());
        assert_eq!(frame(&ctx, &mut doc, &mut state), 0);
        assert_eq!(frame(&ctx, &mut doc, &mut state), 0);
    }

    #[test]
    fn edit_box_renders_with_default_fonts_and_reuses_cached_event() {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().insert_event(
            0,
            AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(250),
                r"{\an5\blur2}Cached\Nevent",
            ),
        );
        let mut doc = DocumentController::new(script);
        let mut state = EditBoxState::default();
        let pal = theme::palette(ThemeSpec::Light);
        let cat = Catalog::for_locale(Locale::En);
        let lookups = std::rc::Rc::new(std::cell::Cell::new(0u64));
        let lookups_c = lookups.clone();

        let mut harness = Harness::builder()
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let _ = show_edit_box(ui, &mut doc, &mut state, None, &pal, &cat);
                lookups_c.set(state.event_lookups());
            });
        for _ in 0..5 {
            harness.step();
        }
        assert_eq!(
            lookups.get(),
            1,
            "edit-box active event should be looked up once across 5 unchanged frames"
        );
    }

    #[test]
    fn edit_box_event_cache_refreshes_on_amend_undo_and_line_change_only() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        sec.insert_event(
            0,
            AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(200), "Original 0"),
        );
        sec.insert_event(
            1,
            AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(400), "Original 1"),
        );
        let mut doc = DocumentController::new(script);
        let mut state = EditBoxState::default();

        // Initial load fetches event 0 once.
        state.sync_active_line(&doc, None);
        assert_eq!(state.text_buf, "Original 0");
        assert_eq!(state.event_cache_refreshes(), 1);
        assert_eq!(state.event_lookups(), 1);

        // Idle frames must not refresh or call get_event.
        for _ in 0..5 {
            state.sync_active_line(&doc, None);
        }
        assert_eq!(state.event_cache_refreshes(), 1);
        assert_eq!(state.event_lookups(), 1);

        // Same-line amend_text refreshes text_buf in O(1) without calling get_event.
        doc.amend_text(0, "typing", "Amended 0").expect("amend");
        state.sync_active_line(&doc, None);
        assert_eq!(state.text_buf, "Amended 0");
        assert_eq!(state.event_cache_refreshes(), 2);
        assert_eq!(state.event_lookups(), 1);

        // Undo refreshes cached event and restores original text.
        doc.undo().expect("undo");
        state.sync_active_line(&doc, None);
        assert_eq!(state.text_buf, "Original 0");
        assert_eq!(state.event_cache_refreshes(), 3);
        assert_eq!(state.event_lookups(), 2);

        // Active-line change refreshes cached event for line 1.
        doc.set_selection(Some(1), &[1]);
        state.sync_active_line(&doc, None);
        assert_eq!(state.text_buf, "Original 1");
        assert_eq!(state.event_cache_refreshes(), 4);
        assert_eq!(state.event_lookups(), 3);

        // Subsequent idle frames stay cached.
        state.sync_active_line(&doc, None);
        assert_eq!(state.event_cache_refreshes(), 4);
        assert_eq!(state.event_lookups(), 3);
    }

    #[test]
    fn parse_ass_colour_and_sync_active_style_swatches() {
        assert_eq!(
            parse_ass_colour_rgb("&H00FFE080"),
            Some(Color32::from_rgb(0x80, 0xE0, 0xFF))
        );
        assert_eq!(
            parse_ass_colour_rgb("&H000000FF&"),
            Some(Color32::from_rgb(0xFF, 0x00, 0x00))
        );
        let raw = "[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Sign,Arial,42,&H00FFE080,&H000000FF,&H00102030,&H00000000,-1,0,0,0,100,100,0,0,1,2,0,8,10,10,10,1
[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:02.00,Sign,,0,0,0,,Test
";
        let doc = DocumentController::new(ass_core::parse_ass(raw).value);
        let mut state = EditBoxState::default();
        state.sync_active_line(&doc, None);
        assert_eq!(
            state.colour_swatches[0],
            Color32::from_rgb(0x80, 0xE0, 0xFF)
        );
        assert_eq!(
            state.colour_swatches[1],
            Color32::from_rgb(0xFF, 0x00, 0x00)
        );
        assert_eq!(
            state.colour_swatches[2],
            Color32::from_rgb(0x30, 0x20, 0x10)
        );
        assert_eq!(
            state.colour_swatches[3],
            Color32::from_rgb(0x00, 0x00, 0x00)
        );
    }

    #[test]
    fn manual_time_duration_frame_mode_and_invalid_revert() {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().insert_event(
            0,
            AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(300), "Line 0"),
        );
        let mut doc = DocumentController::new(script);
        let mut state = EditBoxState::default();
        state.sync_active_line(&doc, None);
        let ev0 = doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(0))
            .expect("ev0")
            .clone();

        // 1. Typed Start time updates event and is undoable.
        "0:00:01.50".clone_into(&mut state.start_buf);
        assert!(commit_time_field(
            &mut doc,
            &mut state,
            0,
            &ev0,
            TimeFieldKind::Start,
            None
        ));
        let ev1 = doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(0))
            .expect("ev1")
            .clone();
        assert_eq!(ev1.start().as_cs(), 150);
        assert_eq!(ev1.end().as_cs(), 300);
        // cached_event is refreshed after commit_time_field succeeds.
        assert_eq!(
            state.cached_event.as_ref().map(AssEvent::start),
            Some(AssTime::from_cs(150))
        );

        // 2. Typed Duration recomputes End.
        "0:00:02.50".clone_into(&mut state.dur_buf);
        assert!(commit_time_field(
            &mut doc,
            &mut state,
            0,
            &ev1,
            TimeFieldKind::Duration,
            None
        ));
        let ev2 = doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(0))
            .expect("ev2")
            .clone();
        assert_eq!(ev2.start().as_cs(), 150);
        assert_eq!(ev2.end().as_cs(), 400);

        // Undo restores previous end.
        let _ = doc.undo().expect("undo");
        let ev_undo = doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(0))
            .expect("ev_undo")
            .clone();
        assert_eq!(ev_undo.end().as_cs(), 300);

        // 3. Invalid input reverts without mutating document.
        "not-a-time".clone_into(&mut state.start_buf);
        assert!(!commit_time_field(
            &mut doc,
            &mut state,
            0,
            &ev_undo,
            TimeFieldKind::Start,
            None
        ));
        assert_eq!(state.start_buf, "0:00:01.50");
    }

    #[test]
    fn manual_frame_mode_with_and_without_video() {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().insert_event(
            0,
            AssEvent::dialogue(AssTime::from_cs(150), AssTime::from_cs(300), "Line 0"),
        );
        let mut doc = DocumentController::new(script);
        let mut state = EditBoxState::default();
        state.sync_active_line(&doc, None);
        let ev_undo = doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(0))
            .expect("ev_undo")
            .clone();

        // 4. Frame mode with video timecodes (24000/1001).
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        state.frame_mode = true;
        "48".clone_into(&mut state.start_buf);
        assert!(commit_time_field(
            &mut doc,
            &mut state,
            0,
            &ev_undo,
            TimeFieldKind::Start,
            Some(&tc)
        ));
        let ev_f = doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(0))
            .expect("ev_f")
            .clone();
        assert_eq!(
            ev_f.start().as_cs(),
            tc.frame_to_time_cs(48, TimeType::Start)
        );

        // 5. Frame mode without video uses default fallback fps.
        "96".clone_into(&mut state.end_buf);
        assert!(commit_time_field(
            &mut doc,
            &mut state,
            0,
            &ev_f,
            TimeFieldKind::End,
            None
        ));
        let ev_fb = doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(0))
            .expect("ev_fb")
            .clone();
        let fb = default_fallback_timecodes();
        assert_eq!(ev_fb.end().as_cs(), fb.frame_to_time_cs(96, TimeType::End));
    }

    #[test]
    fn effective_biu_flags_handles_mid_utf8_and_bare_reset_and_multiline_time_commit() {
        let script = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line 1\nDialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,Line 2\n",
        )
        .value;
        // Must not panic on any byte offset inside Vietnamese override text, and bare `\b` resets.
        let vi = r"{\fnTiếng Việt\b1}foo{\b}bar";
        for b in 0..=vi.len() {
            let _ = effective_biu_flags_at(vi, "Default", &script, b);
        }
        assert!(!effective_biu_flags_at(vi, "Default", &script, vi.len())[0]);

        // Multi-line commit_time_field updates all selected lines in one undo step.
        let mut doc = DocumentController::new(script);
        doc.set_selection(Some(0), &[0, 1]);
        let ev0 = doc.script().events().next().expect("ev0").clone();
        let mut state = EditBoxState::default();
        "0:00:05.00".clone_into(&mut state.end_buf);
        assert!(commit_time_field(
            &mut doc,
            &mut state,
            0,
            &ev0,
            TimeFieldKind::End,
            None
        ));
        let evs: Vec<&AssEvent> = doc.script().events().collect();
        assert_eq!(evs[0].end().as_cs(), 500);
        assert_eq!(evs[1].end().as_cs(), 500);
        assert!(doc.undo().expect("undo").is_some());
        let evs_u: Vec<&AssEvent> = doc.script().events().collect();
        assert_eq!(evs_u[1].end().as_cs(), 400);
    }

    #[test]
    fn non_char_boundary_spell_span_never_duplicates_text() {
        let text = "Xin chào thế giới";
        let spans = tokenize(text);
        let pal = theme::palette(ThemeSpec::Dark);
        let font = FontId::proportional(13.0);
        // Byte 6 is inside multi-byte 'à' (bytes 5..7).
        let bad_errors = vec![
            SpellErrorInfo {
                start: 4,
                end: 6,
                word: "chà".to_owned(),
                suggestions: vec![],
                soft: false,
            },
            SpellErrorInfo {
                start: 6,
                end: text.len(),
                word: "o".to_owned(),
                suggestions: vec![],
                soft: true,
            },
        ];
        let job =
            build_highlighted_layout_job_with_spell(text, &spans, &bad_errors, &pal, &font, 400.0);
        assert_eq!(job.text, text);
        // Verify sections cover 0..text.len() contiguously with zero overlap or duplication.
        let mut pos = 0usize;
        for sec in &job.sections {
            let s: usize = sec.byte_range.start.into();
            let e: usize = sec.byte_range.end.into();
            assert_eq!(s, pos);
            assert!(e > s);
            assert!(text.is_char_boundary(s));
            assert!(text.is_char_boundary(e));
            pos = e;
        }
        assert_eq!(pos, text.len());
    }

    #[test]
    fn layout_job_merges_adjacent_identical_sections_and_uses_palette_escape() {
        let mut pal = theme::palette(ThemeSpec::Dark);
        pal.syntax_escape = theme::Rgba8::rgb(11, 22, 33);
        assert_eq!(
            token_color(TokenKind::Escape, &pal),
            Color32::from_rgb(11, 22, 33)
        );

        let text = r"Hello\Nworld";
        let spans = tokenize(text);
        let font = FontId::monospace(14.0);
        // Make Escape have the same colour as PlainText to verify adjacent section merging.
        pal.syntax_escape = pal.syntax_plain;
        let job = build_highlighted_layout_job(text, &spans, &pal, &font, 400.0);
        assert_eq!(job.sections.len(), 1);
        assert_eq!(
            job.sections[0].byte_range,
            ByteIndex(0)..ByteIndex(text.len())
        );
    }

    #[test]
    fn active_spell_errors_gates_stale_spell_key() {
        let mut state = EditBoxState::default();
        "hello wrld".clone_into(&mut state.text_buf);
        state.spell_errors = vec![SpellErrorInfo {
            start: 6,
            end: 10,
            word: "wrld".to_owned(),
            suggestions: vec!["world".to_owned()],
            soft: false,
        }];
        state.spell_errors_key = Some((0, spell_text_hash("hello wrld")));
        assert_eq!(
            active_spell_errors(
                state.spellcheck_enabled,
                &state.spell_errors,
                state.spell_errors_key,
                0,
                spell_text_hash(&state.text_buf),
            )
            .len(),
            1
        );
        // Wrong line index -> gated off.
        assert_eq!(
            active_spell_errors(
                state.spellcheck_enabled,
                &state.spell_errors,
                state.spell_errors_key,
                1,
                spell_text_hash(&state.text_buf),
            ),
            []
        );
        // Edited text -> hash mismatch -> gated off.
        "hello world!".clone_into(&mut state.text_buf);
        assert_eq!(
            active_spell_errors(
                state.spellcheck_enabled,
                &state.spell_errors,
                state.spell_errors_key,
                0,
                spell_text_hash(&state.text_buf),
            ),
            []
        );
    }

    #[test]
    fn normalize_newlines_shifts_cursor_per_replaced_newline() {
        // Single Enter at char 5 ("Hello\nWorld", cursor at 6 -> "Hello\NWorld", cursor at 7).
        let (norm, p, s) = normalize_newlines_and_shift_cursors("Hello\nWorld", 6, 6);
        assert_eq!(norm, r"Hello\NWorld");
        assert_eq!((p, s), (7, 7));

        // Multiline paste with two `\n` before cursor.
        let (norm2, p2, s2) = normalize_newlines_and_shift_cursors("a\nb\nc", 5, 5);
        assert_eq!(norm2, r"a\Nb\Nc");
        assert_eq!((p2, s2), (7, 7));

        // CRLF (`\r\n`, 2 chars -> `\N`, 2 chars) keeps cursor delta 0.
        let (norm3, p3, s3) = normalize_newlines_and_shift_cursors("a\r\nb", 4, 4);
        assert_eq!(norm3, r"a\Nb");
        assert_eq!((p3, s3), (4, 4));
    }

    #[test]
    fn apply_time_overwrite_rejects_non_ascii_and_invalid_tens_digits() {
        // Non-ASCII multi-byte character rejected without corrupting 10-char mask.
        let mut buf = "0:00:ệ20.90".to_owned();
        let next = apply_time_overwrite_edit("0:00:20.90", &mut buf);
        assert_eq!(buf, "0:00:20.90");
        assert_eq!(next, Some(5));

        // Tens-of-minutes > '5' (slot 2) rejected cleanly.
        let mut buf_m = "0:600:20.90".to_owned();
        let next_m = apply_time_overwrite_edit("0:00:20.90", &mut buf_m);
        assert_eq!(buf_m, "0:00:20.90");
        assert_eq!(next_m, Some(2));

        // Tens-of-seconds > '5' (slot 5) rejected cleanly.
        let mut buf_s = "0:00:920.90".to_owned();
        let next_s = apply_time_overwrite_edit("0:00:20.90", &mut buf_s);
        assert_eq!(buf_s, "0:00:20.90");
        assert_eq!(next_s, Some(5));

        // Tens-of-seconds == '5' is valid.
        let mut buf_ok = "0:00:520.90".to_owned();
        let next_ok = apply_time_overwrite_edit("0:00:20.90", &mut buf_ok);
        assert_eq!(buf_ok, "0:00:50.90");
        assert_eq!(next_ok, Some(6));
    }

    #[test]
    fn count_visible_chars_counts_literal_backslashes() {
        assert_eq!(count_visible_chars_and_cps(r"a\b", 100), (3, 3));
        assert_eq!(count_visible_chars_and_cps(r"a\", 100), (2, 2));
        assert_eq!(count_visible_chars_and_cps(r"a\\b", 100), (4, 4));
        assert_eq!(count_visible_chars_and_cps(r"a\Nb", 100), (1, 2));
        assert_eq!(count_visible_chars_and_cps(r"a\hb", 100), (3, 2));
        assert_eq!(count_visible_chars_and_cps(r"a\{\b1}b", 100), (3, 3));
    }

    #[test]
    fn original_snapshot_and_cursor_preserved_across_non_text_edits_and_focus_loss() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        sec.insert_event(
            0,
            AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(200), "Initial text"),
        );
        sec.insert_event(
            1,
            AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(400), "Second line"),
        );
        let mut doc = DocumentController::new(script);
        let mut state = EditBoxState::default();
        state.sync_active_line(&doc, None);
        assert_eq!(state.original_snapshot, "Initial text");

        // Edit text, flush, then perform a non-text edit (layer change) on the same line.
        doc.amend_text(0, "typing", "Edited text").expect("amend");
        doc.flush_amend().expect("flush");
        commit_field_for_selection(&mut doc, 0, "layer", |ev| ev.set_layer(2));
        state.set_cursor_char_index(Some(4));
        state.sync_active_line(&doc, None);
        // original_snapshot must NOT be clobbered by the non-text edit!
        assert_eq!(state.original_snapshot, "Initial text");
        // cursor_char_index must be preserved while active_line stays 0.
        assert_eq!(state.cursor_char_index(), Some(4));

        // Rendering unfocused preserves cursor_char_index for menu-triggered "Split at cursor".
        let pal = theme::palette(ThemeSpec::Light);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let _ = show_edit_box(ui, &mut doc, &mut state, None, &pal, &cat);
        });
        out.textures_delta.clear();
        assert_eq!(state.cursor_char_index(), Some(4));

        // Switching active line resets cursor_char_index and updates original_snapshot.
        doc.set_selection(Some(1), &[1]);
        state.sync_active_line(&doc, None);
        assert_eq!(state.cursor_char_index(), None);
        assert_eq!(state.original_snapshot, "Second line");
    }

    #[test]
    fn multiline_frame_mode_duration_computes_per_target_end_frame() {
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        sec.insert_event(
            0,
            AssEvent::dialogue(
                AssTime::from_cs(tc.frame_to_time_cs(10, TimeType::Start)),
                AssTime::from_cs(tc.frame_to_time_cs(20, TimeType::End)),
                "L0",
            ),
        );
        sec.insert_event(
            1,
            AssEvent::dialogue(
                AssTime::from_cs(tc.frame_to_time_cs(100, TimeType::Start)),
                AssTime::from_cs(tc.frame_to_time_cs(110, TimeType::End)),
                "L1",
            ),
        );
        let mut doc = DocumentController::new(script);
        // Unsorted + duplicate selection to also verify sort & dedup.
        doc.set_selection(Some(0), &[1, 0, 1]);
        let mut state = EditBoxState {
            frame_mode: true,
            ..EditBoxState::default()
        };
        state.sync_active_line(&doc, Some(&tc));
        let ev0 = state.cached_event.clone().expect("ev0");
        "24".clone_into(&mut state.dur_buf);
        assert!(commit_time_field(
            &mut doc,
            &mut state,
            0,
            &ev0,
            TimeFieldKind::Duration,
            Some(&tc)
        ));
        let evs: Vec<&AssEvent> = doc.script().events().collect();
        assert_eq!(
            evs[0].end().as_cs(),
            tc.frame_to_time_cs(10 + 24, TimeType::End)
        );
        assert_eq!(
            evs[1].end().as_cs(),
            tc.frame_to_time_cs(100 + 24, TimeType::End)
        );
    }

    #[test]
    fn shift_enter_and_ctrl_enter_parity() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        sec.insert_event(
            0,
            AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(200), "HelloWorld"),
        );
        sec.insert_event(
            1,
            AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(400), "NextLine"),
        );
        let mut doc = DocumentController::new(script);
        let mut state = EditBoxState {
            shift_enter_mode: ShiftEnterMode::InsertSoftNewline,
            request_focus: true,
            ..EditBoxState::default()
        };
        let pal = theme::palette(ThemeSpec::Light);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();

        // Frame 1: focus the edit box.
        let mut out1 = ctx.run_ui(egui::RawInput::default(), |ui| {
            let _ = show_edit_box(ui, &mut doc, &mut state, None, &pal, &cat);
        });
        out1.textures_delta.clear();
        state.last_sel_start_byte = 5;
        state.last_sel_end_byte = 5;
        state.last_cursor_byte = 5;

        // Frame 2: Shift+Enter in InsertSoftNewline mode inserts `\n`.
        let mut input = egui::RawInput::default();
        input.events.push(egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::SHIFT,
        });
        let mut out2 = ctx.run_ui(input, |ui| {
            let _ = show_edit_box(ui, &mut doc, &mut state, None, &pal, &cat);
        });
        out2.textures_delta.clear();
        assert_eq!(state.text_buf, r"Hello\nWorld");

        // Frame 3: Ctrl+Enter commits in place via flush_amend (creates undo entry).
        let undo_before = doc.undo_len();
        let mut input_ctrl = egui::RawInput::default();
        input_ctrl.events.push(egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::CTRL,
        });
        let mut out3 = ctx.run_ui(input_ctrl, |ui| {
            let _ = show_edit_box(ui, &mut doc, &mut state, None, &pal, &cat);
        });
        out3.textures_delta.clear();
        assert_eq!(doc.undo_len(), undo_before + 1);
        assert_eq!(doc.active_line(), Some(0));

        // Frame 4: Shift+Enter in CommitAndNextLine mode advances to line 1.
        state.shift_enter_mode = ShiftEnterMode::CommitAndNextLine;
        let mut input_adv = egui::RawInput::default();
        input_adv.events.push(egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::SHIFT,
        });
        let mut out4 = ctx.run_ui(input_adv, |ui| {
            let _ = show_edit_box(ui, &mut doc, &mut state, None, &pal, &cat);
        });
        out4.textures_delta.clear();
        assert_eq!(doc.active_line(), Some(1));
    }

    #[test]
    fn effective_biu_flags_does_not_panic_on_non_ascii_tag_start() {
        let script = ScriptFile::new_default();
        // Multi-byte UTF-8 character immediately after `\` must not panic on byte slice `ts + 1`.
        let s = r"{\ệ\b1}hello";
        for b in 0..=s.len() {
            let _ = effective_biu_flags_at(s, "Default", &script, b);
        }
        assert!(effective_biu_flags_at(s, "Default", &script, s.len())[0]);
        // Bare `{\ệ}` without subsequent tags must also be safe.
        let bare = r"{\ệ}";
        for b in 0..=bare.len() {
            assert_eq!(
                effective_biu_flags_at(bare, "Default", &script, b),
                [false; 4]
            );
        }
    }
}

mod second_sub_panel;
pub use second_sub_panel::{SecondSubPanelAction, SecondSubPanelState, show_second_sub_panel};
