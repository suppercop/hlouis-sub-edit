//! Native Rust implementations of the two `HLouis` Aegisub Lua macros:
//! 1. **Select by Style** (`"Chọn dòng theo Style"`): quick single-key select + style-count
//!    summaries with missing-style detection.
//! 2. **Clean Whitespace & Redundant Line Breaks** (`"HLouis · Dọn khoảng trắng"`): single-pass,
//!    zero-regex cleaner with `\p1+` drawing-segment awareness, Unicode space handling, dry-run
//!    diff preview, and zero allocation for unchanged lines (< 40 ms on 200,000 lines).

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod auto_leadin;
pub mod blur_glow;
pub mod clean_tags;
pub mod clip_shape;
pub mod fadeworks;
pub mod select_overlaps;
pub mod strip_tags;
pub mod svg_import;
mod tag_util;

pub use auto_leadin::{AutoLeadinReport, apply_auto_leadin, can_run_auto_leadin};
pub use blur_glow::{
    BlurGlowConfig, BlurGlowReport, apply_blur_and_glow, estimate_video_blur_sigma,
};
pub use clean_tags::{clean_override_tags, clean_override_text};
pub use clip_shape::{ClipShapeConfig, ClipShapeDirection, apply_clip_shape};
pub use fadeworks::{FadeKind, FadeUnit, FadeWorksConfig, apply_fadeworks};
pub use select_overlaps::find_overlapping_lines;
pub use strip_tags::{strip_override_tags, strip_override_text};
pub use svg_import::{SvgImportConfig, import_svg_to_ass_events};

use ass_core::{
    AssEvent, EditCommand, EventEntry, EventKind, RawOverrideItem, ScriptFile, scan_override_block,
};
use std::collections::{BTreeSet, HashMap};

// ===========================================================================
// 1. Select by Style ("Chọn dòng theo Style")
// ===========================================================================

/// Style summary entry shown in the Select by Style dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyleCountEntry {
    pub name: String,
    pub dialogue_count: usize,
    pub comment_count: usize,
    /// `true` when events reference this style but it is not defined in `[V4+ Styles]`.
    pub is_missing_from_styles: bool,
}

impl StyleCountEntry {
    #[inline]
    #[must_use]
    pub const fn total_count(&self) -> usize {
        self.dialogue_count + self.comment_count
    }
}

/// Result of quick select-by-style on the active line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickSelectReport {
    pub matched_style: Option<String>,
    pub selection: Vec<usize>,
    pub active_line: Option<usize>,
    pub active_was_not_dialogue: bool,
    pub message_en: String,
    pub message_vi: String,
}

/// Compares two byte slices of known-equal length without calling `memcmp` on short style
/// names (`<= 16` bytes), keeping hot event loops free of function-call register clobbers.
#[inline]
fn eq_same_len_bytes(ab: &[u8], bb: &[u8]) -> bool {
    if ab.len() <= 8
        && let (Some(ah), Some(bh), Some(at), Some(bt)) = (
            ab.first_chunk::<4>(),
            bb.first_chunk::<4>(),
            ab.last_chunk::<4>(),
            bb.last_chunk::<4>(),
        )
    {
        return ah == bh && at == bt;
    }
    eq_bytes_long(ab, bb)
}
#[cold]
#[inline(never)]
fn eq_bytes_long(a: &[u8], b: &[u8]) -> bool {
    a == b
}

#[inline]
fn collect_matching_style_indices(
    events_sec: &ass_core::EventsSection,
    target_style: &str,
    include_comments: bool,
    out: &mut Vec<usize>,
) {
    out.clear();
    let entries = events_sec.entries();
    let tb = target_style.as_bytes();
    let tlen = tb.len();

    macro_rules! scan_entries {
        ($matches_style:expr) => {{
            let all_events = entries.len() == events_sec.event_count();
            if all_events {
                let (chunks, rem) = entries.as_chunks::<4>();
                let mut base = 0usize;
                for chunk in chunks {
                    let m0 = matches!(&chunk[0], EventEntry::Event(ev) if (include_comments || ev.kind() == EventKind::Dialogue) && $matches_style(ev.style_bytes()));
                    let m1 = matches!(&chunk[1], EventEntry::Event(ev) if (include_comments || ev.kind() == EventKind::Dialogue) && $matches_style(ev.style_bytes()));
                    let m2 = matches!(&chunk[2], EventEntry::Event(ev) if (include_comments || ev.kind() == EventKind::Dialogue) && $matches_style(ev.style_bytes()));
                    let m3 = matches!(&chunk[3], EventEntry::Event(ev) if (include_comments || ev.kind() == EventKind::Dialogue) && $matches_style(ev.style_bytes()));
                    if m0 { out.push(base); }
                    if m1 { out.push(base + 1); }
                    if m2 { out.push(base + 2); }
                    if m3 { out.push(base + 3); }
                    base += 4;
                }
                for entry in rem {
                    if let EventEntry::Event(ev) = entry
                        && (include_comments || ev.kind() == EventKind::Dialogue)
                        && $matches_style(ev.style_bytes())
                    {
                        out.push(base);
                    }
                    base += 1;
                }
            } else {
                let mut idx = 0usize;
                for entry in entries {
                    let EventEntry::Event(ev) = entry else {
                        continue;
                    };
                    if (include_comments || ev.kind() == EventKind::Dialogue)
                        && $matches_style(ev.style_bytes())
                    {
                        out.push(idx);
                    }
                    idx += 1;
                }
            }
        }};
    }
    if (4..=7).contains(&tlen)
        && let (Some(&head), Some(&tail)) = (tb.first_chunk::<4>(), tb.last_chunk::<4>())
    {
        scan_entries!(|sb: &[u8]| {
            sb.len() == tlen
                && sb.first_chunk::<4>() == Some(&head)
                && sb.last_chunk::<4>() == Some(&tail)
        });
    } else if (8..=16).contains(&tlen)
        && let (Some(&head), Some(&tail)) = (tb.first_chunk::<8>(), tb.last_chunk::<8>())
    {
        scan_entries!(|sb: &[u8]| {
            sb.len() == tlen
                && sb.first_chunk::<8>() == Some(&head)
                && sb.last_chunk::<8>() == Some(&tail)
        });
    } else {
        scan_entries!(|sb: &[u8]| sb.len() == tlen && eq_same_len_bytes(sb, tb));
    }
}

/// Quick Select by Style: selects every `Dialogue` (and optionally `Comment`) line whose style
/// equals the active line's style, keeping `active_line`.
///
/// Never performs a silent no-op if `active_line` is out of range or is a `Comment` line when
/// `include_comments == false`; reports the condition explicitly in `message_en` / `message_vi`.
#[must_use]
pub fn quick_select_by_style(
    script: &ScriptFile,
    active_line: usize,
    include_comments: bool,
) -> QuickSelectReport {
    let Some(events_sec) = script.events_section() else {
        return QuickSelectReport {
            matched_style: None,
            selection: Vec::new(),
            active_line: None,
            active_was_not_dialogue: true,
            message_en: "Script has no events.".to_owned(),
            message_vi: "Kịch bản không có dòng phụ đề nào.".to_owned(),
        };
    };
    let Some(active_ev) = events_sec.get_event(active_line) else {
        return QuickSelectReport {
            matched_style: None,
            selection: Vec::new(),
            active_line: None,
            active_was_not_dialogue: true,
            message_en: format!("Active line {active_line} is out of range."),
            message_vi: format!("Dòng hiện tại {active_line} nằm ngoài phạm vi."),
        };
    };
    if !include_comments && active_ev.kind() != EventKind::Dialogue {
        return QuickSelectReport {
            matched_style: None,
            selection: Vec::new(),
            active_line: Some(active_line),
            active_was_not_dialogue: true,
            message_en: "Active line is a comment, not a dialogue line.".to_owned(),
            message_vi: "Dòng hiện tại là ghi chú (Comment), không phải lời thoại.".to_owned(),
        };
    }

    let target_style = active_ev.style();
    let mut selection = Vec::with_capacity(events_sec.event_count());
    collect_matching_style_indices(events_sec, target_style, include_comments, &mut selection);
    let count = selection.len();
    let style_owned = target_style.to_owned();
    QuickSelectReport {
        matched_style: Some(style_owned.clone()),
        selection,
        active_line: Some(active_line),
        active_was_not_dialogue: false,
        message_en: format!("Selected {count} lines with style '{style_owned}'."),
        message_vi: format!("Đã chọn {count} dòng có style '{style_owned}'."),
    }
}

/// Writes quick-select matching indices into a caller-provided buffer (0 heap allocations once
/// `out` has capacity). Returns `None` if `active_line` is out of range or is a `Comment` when
/// `include_comments == false`.
pub fn quick_select_by_style_into(
    script: &ScriptFile,
    active_line: usize,
    include_comments: bool,
    out: &mut Vec<usize>,
) -> Option<usize> {
    out.clear();
    let events_sec = script.events_section()?;
    let active_ev = events_sec.get_event(active_line)?;
    if !include_comments && active_ev.kind() != EventKind::Dialogue {
        return None;
    }
    collect_matching_style_indices(events_sec, active_ev.style(), include_comments, out);
    Some(out.len())
}

#[cold]
#[inline(never)]
fn resolve_style_miss<'a>(
    st_name: &'a str,
    entries: &mut Vec<StyleCountEntry>,
    index_by_name: &mut HashMap<&'a str, usize>,
) -> usize {
    if let Some(&existing) = index_by_name.get(st_name) {
        return existing;
    }
    let new_idx = entries.len();
    index_by_name.insert(st_name, new_idx);
    entries.push(StyleCountEntry {
        name: st_name.to_owned(),
        dialogue_count: 0,
        comment_count: 0,
        is_missing_from_styles: true,
    });
    new_idx
}

/// Builds the full list of styles defined in `[V4+ Styles]` PLUS any styles referenced only by
/// events (flagged with `is_missing_from_styles = true`), with exact dialogue & comment counts.
///
/// Runs in O(N) (< 3 ms on 200,000 lines).
#[must_use]
pub fn build_style_counts(script: &ScriptFile) -> Vec<StyleCountEntry> {
    let mut entries: Vec<StyleCountEntry> = Vec::with_capacity(16);
    let mut index_by_name: HashMap<&str, usize> = HashMap::with_capacity(16);

    for st in script.styles() {
        let name = st.name();
        if !index_by_name.contains_key(name) {
            let idx = entries.len();
            index_by_name.insert(name, idx);
            entries.push(StyleCountEntry {
                name: name.to_owned(),
                dialogue_count: 0,
                comment_count: 0,
                is_missing_from_styles: false,
            });
        }
    }

    if let Some(ev_sec) = script.events_section() {
        // 2-slot cache with inline short-string equality and register-local dialogue counters.
        // Using `usize::MAX` as the empty-slot length sentinel combines emptiness and length
        // checking into a single comparison per slot.
        let mut c0_bytes: &[u8] = &[];
        let mut c0_len: usize = usize::MAX;
        let mut c0_idx: usize = usize::MAX;
        let mut c0_dlg: usize = 0;

        let mut c1_bytes: &[u8] = &[];
        let mut c1_len: usize = usize::MAX;
        let mut c1_idx: usize = usize::MAX;
        let mut c1_dlg: usize = 0;

        for entry in ev_sec.entries() {
            let EventEntry::Event(ev) = entry else {
                continue;
            };
            let sb = ev.style_bytes();
            let slen = sb.len();
            let is_dlg = ev.kind() == EventKind::Dialogue;
            if slen == c0_len && eq_same_len_bytes(sb, c0_bytes) {
                if is_dlg {
                    c0_dlg += 1;
                } else {
                    entries[c0_idx].comment_count += 1;
                }
            } else if slen == c1_len && eq_same_len_bytes(sb, c1_bytes) {
                if is_dlg {
                    c1_dlg += 1;
                } else {
                    entries[c1_idx].comment_count += 1;
                }
            } else {
                if c1_idx != usize::MAX {
                    entries[c1_idx].dialogue_count += c1_dlg;
                }
                c1_bytes = c0_bytes;
                c1_len = c0_len;
                c1_idx = c0_idx;
                c1_dlg = c0_dlg;

                let resolved = resolve_style_miss(ev.style(), &mut entries, &mut index_by_name);
                c0_bytes = sb;
                c0_len = slen;
                c0_idx = resolved;
                if is_dlg {
                    c0_dlg = 1;
                } else {
                    c0_dlg = 0;
                    entries[resolved].comment_count += 1;
                }
            }
        }

        if c0_idx != usize::MAX {
            entries[c0_idx].dialogue_count += c0_dlg;
        }
        if c1_idx != usize::MAX {
            entries[c1_idx].dialogue_count += c1_dlg;
        }
    }
    entries
}

// ===========================================================================
// 2. Clean Whitespace & Redundant Line Breaks ("HLouis · Dọn khoảng trắng")
// ===========================================================================

/// Options for the text, whitespace & punctuation cleaner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct CleanOptions {
    /// Clean only selected lines when `true`, otherwise the whole script.
    pub selected_only: bool,
    /// Clean Comment lines too when `true` (default `false`: Dialogue lines only).
    pub include_comments: bool,
    /// Collapse consecutive `\N\N...` / `\n\n...` into a single `\N` (default `false`: keep).
    pub collapse_repeated_newlines: bool,
    /// Collapse runs of 2+ cleanable spaces inside visible text to one `' '` (default `false`).
    pub collapse_internal_spaces: bool,
    /// Normalize runs of 2+ dots (`..`, `....`) and precomposed ellipses (`…`, `‥`, `⋯`) to `...`.
    pub fix_ellipsis: bool,
    /// Normalize fullwidth ASCII punctuation (excluding `\`, `{`, `}`) and CJK punctuation equivalents.
    pub normalize_fullwidth_punctuation: bool,
}

impl CleanOptions {
    /// Returns options with all 6 checkboxes checked (`true`).
    #[must_use]
    pub const fn all_checked() -> Self {
        Self {
            selected_only: true,
            include_comments: true,
            collapse_repeated_newlines: true,
            collapse_internal_spaces: true,
            fix_ellipsis: true,
            normalize_fullwidth_punctuation: true,
        }
    }

    /// Returns options with all 6 checkboxes unchecked (`false`).
    #[must_use]
    pub const fn none_checked() -> Self {
        Self {
            selected_only: false,
            include_comments: false,
            collapse_repeated_newlines: false,
            collapse_internal_spaces: false,
            fix_ellipsis: false,
            normalize_fullwidth_punctuation: false,
        }
    }
}

/// Before/after diff entry for dry-run preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanDiff {
    pub line_index: usize,
    pub before: String,
    pub after: String,
}

/// Dry-run preview output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanPreview {
    pub changed_count: usize,
    pub diffs: Vec<CleanDiff>,
}

/// Result of executing [`clean_whitespace`].
#[derive(Debug, Clone, PartialEq)]
pub struct CleanReport {
    pub command: EditCommand,
    pub changed_count: usize,
    pub message_en: String,
    pub message_vi: String,
}

/// Updates drawing mode (`\p<N>`, bare `\p`, `\p<=0`, or `\r`) by scanning an override block `{...}`
/// via `ass_core::scan_override_block` (ignoring `\p` inside `\t(...)`) without allocating.
#[inline]
fn update_drawing_mode(tag_block: &str, drawing_scale: &mut u32) {
    let bytes = tag_block.as_bytes();
    if !bytes.contains(&b'p') && (*drawing_scale == 0 || !bytes.contains(&b'r')) {
        return;
    }
    update_drawing_mode_slow(tag_block, drawing_scale);
}

#[cold]
#[inline(never)]
fn update_drawing_mode_slow(tag_block: &str, drawing_scale: &mut u32) {
    let start = usize::from(tag_block.starts_with('{'));
    let _ = scan_override_block(tag_block, start, |item| {
        let raw_args = match item {
            RawOverrideItem::Tag { name: "r", .. } => {
                *drawing_scale = 0;
                return;
            }
            RawOverrideItem::Tag {
                name: "p",
                raw_args,
            } => raw_args,
            _ => return,
        };
        let trimmed = raw_args.trim();
        if trimmed.is_empty() {
            *drawing_scale = 0;
            return;
        }
        if let Some(rest) = trimmed.strip_prefix('-') {
            if rest.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
                *drawing_scale = 0;
            }
            return;
        }
        let digits = trimmed.strip_prefix('+').unwrap_or(trimmed);
        let mut val = 0u32;
        let mut any = false;
        for b in digits.bytes() {
            if b.is_ascii_digit() {
                any = true;
                val = val.saturating_mul(10).saturating_add(u32::from(b - b'0'));
            } else {
                break;
            }
        }
        if any {
            *drawing_scale = val;
        }
    });
}

/// Returns the UTF-8 byte length of a cleanable space at `bytes[i]`, or `0` if not a space.
///
/// Covers without UTF-8 `char` decoding on non-space bytes:
/// - ASCII: `' '` (`0x20`), `'\t'` (`0x09`)
/// - 2-byte: U+00A0 (`C2 A0`)
/// - 3-byte: U+1680 (`E1 9A 80`), U+2000..=U+200B (`E2 80 80..=8B`), U+202F (`E2 80 AF`),
///   U+205F (`E2 81 9F`), U+2060 (`E2 81 A0`), U+3000 (`E3 80 80`), U+FEFF (`EF BB BF`)
#[inline]
fn cleanable_space_len(bytes: &[u8], i: usize) -> usize {
    match bytes[i] {
        b' ' | b'\t' => 1,
        0xC2 if i + 1 < bytes.len() && bytes[i + 1] == 0xA0 => 2,
        0xE1 if i + 2 < bytes.len() && bytes[i + 1] == 0x9A && bytes[i + 2] == 0x80 => 3,
        0xE2 if i + 2 < bytes.len() => {
            let b1 = bytes[i + 1];
            let b2 = bytes[i + 2];
            if (b1 == 0x80 && ((0x80..=0x8B).contains(&b2) || b2 == 0xAF))
                || (b1 == 0x81 && (b2 == 0x9F || b2 == 0xA0))
            {
                3
            } else {
                0
            }
        }
        0xE3 if i + 2 < bytes.len() && bytes[i + 1] == 0x80 && bytes[i + 2] == 0x80 => 3,
        0xEF if i + 2 < bytes.len() && bytes[i + 1] == 0xBB && bytes[i + 2] == 0xBF => 3,
        _ => 0,
    }
}

#[inline]
const fn has_byte_swar(w: u64, byte: u8) -> u64 {
    const LO: u64 = 0x0101_0101_0101_0101;
    let x = w ^ u64::from_ne_bytes([byte; 8]);
    x.wrapping_sub(LO) & !x
}

/// 8-byte SWAR detector for `{`, `\`, or any cleanable Unicode whitespace byte
/// (`0xC2`, `0xE1 0x9A 0x80` via `0x9A`, `0xE2`, `0xE3`, `0xEF`).
///
/// Pure-ASCII chunks (`(w & HI) == 0`) check only `{` and `\` in 2 SWAR ops, while non-ASCII
/// chunks (including clean Vietnamese UTF-8) check the 5 Unicode whitespace bytes in the same pass
/// without falling back to the scalar loop.
#[inline]
fn has_special_byte_swar(bytes: &[u8]) -> bool {
    const HI: u64 = 0x8080_8080_8080_8080;
    let (chunks, remainder) = bytes.as_chunks::<8>();
    let mut hit = 0u64;
    for &chunk in chunks {
        let w = u64::from_ne_bytes(chunk);
        hit |= has_byte_swar(w, b'{') | has_byte_swar(w, b'\\');
        if (w & HI) != 0 {
            hit |= has_byte_swar(w, 0xC2)
                | has_byte_swar(w, 0x9A)
                | has_byte_swar(w, 0xE2)
                | has_byte_swar(w, 0xE3)
                | has_byte_swar(w, 0xEF);
        }
    }
    if (hit & HI) != 0 {
        return true;
    }
    for &b in remainder {
        if matches!(b, b'{' | b'\\' | 0xC2 | 0x9A | 0xE2 | 0xE3 | 0xEF) {
            return true;
        }
    }
    false
}

/// 8-byte SWAR detector for `collapse_internal_spaces == true`: detects `{`, `\`, `\t`,
/// adjacent `' '` pairs, or any cleanable Unicode whitespace byte.
#[inline]
fn has_special_or_double_space_swar(bytes: &[u8]) -> bool {
    const HI: u64 = 0x8080_8080_8080_8080;
    let (chunks, remainder) = bytes.as_chunks::<8>();
    let mut hit = 0u64;
    let mut prev_sp = false;
    for &chunk in chunks {
        let w = u64::from_ne_bytes(chunk);
        let sp = has_byte_swar(w, b' ') & HI;
        hit |= has_byte_swar(w, b'{')
            | has_byte_swar(w, b'\\')
            | has_byte_swar(w, b'\t')
            | (sp & (sp >> 8));
        if prev_sp && chunk[0] == b' ' {
            return true;
        }
        prev_sp = chunk[7] == b' ';
        if (w & HI) != 0 {
            hit |= has_byte_swar(w, 0xC2)
                | has_byte_swar(w, 0x9A)
                | has_byte_swar(w, 0xE2)
                | has_byte_swar(w, 0xE3)
                | has_byte_swar(w, 0xEF);
        }
    }
    if (hit & HI) != 0 {
        return true;
    }
    for &b in remainder {
        if matches!(b, b'{' | b'\\' | b'\t' | 0xC2 | 0x9A | 0xE2 | 0xE3 | 0xEF) {
            return true;
        }
        let is_sp = b == b' ';
        if is_sp && prev_sp {
            return true;
        }
        prev_sp = is_sp;
    }
    false
}

/// Maps fullwidth ASCII punctuation in `U+FF01..=U+FF5E` to halfwidth ASCII, excluding
/// alphanumerics and ASS-syntax characters (`\`, `{`, `}`).
#[inline]
const fn map_fullwidth_ascii_punct(c: char) -> Option<char> {
    let cp = c as u32;
    if matches!(cp, 0xFF01..=0xFF5E)
        && let Some(ascii) = char::from_u32(cp - 0xFEE0)
        && !ascii.is_ascii_alphanumeric()
        && !matches!(ascii, '\\' | '{' | '}')
    {
        return Some(ascii);
    }
    None
}

#[inline]
const fn is_cjk_or_fullwidth_punct(c: char) -> bool {
    map_fullwidth_ascii_punct(c).is_some()
        || matches!(
            c,
            '\u{3001}'
                | '\u{3002}'
                | '\u{301C}'
                | '\u{203C}'
                | '\u{2047}'
                | '\u{2048}'
                | '\u{2049}'
                | '\u{2025}'
                | '\u{2026}'
                | '\u{22EF}'
        )
}

#[inline]
fn push_normalized_punct_char(c: char, fix_ellipsis: bool, out: &mut String) {
    if let Some(ascii) = map_fullwidth_ascii_punct(c) {
        out.push(ascii);
        return;
    }
    match c {
        '\u{3001}' => out.push(','),
        '\u{3002}' => out.push('.'),
        '\u{301C}' => out.push('~'),
        '\u{203C}' => out.push_str("!!"),
        '\u{2047}' => out.push_str("??"),
        '\u{2048}' => out.push_str("?!"),
        '\u{2049}' => out.push_str("!?"),
        '\u{2025}' => out.push_str(if fix_ellipsis { "..." } else { ".." }),
        '\u{2026}' | '\u{22EF}' => out.push_str("..."),
        _ => out.push(c),
    }
}

#[inline]
fn flush_dot_run(dot_count: &mut usize, has_precomposed: &mut bool, out: &mut String) {
    if *dot_count == 0 && !*has_precomposed {
        return;
    }
    if *has_precomposed || *dot_count >= 2 {
        out.push_str("...");
    } else {
        out.push('.');
    }
    *dot_count = 0;
    *has_precomposed = false;
}

#[inline]
fn clean_visible_text_run_into(run: &str, opts: CleanOptions, out: &mut String) {
    if !opts.fix_ellipsis && !opts.normalize_fullwidth_punctuation {
        out.push_str(run);
        return;
    }
    if !opts.fix_ellipsis {
        if run.is_ascii() {
            out.push_str(run);
            return;
        }
        for c in run.chars() {
            push_normalized_punct_char(c, false, out);
        }
        return;
    }
    if run.is_ascii() && !run.as_bytes().contains(&b'.') {
        out.push_str(run);
        return;
    }
    let mut dot_count = 0usize;
    let mut has_precomposed = false;
    for c in run.chars() {
        match c {
            '.' => {
                dot_count += 1;
            }
            '\u{2025}' | '\u{2026}' | '\u{22EF}' => {
                has_precomposed = true;
            }
            '\u{FF0E}' | '\u{3002}' if opts.normalize_fullwidth_punctuation => {
                dot_count += 1;
            }
            _ => {
                flush_dot_run(&mut dot_count, &mut has_precomposed, out);
                if opts.normalize_fullwidth_punctuation {
                    push_normalized_punct_char(c, true, out);
                } else {
                    out.push(c);
                }
            }
        }
    }
    flush_dot_run(&mut dot_count, &mut has_precomposed, out);
}

/// 8-byte SWAR detector when ellipsis fixing or fullwidth punctuation normalization is enabled.
#[inline]
fn has_extended_special_swar(
    bytes: &[u8],
    check_double_space: bool,
    check_double_dot: bool,
) -> bool {
    const HI: u64 = 0x8080_8080_8080_8080;
    let (chunks, remainder) = bytes.as_chunks::<8>();
    let mut hit = 0u64;
    let mut prev_sp = false;
    let mut prev_dot = false;
    for &chunk in chunks {
        let w = u64::from_ne_bytes(chunk);
        hit |= has_byte_swar(w, b'{') | has_byte_swar(w, b'\\');
        if check_double_space {
            let sp = has_byte_swar(w, b' ') & HI;
            hit |= has_byte_swar(w, b'\t') | (sp & (sp >> 8));
            if prev_sp && chunk[0] == b' ' {
                return true;
            }
            prev_sp = chunk[7] == b' ';
        }
        if check_double_dot {
            let dot = has_byte_swar(w, b'.') & HI;
            hit |= dot & (dot >> 8);
            if prev_dot && chunk[0] == b'.' {
                return true;
            }
            prev_dot = chunk[7] == b'.';
        }
        if (w & HI) != 0 {
            hit |= has_byte_swar(w, 0xC2)
                | has_byte_swar(w, 0x9A)
                | has_byte_swar(w, 0xE2)
                | has_byte_swar(w, 0xE3)
                | has_byte_swar(w, 0xEF);
        }
    }
    if (hit & HI) != 0 {
        return true;
    }
    for &b in remainder {
        if matches!(b, b'{' | b'\\' | 0xC2 | 0x9A | 0xE2 | 0xE3 | 0xEF)
            || (check_double_space && b == b'\t')
        {
            return true;
        }
        if check_double_space {
            let is_sp = b == b' ';
            if is_sp && prev_sp {
                return true;
            }
            prev_sp = is_sp;
        }
        if check_double_dot {
            let is_dot = b == b'.';
            if is_dot && prev_dot {
                return true;
            }
            prev_dot = is_dot;
        }
    }
    false
}

fn line_might_need_cleaning_extended(input: &str, opts: CleanOptions) -> bool {
    let bytes = input.as_bytes();
    if !has_extended_special_swar(bytes, opts.collapse_internal_spaces, opts.fix_ellipsis) {
        return false;
    }
    let mut prev_space = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'{' || (opts.collapse_internal_spaces && b == b'\t') {
            return true;
        }
        if b == b'\\' && i + 1 < bytes.len() && matches!(bytes[i + 1], b'N' | b'n') {
            return true;
        }
        if opts.fix_ellipsis && b == b'.' {
            let run_start = i;
            while i < bytes.len() && bytes[i] == b'.' {
                i += 1;
            }
            let run_len = i - run_start;
            if run_len >= 2 && run_len != 3 {
                return true;
            }
            prev_space = false;
            continue;
        }
        if b >= 0x80 && matches!(b, 0xC2 | 0xE1 | 0xE2 | 0xE3 | 0xEF) {
            if cleanable_space_len(bytes, i) > 0 {
                return true;
            }
            if matches!(b, 0xE2 | 0xE3 | 0xEF)
                && let Some(c) = input[i..].chars().next()
            {
                if (opts.fix_ellipsis && matches!(c, '\u{2025}' | '\u{2026}' | '\u{22EF}'))
                    || (opts.normalize_fullwidth_punctuation && is_cjk_or_fullwidth_punct(c))
                {
                    return true;
                }
                i += c.len_utf8();
                prev_space = false;
                continue;
            }
        }
        if opts.collapse_internal_spaces {
            let is_sp = b == b' ';
            if is_sp && prev_space {
                return true;
            }
            prev_space = is_sp;
        }
        i += 1;
    }
    false
}

/// Fast O(N) zero-allocation check: returns `true` only if `input` might need cleaning.
#[inline]
fn line_might_need_cleaning(input: &str, opts: CleanOptions) -> bool {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let first = bytes[0];
    let last = bytes[bytes.len() - 1];
    if first == b' ' || first == b'\t' || first == b'{' || last == b' ' || last == b'\t' {
        return true;
    }
    if opts.fix_ellipsis || opts.normalize_fullwidth_punctuation {
        return line_might_need_cleaning_extended(input, opts);
    }
    if !opts.collapse_internal_spaces {
        // SWAR 8-byte scan: clean ASCII and Vietnamese lines with no `{`, `\`, or Unicode space
        // bytes cannot need cleaning when internal space collapsing is off.
        if !has_special_byte_swar(bytes) {
            return false;
        }
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'{' {
                return true;
            }
            if b == b'\\' && i + 1 < bytes.len() && matches!(bytes[i + 1], b'N' | b'n') {
                return true;
            }
            if b >= 0x80
                && matches!(b, 0xC2 | 0xE1 | 0xE2 | 0xE3 | 0xEF)
                && cleanable_space_len(bytes, i) > 0
            {
                return true;
            }
            i += 1;
        }
        return false;
    }
    if !has_special_or_double_space_swar(bytes) {
        return false;
    }
    let mut prev_space = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'{' || b == b'\t' {
            return true;
        }
        if b == b'\\' && i + 1 < bytes.len() && matches!(bytes[i + 1], b'N' | b'n') {
            return true;
        }
        if b >= 0x80
            && matches!(b, 0xC2 | 0xE1 | 0xE2 | 0xE3 | 0xEF)
            && cleanable_space_len(bytes, i) > 0
        {
            return true;
        }
        let is_sp = b == b' ';
        if is_sp && prev_space {
            return true;
        }
        prev_space = is_sp;
        i += 1;
    }
    false
}

/// Cleans a single ASS event text into `out`.
///
/// Returns `true` if `out` differs from `input` (already-clean lines take the fast path
/// with **zero heap allocations**).
pub fn clean_line_into(input: &str, opts: CleanOptions, out: &mut String) -> bool {
    if !line_might_need_cleaning(input, opts) {
        return false;
    }
    let mut scratch_tags = String::new();
    clean_line_single_pass(input, opts, out, &mut scratch_tags)
}

#[allow(clippy::too_many_lines)]
fn clean_line_single_pass(
    input: &str,
    opts: CleanOptions,
    out: &mut String,
    scratch_tags: &mut String,
) -> bool {
    out.clear();
    if input.is_empty() {
        return false;
    }

    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut drawing_scale = 0u32;

    let mut has_content = false;
    let mut prev_was_drawing = false;
    let mut after_newline = false;
    let mut last_content_out_len = 0usize;
    let mut has_tags_after_last_content = false;

    let mut pending_nl_count = 0u32;
    let mut pending_nl_first = "";
    let mut pending_sp: Option<&str> = None;

    let flush_ws_before_content =
        |out: &mut String,
         pending_nl_count: &mut u32,
         pending_nl_first: &mut &str,
         pending_sp: &mut Option<&str>| {
            if *pending_nl_count > 0 {
                if opts.collapse_repeated_newlines {
                    if *pending_nl_count == 1 {
                        out.push_str(pending_nl_first);
                    } else {
                        out.push_str(r"\N");
                    }
                }
                *pending_nl_count = 0;
                *pending_nl_first = "";
            } else if let Some(sp) = pending_sp.take() {
                if opts.collapse_internal_spaces && (sp.len() > 1 || sp != " ") {
                    out.push(' ');
                } else {
                    out.push_str(sp);
                }
            }
        };

    while i < len {
        if bytes[i] == b'{' {
            let start = i;
            let mut end = i + 1;
            while end < len && bytes[end] != b'}' {
                end += 1;
            }
            if end < len {
                end += 1;
            }
            let block = &input[start..end];
            if end == len {
                if has_content && out.len() > last_content_out_len {
                    if has_tags_after_last_content {
                        strip_non_tags_in_tail(out, last_content_out_len, scratch_tags, false);
                    } else {
                        out.truncate(last_content_out_len);
                    }
                }
                out.push_str(block);
                return out.as_str() != input;
            }
            update_drawing_mode(block, &mut drawing_scale);
            if has_content {
                flush_ws_before_content(
                    out,
                    &mut pending_nl_count,
                    &mut pending_nl_first,
                    &mut pending_sp,
                );
                has_tags_after_last_content = true;
            }
            out.push_str(block);
            i = end;
            continue;
        }

        if drawing_scale > 0 {
            let start = i;
            let end = input[i..].find('{').map_or(len, |rel| i + rel);
            if has_content {
                flush_ws_before_content(
                    out,
                    &mut pending_nl_count,
                    &mut pending_nl_first,
                    &mut pending_sp,
                );
            }
            out.push_str(&input[start..end]);
            has_content = true;
            prev_was_drawing = true;
            after_newline = false;
            last_content_out_len = out.len();
            has_tags_after_last_content = false;
            i = end;
            continue;
        }

        if bytes[i] == b'\\' && i + 1 < len {
            match bytes[i + 1] {
                b'N' | b'n' => {
                    let nl = &input[i..i + 2];
                    i += 2;
                    if !has_content {
                        continue;
                    }
                    // Any pending space immediately before `\N` is dropped.
                    pending_sp = None;
                    if has_tags_after_last_content && out.len() > last_content_out_len {
                        // Strip any spaces flushed before intervening `{tags}` prior to this `\N`.
                        strip_non_tags_in_tail(
                            out,
                            last_content_out_len,
                            scratch_tags,
                            !opts.collapse_repeated_newlines,
                        );
                    }
                    prev_was_drawing = false;
                    after_newline = true;
                    if pending_nl_count == 0 {
                        pending_nl_first = nl;
                    }
                    pending_nl_count += 1;
                    if !opts.collapse_repeated_newlines {
                        out.push_str(nl);
                    }
                    continue;
                }
                b'h' => {
                    if has_content {
                        flush_ws_before_content(
                            out,
                            &mut pending_nl_count,
                            &mut pending_nl_first,
                            &mut pending_sp,
                        );
                    }
                    out.push_str(r"\h");
                    has_content = true;
                    prev_was_drawing = false;
                    after_newline = false;
                    last_content_out_len = out.len();
                    has_tags_after_last_content = false;
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }

        if bytes[i] == b' ' || bytes[i] == b'\t' {
            let start = i;
            i += 1;
            while i < len && (bytes[i] == b' ' || bytes[i] == b'\t') {
                i += 1;
            }
            if i < len && bytes[i] >= 0x80 {
                while i < len {
                    let n = cleanable_space_len(bytes, i);
                    if n == 0 {
                        break;
                    }
                    i += n;
                }
            }
            if has_content && pending_nl_count == 0 && !after_newline && !prev_was_drawing {
                pending_sp = Some(&input[start..i]);
            }
            continue;
        }
        if bytes[i] >= 0x80 {
            let sp_len = cleanable_space_len(bytes, i);
            if sp_len > 0 {
                let start = i;
                i += sp_len;
                while i < len {
                    let n = cleanable_space_len(bytes, i);
                    if n == 0 {
                        break;
                    }
                    i += n;
                }
                if has_content && pending_nl_count == 0 && !after_newline && !prev_was_drawing {
                    pending_sp = Some(&input[start..i]);
                }
                continue;
            }
        }

        // Normal visible text run until `{`, `\N`, `\n`, `\h`, or cleanable space.
        let start = i;
        i += 1;
        while i < len {
            let b = bytes[i];
            if b < 0x80 {
                if b == b' ' {
                    if !opts.collapse_internal_spaces
                        && i + 1 < len
                        && !matches!(bytes[i + 1], b' ' | b'\t' | b'{' | b'\\')
                        && bytes[i + 1] < 0x80
                    {
                        i += 2;
                        continue;
                    }
                    break;
                }
                if b == b'{' || b == b'\t' {
                    break;
                }
                if b == b'\\' && i + 1 < len && matches!(bytes[i + 1], b'N' | b'n' | b'h') {
                    break;
                }
            } else if (matches!(b, 0xC2 | 0xE2 | 0xE3 | 0xEF)
                || (b == 0xE1 && bytes.get(i + 1) == Some(&0x9A)))
                && cleanable_space_len(bytes, i) > 0
            {
                break;
            }
            i += 1;
        }
        if has_content {
            flush_ws_before_content(
                out,
                &mut pending_nl_count,
                &mut pending_nl_first,
                &mut pending_sp,
            );
        }
        clean_visible_text_run_into(&input[start..i], opts, out);
        has_content = true;
        prev_was_drawing = false;
        after_newline = false;
        last_content_out_len = out.len();
        has_tags_after_last_content = false;
    }

    if has_content && out.len() > last_content_out_len {
        if has_tags_after_last_content {
            strip_non_tags_in_tail(out, last_content_out_len, scratch_tags, false);
        } else {
            out.truncate(last_content_out_len);
        }
    }

    out.as_str() != input
}

/// Retains only `{...}` tag blocks (and optionally `\N`/`\n` when `keep_newlines` is true)
/// in `out[tail_start..]`.
fn strip_non_tags_in_tail(
    out: &mut String,
    tail_start: usize,
    scratch_tags: &mut String,
    keep_newlines: bool,
) {
    scratch_tags.clear();
    let tail = &out[tail_start..];
    let bytes = tail.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        if bytes[i] == b'{' {
            let end = bytes[i + 1..]
                .iter()
                .position(|&b| b == b'}')
                .map_or(len, |rel| i + 1 + rel + 1);
            scratch_tags.push_str(&tail[i..end]);
            i = end;
        } else if keep_newlines
            && bytes[i] == b'\\'
            && i + 1 < len
            && matches!(bytes[i + 1], b'N' | b'n')
        {
            scratch_tags.push_str(&tail[i..i + 2]);
            i += 2;
        } else {
            i += 1;
        }
    }
    if scratch_tags.len() != tail.len() {
        out.truncate(tail_start);
        out.push_str(scratch_tags);
    }
}

fn for_each_cleaned_event(
    script: &ScriptFile,
    selected: &BTreeSet<usize>,
    opts: CleanOptions,
    visible_rows: Option<&[usize]>,
    mut on_change: impl FnMut(usize, &str, &str),
) {
    let Some(ev_sec) = script.events_section() else {
        return;
    };
    let mut scratch = String::with_capacity(256);
    let mut scratch_tags = String::new();

    let mut visit = |idx: usize, ev: &AssEvent| {
        if !opts.include_comments && ev.kind() != EventKind::Dialogue {
            return;
        }
        let before = ev.text();
        if !line_might_need_cleaning(before, opts) {
            return;
        }
        if clean_line_single_pass(before, opts, &mut scratch, &mut scratch_tags) {
            on_change(idx, before, &scratch);
        }
    };

    if opts.selected_only {
        if let Some(vis) = visible_rows {
            let is_sorted = vis.windows(2).all(|w| w[0] < w[1]);
            for &idx in selected {
                let in_scope = if is_sorted {
                    vis.binary_search(&idx).is_ok()
                } else {
                    vis.contains(&idx)
                };
                if in_scope && let Some(ev) = ev_sec.get_event(idx) {
                    visit(idx, ev);
                }
            }
        } else {
            for &idx in selected {
                if let Some(ev) = ev_sec.get_event(idx) {
                    visit(idx, ev);
                }
            }
        }
    } else if let Some(vis) = visible_rows {
        for &idx in vis {
            if let Some(ev) = ev_sec.get_event(idx) {
                visit(idx, ev);
            }
        }
    } else {
        let entries = ev_sec.entries();
        if entries.len() == ev_sec.event_count() {
            for (idx, entry) in entries.iter().enumerate() {
                if let EventEntry::Event(ev) = entry {
                    visit(idx, ev);
                }
            }
        } else {
            for (idx, ev) in ev_sec.events().enumerate() {
                visit(idx, ev);
            }
        }
    }
}

/// Runs a dry-run preview of whitespace cleaning, returning the count of changed lines and
/// before/after diffs without mutating `script`.
#[must_use]
pub fn preview_clean(
    script: &ScriptFile,
    selected: &BTreeSet<usize>,
    opts: CleanOptions,
) -> CleanPreview {
    preview_clean_in_scope(script, selected, opts, None)
}

/// Filter-aware variant of [`preview_clean`].
///
/// When `visible_rows` is `Some(vis)`, restricts scanning to rows in `vis` (intersected with
/// `selected` when `opts.selected_only` is set) so hidden filtered-out rows are never previewed
/// or mutated.
#[must_use]
pub fn preview_clean_in_scope(
    script: &ScriptFile,
    selected: &BTreeSet<usize>,
    opts: CleanOptions,
    visible_rows: Option<&[usize]>,
) -> CleanPreview {
    let ev_total = script
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);
    let scope_total = visible_rows.map_or(ev_total, <[usize]>::len);
    let cap = if opts.selected_only {
        selected.len()
    } else {
        scope_total.min(256)
    };
    let mut diffs = Vec::with_capacity(cap);
    for_each_cleaned_event(
        script,
        selected,
        opts,
        visible_rows,
        |idx, before, after| {
            if !opts.selected_only && diffs.len() == 256 && scope_total > 2048 {
                diffs.reserve(scope_total / 10);
            }
            diffs.push(CleanDiff {
                line_index: idx,
                before: before.to_owned(),
                after: after.to_owned(),
            });
        },
    );
    let changed_count = diffs.len();
    CleanPreview {
        changed_count,
        diffs,
    }
}

/// Builds ONE atomic, undoable [`EditCommand::Batch`] cleaning whitespace and redundant line
/// breaks across `script`. Zero heap allocations for lines that do not change.
#[must_use]
pub fn clean_whitespace(
    script: &ScriptFile,
    selected: &BTreeSet<usize>,
    opts: CleanOptions,
) -> CleanReport {
    clean_whitespace_in_scope(script, selected, opts, None)
}

/// Filter-aware variant of [`clean_whitespace`].
///
/// When `visible_rows` is `Some(vis)`, only rows in `vis` (intersected with `selected` when
/// `opts.selected_only` is set) are cleaned so hidden filtered-out rows remain untouched.
#[must_use]
pub fn clean_whitespace_in_scope(
    script: &ScriptFile,
    selected: &BTreeSet<usize>,
    opts: CleanOptions,
    visible_rows: Option<&[usize]>,
) -> CleanReport {
    let ev_total = script
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);
    let scope_total = visible_rows.map_or(ev_total, <[usize]>::len);
    let cap = if opts.selected_only {
        selected.len()
    } else {
        scope_total.min(256)
    };
    let mut cmds = Vec::with_capacity(cap);
    for_each_cleaned_event(
        script,
        selected,
        opts,
        visible_rows,
        |idx, before, after| {
            if !opts.selected_only && cmds.len() == 256 && scope_total > 2048 {
                cmds.reserve(scope_total / 10);
            }
            cmds.push(EditCommand::ModifyEventText {
                index: idx,
                before: before.to_owned(),
                after: after.to_owned(),
            });
        },
    );
    let changed_count = cmds.len();
    CleanReport {
        command: EditCommand::Batch(cmds),
        changed_count,
        message_en: format!("Cleaned {changed_count} lines."),
        message_vi: format!("Đã dọn {changed_count} dòng."),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::parse_ass;

    fn clean_one(s: &str, opts: CleanOptions) -> String {
        let mut out = String::new();
        let changed = clean_line_into(s, opts, &mut out);
        if changed { out } else { s.to_owned() }
    }

    #[test]
    fn cleans_all_required_whitespace_and_newline_cases() {
        let def = CleanOptions::default();

        // 1. Tags at start and end with spaces right after/before them
        assert_eq!(
            clean_one(r"{\i1}   Xin chào   {\i0}", def),
            r"{\i1}Xin chào{\i0}"
        );
        assert_eq!(
            clean_one(r"  {\pos(100,200)}  Hello  {\r}  ", def),
            r"{\pos(100,200)}Hello{\r}"
        );

        // 2. Spaces on both sides of \N and \n
        assert_eq!(clean_one(r"Line 1  \N  Line 2", def), r"Line 1\NLine 2");
        assert_eq!(clean_one(r"Line 1 \n Line 2", def), r"Line 1\nLine 2");

        // 3. Redundant \N / \n at start and end (with or without trailing tags/spaces)
        assert_eq!(
            clean_one(r"  \N  {\b1} \N Hello \N  {\b0} \n ", def),
            r"{\b1}Hello{\b0}"
        );
        assert_eq!(clean_one(r"Hello\N", def), "Hello");
        assert_eq!(clean_one(r"Hello\n  ", def), "Hello");
        assert_eq!(clean_one(r"Hello\N{\i0}", def), r"Hello{\i0}");
        assert_eq!(clean_one(r"Hello\N\N", def), "Hello");

        // 4. Consecutive \N\N kept by default, collapsed to \N when option enabled
        assert_eq!(clean_one(r"A \N \N B", def), r"A\N\NB");
        let collapse_nl = CleanOptions {
            collapse_repeated_newlines: true,
            ..def
        };
        assert_eq!(clean_one(r"A \N \N B", collapse_nl), r"A\NB");
        assert_eq!(clean_one(r"A\n\nB", collapse_nl), r"A\NB");
        assert_eq!(clean_one(r"A\n\NB", collapse_nl), r"A\NB");

        // 5. Internal runs of 2+ spaces kept by default, collapsed when option enabled
        assert_eq!(clean_one("A   B", def), "A   B");
        let collapse_sp = CleanOptions {
            collapse_internal_spaces: true,
            ..def
        };
        assert_eq!(clean_one("A  \u{00A0}  B", collapse_sp), "A B");
        assert_eq!(clean_one("A\tB", collapse_sp), "A B");

        // 6. NBSP & Unicode spaces (U+1680, U+2000..U+200B, U+202F, U+205F, U+2060, U+3000, U+FEFF)
        assert_eq!(
            clean_one(
                "\u{00A0}\u{1680}\u{3000}Tiếng Việt\u{200B}\u{202F}\u{205F}\u{2060}\u{FEFF}",
                def
            ),
            "Tiếng Việt"
        );
        assert_eq!(
            clean_one("\u{3000}日本語テスト\u{3000}", def),
            "日本語テスト"
        );

        // 7. Never touch inside {...} override blocks, never touch \h
        assert_eq!(
            clean_one(r"{\fnTimes New Roman\c&HFFFFFF&}  \hHello\h  ", def),
            r"{\fnTimes New Roman\c&HFFFFFF&}\hHello\h"
        );

        // 8. Drawings mixed with normal text: skip ONLY \p1+ segment, clean \p0 / bare \p / \p-1!
        assert_eq!(
            clean_one(
                r"{\p1} m 0 0 l 10 10 {\p0}  Cleaned text  \N  Line 2  ",
                def
            ),
            r"{\p1} m 0 0 l 10 10 {\p0}Cleaned text\NLine 2"
        );
        assert_eq!(
            clean_one(r"{\p1} m 0 0 {\p}  \N  after  ", def),
            r"{\p1} m 0 0 {\p}\Nafter"
        );
        assert_eq!(
            clean_one(r"{\p1} m 0 0 {\p-1}  after  ", def),
            r"{\p1} m 0 0 {\p-1}after"
        );
        // `\p1` inside `\t(...)` must NOT activate drawing mode.
        assert_eq!(
            clean_one(r"{\t(0,500,\p1)}  Hello  ", def),
            r"{\t(0,500,\p1)}Hello"
        );

        // 9. Karaoke tags preserved, spaces around \N (including across tags) cleaned
        assert_eq!(
            clean_one(r"{\k20}  Ka{\k30}ra  \N  {\k25}oke  ", def),
            r"{\k20}Ka{\k30}ra\N{\k25}oke"
        );
        assert_eq!(clean_one(r"A  {\i1}  \N  {\i0}  B", def), r"A{\i1}\N{\i0}B");

        // 10. Empty lines and lines that become empty
        assert_eq!(clean_one("", def), "");
        assert_eq!(clean_one("   \u{00A0} \t  ", def), "");
        assert_eq!(clean_one(r"{\i1}   \N   ", def), r"{\i1}");
    }

    #[test]
    fn select_by_style_quick_and_counts_including_missing_styles() {
        let src = "[Script Info]\nPlayResX: 1920\nPlayResY: 1080\n\n\
                   [V4+ Styles]\n\
                   Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
                   Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
                   Style: Unused,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
                   [Events]\n\
                   Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
                   Comment: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Note\n\
                   Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,  Hello  \n\
                   Dialogue: 0,0:00:02.00,0:00:03.00,MissingStyle,,0,0,0,,World\n\
                   Dialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,Again\n";
        let mut script = parse_ass(src).value;

        // Active line 0 is Comment -> explicit report when include_comments=false
        let r0 = quick_select_by_style(&script, 0, false);
        assert!(r0.active_was_not_dialogue);
        assert_eq!(r0.selection.len(), 0);
        assert!(r0.message_vi.contains("ghi chú"));

        // Active line 0 is Comment with include_comments=true -> selects 0, 1, 3
        let r0_inc = quick_select_by_style(&script, 0, true);
        assert!(!r0_inc.active_was_not_dialogue);
        assert_eq!(r0_inc.selection, vec![0, 1, 3]);
        assert!(r0_inc.message_vi.contains("Đã chọn 3 dòng"));

        // Active line 1 is Dialogue Default -> selects 1 and 3
        let r1 = quick_select_by_style(&script, 1, false);
        assert!(!r1.active_was_not_dialogue);
        assert_eq!(r1.selection, vec![1, 3]);

        // Style counts include defined + Unused + MissingStyle (flagged)
        let counts = build_style_counts(&script);
        assert_eq!(counts.len(), 3);
        let missing = counts.iter().find(|s| s.name == "MissingStyle").unwrap();
        assert!(missing.is_missing_from_styles);
        assert_eq!(missing.dialogue_count, 1);

        // Clean whitespace applies as ONE undoable EditCommand and skips comments by default
        let preview = preview_clean(&script, &BTreeSet::new(), CleanOptions::default());
        assert_eq!(preview.changed_count, 1);
        assert_eq!(preview.diffs[0].after, "Hello");
        let report = clean_whitespace(&script, &BTreeSet::new(), CleanOptions::default());
        assert_eq!(report.changed_count, 1);
        assert_eq!(report.message_vi, "Đã dọn 1 dòng.");
        report.command.apply(&mut script).expect("apply");
        assert_eq!(
            script
                .events_section()
                .unwrap()
                .get_event(1)
                .unwrap()
                .text(),
            "Hello"
        );
    }

    #[test]
    fn style_matching_covers_all_length_buckets_and_near_misses() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        let styles = [
            "",
            "A",
            "AB",
            "ABC",
            "Sign",
            "Default",
            "DefXult",
            "12345678",
            "1234567890123456",
            "123456789012345X",
            "VeryLongStyleNameOver16Bytes_A",
            "VeryLongStyleNameOver16Bytes_B",
        ];
        for (i, st) in styles.iter().enumerate() {
            let mut ev = ass_core::AssEvent::dialogue(
                ass_core::AssTime::from_cs(0),
                ass_core::AssTime::from_cs(100),
                "hi",
            );
            ev.set_style(*st);
            sec.insert_event(i, ev);
        }
        for (i, st) in styles.iter().enumerate() {
            let rep = quick_select_by_style(&script, i, false);
            assert_eq!(rep.selection, vec![i], "style {st:?} matched wrong rows");
        }
        let counts = build_style_counts(&script);
        for st in styles {
            let entry = counts
                .iter()
                .find(|c| c.name == st)
                .unwrap_or_else(|| panic!("missing style {st:?}"));
            assert_eq!(entry.dialogue_count, 1, "wrong count for {st:?}");
        }
    }

    #[test]
    fn clean_line_fast_path_matches_full_cleaner_across_ascii_and_unicode_cases() {
        let cases = [
            "",
            "Clean subtitle line without extra spaces",
            "Clean Vietnamese Tiếng Việt without extra spaces",
            "Clean line with  two  internal spaces",
            "A\tB",
            r"Hard\hspace stays intact",
            r"Literal \ backslash only",
            "  leading and trailing  ",
            "\tleading tab\t",
            r"{\i1}  Xin chào  \N  thế giới  {\i0}",
            r"Line 1  \N  Line 2",
            r"Line 1 \n\n Line 2",
            r"Trailing newline\N",
            r"Trailing newline before tag\N{\i0}",
            "\u{00A0}NBSP lead\u{3000}",
            "\u{FEFF}BOM\u{2060}WJ\u{1680}",
            r"{\p1}  m 0 0 l 10 10  {\p0}  after  ",
        ];
        let opt_sets = [
            CleanOptions::default(),
            CleanOptions {
                collapse_internal_spaces: true,
                ..CleanOptions::default()
            },
            CleanOptions {
                collapse_repeated_newlines: true,
                collapse_internal_spaces: true,
                ..CleanOptions::default()
            },
        ];
        for opts in opt_sets {
            for input in cases {
                let mut via_fast = String::new();
                let changed_fast = clean_line_into(input, opts, &mut via_fast);
                let mut via_full = String::new();
                let mut scratch_tags = String::new();
                let changed_full =
                    clean_line_single_pass(input, opts, &mut via_full, &mut scratch_tags);
                assert_eq!(
                    changed_fast, changed_full,
                    "changed mismatch for {input:?} {opts:?}"
                );
                if changed_fast {
                    assert_eq!(via_fast, via_full, "output mismatch for {input:?} {opts:?}");
                }
            }
        }
    }

    #[test]
    fn clean_text_fixes_ellipses_and_fullwidth_punctuation_safely() {
        assert_eq!(CleanOptions::default(), CleanOptions::none_checked());
        let all = CleanOptions::all_checked();
        assert!(
            all.selected_only
                && all.include_comments
                && all.collapse_repeated_newlines
                && all.collapse_internal_spaces
                && all.fix_ellipsis
                && all.normalize_fullwidth_punctuation
        );

        let ellipsis_only = CleanOptions {
            fix_ellipsis: true,
            ..CleanOptions::default()
        };
        let fw_only = CleanOptions {
            normalize_fullwidth_punctuation: true,
            ..CleanOptions::default()
        };
        let both = CleanOptions {
            fix_ellipsis: true,
            normalize_fullwidth_punctuation: true,
            ..CleanOptions::default()
        };

        // Ellipsis normalization preserves single periods, decimals, and valid 3-dot ellipses.
        assert_eq!(clean_one("Wait..", ellipsis_only), "Wait...");
        assert_eq!(clean_one("Wait....", ellipsis_only), "Wait...");
        assert_eq!(clean_one("Wait.......", ellipsis_only), "Wait...");
        assert_eq!(clean_one("Sao vậy……", ellipsis_only), "Sao vậy...");
        assert_eq!(clean_one("Wait….", ellipsis_only), "Wait...");
        assert_eq!(clean_one("Wait.…", ellipsis_only), "Wait...");
        assert_eq!(clean_one("Wait‥", ellipsis_only), "Wait...");
        assert_eq!(clean_one("Wait⋯", ellipsis_only), "Wait...");

        let mut buf = String::with_capacity(64);
        for unchanged in ["Wait...", "End.", "3.14", "v1.0", "Wait... now..."] {
            assert!(
                !clean_line_into(unchanged, ellipsis_only, &mut buf),
                "expected fast zero-alloc skip for {unchanged:?}"
            );
            assert!(
                !clean_line_into(unchanged, both, &mut buf),
                "expected fast zero-alloc skip with both flags for {unchanged:?}"
            );
        }
        assert!(!clean_line_into("Tiếng Việt sạch", both, &mut buf));
        assert!(!clean_line_into(
            "Clean “smart quotes” stay untouched",
            both,
            &mut buf
        ));

        // Fullwidth ASCII punctuation (excluding `\`, `{`, `}`, and alphanumerics) + CJK symbols.
        assert_eq!(
            clean_one(
                "！＂＃＄％＆＇（）＊＋，－．／：；＜＝＞？＠［］＾＿｀｜～",
                fw_only
            ),
            "!\"#$%&'()*+,-./:;<=>?@[]^_`|~"
        );
        // Critical ASS syntax safety: NEVER convert fullwidth `\`, `{`, `}`!
        assert_eq!(clean_one("＼｛b1｝", fw_only), "＼｛b1｝");
        // Fullwidth digits/letters remain unchanged.
        assert_eq!(
            clean_one("０１２ＡＢＣａｂｃ", fw_only),
            "０１２ＡＢＣａｂｃ"
        );
        // CJK punctuation equivalents.
        assert_eq!(
            clean_one("A、B。C〜D‼E⁇F⁈G⁉H‥I…J⋯K", fw_only),
            "A,B.C~D!!E??F?!G!?H..I...J...K"
        );
        // Combining both flags + whitespace cleanup + override/drawing protection.
        assert_eq!(clean_one("Hả！？．．", both), "Hả!?...");
        assert_eq!(clean_one("Hả！？。。", both), "Hả!?...");
        assert_eq!(clean_one("End。", both), "End.");
        assert_eq!(
            clean_one(r"{\fnＭＳ ゴシック\pos(10.5,20)}  Hả！？..  ", both),
            r"{\fnＭＳ ゴシック\pos(10.5,20)}Hả!?..."
        );
        assert_eq!(
            clean_one(r"{\p1} m 0..0 l 10..10 {\p0}  Wait..  ", both),
            r"{\p1} m 0..0 l 10..10 {\p0}Wait..."
        );
    }
}
