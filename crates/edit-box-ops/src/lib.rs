//! Aegisub 3.5.1 edit-box operations: override tag insertion/toggling, effective style state
//! resolution, `\h`/`\N` & Shift+Enter handling, autocomplete, time/frame field parsing, and CPS.
//!
//! Mirrors Aegisub:
//! - `src/subs_edit_box.cpp` (`SubsEditBox::SetSelectedRows`, `ToggleTag`, `SetOverrideTag`)
//! - `src/subs_edit_ctrl.cpp` (`SubsTextEditCtrl`)
//! - `src/timeedit_ctrl.cpp` (`TimeEdit`, `TimeType::START` / `TimeType::END`)

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use ass_core::{AssEvent, AssStyle, AssTime, ScriptFile};
use edit_ops::{CpsOptions, LineMetrics, event_metrics};
use keyframes::{TimeType, Timecodes};
use std::collections::HashMap;
use std::fmt::Write as _;
use thiserror::Error;

/// Errors returned by `edit-box-ops`.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum EditBoxError {
    /// Invalid colour channel (expected 1..=4).
    #[error("invalid colour channel {0} (expected 1..=4)")]
    InvalidColorChannel(u8),
    /// Invalid alpha channel (expected 0 for `\\alpha` or 1..=4 for `\\1a`..`\\4a`).
    #[error("invalid alpha channel {0} (expected 0..=4)")]
    InvalidAlphaChannel(u8),
    /// Invalid `\an` alignment (expected 1..=9).
    #[error("invalid alignment {0} (expected 1..=9)")]
    InvalidAlignment(u8),
    /// Invalid time or frame string.
    #[error("invalid time/frame input: {0}")]
    InvalidTimeOrFrame(String),
}

/// Byte selection range in the edit box (`start <= end`, both UTF-8 char boundaries).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextSelection {
    pub start: usize,
    pub end: usize,
}

impl TextSelection {
    /// Collapsed caret at `pos`.
    #[must_use]
    pub const fn caret(pos: usize) -> Self {
        Self {
            start: pos,
            end: pos,
        }
    }

    /// Selection spanning `start..end` (clamped and normalized).
    #[inline]
    #[must_use]
    pub fn clamped(start: usize, end: usize, text: &str) -> Self {
        let len = text.len();
        if start <= end && end <= len && text.is_char_boundary(start) && text.is_char_boundary(end)
        {
            return Self { start, end };
        }
        Self::clamped_slow(start, end, text)
    }

    #[cold]
    #[inline(never)]
    fn clamped_slow(start: usize, end: usize, text: &str) -> Self {
        let len = text.len();
        let a = snap_char_boundary(text, start.min(len));
        let b = snap_char_boundary(text, end.min(len));
        if a <= b {
            Self { start: a, end: b }
        } else {
            Self { start: b, end: a }
        }
    }

    /// Returns `true` when selection is collapsed (caret only).
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.start == self.end
    }
}

/// Result of an edit-box text transformation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEditResult {
    pub text: String,
    pub selection: TextSelection,
}

/// Effective formatting state at a cursor position, resolved from the line's base [`AssStyle`]
/// plus all preceding override blocks.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::struct_excessive_bools)]
pub struct EffectiveStyleState {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikeout: bool,
    pub font_name: String,
    pub font_size: f64,
    pub alignment: u8,
    pub primary_color: String,
    pub secondary_color: String,
    pub outline_color: String,
    pub back_color: String,
}

impl EffectiveStyleState {
    /// Initializes state from an [`AssStyle`] (or Aegisub defaults if `None`).
    #[must_use]
    pub fn from_style(style: Option<&AssStyle>) -> Self {
        BorrowedStyleState::from_style(style).into_owned()
    }
}

/// Zero-allocation borrowed mirror of [`EffectiveStyleState`] used during scanning so we only
/// parse the final `\fs` and allocate the 5 `String`s once at the end.
#[allow(clippy::inline_always)]
#[inline(always)]
fn split_extradata_prefix(text: &str) -> (&str, &str, usize) {
    if text.as_bytes().starts_with(b"{=") {
        let len = ass_core::extradata::event_extradata_prefix_len(text);
        if len > 0 {
            let (prefix, body) = text.split_at(len);
            return (prefix, body, len);
        }
    }
    ("", text, 0)
}

#[inline]
const fn ass_bold_is_on(weight: i32) -> bool {
    weight < 0 || weight == 1 || weight >= 700
}

#[inline]
const fn ssa_to_ass_alignment(ssa: u8) -> Option<u8> {
    match ssa {
        1..=3 => Some(ssa),
        5..=7 => Some(ssa + 2),
        9..=11 => Some(ssa - 5),
        _ => None,
    }
}

#[allow(clippy::struct_excessive_bools)]
struct BorrowedStyleState<'a> {
    bold: bool,
    italic: bool,
    underline: bool,
    strikeout: bool,
    font_name: &'a str,
    font_size: f64,
    pending_font_size: Option<&'a str>,
    alignment: u8,
    seen_alignment: bool,
    primary_color: &'a str,
    secondary_color: &'a str,
    outline_color: &'a str,
    back_color: &'a str,
}

impl<'a> BorrowedStyleState<'a> {
    #[inline]
    fn from_style(style: Option<&'a AssStyle>) -> Self {
        if let Some(st) = style {
            Self {
                bold: ass_bold_is_on(st.bold()),
                italic: st.italic() != 0,
                underline: st.underline() != 0,
                strikeout: st.strike_out() != 0,
                font_name: st.fontname(),
                font_size: st.fontsize(),
                pending_font_size: None,
                alignment: u8::try_from(st.alignment().clamp(1, 9)).unwrap_or(2),
                seen_alignment: false,
                primary_color: st.primary_colour(),
                secondary_color: st.secondary_colour(),
                outline_color: st.outline_colour(),
                back_color: st.back_colour(),
            }
        } else {
            Self {
                bold: false,
                italic: false,
                underline: false,
                strikeout: false,
                font_name: "Arial",
                font_size: 48.0,
                pending_font_size: None,
                alignment: 2,
                seen_alignment: false,
                primary_color: "&H00FFFFFF",
                secondary_color: "&H000000FF",
                outline_color: "&H00000000",
                back_color: "&H00000000",
            }
        }
    }

    #[inline]
    fn into_owned(mut self) -> EffectiveStyleState {
        if let Some(fs_str) = self.pending_font_size
            && let Ok(v) = fs_str.parse::<f64>()
            && v.is_finite()
        {
            self.font_size = v;
        }
        EffectiveStyleState {
            bold: self.bold,
            italic: self.italic,
            underline: self.underline,
            strikeout: self.strikeout,
            font_name: self.font_name.to_owned(),
            font_size: self.font_size,
            alignment: self.alignment,
            primary_color: self.primary_color.to_owned(),
            secondary_color: self.secondary_color.to_owned(),
            outline_color: self.outline_color.to_owned(),
            back_color: self.back_color.to_owned(),
        }
    }
}

/// Returns `true` if `s` is a non-empty short ASCII decimal (`[+-]?[0-9]+(\.[0-9]+)?`) guaranteed
/// to parse as a finite `f64`.
#[inline]
fn is_simple_ascii_decimal(s: &str) -> bool {
    let mut b = s.as_bytes();
    if b.is_empty() || b.len() > 20 {
        return false;
    }
    if b[0] == b'+' || b[0] == b'-' {
        b = &b[1..];
        if b.is_empty() {
            return false;
        }
    }
    let mut has_digit = false;
    let mut has_dot = false;
    for &c in b {
        if c.is_ascii_digit() {
            has_digit = true;
        } else if c == b'.' && !has_dot {
            has_dot = true;
        } else {
            return false;
        }
    }
    has_digit
}

/// Computes the effective style state at `byte_pos`, resolving both bare `\r` (back to
/// `active_style_name`) and named `\rStyleName` against the script's full `styles` table
/// (mirrors Aegisub `SubsEditBox` / `AssDialogueBlockOverride`), including animated `\t(...)`
/// end states.
#[must_use]
pub fn effective_state_at(
    text: &str,
    active_style_name: &str,
    styles: &[AssStyle],
    byte_pos: usize,
) -> EffectiveStyleState {
    borrowed_state_at(text, active_style_name, byte_pos, |name| {
        styles.iter().find(|s| s.name().eq_ignore_ascii_case(name))
    })
    .into_owned()
}

/// Effective toolbar `[bold, italic, underline, strikeout]` without cloning the style
/// table or materializing the owned font and color strings of [`EffectiveStyleState`].
#[must_use]
pub fn effective_biu_flags_at(
    text: &str,
    style_name: &str,
    script: &ScriptFile,
    byte_pos: usize,
) -> [bool; 4] {
    let state = borrowed_state_at(text, style_name, byte_pos, |name| {
        script
            .styles()
            .find(|s| s.name().eq_ignore_ascii_case(name))
    });
    [state.bold, state.italic, state.underline, state.strikeout]
}

/// Effective ASS colour slices `[primary, secondary, outline, back]` at `byte_pos`
/// without cloning styles or allocating heap `String`s.
#[must_use]
pub fn effective_colour_slices_at<'a>(
    text: &'a str,
    style_name: &str,
    styles: &'a [AssStyle],
    byte_pos: usize,
) -> [&'a str; 4] {
    let state = borrowed_state_at(text, style_name, byte_pos, |name| {
        styles.iter().find(|s| s.name().eq_ignore_ascii_case(name))
    });
    [
        state.primary_color,
        state.secondary_color,
        state.outline_color,
        state.back_color,
    ]
}

fn borrowed_state_at<'a>(
    text: &'a str,
    active_style_name: &str,
    byte_pos: usize,
    find_style: impl Fn(&str) -> Option<&'a AssStyle> + Copy,
) -> BorrowedStyleState<'a> {
    let (_, body, prefix_len) = split_extradata_prefix(text);
    let body_pos = byte_pos.saturating_sub(prefix_len);
    let base_style = find_style(active_style_name);
    let mut cur_style = base_style;
    let mut state = BorrowedStyleState::from_style(base_style);
    let limit = snap_char_boundary(body, body_pos.min(body.len()));
    let bytes = body.as_bytes();
    let mut pos = 0usize;

    while pos < limit {
        let Some(rel_open) = find_byte(&bytes[pos..limit], b'{') else {
            break;
        };
        let block_start = pos + rel_open + 1;
        let Some(rel_close) = find_byte(&bytes[block_start..], b'}') else {
            break;
        };
        let block_end = block_start + rel_close;
        let scan_end = limit.min(block_end);
        apply_override_block_to_state(
            &body[block_start..scan_end],
            base_style,
            &mut cur_style,
            find_style,
            &mut state,
            0,
        );
        pos = block_end + 1;
    }

    state
}

/// Scans forward from `start` (the first byte after `\`) to the next top-level `\` in `bytes`.
/// Per Aegisub / libass, only `\t(...)` may contain nested `\` override tags inside parens;
/// unbalanced `(` in any other tag (e.g. `\fnFont(`) ends at the next `\`.
#[inline]
fn find_tag_end(bytes: &[u8], start: usize) -> usize {
    let len = bytes.len();
    if start < len
        && bytes[start] == b't'
        && !bytes.get(start + 1).is_some_and(u8::is_ascii_alphabetic)
    {
        return find_transform_tag_end(bytes, start);
    }
    match find_byte(&bytes[start..], b'\\') {
        Some(rel) => start + rel,
        None => len,
    }
}

#[cold]
#[inline(never)]
fn find_transform_tag_end(bytes: &[u8], start: usize) -> usize {
    let len = bytes.len();
    let mut j = start;
    let mut parens = 0usize;
    while j < len {
        if parens == 0 {
            let Some(rel) = find_byte2(&bytes[j..], b'\\', b'(') else {
                return len;
            };
            j += rel;
            if bytes[j] == b'\\' {
                return j;
            }
            parens = 1;
            j += 1;
        } else {
            let Some(rel) = find_byte2(&bytes[j..], b'(', b')') else {
                return len;
            };
            j += rel;
            if bytes[j] == b'(' {
                parens += 1;
            } else {
                parens -= 1;
            }
            j += 1;
        }
    }
    len
}

/// Extracts the inner tag substring from `\t([t1,t2,][accel,]<tags>)` (returns `None` if unclosed
/// or containing no `\` tags).
#[inline]
fn extract_t_inner_tags(rest: &str) -> Option<&str> {
    let trimmed = rest.trim_start();
    if !trimmed.starts_with('(') {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut depth = 0usize;
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'(' {
            depth += 1;
        } else if b == b')' {
            depth -= 1;
            if depth == 0 {
                let inner = &trimmed[1..idx];
                let first_bs = find_byte(inner.as_bytes(), b'\\')?;
                return Some(&inner[first_bs..]);
            }
        }
    }
    None
}

#[allow(clippy::too_many_lines)]
fn apply_override_block_to_state<'a>(
    block: &'a str,
    base_style: Option<&'a AssStyle>,
    cur_style: &mut Option<&'a AssStyle>,
    find_style: impl Fn(&str) -> Option<&'a AssStyle> + Copy,
    state: &mut BorrowedStyleState<'a>,
    depth: u8,
) {
    let bytes = block.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        if bytes[i] != b'\\' {
            if let Some(rel) = find_byte(&bytes[i..], b'\\') {
                i += rel;
            } else {
                break;
            }
        }
        let tag_start = i + 1;
        if tag_start >= len {
            break;
        }
        let j = find_tag_end(bytes, tag_start);
        let first = bytes[tag_start];
        let tag = &block[tag_start..j];
        match first {
            b'a' => {
                if !state.seen_alignment {
                    if let Some(rest) = tag.strip_prefix("an") {
                        let trimmed = rest.trim();
                        let tb = trimmed.as_bytes();
                        if tb.len() == 1 && (b'1'..=b'9').contains(&tb[0]) {
                            state.alignment = tb[0] - b'0';
                            state.seen_alignment = true;
                        } else if let Ok(v) = trimmed.parse::<u8>()
                            && (1..=9).contains(&v)
                        {
                            state.alignment = v;
                            state.seen_alignment = true;
                        }
                    } else if let Some(rest) = tag
                        .strip_prefix('a')
                        .filter(|r| r.is_empty() || !r.as_bytes()[0].is_ascii_alphabetic())
                        && let Ok(ssa) = rest.trim().parse::<u8>()
                        && let Some(ass) = ssa_to_ass_alignment(ssa)
                    {
                        state.alignment = ass;
                        state.seen_alignment = true;
                    }
                }
            }
            b'f' => {
                if let Some(rest) = tag.strip_prefix("fn") {
                    state.font_name = if rest.is_empty() {
                        cur_style.map_or("Arial", AssStyle::fontname)
                    } else {
                        rest
                    };
                } else if let Some(rest) = tag.strip_prefix("fs") {
                    if rest.is_empty() {
                        state.font_size = cur_style.map_or(48.0, AssStyle::fontsize);
                        state.pending_font_size = None;
                    } else if !rest.starts_with('c') && !rest.starts_with('p') {
                        let trimmed = rest.trim();
                        let is_relative = (trimmed.starts_with('+') || trimmed.starts_with('-'))
                            && trimmed.len() > 1
                            && is_simple_ascii_decimal(&trimmed[1..]);
                        if is_relative {
                            if let Some(pending) = state.pending_font_size.take()
                                && let Ok(v) = pending.parse::<f64>()
                                && v.is_finite()
                            {
                                state.font_size = v;
                            }
                            if let Ok(delta) = trimmed.parse::<f64>()
                                && delta.is_finite()
                            {
                                let scaled = state.font_size * (1.0 + delta / 10.0);
                                state.font_size = if scaled.is_finite() && scaled > 0.0 {
                                    scaled
                                } else {
                                    cur_style.map_or(48.0, AssStyle::fontsize)
                                };
                            }
                        } else if is_simple_ascii_decimal(trimmed) {
                            state.pending_font_size = Some(trimmed);
                        } else if let Ok(v) = trimmed.parse::<f64>()
                            && v.is_finite()
                        {
                            state.font_size = v;
                            state.pending_font_size = None;
                        }
                    }
                }
            }
            b'1' => {
                if let Some(rest) = tag.strip_prefix("1c") {
                    state.primary_color = if rest.is_empty() {
                        cur_style.map_or("&H00FFFFFF", AssStyle::primary_colour)
                    } else {
                        rest
                    };
                }
            }
            b'2' => {
                if let Some(rest) = tag.strip_prefix("2c") {
                    state.secondary_color = if rest.is_empty() {
                        cur_style.map_or("&H000000FF", AssStyle::secondary_colour)
                    } else {
                        rest
                    };
                }
            }
            b'3' => {
                if let Some(rest) = tag.strip_prefix("3c") {
                    state.outline_color = if rest.is_empty() {
                        cur_style.map_or("&H00000000", AssStyle::outline_colour)
                    } else {
                        rest
                    };
                }
            }
            b'4' => {
                if let Some(rest) = tag.strip_prefix("4c") {
                    state.back_color = if rest.is_empty() {
                        cur_style.map_or("&H00000000", AssStyle::back_colour)
                    } else {
                        rest
                    };
                }
            }
            b'c' => {
                let rest = &tag[1..];
                if rest.is_empty() {
                    state.primary_color = cur_style.map_or("&H00FFFFFF", AssStyle::primary_colour);
                } else if rest.starts_with('&') {
                    state.primary_color = rest;
                }
            }
            b'b' => {
                let rest = bytes[tag_start + 1..j].trim_ascii_start();
                if rest.is_empty() {
                    state.bold = cur_style.is_some_and(|s| ass_bold_is_on(s.bold()));
                } else if matches!(rest[0], b'0'..=b'9' | b'-' | b'+')
                    && let Some(on) = parse_ass_bold_checked(rest)
                {
                    state.bold = on;
                }
            }
            b'i' => {
                let rest = bytes[tag_start + 1..j].trim_ascii_start();
                if rest.is_empty() {
                    state.italic = cur_style.is_some_and(|s| s.italic() != 0);
                } else if matches!(rest[0], b'0'..=b'9' | b'-' | b'+')
                    && let Some(nz) = parse_ascii_i32_nonzero_checked(rest)
                {
                    state.italic = nz;
                }
            }
            b'u' => {
                let rest = bytes[tag_start + 1..j].trim_ascii_start();
                if rest.is_empty() {
                    state.underline = cur_style.is_some_and(|s| s.underline() != 0);
                } else if matches!(rest[0], b'0'..=b'9' | b'-' | b'+')
                    && let Some(nz) = parse_ascii_i32_nonzero_checked(rest)
                {
                    state.underline = nz;
                }
            }
            b's' => {
                let rest = bytes[tag_start + 1..j].trim_ascii_start();
                if rest.is_empty() {
                    state.strikeout = cur_style.is_some_and(|s| s.strike_out() != 0);
                } else if matches!(rest[0], b'0'..=b'9' | b'-' | b'+')
                    && let Some(nz) = parse_ascii_i32_nonzero_checked(rest)
                {
                    state.strikeout = nz;
                }
            }
            b't' => {
                if depth < 16
                    && let Some(inner_tags) = extract_t_inner_tags(&tag[1..])
                {
                    apply_override_block_to_state(
                        inner_tags,
                        base_style,
                        cur_style,
                        find_style,
                        state,
                        depth + 1,
                    );
                }
            }
            b'r' => {
                let name = &tag[1..];
                let named = if name.is_empty() {
                    None
                } else {
                    find_style(name)
                };
                // A literal style named "nd..." takes precedence over VSFilterMod \rnd.
                if named.is_none() && is_vsfiltermod_rnd(tag.as_bytes()) {
                    i = j;
                    continue;
                }
                let target = named.or(base_style);
                if state.seen_alignment {
                    let saved_align = state.alignment;
                    *cur_style = target;
                    *state = BorrowedStyleState::from_style(target);
                    state.alignment = saved_align;
                    state.seen_alignment = true;
                } else {
                    *cur_style = target;
                    *state = BorrowedStyleState::from_style(target);
                }
            }
            _ => {}
        }
        i = j;
    }
}

#[inline]
fn adjust_offset_after_span(
    pos: usize,
    span_start: usize,
    span_end: usize,
    emitted_end: usize,
) -> usize {
    if pos < span_start {
        pos
    } else if pos <= span_end {
        emitted_end
    } else {
        let delta = emitted_end.cast_signed() - span_end.cast_signed();
        pos.saturating_add_signed(delta)
    }
}

/// Inserts or merges `\tag_name<value>` at `pos` following Aegisub `SubsEditBox::SetOverrideTag`:
/// - If `pos` lies inside an existing `{...}` block (or immediately after `}`), replaces any
///   existing `tag_name` in that block or appends right before `}`.
/// - Otherwise inserts a fresh `{\tag_name<value>}` at `pos`.
#[must_use]
pub fn set_tag(
    text: &str,
    selection: TextSelection,
    tag_name: &str,
    value: &str,
) -> TextEditResult {
    set_tag_with_styles(text, selection, tag_name, value, &[])
}

/// Like [`set_tag`] but resolves `\rStyle` vs `VSFilterMod` `\rnd*` using `styles`.
#[must_use]
pub fn set_tag_with_styles(
    text: &str,
    selection: TextSelection,
    tag_name: &str,
    value: &str,
    styles: &[AssStyle],
) -> TextEditResult {
    let raw_sel = TextSelection::clamped(selection.start, selection.end, text);
    let (prefix, body, prefix_len) = split_extradata_prefix(text);
    let sel = TextSelection::clamped(
        raw_sel.start.saturating_sub(prefix_len),
        raw_sel.end.saturating_sub(prefix_len),
        body,
    );
    let clean_name = tag_name.strip_prefix('\\').unwrap_or(tag_name);
    let (new_body, span_start, span_end, emitted_end) =
        insert_or_merge_tag_at_with_styles(body, sel.start, clean_name, value, styles);
    let new_start = adjust_offset_after_span(sel.start, span_start, span_end, emitted_end);
    let new_end = adjust_offset_after_span(sel.end, span_start, span_end, emitted_end);
    if prefix_len == 0 {
        let selection = TextSelection::clamped(new_start, new_end, &new_body);
        TextEditResult {
            text: new_body,
            selection,
        }
    } else {
        let mut new_text = String::with_capacity(prefix_len + new_body.len());
        new_text.push_str(prefix);
        new_text.push_str(&new_body);
        let selection =
            TextSelection::clamped(new_start + prefix_len, new_end + prefix_len, &new_text);
        TextEditResult {
            text: new_text,
            selection,
        }
    }
}

/// Toggles bold (`\b1`/`\b0`) at cursor or around selection (restoring prior state after
/// selection, matching Aegisub `SubsEditBox::ToggleTag`).
#[must_use]
pub fn toggle_bold(
    text: &str,
    selection: TextSelection,
    active_style_name: &str,
    styles: &[AssStyle],
) -> TextEditResult {
    let sel = TextSelection::clamped(selection.start, selection.end, text);
    toggle_binary_tag(text, sel, b'b', active_style_name, styles, |s| {
        ass_bold_is_on(s.bold())
    })
}

/// Toggles italic (`\i1`/`\i0`) at cursor or around selection.
#[must_use]
pub fn toggle_italic(
    text: &str,
    selection: TextSelection,
    active_style_name: &str,
    styles: &[AssStyle],
) -> TextEditResult {
    let sel = TextSelection::clamped(selection.start, selection.end, text);
    toggle_binary_tag(text, sel, b'i', active_style_name, styles, |s| {
        s.italic() != 0
    })
}

/// Toggles underline (`\u1`/`\u0`) at cursor or around selection.
#[must_use]
pub fn toggle_underline(
    text: &str,
    selection: TextSelection,
    active_style_name: &str,
    styles: &[AssStyle],
) -> TextEditResult {
    let sel = TextSelection::clamped(selection.start, selection.end, text);
    toggle_binary_tag(text, sel, b'u', active_style_name, styles, |s| {
        s.underline() != 0
    })
}

/// Toggles strikeout (`\s1`/`\s0`) at cursor or around selection.
#[must_use]
pub fn toggle_strikeout(
    text: &str,
    selection: TextSelection,
    active_style_name: &str,
    styles: &[AssStyle],
) -> TextEditResult {
    let sel = TextSelection::clamped(selection.start, selection.end, text);
    toggle_binary_tag(text, sel, b's', active_style_name, styles, |s| {
        s.strike_out() != 0
    })
}

/// Sets font name (`\fn`) at cursor or around selection.
#[must_use]
pub fn set_font_name(text: &str, selection: TextSelection, font_name: &str) -> TextEditResult {
    set_tag(text, selection, "fn", font_name)
}

/// Sets font size (`\fs`) at cursor or around selection.
#[must_use]
pub fn set_font_size(text: &str, selection: TextSelection, size: f64) -> TextEditResult {
    let clamped = if size.is_finite() { size.max(0.0) } else { 0.0 };
    let mut val = String::with_capacity(16);
    if clamped <= 1e15 && (clamped - clamped.round()).abs() < 1e-6 {
        #[allow(clippy::cast_possible_truncation)]
        let _ = write!(val, "{}", clamped.round() as i64);
    } else {
        let _ = write!(val, "{clamped:.2}");
        while val.ends_with('0') {
            val.pop();
        }
        if val.ends_with('.') {
            val.pop();
        }
    }
    set_tag(text, selection, "fs", &val)
}

#[inline]
const fn build_ass_color_wrapped(ch_digit: u8, r: u8, g: u8, b: u8) -> [u8; 14] {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    [
        b'{',
        b'\\',
        ch_digit,
        b'c',
        b'&',
        b'H',
        HEX[(b >> 4) as usize],
        HEX[(b & 0x0F) as usize],
        HEX[(g >> 4) as usize],
        HEX[(g & 0x0F) as usize],
        HEX[(r >> 4) as usize],
        HEX[(r & 0x0F) as usize],
        b'&',
        b'}',
    ]
}

/// Sets colour channel 1..=4 (`\1c`, `\2c`, `\3c`, `\4c`) formatted as `&HBBGGRR&`.
///
/// # Errors
/// Returns [`EditBoxError::InvalidColorChannel`] if `channel` is not in `1..=4`.
pub fn set_color(
    text: &str,
    selection: TextSelection,
    channel: u8,
    r: u8,
    g: u8,
    b: u8,
) -> Result<TextEditResult, EditBoxError> {
    if !(1..=4).contains(&channel) {
        return Err(EditBoxError::InvalidColorChannel(channel));
    }
    let bytes = text.as_bytes();
    if bytes.len() >= 2 && bytes[0] == b'{' && bytes[1] == b'=' {
        return Ok(set_color_with_styles_extradata_cold(
            text,
            selection,
            u32::from_le_bytes([channel, r, g, b]),
            &[],
        ));
    }
    Ok(set_color_impl::<false>(
        text,
        selection,
        channel,
        r,
        g,
        b,
        &[],
    ))
}

#[cold]
#[inline(never)]
fn extradata_prefix_len_cold(text: &str) -> usize {
    ass_core::extradata::event_extradata_prefix_len(text)
}

#[cold]
#[inline(never)]
fn set_color_with_styles_extradata_cold(
    text: &str,
    selection: TextSelection,
    packed_ch_rgb: u32,
    styles: &[AssStyle],
) -> TextEditResult {
    let [channel, r, g, b] = packed_ch_rgb.to_le_bytes();
    let raw_sel = TextSelection::clamped(selection.start, selection.end, text);
    let prefix_len = ass_core::extradata::event_extradata_prefix_len(text);
    if prefix_len == 0 {
        return set_color_impl::<true>(text, raw_sel, channel, r, g, b, styles);
    }
    let (prefix, body) = text.split_at(prefix_len);
    let body_sel = TextSelection::clamped(
        raw_sel.start.saturating_sub(prefix_len),
        raw_sel.end.saturating_sub(prefix_len),
        body,
    );
    let mut res = set_color_impl::<true>(body, body_sel, channel, r, g, b, styles);
    let mut full = String::with_capacity(prefix_len + res.text.len());
    full.push_str(prefix);
    full.push_str(&res.text);
    res.text = full;
    res.selection = TextSelection::clamped(
        res.selection.start + prefix_len,
        res.selection.end + prefix_len,
        &res.text,
    );
    res
}

/// Sets colour channel 1..=4 (`\1c`..`\4c`) while distinguishing `\rStyle` resets from
/// `VSFilterMod` `\rnd*` tags using `styles`.
///
/// # Errors
/// Returns [`EditBoxError::InvalidColorChannel`] if `channel` is not in `1..=4`.
pub fn set_color_with_styles(
    text: &str,
    selection: TextSelection,
    channel: u8,
    r: u8,
    g: u8,
    b: u8,
    styles: &[AssStyle],
) -> Result<TextEditResult, EditBoxError> {
    if !(1..=4).contains(&channel) {
        return Err(EditBoxError::InvalidColorChannel(channel));
    }
    let bytes = text.as_bytes();
    if bytes.len() >= 2 && bytes[0] == b'{' && bytes[1] == b'=' {
        return Ok(set_color_with_styles_extradata_cold(
            text,
            selection,
            u32::from_le_bytes([channel, r, g, b]),
            styles,
        ));
    }
    if styles.is_empty() {
        Ok(set_color_impl::<false>(
            text,
            selection,
            channel,
            r,
            g,
            b,
            &[],
        ))
    } else {
        Ok(set_color_impl::<true>(
            text, selection, channel, r, g, b, styles,
        ))
    }
}

#[cold]
#[inline(never)]
fn replace_duplicate_color_block_cold(
    text: &str,
    open_idx: usize,
    close_idx: usize,
    tag: &str,
    val_str: &str,
    styles: &[AssStyle],
) -> (String, usize, usize, usize) {
    let mut out = String::with_capacity(text.len() + 12);
    out.push_str(&text[..=open_idx]);
    write_block_with_tag_with_styles(
        &mut out,
        &text[open_idx + 1..close_idx],
        tag,
        Some(val_str),
        styles,
    );
    out.push('}');
    let emitted_end = out.len();
    out.push_str(&text[close_idx + 1..]);
    (out, open_idx, close_idx + 1, emitted_end)
}

#[allow(clippy::too_many_lines)]
fn set_color_impl<const WITH_STYLES: bool>(
    text: &str,
    selection: TextSelection,
    channel: u8,
    r: u8,
    g: u8,
    b: u8,
    styles: &[AssStyle],
) -> TextEditResult {
    let (tag, ch_digit) = match channel {
        1 => ("1c", b'1'),
        2 => ("2c", b'2'),
        3 => ("3c", b'3'),
        _ => ("4c", b'4'),
    };
    let sel = TextSelection::clamped(selection.start, selection.end, text);
    let bytes = text.as_bytes();
    let pos = sel.start;
    let wrapped_buf = build_ass_color_wrapped(ch_digit, r, g, b);
    // Infallible: `build_ass_color_wrapped` writes pure ASCII hex bytes and delimiters.
    let wrapped_str = std::str::from_utf8(&wrapped_buf).unwrap_or(r"{\1c&H000000&}");
    let tag_str = &wrapped_str[1..13];
    let val_str = &wrapped_str[4..13];

    let (new_text, span_start, span_end, emitted_end) =
        if let Some((open_idx, close_idx)) = find_enclosing_or_adjacent_block(bytes, pos) {
            let block_start = open_idx + 1;
            let block_bytes = &bytes[block_start..close_idx];
            let tag_b = tag.as_bytes();
            let mut first_span: Option<(usize, usize)> = None;
            let mut has_duplicate = false;
            let len = block_bytes.len();
            let mut cur = 0usize;
            while let Some(rel) = find_byte(&block_bytes[cur..], b'\\') {
                let slash = cur + rel;
                let after = slash + 1;
                if after >= len {
                    break;
                }
                let b1 = block_bytes[after];
                if b1 == b't'
                    && !block_bytes
                        .get(after + 1)
                        .is_some_and(u8::is_ascii_alphabetic)
                {
                    cur = find_transform_tag_end(block_bytes, after);
                    continue;
                }
                if b1 == b'r' {
                    let tag_end = match find_byte(&block_bytes[after..], b'\\') {
                        Some(r) => after + r,
                        None => len,
                    };
                    let is_reset = if WITH_STYLES {
                        is_r_reset_tag(&block_bytes[after..tag_end], styles)
                    } else {
                        !is_vsfiltermod_rnd(&block_bytes[after..tag_end])
                    };
                    if is_reset {
                        first_span = None;
                        has_duplicate = false;
                    }
                    cur = tag_end;
                    continue;
                }
                if (b1 == tag_b[0] && block_bytes.get(after + 1) == Some(&tag_b[1]))
                    || (channel == 1
                        && b1 == b'c'
                        && !block_bytes
                            .get(after + 1)
                            .is_some_and(u8::is_ascii_alphabetic))
                {
                    let tag_end = match find_byte(&block_bytes[after..], b'\\') {
                        Some(r) => after + r,
                        None => len,
                    };
                    if first_span.is_none() {
                        first_span = Some((block_start + slash, block_start + tag_end));
                    } else {
                        has_duplicate = true;
                    }
                    cur = tag_end;
                    continue;
                }
                cur = after + 1;
            }
            if has_duplicate {
                replace_duplicate_color_block_cold(
                    text,
                    open_idx,
                    close_idx,
                    tag,
                    val_str,
                    if WITH_STYLES { styles } else { &[] },
                )
            } else if let Some((s, e)) = first_span {
                let mut out = String::with_capacity(text.len() + 12 - (e - s));
                out.push_str(&text[..s]);
                out.push_str(tag_str);
                let emitted_block_end = (close_idx + 13) - (e - s);
                out.push_str(&text[e..]);
                (out, open_idx, close_idx + 1, emitted_block_end)
            } else {
                let mut out = String::with_capacity(text.len() + 12);
                out.push_str(&text[..close_idx]);
                out.push_str(tag_str);
                out.push('}');
                let emitted_end = out.len();
                out.push_str(&text[close_idx + 1..]);
                (out, open_idx, close_idx + 1, emitted_end)
            }
        } else {
            let mut out = String::with_capacity(text.len() + 14);
            out.push_str(&text[..pos]);
            out.push_str(wrapped_str);
            let emitted_end = out.len();
            out.push_str(&text[pos..]);
            (out, pos, pos, emitted_end)
        };

    let new_start = adjust_offset_after_span(sel.start, span_start, span_end, emitted_end);
    let new_end = adjust_offset_after_span(sel.end, span_start, span_end, emitted_end);
    let selection = TextSelection::clamped(new_start, new_end, &new_text);
    TextEditResult {
        text: new_text,
        selection,
    }
}

/// Sets alpha (`0` -> `\alpha`, `1..=4` -> `\1a`..`\4a`) formatted as `&HAA&`.
///
/// # Errors
/// Returns [`EditBoxError::InvalidAlphaChannel`] if `channel > 4`.
pub fn set_alpha(
    text: &str,
    selection: TextSelection,
    channel: u8,
    alpha: u8,
) -> Result<TextEditResult, EditBoxError> {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let tag = match channel {
        0 => "alpha",
        1 => "1a",
        2 => "2a",
        3 => "3a",
        4 => "4a",
        _ => return Err(EditBoxError::InvalidAlphaChannel(channel)),
    };
    let buf = [
        b'&',
        b'H',
        HEX[(alpha >> 4) as usize],
        HEX[(alpha & 0x0F) as usize],
        b'&',
    ];
    // Infallible: `buf` contains only ASCII hex digits and `&`/`H`.
    let val = std::str::from_utf8(&buf).unwrap_or("&H00&");
    Ok(set_tag(text, selection, tag, val))
}

/// Returns `true` if `raw` (tag body after `\`) is `\an` or legacy `\a` (excluding `\alpha`, etc.).
#[inline]
fn is_align_tag_raw(raw: &[u8]) -> bool {
    (raw.starts_with(b"an") && (raw.len() == 2 || !raw[2].is_ascii_alphabetic()))
        || (raw.starts_with(b"a") && (raw.len() == 1 || !raw[1].is_ascii_alphabetic()))
}

/// Fast SWAR check for whether `slice` contains `\\an` or `\\a` (excluding `\\alpha`, etc.).
#[inline]
fn has_align_tag(slice: &[u8]) -> bool {
    let len = slice.len();
    if len < 2 {
        return false;
    }
    let mut pos = 0usize;
    let limit = len - 1;
    while pos < limit {
        let Some(rel) = find_byte(&slice[pos..limit], b'\\') else {
            return false;
        };
        let idx = pos + rel;
        if slice[idx + 1] == b'a' {
            let after_a = idx + 2;
            if after_a >= len
                || !slice[after_a].is_ascii_alphabetic()
                || (slice[after_a] == b'n'
                    && (after_a + 1 >= len || !slice[after_a + 1].is_ascii_alphabetic()))
            {
                return true;
            }
        }
        pos = idx + 1;
    }
    false
}

fn write_block_with_alignment(out: &mut String, block: &str, replacement: Option<&str>) {
    let bytes = block.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut copy_from = 0usize;
    let mut written = false;

    while i < len {
        if bytes[i] != b'\\' {
            if let Some(rel) = find_byte(&bytes[i..], b'\\') {
                i += rel;
            } else {
                break;
            }
        }
        let start = i;
        let j = find_tag_end(bytes, i + 1);
        let raw = &bytes[start + 1..j];
        if is_align_tag_raw(raw) {
            if copy_from < start {
                out.push_str(&block[copy_from..start]);
            }
            if !written && let Some(rep) = replacement {
                out.push_str(rep);
                written = true;
            }
            copy_from = j;
        }
        i = j;
    }

    if copy_from < len {
        out.push_str(&block[copy_from..len]);
    }
    if !written && let Some(rep) = replacement {
        out.push_str(rep);
    }
}

struct DualOffsetMapper {
    orig_start: usize,
    orig_end: usize,
    out_start: usize,
    out_end: usize,
    start_done: bool,
    end_done: bool,
}

impl DualOffsetMapper {
    #[inline]
    const fn new(sel: TextSelection) -> Self {
        Self {
            orig_start: sel.start,
            orig_end: sel.end,
            out_start: sel.start,
            out_end: sel.end,
            start_done: false,
            end_done: false,
        }
    }

    #[inline]
    const fn advance_unchanged(&mut self, orig_from: usize, orig_to: usize, out_from: usize) {
        if !self.start_done && self.orig_start >= orig_from && self.orig_start <= orig_to {
            self.out_start = out_from + (self.orig_start - orig_from);
            self.start_done = true;
        }
        if !self.end_done && self.orig_end >= orig_from && self.orig_end <= orig_to {
            self.out_end = out_from + (self.orig_end - orig_from);
            self.end_done = true;
        }
    }

    #[inline]
    const fn finish_span(&mut self, orig_s: usize, orig_e: usize, out_s: usize, out_e: usize) {
        if !self.start_done && self.orig_start <= orig_e {
            self.out_start = if self.orig_start < orig_s {
                out_s
            } else {
                out_e
            };
            self.start_done = true;
        }
        if !self.end_done && self.orig_end <= orig_e {
            self.out_end = if self.orig_end < orig_s { out_s } else { out_e };
            self.end_done = true;
        }
    }

    #[inline]
    fn selection(&self, new_text: &str) -> TextSelection {
        TextSelection::clamped(self.out_start, self.out_end, new_text)
    }
}

fn strip_align_tags_across_tail(
    tail: &str,
    base_orig: usize,
    out: &mut String,
    mapper: &mut DualOffsetMapper,
) {
    let bytes = tail.as_bytes();
    let len = bytes.len();
    let mut copy_from = 0usize;
    let mut pos = 0usize;
    let mut block_buf = String::new();

    while pos < len {
        let Some(rel_open) = find_byte(&bytes[pos..], b'{') else {
            break;
        };
        let open_idx = pos + rel_open;
        let Some(rel_close) = find_byte(&bytes[open_idx + 1..], b'}') else {
            break;
        };
        let close_idx = open_idx + 1 + rel_close;
        if has_align_tag(&bytes[open_idx + 1..close_idx]) {
            if copy_from < open_idx {
                let out_before = out.len();
                out.push_str(&tail[copy_from..open_idx]);
                mapper.advance_unchanged(base_orig + copy_from, base_orig + open_idx, out_before);
            }
            block_buf.clear();
            write_block_with_alignment(&mut block_buf, &tail[open_idx + 1..close_idx], None);
            let out_s = out.len();
            if !block_buf.is_empty() {
                out.push('{');
                out.push_str(&block_buf);
                out.push('}');
            }
            let out_e = out.len();
            mapper.finish_span(
                base_orig + open_idx,
                base_orig + close_idx + 1,
                out_s,
                out_e,
            );
            copy_from = close_idx + 1;
        }
        pos = close_idx + 1;
    }

    if copy_from < len {
        let out_before = out.len();
        out.push_str(&tail[copy_from..]);
        mapper.advance_unchanged(base_orig + copy_from, base_orig + len, out_before);
    }
}

#[cold]
#[inline(never)]
fn set_alignment_extradata_cold(
    text: &str,
    selection: TextSelection,
    alignment: u8,
) -> TextEditResult {
    let raw_sel = TextSelection::clamped(selection.start, selection.end, text);
    let prefix_len = ass_core::extradata::event_extradata_prefix_len(text);
    if prefix_len == 0 {
        return set_alignment_body(text, raw_sel, alignment);
    }
    let (prefix, body) = text.split_at(prefix_len);
    let body_sel = TextSelection::clamped(
        raw_sel.start.saturating_sub(prefix_len),
        raw_sel.end.saturating_sub(prefix_len),
        body,
    );
    let mut res = set_alignment_body(body, body_sel, alignment);
    let mut full = String::with_capacity(prefix_len + res.text.len());
    full.push_str(prefix);
    full.push_str(&res.text);
    res.text = full;
    res.selection = TextSelection::clamped(
        res.selection.start + prefix_len,
        res.selection.end + prefix_len,
        &res.text,
    );
    res
}

#[inline(never)]
fn set_alignment_slow(text: &str, selection: TextSelection, alignment: u8) -> TextEditResult {
    if text.as_bytes().starts_with(b"{=") {
        return set_alignment_extradata_cold(text, selection, alignment);
    }
    let sel = TextSelection::clamped(selection.start, selection.end, text);
    set_alignment_body(text, sel, alignment)
}

/// Sets line alignment `\an1..=9` in the leading override block (matching libass/Aegisub, where
/// `\an` is line-global and always placed in the first block at byte 0). Strips any conflicting
/// `\an` and legacy `\a<N>` alignment tags across the line and preserves leading `{=<id>}` extradata.
///
/// # Errors
/// Returns [`EditBoxError::InvalidAlignment`] if `alignment` is not in `1..=9`.
pub fn set_alignment(
    text: &str,
    selection: TextSelection,
    alignment: u8,
) -> Result<TextEditResult, EditBoxError> {
    if !(1..=9).contains(&alignment) {
        return Err(EditBoxError::InvalidAlignment(alignment));
    }
    let bytes = text.as_bytes();
    if bytes.len() >= 6
        && bytes[0] == b'{'
        && bytes[1] == b'\\'
        && bytes[2] == b'a'
        && bytes[3] == b'n'
        && bytes[4] == b'0' + alignment
    {
        let fast_noop = if bytes[5] == b'}' {
            true
        } else if bytes[5] == b'\\' {
            if let Some(rel_close) = find_byte(&bytes[5..], b'}') {
                !has_align_tag(&bytes[5..5 + rel_close])
            } else {
                false
            }
        } else {
            false
        };
        if fast_noop {
            let sel = TextSelection::clamped(selection.start, selection.end, text);
            return Ok(TextEditResult {
                text: text.to_owned(),
                selection: sel,
            });
        }
    }
    Ok(set_alignment_slow(text, selection, alignment))
}

#[allow(clippy::too_many_lines)]
fn set_alignment_body(text: &str, sel: TextSelection, alignment: u8) -> TextEditResult {
    const AN_TAGS: [&str; 10] = [
        r"\an0", r"\an1", r"\an2", r"\an3", r"\an4", r"\an5", r"\an6", r"\an7", r"\an8", r"\an9",
    ];
    const AN_WRAPPED: [&str; 10] = [
        r"{\an0}", r"{\an1}", r"{\an2}", r"{\an3}", r"{\an4}", r"{\an5}", r"{\an6}", r"{\an7}",
        r"{\an8}", r"{\an9}",
    ];

    let align_idx = usize::from(alignment);
    let tag_str = AN_TAGS[align_idx];
    let tag_bytes = tag_str.as_bytes();
    let bytes = text.as_bytes();

    if bytes.first() == Some(&b'{')
        && let Some(rel_close) = find_byte(&bytes[1..], b'}')
    {
        let close_idx = 1 + rel_close;
        if close_idx >= 5
            && &bytes[1..5] == tag_bytes
            && (close_idx == 5 || bytes[5] == b'\\')
            && !has_align_tag(&bytes[5..close_idx])
        {
            // `\an<N>` is first-wins across the entire line, so trailing `\an`/`\a` tags are dead.
            return TextEditResult {
                text: text.to_owned(),
                selection: sel,
            };
        }
        let tail_has_align = has_align_tag(&bytes[close_idx + 1..]);

        let mut first_span: Option<(usize, usize)> = None;
        let mut has_duplicate = false;
        let mut i = 1usize;
        while i < close_idx {
            if bytes[i] != b'\\' {
                if let Some(rel) = find_byte(&bytes[i..close_idx], b'\\') {
                    i += rel;
                } else {
                    break;
                }
            }
            let start = i;
            let j = find_tag_end(&bytes[..close_idx], i + 1);
            let raw = &bytes[start + 1..j];
            if is_align_tag_raw(raw) {
                if first_span.is_none() {
                    first_span = Some((start, j));
                    if !has_align_tag(&bytes[j..close_idx]) {
                        break;
                    }
                } else {
                    has_duplicate = true;
                    break;
                }
            }
            i = j;
        }

        if !tail_has_align {
            let (new_text, span_start, span_end, emitted_end) = if has_duplicate {
                let mut out = String::with_capacity(text.len() + 4);
                out.push('{');
                write_block_with_alignment(&mut out, &text[1..close_idx], Some(tag_str));
                let emitted_end = out.len();
                out.push_str(&text[close_idx..]);
                (out, 1usize, close_idx, emitted_end)
            } else if let Some((s, e)) = first_span {
                if &bytes[s..e] == tag_bytes {
                    return TextEditResult {
                        text: text.to_owned(),
                        selection: sel,
                    };
                }
                let old_len = e - s;
                let mut out = String::with_capacity(text.len() - old_len + 4);
                out.push_str(&text[..s]);
                out.push_str(tag_str);
                let emitted_end = out.len();
                out.push_str(&text[e..]);
                (out, s, e, emitted_end)
            } else {
                let mut out = String::with_capacity(text.len() + 4);
                out.push_str(&text[..close_idx]);
                out.push_str(tag_str);
                let emitted_end = out.len();
                out.push_str(&text[close_idx..]);
                (out, close_idx, close_idx, emitted_end)
            };
            let new_start = adjust_offset_after_span(sel.start, span_start, span_end, emitted_end);
            let new_end = adjust_offset_after_span(sel.end, span_start, span_end, emitted_end);
            let selection = TextSelection::clamped(new_start, new_end, &new_text);
            return TextEditResult {
                text: new_text,
                selection,
            };
        }

        let mut mapper = DualOffsetMapper::new(sel);
        let mut out = String::with_capacity(text.len() + 4);
        if has_duplicate {
            mapper.advance_unchanged(0, 1, 0);
            out.push('{');
            let out_s = out.len();
            write_block_with_alignment(&mut out, &text[1..close_idx], Some(tag_str));
            let out_e = out.len();
            mapper.finish_span(1, close_idx, out_s, out_e);
            out.push('}');
            mapper.advance_unchanged(close_idx, close_idx + 1, out_e);
        } else if let Some((s, e)) = first_span {
            mapper.advance_unchanged(0, s, 0);
            out.push_str(&text[..s]);
            let out_s = out.len();
            out.push_str(tag_str);
            let out_e = out.len();
            mapper.finish_span(s, e, out_s, out_e);
            let rem_start = out.len();
            out.push_str(&text[e..=close_idx]);
            mapper.advance_unchanged(e, close_idx + 1, rem_start);
        } else {
            mapper.advance_unchanged(0, close_idx, 0);
            out.push_str(&text[..close_idx]);
            let out_s = out.len();
            out.push_str(tag_str);
            let out_e = out.len();
            mapper.finish_span(close_idx, close_idx, out_s, out_e);
            out.push('}');
            mapper.advance_unchanged(close_idx, close_idx + 1, out_e);
        }
        strip_align_tags_across_tail(&text[close_idx + 1..], close_idx + 1, &mut out, &mut mapper);
        let selection = mapper.selection(&out);
        return TextEditResult {
            text: out,
            selection,
        };
    }

    if !has_align_tag(bytes) {
        let mut out = String::with_capacity(text.len() + 6);
        out.push_str(AN_WRAPPED[align_idx]);
        out.push_str(text);
        let new_start = adjust_offset_after_span(sel.start, 0, 0, 6);
        let new_end = adjust_offset_after_span(sel.end, 0, 0, 6);
        let selection = TextSelection::clamped(new_start, new_end, &out);
        return TextEditResult {
            text: out,
            selection,
        };
    }

    let mut mapper = DualOffsetMapper::new(sel);
    let mut out = String::with_capacity(text.len() + 6);
    out.push_str(AN_WRAPPED[align_idx]);
    mapper.finish_span(0, 0, 0, 6);
    strip_align_tags_across_tail(text, 0, &mut out, &mut mapper);
    let selection = mapper.selection(&out);
    TextEditResult {
        text: out,
        selection,
    }
}

/// Inserts `\N` (hard line break) replacing the current selection.
#[must_use]
pub fn insert_hard_newline(text: &str, selection: TextSelection) -> TextEditResult {
    replace_selection(text, selection, r"\N")
}

/// Inserts `\h` (hard space) replacing the current selection.
#[must_use]
pub fn insert_hard_space(text: &str, selection: TextSelection) -> TextEditResult {
    replace_selection(text, selection, r"\h")
}

/// Configured behaviour for `Shift+Enter` in the edit box (matches Aegisub
/// `Subtitle/Edit Box/Soft Line Break` preference).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShiftEnterMode {
    InsertHardNewline,
    InsertSoftNewline,
    CommitAndNextLine,
}

/// Outcome of handling `Shift+Enter`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShiftEnterAction {
    TextEdited(TextEditResult),
    CommitAndAdvance,
}

/// Handles `Shift+Enter` according to `mode`.
#[must_use]
pub fn handle_shift_enter(
    text: &str,
    selection: TextSelection,
    mode: ShiftEnterMode,
) -> ShiftEnterAction {
    match mode {
        ShiftEnterMode::InsertHardNewline => {
            ShiftEnterAction::TextEdited(replace_selection(text, selection, r"\N"))
        }
        ShiftEnterMode::InsertSoftNewline => {
            ShiftEnterAction::TextEdited(replace_selection(text, selection, r"\n"))
        }
        ShiftEnterMode::CommitAndNextLine => ShiftEnterAction::CommitAndAdvance,
    }
}

/// Pre-lowercased autocomplete candidate `(display, lowercase, frequency)` for caching in UI state.
pub type CachedCandidate = (String, String, usize);

/// Reusable scratch buffers for zero-allocation per-frame candidate ranking.
#[derive(Debug, Clone, Default)]
pub struct AutocompleteScratch {
    query_lower: String,
    scored: Vec<(u8, usize, usize)>,
}

fn finalize_candidate_list(counts: HashMap<&str, usize>) -> Vec<CachedCandidate> {
    let mut items: Vec<CachedCandidate> = counts
        .into_iter()
        .map(|(name, freq)| (name.to_owned(), name.to_lowercase(), freq))
        .collect();
    items.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    items
}

/// Collects pre-lowercased style candidates `(display, lower, count)` sorted by descending frequency.
#[must_use]
pub fn collect_style_candidates(script: &ScriptFile) -> Vec<CachedCandidate> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for st in script.styles() {
        counts.entry(st.name()).or_insert(1);
    }
    for ev in script.events() {
        if !ev.style().is_empty() {
            *counts.entry(ev.style()).or_insert(0) += 1;
        }
    }
    finalize_candidate_list(counts)
}

/// Collects pre-lowercased actor (`Name`) candidates `(display, lower, count)` sorted by descending frequency.
#[must_use]
pub fn collect_actor_candidates(script: &ScriptFile) -> Vec<CachedCandidate> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for ev in script.events() {
        if !ev.name().is_empty() {
            *counts.entry(ev.name()).or_insert(0) += 1;
        }
    }
    finalize_candidate_list(counts)
}

/// Collects pre-lowercased `Effect` candidates `(display, lower, count)` sorted by descending frequency.
#[must_use]
pub fn collect_effect_candidates(script: &ScriptFile) -> Vec<CachedCandidate> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for ev in script.events() {
        if !ev.effect().is_empty() {
            *counts.entry(ev.effect()).or_insert(0) += 1;
        }
    }
    finalize_candidate_list(counts)
}

/// Ranks pre-collected [`CachedCandidate`] items into `out` reusing `scratch` (0 heap allocations once warmed).
pub fn rank_cached_candidates_into<'a>(
    cached: &'a [CachedCandidate],
    query: &str,
    limit: usize,
    scratch: &mut AutocompleteScratch,
    out: &mut Vec<&'a str>,
) {
    out.clear();
    if limit == 0 || cached.is_empty() {
        return;
    }
    if query.is_empty() {
        out.extend(cached.iter().take(limit).map(|c| c.0.as_str()));
        return;
    }
    scratch.query_lower.clear();
    for ch in query.chars() {
        for lc in ch.to_lowercase() {
            scratch.query_lower.push(lc);
        }
    }
    let q_lower = scratch.query_lower.as_str();
    scratch.scored.clear();
    for (idx, (_, lower, freq)) in cached.iter().enumerate() {
        if lower == q_lower {
            scratch.scored.push((0, *freq, idx));
        } else if lower.starts_with(q_lower) {
            scratch.scored.push((1, *freq, idx));
        } else if lower.contains(q_lower) {
            scratch.scored.push((2, *freq, idx));
        }
    }
    scratch.scored.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| cached[a.2].0.cmp(&cached[b.2].0))
    });
    out.extend(
        scratch
            .scored
            .iter()
            .take(limit)
            .map(|&(_, _, idx)| cached[idx].0.as_str()),
    );
}

/// Convenience wrapper returning ranked owned candidate strings from a pre-collected cache.
#[must_use]
pub fn rank_cached_candidates(
    cached: &[CachedCandidate],
    query: &str,
    limit: usize,
) -> Vec<String> {
    let mut scratch = AutocompleteScratch::default();
    let mut refs = Vec::new();
    rank_cached_candidates_into(cached, query, limit, &mut scratch, &mut refs);
    refs.into_iter().map(str::to_owned).collect()
}

/// Ranked, case-insensitive autocomplete candidates for style names in `script`.
#[must_use]
pub fn autocomplete_styles(script: &ScriptFile, query: &str, limit: usize) -> Vec<String> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for st in script.styles() {
        counts.entry(st.name()).or_insert(1);
    }
    for ev in script.events() {
        if !ev.style().is_empty() {
            *counts.entry(ev.style()).or_insert(0) += 1;
        }
    }
    rank_candidates(counts, query, limit)
}

/// Ranked, case-insensitive autocomplete candidates for actor (`Name`) values in `script`.
#[must_use]
pub fn autocomplete_actors(script: &ScriptFile, query: &str, limit: usize) -> Vec<String> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for ev in script.events() {
        if !ev.name().is_empty() {
            *counts.entry(ev.name()).or_insert(0) += 1;
        }
    }
    rank_candidates(counts, query, limit)
}

/// Ranked, case-insensitive autocomplete candidates for `Effect` values in `script`.
#[must_use]
pub fn autocomplete_effects(script: &ScriptFile, query: &str, limit: usize) -> Vec<String> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for ev in script.events() {
        if !ev.effect().is_empty() {
            *counts.entry(ev.effect()).or_insert(0) += 1;
        }
    }
    rank_candidates(counts, query, limit)
}

/// Default fallback CFR timecodes (23.976 fps = `24000/1001`) used in frame mode when no video
/// is loaded, matching Aegisub's default dummy-video framerate.
#[must_use]
pub fn default_fallback_timecodes() -> Timecodes {
    Timecodes::from_cfr(24_000, 1_001)
        .unwrap_or_else(|_| Timecodes::from_vfr_ms(vec![0, 42]).unwrap_or_else(|_| unreachable!()))
}

/// Parses an edit-box time or frame field (mirrors Aegisub `src/timeedit_ctrl.cpp`):
/// - When `frame_mode` is `true`, parses an unsigned frame number and converts via `timecodes`
///   (or [`default_fallback_timecodes`] when no video is loaded) using `time_type`.
/// - Otherwise parses `H:MM:SS.cc` via [`AssTime::parse_ass`].
///
/// # Errors
/// Returns [`EditBoxError::InvalidTimeOrFrame`] if the input cannot be parsed.
pub fn parse_time_or_frame(
    input: &str,
    frame_mode: bool,
    time_type: TimeType,
    timecodes: Option<&Timecodes>,
) -> Result<AssTime, EditBoxError> {
    let trimmed = input.trim();
    if frame_mode {
        let fallback;
        let tc = if let Some(tc) = timecodes {
            tc
        } else {
            fallback = default_fallback_timecodes();
            &fallback
        };
        let frame: u32 = trimmed
            .parse()
            .map_err(|_| EditBoxError::InvalidTimeOrFrame(trimmed.to_owned()))?;
        let cs = tc.frame_to_time_cs(frame, time_type);
        Ok(AssTime::from_cs(cs))
    } else {
        AssTime::parse_ass(trimmed)
            .ok_or_else(|| EditBoxError::InvalidTimeOrFrame(trimmed.to_owned()))
    }
}

/// Formats an [`AssTime`] for the edit-box time or frame field (uses [`default_fallback_timecodes`]
/// in frame mode when no video is loaded).
#[must_use]
pub fn format_time_or_frame(
    time: AssTime,
    frame_mode: bool,
    time_type: TimeType,
    timecodes: Option<&Timecodes>,
) -> String {
    if frame_mode {
        let fallback;
        let tc = if let Some(tc) = timecodes {
            tc
        } else {
            fallback = default_fallback_timecodes();
            &fallback
        };
        return tc.time_cs_to_frame(time.as_cs(), time_type).to_string();
    }
    time.to_ass_string()
}

/// Computes live character-count / max-line-length / CPS metrics for the active line.
#[must_use]
pub fn active_line_metrics(event: &AssEvent, options: CpsOptions) -> LineMetrics {
    event_metrics(event, options)
}

/// Safe SWAR (8-byte parallel) byte search.
#[inline]
fn find_byte(haystack: &[u8], needle: u8) -> Option<usize> {
    let splat = u64::from_ne_bytes([needle; 8]);
    let mut offset = 0usize;
    let (chunks, rem) = haystack.as_chunks::<8>();
    for chunk in chunks {
        let word = u64::from_ne_bytes(*chunk);
        let x = word ^ splat;
        let mask = x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080;
        if mask != 0 {
            #[cfg(target_endian = "little")]
            let idx = (mask.trailing_zeros() >> 3) as usize;
            #[cfg(target_endian = "big")]
            let idx = (mask.leading_zeros() >> 3) as usize;
            return Some(offset + idx);
        }
        offset += 8;
    }
    for (j, &b) in rem.iter().enumerate() {
        if b == needle {
            return Some(offset + j);
        }
    }
    None
}

/// Safe SWAR (8-byte parallel) search for either of two bytes.
#[inline]
fn find_byte2(haystack: &[u8], a: u8, b: u8) -> Option<usize> {
    let sa = u64::from_ne_bytes([a; 8]);
    let sb = u64::from_ne_bytes([b; 8]);
    let mut offset = 0usize;
    let (chunks, rem) = haystack.as_chunks::<8>();
    for chunk in chunks {
        let word = u64::from_ne_bytes(*chunk);
        let xa = word ^ sa;
        let xb = word ^ sb;
        let ma = xa.wrapping_sub(0x0101_0101_0101_0101) & !xa & 0x8080_8080_8080_8080;
        let mb = xb.wrapping_sub(0x0101_0101_0101_0101) & !xb & 0x8080_8080_8080_8080;
        let mask = ma | mb;
        if mask != 0 {
            #[cfg(target_endian = "little")]
            let idx = (mask.trailing_zeros() >> 3) as usize;
            #[cfg(target_endian = "big")]
            let idx = (mask.leading_zeros() >> 3) as usize;
            return Some(offset + idx);
        }
        offset += 8;
    }
    for (j, &c) in rem.iter().enumerate() {
        if c == a || c == b {
            return Some(offset + j);
        }
    }
    None
}

/// Safe SWAR (8-byte parallel) reverse search for the last occurrence of either of two bytes.
#[inline]
fn rfind_byte2(haystack: &[u8], a: u8, b: u8) -> Option<usize> {
    let sa = u64::from_ne_bytes([a; 8]);
    let sb = u64::from_ne_bytes([b; 8]);
    let (rem, chunks) = haystack.as_rchunks::<8>();
    let mut end = haystack.len();
    for chunk in chunks.iter().rev() {
        end -= 8;
        let word = u64::from_ne_bytes(*chunk);
        let xa = word ^ sa;
        let xb = word ^ sb;
        let ma = xa.wrapping_sub(0x0101_0101_0101_0101) & !xa & 0x8080_8080_8080_8080;
        let mb = xb.wrapping_sub(0x0101_0101_0101_0101) & !xb & 0x8080_8080_8080_8080;
        let mask = ma | mb;
        if mask != 0 {
            #[cfg(target_endian = "little")]
            let idx = 7 - ((mask.leading_zeros() >> 3) as usize);
            #[cfg(target_endian = "big")]
            let idx = 7 - ((mask.trailing_zeros() >> 3) as usize);
            return Some(end + idx);
        }
    }
    for (j, &c) in rem.iter().enumerate().rev() {
        if c == a || c == b {
            return Some(j);
        }
    }
    None
}

/// Returns `true` when `tag` (without leading `\`) is a `VSFilterMod` `\rnd`, `\rndx`, `\rndy`,
/// or `\rndz` tag rather than an ASS `\r` style reset.
#[inline]
#[must_use]
pub fn is_vsfiltermod_rnd(tag: &[u8]) -> bool {
    if tag.len() < 3 || !tag[..3].eq_ignore_ascii_case(b"rnd") {
        return false;
    }
    match tag.get(3).copied() {
        None => true,
        Some(b'x' | b'y' | b'z' | b'X' | b'Y' | b'Z') => {
            !tag.get(4).is_some_and(u8::is_ascii_alphabetic)
        }
        Some(c) => !c.is_ascii_alphabetic(),
    }
}

/// Returns `true` when `raw` (without leading `\`, either up to tag end or extending to slice end)
/// represents an ASS `\r` style reset rather than `VSFilterMod` `\rnd*` (unless a style matching the
/// tag's remainder explicitly exists in `styles`).
#[inline]
#[must_use]
pub fn is_r_reset_tag(raw: &[u8], styles: &[AssStyle]) -> bool {
    if raw.is_empty() || raw[0] != b'r' {
        return false;
    }
    if raw.len() == 1 {
        return true;
    }
    if is_vsfiltermod_rnd(raw) {
        if styles.is_empty() {
            return false;
        }
        if let Ok(style_name) = std::str::from_utf8(&raw[1..]) {
            return styles
                .iter()
                .any(|s| s.name().eq_ignore_ascii_case(style_name));
        }
        return false;
    }
    true
}

/// Checks if any style name starts with `"nd"` (so `\rnd*` could match a literal style name).
#[inline]
fn has_nd_style(styles: &[AssStyle]) -> bool {
    styles
        .iter()
        .any(|s| s.name().len() >= 2 && s.name().as_bytes()[..2].eq_ignore_ascii_case(b"nd"))
}

/// Single-pass branchless 8-byte SWAR pre-check: returns `true` if `slice` contains any `\`
/// immediately followed by a `\r` reset or by `tag_byte` (not followed by an ASCII letter). If
/// `false`, no override block inside `slice` can possibly modify the boolean state of `tag_byte`.
#[inline]
fn has_relevant_binary_tag(slice: &[u8], tag_byte: u8, allow_rnd_reset: bool) -> bool {
    let len = slice.len();
    if len < 2 {
        return false;
    }
    let splat_bs = u64::from_ne_bytes([b'\\'; 8]);
    let splat_tag = u64::from_ne_bytes([tag_byte; 8]);
    let splat_r = u64::from_ne_bytes([b'r'; 8]);
    let scan = &slice[..len - 1];
    let (chunks, rem) = scan.as_chunks::<8>();
    let mut offset = 0usize;
    let mut prev_bs = 0u64;

    for chunk in chunks {
        let w = u64::from_ne_bytes(*chunk);
        let x_bs = w ^ splat_bs;
        let m_bs = x_bs.wrapping_sub(0x0101_0101_0101_0101) & !x_bs & 0x8080_8080_8080_8080;
        let x_tag = w ^ splat_tag;
        let m_tag = x_tag.wrapping_sub(0x0101_0101_0101_0101) & !x_tag & 0x8080_8080_8080_8080;
        let x_r = w ^ splat_r;
        let m_r = x_r.wrapping_sub(0x0101_0101_0101_0101) & !x_r & 0x8080_8080_8080_8080;
        #[cfg(target_endian = "little")]
        let mut hit = ((m_bs << 8) | prev_bs) & (m_tag | m_r);
        #[cfg(target_endian = "little")]
        {
            prev_bs = m_bs >> 56;
        }
        #[cfg(target_endian = "big")]
        let mut hit = ((m_bs >> 8) | prev_bs) & (m_tag | m_r);
        #[cfg(target_endian = "big")]
        {
            prev_bs = m_bs << 56;
        }
        if hit != 0 {
            while hit != 0 {
                #[cfg(target_endian = "little")]
                let next_idx = {
                    let i = (hit.trailing_zeros() >> 3) as usize;
                    hit &= hit - 1;
                    i
                };
                #[cfg(target_endian = "big")]
                let next_idx = {
                    let lz = hit.leading_zeros();
                    hit ^= 1u64 << (63 - lz);
                    (lz >> 3) as usize
                };
                let next_pos = offset + next_idx;
                let next = slice[next_pos];
                if (next == b'r' && (allow_rnd_reset || !is_vsfiltermod_rnd(&slice[next_pos..])))
                    || (next == tag_byte
                        && (next_pos + 1 >= len || !slice[next_pos + 1].is_ascii_alphabetic()))
                {
                    return true;
                }
            }
        }
        offset += 8;
    }
    if prev_bs != 0 {
        let next = slice[offset];
        if (next == b'r' && (allow_rnd_reset || !is_vsfiltermod_rnd(&slice[offset..])))
            || (next == tag_byte && (offset + 1 >= len || !slice[offset + 1].is_ascii_alphabetic()))
        {
            return true;
        }
    }
    for (j, &b) in rem.iter().enumerate() {
        if b == b'\\' {
            let bs = offset + j;
            let next = slice[bs + 1];
            if (next == b'r' && (allow_rnd_reset || !is_vsfiltermod_rnd(&slice[bs + 1..])))
                || (next == tag_byte && (bs + 2 >= len || !slice[bs + 2].is_ascii_alphabetic()))
            {
                return true;
            }
        }
    }
    false
}

/// Planned edit at a single boundary (either modifying an existing `{...}` block or inserting
/// a new `{...}` block at a byte position).
#[derive(Clone, Copy)]
enum BoundaryEdit {
    /// No change at this boundary.
    None { pos: usize },
    /// Insert `{\<tag><val>}` at `pos`.
    Insert { pos: usize, val: u8 },
    /// Replace/append `\<tag><val>` inside existing block `open..=close`, or remove all
    /// occurrences of `\<tag>` (and `{}` if empty) when `val` is `None`.
    ModifyBlock {
        open: usize,
        close: usize,
        val: Option<u8>,
    },
}

impl BoundaryEdit {
    const fn span_start(self) -> usize {
        match self {
            Self::None { pos } | Self::Insert { pos, .. } => pos,
            Self::ModifyBlock { open, .. } => open,
        }
    }

    const fn span_end(self) -> usize {
        match self {
            Self::None { pos } | Self::Insert { pos, .. } => pos,
            Self::ModifyBlock { close, .. } => close + 1,
        }
    }
}

#[inline]
fn parse_ass_bold_checked(mut bytes: &[u8]) -> Option<bool> {
    while let Some(&first) = bytes.first() {
        if first.is_ascii_whitespace() {
            bytes = &bytes[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = bytes.last() {
        if last.is_ascii_whitespace() {
            bytes = &bytes[..bytes.len() - 1];
        } else {
            break;
        }
    }
    if bytes == b"0" {
        return Some(false);
    }
    if bytes == b"1" || bytes == b"-1" {
        return Some(true);
    }
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|s| s.parse::<i32>().ok())
        .map(ass_bold_is_on)
}

#[inline]
fn parse_binary_tag_value(tag_byte: u8, bytes: &[u8]) -> Option<bool> {
    if tag_byte == b'b' {
        parse_ass_bold_checked(bytes)
    } else {
        parse_ascii_i32_nonzero_checked(bytes)
    }
}

/// Parses an ASCII `i32` (optional leading/trailing spaces and optional sign) from a byte slice
/// without allocating. Returns `None` if empty, non-numeric, or out of `i32` range.
#[inline]
fn parse_ascii_i32_nonzero_checked(mut bytes: &[u8]) -> Option<bool> {
    while let Some(&first) = bytes.first() {
        if first.is_ascii_whitespace() {
            bytes = &bytes[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = bytes.last() {
        if last.is_ascii_whitespace() {
            bytes = &bytes[..bytes.len() - 1];
        } else {
            break;
        }
    }
    if bytes.is_empty() {
        return None;
    }
    let raw = bytes;
    if bytes[0] == b'-' || bytes[0] == b'+' {
        bytes = &bytes[1..];
        if bytes.is_empty() {
            return None;
        }
    }
    if bytes.len() > 9 {
        return std::str::from_utf8(raw)
            .ok()
            .and_then(|s| s.parse::<i32>().ok())
            .map(|v| v != 0);
    }
    let mut nonzero = false;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        if b != b'0' {
            nonzero = true;
        }
    }
    Some(nonzero)
}

/// Applies only `\r` (and optionally `\<tag_byte>`) from a single override block to a boolean flag
/// while tracking `cur_base_flag` (the style's flag after the latest `\r` / `\rStyleName`).
/// Zero allocations, single pass over `block`.
#[inline]
#[allow(clippy::too_many_arguments)]
fn apply_block_binary_flag(
    block: &str,
    tag_byte: u8,
    base_flag: bool,
    styles: &[AssStyle],
    base_flag_of: fn(&AssStyle) -> bool,
    cur_base_flag: &mut bool,
    flag: &mut bool,
    ignore_target_tag: bool,
) {
    apply_block_binary_flag_depth(
        block,
        tag_byte,
        base_flag,
        styles,
        base_flag_of,
        cur_base_flag,
        flag,
        ignore_target_tag,
        0,
    );
}

#[allow(clippy::too_many_arguments)]
fn apply_block_binary_flag_depth(
    block: &str,
    tag_byte: u8,
    base_flag: bool,
    styles: &[AssStyle],
    base_flag_of: fn(&AssStyle) -> bool,
    cur_base_flag: &mut bool,
    flag: &mut bool,
    ignore_target_tag: bool,
    depth: u8,
) {
    let bytes = block.as_bytes();
    if !has_relevant_binary_tag(bytes, tag_byte, has_nd_style(styles)) {
        return;
    }
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        if bytes[i] != b'\\' {
            if let Some(rel) = find_byte(&bytes[i..], b'\\') {
                i += rel;
            } else {
                break;
            }
        }
        let tag_start = i + 1;
        if tag_start >= len {
            break;
        }
        let first = bytes[tag_start];
        let j = find_tag_end(bytes, tag_start);
        if !ignore_target_tag && first == tag_byte {
            let rest = bytes[tag_start + 1..j].trim_ascii_start();
            if rest.is_empty() {
                *flag = *cur_base_flag;
            } else if matches!(rest[0], b'0'..=b'9' | b'-' | b'+')
                && let Some(on) = parse_binary_tag_value(tag_byte, rest)
            {
                *flag = on;
            }
        } else if first == b't'
            && depth < 16
            && let Some(inner_tags) = extract_t_inner_tags(&block[tag_start + 1..j])
        {
            // `\t(...)` tags are never stripped by top-level `write_block_with_tag_with_styles`,
            // so evaluate `inner_tags` even when `ignore_target_tag` is set.
            apply_block_binary_flag_depth(
                inner_tags,
                tag_byte,
                base_flag,
                styles,
                base_flag_of,
                cur_base_flag,
                flag,
                false,
                depth + 1,
            );
        } else if is_r_reset_tag(&bytes[tag_start..j], styles) {
            let rest = &block[tag_start + 1..j];
            let reset_val = if rest.is_empty() {
                base_flag
            } else {
                styles
                    .iter()
                    .find(|s| s.name().eq_ignore_ascii_case(rest))
                    .map_or(base_flag, base_flag_of)
            };
            *cur_base_flag = reset_val;
            *flag = reset_val;
        }
        i = j;
    }
}

/// Simultaneously computes `flag_with` (applying `\<tag_byte>` and `\r`) and `flag_without`
/// (applying only `\r`) across a single override block in one pass, tracking `cur_base_flag`.
#[inline]
#[allow(clippy::too_many_arguments)]
fn apply_block_binary_dual(
    block: &str,
    tag_byte: u8,
    base_flag: bool,
    styles: &[AssStyle],
    base_flag_of: fn(&AssStyle) -> bool,
    cur_base_flag: &mut bool,
    flag_with: &mut bool,
    flag_without: &mut bool,
) {
    let bytes = block.as_bytes();
    if !has_relevant_binary_tag(bytes, tag_byte, has_nd_style(styles)) {
        return;
    }
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        if bytes[i] != b'\\' {
            if let Some(rel) = find_byte(&bytes[i..], b'\\') {
                i += rel;
            } else {
                break;
            }
        }
        let tag_start = i + 1;
        if tag_start >= len {
            break;
        }
        let first = bytes[tag_start];
        let j = find_tag_end(bytes, tag_start);
        if first == tag_byte {
            let rest = bytes[tag_start + 1..j].trim_ascii_start();
            if rest.is_empty() {
                *flag_with = *cur_base_flag;
            } else if matches!(rest[0], b'0'..=b'9' | b'-' | b'+')
                && let Some(on) = parse_binary_tag_value(tag_byte, rest)
            {
                *flag_with = on;
            }
        } else if first == b't'
            && let Some(inner_tags) = extract_t_inner_tags(&block[tag_start + 1..j])
        {
            // `\t(...)` remains intact when top-level `\<tag>` is stripped, so its effect
            // applies to both `flag_with` and `flag_without`.
            let mut base_wo = *cur_base_flag;
            apply_block_binary_flag_depth(
                inner_tags,
                tag_byte,
                base_flag,
                styles,
                base_flag_of,
                cur_base_flag,
                flag_with,
                false,
                1,
            );
            apply_block_binary_flag_depth(
                inner_tags,
                tag_byte,
                base_flag,
                styles,
                base_flag_of,
                &mut base_wo,
                flag_without,
                false,
                1,
            );
        } else if is_r_reset_tag(&bytes[tag_start..j], styles) {
            let rest = &block[tag_start + 1..j];
            let reset_val = if rest.is_empty() {
                base_flag
            } else {
                styles
                    .iter()
                    .find(|s| s.name().eq_ignore_ascii_case(rest))
                    .map_or(base_flag, base_flag_of)
            };
            *cur_base_flag = reset_val;
            *flag_with = reset_val;
            *flag_without = reset_val;
        }
        i = j;
    }
}

#[cold]
#[inline(never)]
fn toggle_binary_tag_extradata_cold(
    text: &str,
    sel: TextSelection,
    tag_byte: u8,
    active_style_name: &str,
    styles: &[AssStyle],
    base_flag_of: fn(&AssStyle) -> bool,
) -> TextEditResult {
    let prefix_len = ass_core::extradata::event_extradata_prefix_len(text);
    if prefix_len == 0 {
        return toggle_binary_tag_body(
            text,
            sel,
            tag_byte,
            active_style_name,
            styles,
            base_flag_of,
        );
    }
    let (prefix, body) = text.split_at(prefix_len);
    let body_sel = TextSelection::clamped(
        sel.start.saturating_sub(prefix_len),
        sel.end.saturating_sub(prefix_len),
        body,
    );
    let mut res = toggle_binary_tag_body(
        body,
        body_sel,
        tag_byte,
        active_style_name,
        styles,
        base_flag_of,
    );
    let mut full = String::with_capacity(prefix_len + res.text.len());
    full.push_str(prefix);
    full.push_str(&res.text);
    res.text = full;
    res.selection = TextSelection::clamped(
        res.selection.start + prefix_len,
        res.selection.end + prefix_len,
        &res.text,
    );
    res
}

fn toggle_binary_tag(
    text: &str,
    sel: TextSelection,
    tag_byte: u8,
    active_style_name: &str,
    styles: &[AssStyle],
    base_flag_of: fn(&AssStyle) -> bool,
) -> TextEditResult {
    if text.as_bytes().starts_with(b"{=") {
        return toggle_binary_tag_extradata_cold(
            text,
            sel,
            tag_byte,
            active_style_name,
            styles,
            base_flag_of,
        );
    }
    toggle_binary_tag_body(text, sel, tag_byte, active_style_name, styles, base_flag_of)
}

#[inline]
#[allow(clippy::too_many_lines)]
fn toggle_binary_tag_body(
    text: &str,
    sel: TextSelection,
    tag_byte: u8,
    active_style_name: &str,
    styles: &[AssStyle],
    base_flag_of: fn(&AssStyle) -> bool,
) -> TextEditResult {
    let bytes = text.as_bytes();
    let base_flag = styles
        .iter()
        .find(|s| s.name().eq_ignore_ascii_case(active_style_name))
        .is_some_and(base_flag_of);

    let start_block = find_enclosing_or_adjacent_block(bytes, sel.start);
    let eff_pos = start_block.map_or(sel.start, |(_, close_idx)| close_idx + 1);

    // Single pass from 0..eff_pos to compute `currently_on`, `state_without_start`, and `cur_base_flag`.
    // Fast SWAR pre-check skips all block parsing when no `\<tag_byte>` or `\r` exists.
    let mut currently_on = base_flag;
    let mut state_without_start = base_flag;
    let mut cur_base_flag = base_flag;
    if has_relevant_binary_tag(&bytes[..eff_pos], tag_byte, has_nd_style(styles)) {
        let mut flag = base_flag;
        let mut pos = 0usize;
        let mut handled_start_block = false;

        while pos < eff_pos {
            let Some(rel_open) = find_byte(&bytes[pos..eff_pos], b'{') else {
                break;
            };
            let open_idx = pos + rel_open;
            let block_start = open_idx + 1;
            let Some(rel_close) = find_byte(&bytes[block_start..], b'}') else {
                break;
            };
            let block_end = block_start + rel_close;
            if start_block == Some((open_idx, block_end)) {
                let mut flag_with = flag;
                let mut flag_without = flag;
                apply_block_binary_dual(
                    &text[block_start..block_end],
                    tag_byte,
                    base_flag,
                    styles,
                    base_flag_of,
                    &mut cur_base_flag,
                    &mut flag_with,
                    &mut flag_without,
                );
                currently_on = flag_with;
                state_without_start = flag_without;
                handled_start_block = true;
                break;
            }
            let scan_end = eff_pos.min(block_end);
            apply_block_binary_flag(
                &text[block_start..scan_end],
                tag_byte,
                base_flag,
                styles,
                base_flag_of,
                &mut cur_base_flag,
                &mut flag,
                false,
            );
            pos = block_end + 1;
        }
        if !handled_start_block {
            currently_on = flag;
            state_without_start = flag;
        }
    }

    let target_on = !currently_on;
    let start_edit = if let Some((s_open, s_close)) = start_block {
        if state_without_start == target_on {
            BoundaryEdit::ModifyBlock {
                open: s_open,
                close: s_close,
                val: None,
            }
        } else {
            BoundaryEdit::ModifyBlock {
                open: s_open,
                close: s_close,
                val: Some(if target_on { b'1' } else { b'0' }),
            }
        }
    } else {
        BoundaryEdit::Insert {
            pos: sel.start,
            val: if target_on { b'1' } else { b'0' },
        }
    };

    // Fast path / early exit: collapsed caret does not need to scan past `eff_pos`.
    if sel.is_empty() {
        let mut out = String::with_capacity(text.len() + 6);
        let span_start = start_edit.span_start();
        let span_end = start_edit.span_end();
        out.push_str(&text[..span_start]);
        emit_boundary_edit(&mut out, text, tag_byte, start_edit, styles);
        let emitted_end = out.len();
        out.push_str(&text[span_end..]);
        let new_start = adjust_offset_after_span(sel.start, span_start, span_end, emitted_end);
        let selection = TextSelection::clamped(new_start, new_start, &out);
        return TextEditResult {
            text: out,
            selection,
        };
    }

    // Non-empty selection: resolve end block and continue from `eff_pos`.
    let mut end_block = find_enclosing_or_adjacent_block(bytes, sel.end);
    if end_block.is_none()
        && sel.end < bytes.len()
        && bytes[sel.end] == b'{'
        && let Some(rel_close) = find_byte(&bytes[sel.end + 1..], b'}')
    {
        end_block = Some((sel.end, sel.end + 1 + rel_close));
    }

    let mut after_sel_pos = sel.end;
    if after_sel_pos < bytes.len()
        && bytes[after_sel_pos] == b'{'
        && let Some(rel_close) = find_byte(&bytes[after_sel_pos + 1..], b'}')
    {
        after_sel_pos += rel_close + 2;
    }

    let end_span_start = end_block.map_or(sel.end, |(e_open, _)| e_open);
    if eff_pos > end_span_start {
        // Degenerate case: selection is strictly inside a single `{...}` block.
        let mut out = String::with_capacity(text.len() + 6);
        let span_start = start_edit.span_start();
        let span_end = start_edit.span_end();
        out.push_str(&text[..span_start]);
        emit_boundary_edit(&mut out, text, tag_byte, start_edit, styles);
        let emitted_end = out.len();
        out.push_str(&text[span_end..]);
        let new_start = adjust_offset_after_span(sel.start, span_start, span_end, emitted_end);
        let new_end = adjust_offset_after_span(sel.end, span_start, span_end, emitted_end);
        let selection = TextSelection::clamped(new_start, new_end, &out);
        return TextEditResult {
            text: out,
            selection,
        };
    }

    let end_scan_limit = end_block.map_or(after_sel_pos, |(_, c)| (c + 1).max(after_sel_pos));
    let mut orig_flag = currently_on;
    let mut orig_base = cur_base_flag;
    let mut state_without_end = target_on;

    if eff_pos < end_scan_limit
        && has_relevant_binary_tag(
            &bytes[eff_pos..end_scan_limit],
            tag_byte,
            has_nd_style(styles),
        )
    {
        let mut post_flag = target_on;
        let mut post_base = cur_base_flag;
        let mut handled_end_block = false;
        let mut scan_pos = eff_pos;

        while scan_pos < end_scan_limit {
            let Some(rel_open) = find_byte(&bytes[scan_pos..end_scan_limit], b'{') else {
                break;
            };
            let open_idx = scan_pos + rel_open;
            let block_start = open_idx + 1;
            let Some(rel_close) = find_byte(&bytes[block_start..], b'}') else {
                break;
            };
            let block_end = block_start + rel_close;

            if end_block == Some((open_idx, block_end)) {
                if block_start < after_sel_pos {
                    let orig_end = after_sel_pos.min(block_end);
                    apply_block_binary_flag(
                        &text[block_start..orig_end],
                        tag_byte,
                        base_flag,
                        styles,
                        base_flag_of,
                        &mut orig_base,
                        &mut orig_flag,
                        false,
                    );
                }
                state_without_end = post_flag;
                let mut end_base = post_base;
                apply_block_binary_flag(
                    &text[block_start..block_end],
                    tag_byte,
                    base_flag,
                    styles,
                    base_flag_of,
                    &mut end_base,
                    &mut state_without_end,
                    true,
                );
                handled_end_block = true;
                break;
            }

            if block_start < after_sel_pos {
                let orig_end = after_sel_pos.min(block_end);
                apply_block_binary_flag(
                    &text[block_start..orig_end],
                    tag_byte,
                    base_flag,
                    styles,
                    base_flag_of,
                    &mut orig_base,
                    &mut orig_flag,
                    false,
                );
            }
            if block_start < end_span_start {
                let post_end = end_span_start.min(block_end);
                apply_block_binary_flag(
                    &text[block_start..post_end],
                    tag_byte,
                    base_flag,
                    styles,
                    base_flag_of,
                    &mut post_base,
                    &mut post_flag,
                    false,
                );
            }
            scan_pos = block_end + 1;
        }
        if !handled_end_block {
            state_without_end = post_flag;
        }
    }

    let restore_on = orig_flag;
    let end_edit = if let Some((e_open, e_close)) = end_block {
        if state_without_end == restore_on {
            BoundaryEdit::ModifyBlock {
                open: e_open,
                close: e_close,
                val: None,
            }
        } else {
            BoundaryEdit::ModifyBlock {
                open: e_open,
                close: e_close,
                val: Some(if restore_on { b'1' } else { b'0' }),
            }
        }
    } else if state_without_end == restore_on {
        BoundaryEdit::None { pos: sel.end }
    } else {
        BoundaryEdit::Insert {
            pos: sel.end,
            val: if restore_on { b'1' } else { b'0' },
        }
    };

    // Build final string in a single allocation.
    let s_span_start = start_edit.span_start();
    let s_span_end = start_edit.span_end();
    let e_span_start = end_edit.span_start();
    let e_span_end = end_edit.span_end();

    let mut out = String::with_capacity(text.len() + 12);
    out.push_str(&text[..s_span_start]);
    emit_boundary_edit(&mut out, text, tag_byte, start_edit, styles);
    let s_emitted_end = out.len();
    let delta_start = s_emitted_end.cast_signed() - s_span_end.cast_signed();
    out.push_str(&text[s_span_end..e_span_start]);
    let e_shifted_start = out.len();
    let e_shifted_end = e_span_end.saturating_add_signed(delta_start);
    emit_boundary_edit(&mut out, text, tag_byte, end_edit, styles);
    let e_emitted_end = out.len();
    out.push_str(&text[e_span_end..]);

    let new_start = adjust_offset_after_span(sel.start, s_span_start, s_span_end, s_emitted_end);
    let end_after_start =
        adjust_offset_after_span(sel.end, s_span_start, s_span_end, s_emitted_end);
    // Keep `sel.end` positioned before `end_edit` when `sel.end` lay at/before `e_span_start`
    // (preserving selected text when wrapping/unwrapping), while properly clamping/shifting if
    // `sel.end` was inside or after `end_edit`.
    let new_end = if end_after_start > e_shifted_start {
        adjust_offset_after_span(
            end_after_start,
            e_shifted_start,
            e_shifted_end,
            e_emitted_end,
        )
    } else {
        end_after_start
    };
    let selection = TextSelection::clamped(new_start, new_end, &out);
    TextEditResult {
        text: out,
        selection,
    }
}

#[inline]
fn emit_boundary_edit(
    out: &mut String,
    text: &str,
    tag_byte: u8,
    edit: BoundaryEdit,
    styles: &[AssStyle],
) {
    match edit {
        BoundaryEdit::None { .. } => {}
        BoundaryEdit::Insert { val, .. } => {
            let buf = [b'{', b'\\', tag_byte, val, b'}'];
            if let Ok(s) = std::str::from_utf8(&buf) {
                out.push_str(s);
            }
        }
        BoundaryEdit::ModifyBlock { open, close, val } => {
            let block = &text[open + 1..close];
            let tag_buf = [tag_byte];
            // Infallible: `tag_byte` is always ASCII (`b`, `i`, `u`, `s`) and `val` is `0`/`1`.
            let tag_name = std::str::from_utf8(&tag_buf).unwrap_or("b");
            let val_buf = [val.unwrap_or(b'0')];
            let val_str = val.map(|_| std::str::from_utf8(&val_buf).unwrap_or("0"));
            let before_len = out.len();
            out.push('{');
            let body_start = out.len();
            write_block_with_tag_with_styles(out, block, tag_name, val_str, styles);
            if out.len() == body_start {
                // Block became empty after stripping the tag -> drop `{}` too.
                out.truncate(before_len);
            } else {
                out.push('}');
            }
        }
    }
}

/// Writes `block` (contents between `{` and `}`) into `out` in a single pass, replacing the first
/// occurrence of `clean_name` with `\<clean_name><value>` (or appending it if absent) and skipping
/// any duplicates. When `value` is `None`, strips all occurrences of `clean_name`.
fn write_block_with_tag_with_styles(
    out: &mut String,
    block: &str,
    clean_name: &str,
    value: Option<&str>,
    styles: &[AssStyle],
) {
    let bytes = block.as_bytes();
    let target = clean_name.as_bytes();
    let takes_text = target == b"fn" || target == b"r";
    let len = bytes.len();
    // Preserve any tags appearing before the last `\r...` reset in the same block (unless editing
    // `\r` itself or line-global `\an`).
    let mut scan_start = 0usize;
    if target != b"r" && target != b"an" && find_byte(bytes, b'r').is_some() {
        let mut k = 0usize;
        while k < len {
            if bytes[k] != b'\\' {
                if let Some(rel) = find_byte(&bytes[k..], b'\\') {
                    k += rel;
                } else {
                    break;
                }
            }
            let m = find_tag_end(bytes, k + 1);
            if is_r_reset_tag(&bytes[k + 1..m], styles) {
                scan_start = m;
            }
            k = m;
        }
    }
    let mut i = scan_start;
    let mut copy_from = 0usize;
    let mut written = false;

    while i < len {
        if bytes[i] != b'\\' {
            if let Some(rel) = find_byte(&bytes[i..], b'\\') {
                i += rel;
            } else {
                break;
            }
        }
        let start = i;
        let j = find_tag_end(bytes, i + 1);
        let raw = &bytes[start + 1..j];
        let is_exact = raw.starts_with(target) && {
            let rest = &raw[target.len()..];
            (takes_text && (target != b"r" || is_r_reset_tag(raw, styles)))
                || rest.is_empty()
                || !rest[0].is_ascii_alphabetic()
        };
        let is_color_alias = target == b"1c"
            && raw.starts_with(b"c")
            && (raw.len() == 1 || !raw[1].is_ascii_alphabetic());
        let is_match = is_exact || is_color_alias;
        if is_match {
            if copy_from < start {
                out.push_str(&block[copy_from..start]);
            }
            if !written && let Some(val) = value {
                out.push('\\');
                out.push_str(clean_name);
                out.push_str(val);
                written = true;
            }
            copy_from = j;
        }
        i = j;
    }

    if copy_from < len {
        out.push_str(&block[copy_from..len]);
    }
    if !written && let Some(val) = value {
        out.push('\\');
        out.push_str(clean_name);
        out.push_str(val);
    }
}

#[inline]
fn replace_selection(text: &str, selection: TextSelection, insert: &str) -> TextEditResult {
    let sel = if text.as_bytes().starts_with(b"{=") {
        let plen = extradata_prefix_len_cold(text);
        TextSelection::clamped(selection.start.max(plen), selection.end.max(plen), text)
    } else {
        TextSelection::clamped(selection.start, selection.end, text)
    };
    let mut out = String::with_capacity(text.len() - (sel.end - sel.start) + insert.len());
    out.push_str(&text[..sel.start]);
    out.push_str(insert);
    out.push_str(&text[sel.end..]);
    let caret = sel.start + insert.len();
    TextEditResult {
        text: out,
        selection: TextSelection::caret(caret),
    }
}

/// Core Aegisub tag insertion/merging helper. Returns `(new_text, span_start, span_end, emitted_end)`.
fn insert_or_merge_tag_at_with_styles(
    text: &str,
    pos: usize,
    clean_name: &str,
    value: &str,
    styles: &[AssStyle],
) -> (String, usize, usize, usize) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let pos = pos.min(len);

    // Check if `pos` is inside an existing `{...}` block, or immediately after `}`.
    let block_bounds = find_enclosing_or_adjacent_block(bytes, pos);

    if let Some((open_idx, close_idx)) = block_bounds {
        let mut out = String::with_capacity(text.len() + 1 + clean_name.len() + value.len());
        out.push_str(&text[..=open_idx]);
        write_block_with_tag_with_styles(
            &mut out,
            &text[open_idx + 1..close_idx],
            clean_name,
            Some(value),
            styles,
        );
        out.push('}');
        let emitted_end = out.len();
        out.push_str(&text[close_idx + 1..]);
        return (out, open_idx, close_idx + 1, emitted_end);
    }

    // Insert a brand-new `{\clean_name<value>}` at `pos`.
    let mut out = String::with_capacity(text.len() + 3 + clean_name.len() + value.len());
    out.push_str(&text[..pos]);
    out.push('{');
    out.push('\\');
    out.push_str(clean_name);
    out.push_str(value);
    out.push('}');
    let emitted_end = out.len();
    out.push_str(&text[pos..]);
    (out, pos, pos, emitted_end)
}

#[inline]
fn find_enclosing_or_adjacent_block(bytes: &[u8], pos: usize) -> Option<(usize, usize)> {
    // Case 1: immediately after `}` (e.g. `{\an8}|Hello`)
    if pos > 0 && bytes[pos - 1] == b'}' {
        if let Some(i) = rfind_byte2(&bytes[..pos - 1], b'{', b'}')
            && bytes[i] == b'{'
        {
            return Some((i, pos - 1));
        }
        return None;
    }
    // Case 2: strictly inside `{...}` — single backwards SWAR scan stops at first `{` or `}`.
    if let Some(i) = rfind_byte2(&bytes[..pos], b'{', b'}')
        && bytes[i] == b'{'
    {
        let rel_close = find_byte(&bytes[pos..], b'}')?;
        return Some((i, pos + rel_close));
    }
    // Case 3: immediately before `{` (e.g. `|{\an8}Hello`)
    if pos < bytes.len()
        && bytes[pos] == b'{'
        && let Some(rel_close) = find_byte(&bytes[pos + 1..], b'}')
    {
        return Some((pos, pos + 1 + rel_close));
    }
    None
}

fn rank_candidates(counts: HashMap<&str, usize>, query: &str, limit: usize) -> Vec<String> {
    let q_lower = query.to_lowercase();
    let mut scored: Vec<(u8, usize, &str)> = Vec::new();
    for (name, freq) in counts {
        if q_lower.is_empty() {
            scored.push((0, freq, name));
            continue;
        }
        let n_lower = name.to_lowercase();
        if n_lower == q_lower {
            scored.push((0, freq, name));
        } else if n_lower.starts_with(&q_lower) {
            scored.push((1, freq, name));
        } else if n_lower.contains(&q_lower) {
            scored.push((2, freq, name));
        }
    }
    scored.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(b.2))
    });
    scored
        .into_iter()
        .take(limit)
        .map(|(_, _, s)| s.to_owned())
        .collect()
}

#[inline]
fn snap_char_boundary(s: &str, mut idx: usize) -> usize {
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bold_style() -> AssStyle {
        let raw = "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: BoldDef,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,-1,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n";
        ass_core::parse_ass(raw)
            .value
            .styles()
            .next()
            .expect("style")
            .clone()
    }

    #[test]
    fn toggle_bold_respects_style_and_merges_existing_override_block() {
        let st = bold_style();
        // Style is already bold -> toggling bold writes \b0!
        let r1 = toggle_bold(
            r"{\an8}Hello",
            TextSelection::caret(6),
            "BoldDef",
            std::slice::from_ref(&st),
        );
        assert_eq!(r1.text, r"{\an8\b0}Hello");

        // Selection wrap toggles bold off over "Hello" and restores \b1 after
        let r2 = toggle_bold(
            "Hello world",
            TextSelection { start: 0, end: 5 },
            "BoldDef",
            std::slice::from_ref(&st),
        );
        assert_eq!(r2.text, r"{\b0}Hello{\b1} world");

        // Color & alignment
        let r3 = set_color(&r2.text, TextSelection::caret(0), 1, 0x11, 0x22, 0x33).expect("c");
        assert!(r3.text.starts_with(r"{\b0\1c&H332211&}"));
        let r4 = set_alignment(&r3.text, TextSelection::caret(0), 8).expect("an");
        assert!(r4.text.contains(r"\an8"));
    }

    #[test]
    fn resolves_named_r_style_reset_against_full_style_table() {
        let raw = "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Plain,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\nStyle: Strong,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,-1,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n";
        let styles: Vec<AssStyle> = ass_core::parse_ass(raw).value.styles().cloned().collect();
        let line = r"Hello {\rStrong}BoldWord{\r}PlainAgain";
        let pos_in_strong = line.find("BoldWord").expect("pos");
        assert!(effective_state_at(line, "Plain", &styles, pos_in_strong).bold);
        let toggled = toggle_bold(line, TextSelection::caret(pos_in_strong), "Plain", &styles);
        assert!(toggled.text.contains(r"{\rStrong\b0}BoldWord"));
        let pos_after_reset = line.find("PlainAgain").expect("pos2");
        assert!(!effective_state_at(line, "Plain", &styles, pos_after_reset).bold);
    }

    #[test]
    fn escapes_autocomplete_and_time_frame_parsing() {
        let r = insert_hard_newline("Hello world", TextSelection { start: 5, end: 6 });
        assert_eq!(r.text, r"Hello\Nworld");
        let r2 = insert_hard_space(&r.text, r.selection);
        assert_eq!(r2.text, r"Hello\N\hworld");

        let tc = Timecodes::from_cfr(24_000, 1001).expect("cfr");
        let t = parse_time_or_frame("24", true, TimeType::Start, Some(&tc)).expect("frame 24");
        assert_eq!(t.as_cs(), 98);
        assert_eq!(
            format_time_or_frame(t, true, TimeType::Start, Some(&tc)),
            "24"
        );

        let script = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,Sakura,0,0,0,karaoke,Hi\nDialogue: 0,0:00:02.00,0:00:03.00,Default,Satoshi,0,0,0,,Yo\n",
        )
        .value;
        let actors = autocomplete_actors(&script, "sa", 10);
        assert_eq!(actors, vec!["Sakura", "Satoshi"]);

        // Frame mode without video uses default 24000/1001 fallback timecodes.
        let t_fb = parse_time_or_frame("24", true, TimeType::Start, None).expect("fallback frame");
        assert_eq!(t_fb.as_cs(), 98);
        assert_eq!(
            format_time_or_frame(t_fb, true, TimeType::Start, None),
            "24"
        );
    }

    #[test]
    fn toggle_tags_undo_on_second_press_and_never_duplicate() {
        // B twice at caret -> text unchanged.
        let r1 = toggle_bold("Hello", TextSelection::caret(0), "Default", &[]);
        assert_eq!(r1.text, r"{\b1}Hello");
        let r2 = toggle_bold(&r1.text, r1.selection, "Default", &[]);
        assert_eq!(r2.text, "Hello");

        // B on a selection twice -> text unchanged.
        let s1 = toggle_bold(
            "Hello world",
            TextSelection { start: 0, end: 5 },
            "Default",
            &[],
        );
        assert_eq!(s1.text, r"{\b1}Hello{\b0} world");
        let s2 = toggle_bold(&s1.text, s1.selection, "Default", &[]);
        assert_eq!(s2.text, "Hello world");

        // B inside {\an8} -> {\an8\b1}, then B again -> {\an8}.
        let a1 = toggle_bold(r"{\an8}Hello", TextSelection::caret(3), "Default", &[]);
        assert_eq!(a1.text, r"{\an8\b1}Hello");
        let a2 = toggle_bold(&a1.text, a1.selection, "Default", &[]);
        assert_eq!(a2.text, r"{\an8}Hello");

        // fn / colour twice -> single tag (never duplicated).
        let f1 = set_font_name("Hello", TextSelection::caret(0), "Arial");
        assert_eq!(f1.text, r"{\fnArial}Hello");
        let f2 = set_font_name(&f1.text, f1.selection, "Arial");
        assert_eq!(f2.text, r"{\fnArial}Hello");

        let c1 = set_color("Hello", TextSelection::caret(0), 1, 0xFF, 0xFF, 0xFF).expect("c1");
        assert_eq!(c1.text, r"{\1c&HFFFFFF&}Hello");
        let c2 = set_color(&c1.text, c1.selection, 1, 0xFF, 0xFF, 0xFF).expect("c2");
        assert_eq!(c2.text, r"{\1c&HFFFFFF&}Hello");
    }

    #[test]
    fn utf8_boundaries_bare_resets_r_order_leading_block_and_color_alias() {
        // Non-char-boundary byte_pos inside Vietnamese override must not panic.
        let vi = r"{\fnTiếng Việt\b1}Chào";
        for b in 0..=vi.len() {
            let _ = effective_state_at(vi, "Default", &[], b);
        }
        // set_alignment inside a Vietnamese block must keep selection on a UTF-8 char boundary.
        let al = set_alignment(r"{\fnTế}Hi", TextSelection::caret(2), 8).expect("an8");
        assert!(al.text.is_char_boundary(al.selection.start));
        assert!(al.text.is_char_boundary(al.selection.end));

        // Caret at 0 before `{\an8}` or `{\b1}` merges into the leading block.
        let b0 = toggle_bold(r"{\an8}Hello", TextSelection::caret(0), "Default", &[]);
        assert_eq!(b0.text, r"{\an8\b1}Hello");
        let b1 = toggle_bold(r"{\b1}Hello", TextSelection::caret(0), "Default", &[]);
        assert_eq!(b1.text, "Hello");

        // Bare `\b` resets bold to style default.
        let st = effective_state_at(r"{\b1}foo{\b}bar", "Default", &[], 12);
        assert!(!st.bold);

        // Toggling after `\r` in the same block appends after `\r` instead of replacing before `\r`.
        let after_r = toggle_bold(r"{\b1\r}Hello", TextSelection::caret(7), "Default", &[]);
        assert_eq!(after_r.text, r"{\b1\r\b1}Hello");

        // Setting primary colour replaces shorthand `\c` alias.
        let col = set_color(
            r"{\c&H0000FF&}Hello",
            TextSelection::caret(12),
            1,
            0x11,
            0x22,
            0x33,
        )
        .expect("color");
        assert_eq!(col.text, r"{\1c&H332211&}Hello");
    }

    #[test]
    fn regression_set_color_respects_r_reset_in_same_block() {
        // Color tag before `\r` must be preserved; new `\1c` must be appended after `\r`.
        let res = set_color(
            r"{\c&H0000FF&\r}Hello",
            TextSelection::caret(15),
            1,
            0x11,
            0x22,
            0x33,
        )
        .expect("color after \\r");
        assert_eq!(res.text, r"{\c&H0000FF&\r\1c&H332211&}Hello");
    }

    #[test]
    fn regression_toggle_bold_non_empty_selection_preserves_utf8_boundaries() {
        // Selection starting inside a UTF-8 override block must return valid char boundaries.
        let line = r"{\fnTiếng}Hello";
        let res = toggle_bold(
            line,
            TextSelection {
                start: 4,
                end: line.len(),
            },
            "Default",
            &[],
        );
        assert!(res.text.is_char_boundary(res.selection.start));
        assert!(res.text.is_char_boundary(res.selection.end));
        assert!(res.selection.start <= res.selection.end);
    }

    #[test]
    fn regression_bare_fs_and_color_resets_and_font_size_formatting() {
        let st = bold_style();
        let line = r"{\fs72\1c&H0000FF&\2c&H112233&}A{\fs\1c\2c}B";
        let pos_b = line.find('B').expect("B");
        let state = effective_state_at(line, "BoldDef", std::slice::from_ref(&st), pos_b);
        assert!((state.font_size - 48.0).abs() < 1e-6);
        assert_eq!(state.primary_color, "&H00FFFFFF");
        assert_eq!(state.secondary_color, "&H000000FF");

        // Bare `\b` after `\rStrong` resets to Strong's bold=true, not Plain's bold=false.
        let raw = "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Plain,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\nStyle: Strong,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,-1,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n";
        let styles: Vec<AssStyle> = ass_core::parse_ass(raw).value.styles().cloned().collect();
        let reset_line = r"{\rStrong\b0}A{\b}B";
        let state2 = effective_state_at(reset_line, "Plain", &styles, reset_line.len());
        assert!(state2.bold);

        // set_font_size trims trailing fractional zero and clamps negative/NaN.
        assert_eq!(
            set_font_size("Hi", TextSelection::caret(0), 12.5).text,
            r"{\fs12.5}Hi"
        );
        assert_eq!(
            set_font_size("Hi", TextSelection::caret(0), f64::NAN).text,
            r"{\fs0}Hi"
        );
    }

    #[test]
    fn swar_helpers_match_scalar_reference_across_all_alignments() {
        fn scalar_has_relevant(slice: &[u8], tag_byte: u8) -> bool {
            let len = slice.len();
            for i in 0..len.saturating_sub(1) {
                if slice[i] == b'\\' {
                    let next = slice[i + 1];
                    if (next == b'r' && !is_vsfiltermod_rnd(&slice[i + 1..]))
                        || (next == tag_byte
                            && (i + 2 >= len || !slice[i + 2].is_ascii_alphabetic()))
                    {
                        return true;
                    }
                }
            }
            false
        }

        let patterns = [
            "",
            "\\",
            r"\b",
            r"\b1",
            r"\b0",
            r"\bord2",
            r"\blur1",
            r"\r",
            r"\rStyle",
            r"\rnd",
            r"\rnd10",
            r"\rndx5",
            r"\an8\pos(10,20)\fs48\c&HFFFFFF&",
        ];
        for pad in 0..17usize {
            let prefix = "x".repeat(pad);
            for pat in patterns {
                for suffix in ["", "x", "1", "o", "\\"] {
                    let s = format!("{prefix}{pat}{suffix}");
                    let b = s.as_bytes();
                    for &tag in b"bius" {
                        assert_eq!(
                            has_relevant_binary_tag(b, tag, false),
                            scalar_has_relevant(b, tag),
                            "mismatch on {s:?} tag={}",
                            tag as char
                        );
                    }
                    assert_eq!(find_byte(b, b'\\'), b.iter().position(|&c| c == b'\\'));
                    assert_eq!(
                        find_byte2(b, b'\\', b'('),
                        b.iter().position(|&c| c == b'\\' || c == b'(')
                    );
                    assert_eq!(
                        rfind_byte2(b, b'{', b'}'),
                        b.iter().rposition(|&c| c == b'{' || c == b'}')
                    );
                }
            }
        }
    }

    #[test]
    fn vsfiltermod_rnd_tags_are_not_treated_as_r_style_reset() {
        let st_bold = bold_style();
        assert_eq!(
            toggle_bold(
                r"{\b1\rnd10}Hi",
                TextSelection::caret(0),
                "BoldDef",
                std::slice::from_ref(&st_bold),
            )
            .text,
            r"{\b0\rnd10}Hi"
        );
        assert_eq!(
            toggle_bold(r"{\b1\rnd10}Hi", TextSelection::caret(0), "Default", &[]).text,
            r"{\rnd10}Hi"
        );
        assert_eq!(
            toggle_italic(r"{\rndx5\i1}Hi", TextSelection::caret(0), "Default", &[]).text,
            r"{\rndx5}Hi"
        );
        assert_eq!(
            set_font_size(r"{\fs20\rndx5}Hi", TextSelection::caret(0), 30.0).text,
            r"{\fs30\rndx5}Hi"
        );
        assert_eq!(
            set_color(
                r"{\c&H0000FF&\rndy2}Hi",
                TextSelection::caret(0),
                1,
                0,
                255,
                0
            )
            .expect("color")
            .text,
            r"{\1c&H00FF00&\rndy2}Hi"
        );
        assert_eq!(
            set_tag(r"{\rnd10}Hi", TextSelection::caret(0), "r", "Alt").text,
            r"{\rnd10\rAlt}Hi"
        );

        let st = effective_state_at(r"{\b1\rnd10\rndy-2\rndz3}Hi", "Default", &[], usize::MAX);
        assert!(st.bold);

        // If a script literally defines a style named "nd10", `\rnd10` matches that style name.
        let mut custom_style = AssStyle::default();
        custom_style.set_name("nd10".to_owned());
        custom_style.set_bold(0);
        assert_eq!(
            toggle_bold(
                r"{\b1\rnd10}Hi",
                TextSelection::caret(0),
                "Default",
                &[custom_style],
            )
            .text,
            r"{\b1\rnd10\b1}Hi"
        );
    }

    #[test]
    fn h08_h09_shrinking_block_caret_clamped_and_nd2_style_threaded() {
        // H-08: caret inside/before deleted override block never jumps backwards before block start.
        let r_at_start = toggle_bold(r"ab{\b1}cd", TextSelection::caret(2), "Default", &[]);
        assert_eq!(r_at_start.text, "abcd");
        assert_eq!(r_at_start.selection, TextSelection::caret(2));

        let r_inside = toggle_bold(r"ab{\b1}cd", TextSelection::caret(3), "Default", &[]);
        assert_eq!(r_inside.text, "abcd");
        assert_eq!(r_inside.selection, TextSelection::caret(2));

        // H-09: style named "nd2" triggers `\rnd2` as style reset in set_color_with_styles & set_tag_with_styles.
        let mut nd2 = AssStyle::default();
        nd2.set_name("nd2".to_owned());
        let colored = set_color_with_styles(
            r"{\1c&HFF0000&\rnd2}a",
            TextSelection::caret(15),
            1,
            0x00,
            0xFF,
            0x00,
            std::slice::from_ref(&nd2),
        )
        .expect("color with styles");
        assert_eq!(colored.text, r"{\1c&HFF0000&\rnd2\1c&H00FF00&}a");

        let reset = set_tag_with_styles(
            r"{\rnd2}a",
            TextSelection::caret(3),
            "r",
            "Default",
            std::slice::from_ref(&nd2),
        );
        assert_eq!(reset.text, r"{\rDefault}a");
    }

    #[test]
    fn w14_p2_162_cached_candidates_match_uncached_without_per_frame_alloc() {
        let raw = "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
            Dialogue: 0,0:00:00.00,0:00:01.00,Default,Alice,0,0,0,fx1,hi\n\
            Dialogue: 0,0:00:01.00,0:00:02.00,Default,Bob,0,0,0,fx2,hi\n\
            Dialogue: 0,0:00:02.00,0:00:03.00,Alt,alice,0,0,0,fx1,hi\n\
            Dialogue: 0,0:00:03.00,0:00:04.00,Default,Malice,0,0,0,scroll,hi\n";
        let script = ass_core::parse_ass(raw).value;

        let cached_actors = collect_actor_candidates(&script);
        let cached_effects = collect_effect_candidates(&script);
        let cached_styles = collect_style_candidates(&script);

        assert_eq!(
            rank_cached_candidates(&cached_actors, "ali", 10),
            autocomplete_actors(&script, "ali", 10)
        );
        assert_eq!(
            rank_cached_candidates(&cached_effects, "fx", 10),
            autocomplete_effects(&script, "fx", 10)
        );
        assert_eq!(
            rank_cached_candidates(&cached_styles, "", 10),
            autocomplete_styles(&script, "", 10)
        );

        let mut scratch = AutocompleteScratch::default();
        let mut out = Vec::with_capacity(16);
        // Warm scratch & output buffers.
        rank_cached_candidates_into(&cached_actors, "al", 10, &mut scratch, &mut out);
        assert_eq!(out, vec!["Alice", "alice", "Malice"]);
        let out_cap = out.capacity();
        let lower_cap = scratch.query_lower.capacity();
        let scored_cap = scratch.scored.capacity();
        rank_cached_candidates_into(&cached_actors, "ali", 10, &mut scratch, &mut out);
        assert_eq!(out, vec!["Alice", "alice", "Malice"]);
        assert_eq!(out.capacity(), out_cap);
        assert_eq!(scratch.query_lower.capacity(), lower_cap);
        assert_eq!(scratch.scored.capacity(), scored_cap);
    }

    #[test]
    fn opus_32_extradata_prefix_alignment_first_wins_and_legacy_a() {
        // 1. Extradata prefix `{=42}` is never corrupted by formatting tags or caret clamping.
        let t1 = toggle_bold("{=42}Hello", TextSelection::caret(0), "Default", &[]);
        assert_eq!(t1.text, r"{=42}{\b1}Hello");
        assert!(t1.selection.start >= 5);
        let t2 = toggle_bold(&t1.text, t1.selection, "Default", &[]);
        assert_eq!(t2.text, "{=42}Hello");

        let col =
            set_color("{=42}Hello", TextSelection::caret(0), 1, 0x10, 0x20, 0x30).expect("color");
        assert_eq!(col.text, r"{=42}{\1c&H302010&}Hello");

        let al = set_alignment(r"{=42}{\a6}Hello", TextSelection::caret(0), 2).expect("align");
        assert_eq!(al.text, r"{=42}{\an2}Hello");
        assert_eq!(al.selection.start, 5);

        let nl = insert_hard_newline("{=42}Hello", TextSelection::caret(0));
        assert_eq!(nl.text, r"{=42}\NHello");

        // 2. set_alignment strips both legacy `\a<N>` and duplicate `\an<N>` across all blocks
        //    while leaving `\alpha` untouched.
        assert_eq!(
            set_alignment(r"{\a6}Hello", TextSelection::caret(0), 2)
                .expect("a6->an2")
                .text,
            r"{\an2}Hello"
        );
        assert_eq!(
            set_alignment(
                r"{\alpha&H80&\a6}Hello{\an9}World",
                TextSelection::caret(19),
                5
            )
            .expect("multi")
            .text,
            r"{\alpha&H80&\an5}HelloWorld"
        );

        // 3. effective_state_at parses legacy `\a6` (=8), applies ASS first-wins alignment,
        //    and preserves alignment across `\r`.
        let st_a = effective_state_at(r"{\a6\an1\r}Text", "Default", &[], 15);
        assert_eq!(st_a.alignment, 8);
    }

    #[test]
    fn opus_58_opentype_bold_weights_and_relative_font_size() {
        // \b400 & \b600 are below bold threshold (700) -> toggling turns ON (`\b1`);
        // \b700 matches bold threshold -> toggling on Default simplifies to `"Hi"`,
        // while toggling bold style (`Bold = 700`) produces `\b0` and `Bold = 600` emits `\b1`.
        assert!(!effective_state_at(r"{\b400}Hi", "Default", &[], 8).bold);
        assert!(!effective_state_at(r"{\b600}Hi", "Default", &[], 8).bold);
        assert!(effective_state_at(r"{\b700}Hi", "Default", &[], 8).bold);
        assert_eq!(
            toggle_bold(r"{\b600}Hi", TextSelection::caret(0), "Default", &[]).text,
            r"{\b1}Hi"
        );
        assert_eq!(
            toggle_bold(r"{\b700}Hi", TextSelection::caret(0), "Default", &[]).text,
            "Hi"
        );

        // Style Bold weight 600 < 700 is not bold, 700 & 900 >= 700 are bold.
        let mut st600 = AssStyle::default();
        st600.set_name("Semi".to_owned());
        st600.set_bold(600);
        assert!(!EffectiveStyleState::from_style(Some(&st600)).bold);
        assert_eq!(
            toggle_bold("Hi", TextSelection::caret(0), "Semi", &[st600]).text,
            r"{\b1}Hi"
        );
        let mut st700 = AssStyle::default();
        st700.set_name("Bold700".to_owned());
        st700.set_bold(700);
        assert!(EffectiveStyleState::from_style(Some(&st700)).bold);
        assert_eq!(
            toggle_bold("Hi", TextSelection::caret(0), "Bold700", &[st700]).text,
            r"{\b0}Hi"
        );
        let mut st900 = AssStyle::default();
        st900.set_name("Black".to_owned());
        st900.set_bold(900);
        assert!(EffectiveStyleState::from_style(Some(&st900)).bold);

        // Relative \fs-2 and \fs+5 follow libass scaling (`fontsize * (1.0 + delta / 10.0)`).
        let fs_minus = effective_state_at(r"{\fs-2}Hi", "Default", &[], 10);
        assert!((fs_minus.font_size - 38.4).abs() < 1e-6);
        let fs_chain = effective_state_at(r"{\fs20\fs+5}Hi", "Default", &[], 15);
        assert!((fs_chain.font_size - 30.0).abs() < 1e-6);
        // Zero/negative scaled size falls back to current style fontsize (48.0).
        let fs_zero = effective_state_at(r"{\fs-10}Hi", "Default", &[], 10);
        assert!((fs_zero.font_size - 48.0).abs() < 1e-6);
    }
}
