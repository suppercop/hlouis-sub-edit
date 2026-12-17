//! `SubRip` (`.srt`) reader and writer matching Aegisub 3.5.1 while fixing known Aegisub bugs:
//!
//! 1. **Timing rounding**: rounds milliseconds half-up (`AssTime::from_ms_rounded`) instead of
//!    truncating to centiseconds.
//! 2. **Broken numbering & tolerant parsing**: handles missing/duplicate/out-of-order cue indices,
//!    `.` or `,` fractional separators, 1–3+ fractional digits, BOM, CRLF/LF, trailing cue
//!    coordinates (`X1:...`), overlapping timestamps, inverted timestamps (warn + clamp), and
//!    empty cue bodies at EOF without aborting.
//! 3. **`{\anN}` alignment preservation**: preserves `{\an1}`..`{\an9}` tags on both read and
//!    write (Aegisub's writer stripped all positioning tags).
//! 4. **Rich HTML tag & entity support**: converts `<i>`, `<b>`, `<u>`, `<s>`, `<strike>`,
//!    `<font color="..." face="..." size="...">`, `<br>`, legacy `{i}`/`{b}`/`{u}`/`{s}`, and HTML
//!    entities on read, and emits properly nested & closed `<b>`/`<i>`/`<u>`/`<s>`/`<font>` tags
//!    on write (preventing tag bleed across cues, Aegisub bug #809).

use crate::SubtitleFormatError;
use crate::non_ass::order_dialogues;
use ass_core::tags::{EscapeKind, OverrideItem, TextBlock, parse_text_blocks};
use ass_core::{AssEvent, AssTime, LineEnding, ScriptFile};
use mkv_import::srt_plain_text_to_ass_into;
use std::fmt::Write as _;

/// Parses an SRT timestamp (`H:MM:SS,mmm`, `HH:MM:SS.mmm`, 1–3+ fractional digits) with half-up
/// rounding to centiseconds.
fn parse_srt_time(raw: &str) -> Option<AssTime> {
    let s = raw.trim();
    let mut parts = s.split(':');
    let h_str = parts.next()?;
    let m_str = parts.next()?;
    let rest = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if h_str.is_empty()
        || m_str.is_empty()
        || !h_str.bytes().all(|b| b.is_ascii_digit())
        || !m_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let h = h_str.parse::<u64>().ok()?;
    let m = m_str.parse::<u64>().ok()?;

    let (sec_str, frac_opt) = rest
        .split_once(',')
        .or_else(|| rest.split_once('.'))
        .map_or((rest, None), |(a, b)| (a, Some(b)));
    if sec_str.is_empty() || !sec_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let sec = sec_str.parse::<u64>().ok()?;

    let ms: u64 = match frac_opt {
        None => 0,
        Some("") => return None,
        Some(frac) => {
            if !frac.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            match frac.len() {
                1 => frac.parse::<u64>().ok()? * 100,
                2 => frac.parse::<u64>().ok()? * 10,
                _ => frac[..3].parse::<u64>().ok()?,
            }
        }
    };

    let total_sec = h
        .checked_mul(3600)?
        .checked_add(m.checked_mul(60)?)?
        .checked_add(sec)?;
    let total_ms = total_sec.checked_mul(1000)?.checked_add(ms)?;
    Some(AssTime::from_ms_rounded(total_ms))
}

fn parse_srt_timing_line(line: &str) -> Option<(AssTime, AssTime)> {
    let (lhs, rhs_full) = line.split_once("-->")?;
    let start = parse_srt_time(lhs)?;
    let rhs = rhs_full.split_whitespace().next()?;
    let end = parse_srt_time(rhs)?;
    Some((start, end))
}

fn is_numeric_index(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Converts `<br>`, `<br/>`, `<br />` (case-insensitive) to `\n` and trims trailing horizontal
/// whitespace before line breaks before feeding `srt_text_to_ass_into`.
fn preprocess_srt_br(input: &str, out: &mut String) {
    out.clear();
    if !input.as_bytes().contains(&b'<') {
        out.push_str(input);
        return;
    }
    let bytes = input.as_bytes();
    let mut cached_gt: Option<usize> = None;
    let mut no_more_gt = false;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<'
            && !no_more_gt
            && i + 3 < bytes.len()
            && bytes[i + 1].eq_ignore_ascii_case(&b'b')
            && bytes[i + 2].eq_ignore_ascii_case(&b'r')
        {
            let gt = match cached_gt {
                Some(g) if g >= i + 3 => Some(g),
                _ => {
                    if let Some(rel) = bytes[i + 3..].iter().position(|&b| b == b'>') {
                        let g = i + 3 + rel;
                        cached_gt = Some(g);
                        Some(g)
                    } else {
                        no_more_gt = true;
                        None
                    }
                }
            };
            if let Some(gt) = gt {
                let between = input[i + 3..gt].trim();
                if between.is_empty() || between == "/" {
                    while out.ends_with([' ', '\t']) {
                        out.pop();
                    }
                    out.push('\n');
                    i = gt + 1;
                    continue;
                }
            }
        }
        let start = i;
        i += 1;
        while i < bytes.len() && bytes[i] != b'<' {
            i += 1;
        }
        out.push_str(&input[start..i]);
    }
}

/// Parses an SRT subtitle string into an ASS [`ScriptFile`] with non-fatal warnings.
pub fn open_srt(text: &str) -> Result<(ScriptFile, Vec<String>), SubtitleFormatError> {
    open_srt_with_known_cr(text, None)
}

pub(crate) fn open_srt_with_known_cr(
    text: &str,
    known_has_cr: Option<bool>,
) -> Result<(ScriptFile, Vec<String>), SubtitleFormatError> {
    if text.is_empty() {
        return Err(SubtitleFormatError::EmptyInput);
    }

    let (has_bom, body) = match text.strip_prefix('\u{FEFF}') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let has_cr = known_has_cr.unwrap_or_else(|| body.contains('\r'));
    let line_ending = if has_cr && body.contains("\r\n") {
        LineEnding::CrLf
    } else {
        LineEnding::Lf
    };

    let lines: Vec<&str> = crate::split_lines_any_known_cr(body, has_cr).collect();

    let mut script = ScriptFile::new_default();
    script.has_bom = has_bom;
    script.line_ending = line_ending;
    let mut warnings = Vec::new();
    let sec = script.ensure_events_section_mut();

    let mut raw_buf = String::with_capacity(128);
    let mut pre_buf = String::with_capacity(128);
    let mut ass_buf = String::with_capacity(128);

    let mut i = 0usize;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        let timing_idx = if parse_srt_timing_line(trimmed).is_some() {
            i
        } else if is_numeric_index(trimmed)
            && i + 1 < lines.len()
            && parse_srt_timing_line(lines[i + 1].trim()).is_some()
        {
            i + 1
        } else if i + 1 < lines.len() && parse_srt_timing_line(lines[i + 1].trim()).is_some() {
            warnings.push(format!(
                "line {}: malformed SRT cue index `{trimmed}`",
                i + 1
            ));
            i + 1
        } else {
            warnings.push(format!(
                "line {}: unexpected SRT line outside cue: `{trimmed}`",
                i + 1
            ));
            i += 1;
            continue;
        };

        let Some((start, end_raw)) = parse_srt_timing_line(lines[timing_idx].trim()) else {
            i = timing_idx + 1;
            continue;
        };
        let end = if end_raw < start {
            warnings.push(format!(
                "line {}: SRT end timestamp ({end_raw}) is earlier than start ({start}); clamped",
                timing_idx + 1
            ));
            start
        } else {
            end_raw
        };

        i = timing_idx + 1;
        raw_buf.clear();
        while i < lines.len() {
            let cur = lines[i];
            let cur_trim = cur.trim();
            if cur_trim.is_empty() {
                i += 1;
                break;
            }
            if parse_srt_timing_line(cur_trim).is_some() {
                break;
            }
            if is_numeric_index(cur_trim)
                && i + 1 < lines.len()
                && parse_srt_timing_line(lines[i + 1].trim()).is_some()
            {
                break;
            }
            if !raw_buf.is_empty() {
                raw_buf.push('\n');
            }
            raw_buf.push_str(cur.trim_end_matches([' ', '\t', '\r']));
            i += 1;
        }

        preprocess_srt_br(&raw_buf, &mut pre_buf);
        srt_plain_text_to_ass_into(&pre_buf, &mut ass_buf);
        sec.push_event(AssEvent::dialogue(start, end, ass_buf.as_str()));
    }

    if sec.event_count() == 0 {
        warnings.push("SRT file contains 0 subtitle cues".to_owned());
    }

    Ok((script, warnings))
}

#[inline]
fn format_srt_time(t: AssTime, out: &mut String) {
    let total_ms = t.as_ms();
    let h = total_ms / 3_600_000;
    let m = (total_ms / 60_000) % 60;
    let s = (total_ms / 1_000) % 60;
    let ms = total_ms % 1_000;
    let _ = write!(out, "{h:02}:{m:02}:{s:02},{ms:03}");
}

fn ass_bgr_to_html_hex(arg: &str) -> Option<String> {
    let s = arg.trim();
    let hex = s
        .strip_prefix("&H")
        .or_else(|| s.strip_prefix("&h"))
        .unwrap_or(s)
        .trim_end_matches('&');
    if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let val = u32::from_str_radix(hex, 16).ok()?;
    let b = (val >> 16) & 0xFF;
    let g = (val >> 8) & 0xFF;
    let r = val & 0xFF;
    Some(format!("#{r:02X}{g:02X}{b:02X}"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HtmlTagKind {
    Bold,
    Italic,
    Underline,
    Strike,
    Font,
}

impl HtmlTagKind {
    const fn open_str(self) -> &'static str {
        match self {
            Self::Bold => "<b>",
            Self::Italic => "<i>",
            Self::Underline => "<u>",
            Self::Strike => "<s>",
            Self::Font => "<font>",
        }
    }
}

#[derive(Clone)]
struct OpenHtmlTag {
    kind: HtmlTagKind,
    open_tag: String,
}

impl OpenHtmlTag {
    fn close_str(&self) -> &'static str {
        match self.kind {
            HtmlTagKind::Bold => "</b>",
            HtmlTagKind::Italic => "</i>",
            HtmlTagKind::Underline => "</u>",
            HtmlTagKind::Strike => "</s>",
            HtmlTagKind::Font => "</font>",
        }
    }
}

#[derive(Default)]
struct SrtWriteState {
    stack: Vec<OpenHtmlTag>,
    pending_simple: [Option<HtmlTagKind>; 4],
    pending_len: usize,
    font_color: Option<String>,
    font_face: Option<String>,
    font_size: Option<String>,
    font_dirty: bool,
}

impl SrtWriteState {
    fn is_open(&self, kind: HtmlTagKind) -> bool {
        self.stack.iter().any(|t| t.kind == kind)
    }

    fn open_simple(&mut self, kind: HtmlTagKind, open_tag: &str, out: &mut String) {
        if self.is_open(kind) {
            return;
        }
        out.push_str(open_tag);
        self.stack.push(OpenHtmlTag {
            kind,
            open_tag: open_tag.to_owned(),
        });
    }

    fn set_simple(&mut self, kind: HtmlTagKind, on: bool, out: &mut String) {
        if on {
            if self.is_open(kind) || self.pending_simple[..self.pending_len].contains(&Some(kind)) {
                return;
            }
            if self.pending_len < self.pending_simple.len() {
                self.pending_simple[self.pending_len] = Some(kind);
                self.pending_len += 1;
            }
        } else {
            if let Some(pos) = self.pending_simple[..self.pending_len]
                .iter()
                .position(|&k| k == Some(kind))
            {
                for idx in pos..self.pending_len - 1 {
                    self.pending_simple[idx] = self.pending_simple[idx + 1];
                }
                self.pending_len -= 1;
                self.pending_simple[self.pending_len] = None;
            }
            self.close_kind(kind, out);
        }
    }

    fn sync_tags(&mut self, out: &mut String) {
        for idx in 0..self.pending_len {
            if let Some(kind) = self.pending_simple[idx].take() {
                self.open_simple(kind, kind.open_str(), out);
            }
        }
        self.pending_len = 0;
        self.sync_font(out);
    }

    fn close_kind(&mut self, kind: HtmlTagKind, out: &mut String) {
        let Some(pos) = self.stack.iter().rposition(|t| t.kind == kind) else {
            return;
        };
        let mut reopen = Vec::with_capacity(self.stack.len().saturating_sub(pos + 1));
        while self.stack.len() > pos {
            if let Some(top) = self.stack.pop() {
                out.push_str(top.close_str());
                if top.kind != kind {
                    reopen.push(top);
                }
            }
        }
        for tag in reopen.into_iter().rev() {
            out.push_str(&tag.open_tag);
            self.stack.push(tag);
        }
    }

    fn sync_font(&mut self, out: &mut String) {
        if !self.font_dirty {
            return;
        }
        self.font_dirty = false;
        self.close_kind(HtmlTagKind::Font, out);
        if self.font_color.is_none() && self.font_face.is_none() && self.font_size.is_none() {
            return;
        }
        let mut open_tag = String::from("<font");
        if let Some(ref color) = self.font_color {
            let _ = write!(open_tag, " color=\"{color}\"");
        }
        if let Some(ref face) = self.font_face {
            let _ = write!(open_tag, " face=\"{face}\"");
        }
        if let Some(ref size) = self.font_size {
            let _ = write!(open_tag, " size=\"{size}\"");
        }
        open_tag.push('>');
        out.push_str(&open_tag);
        self.stack.push(OpenHtmlTag {
            kind: HtmlTagKind::Font,
            open_tag,
        });
    }

    fn close_all(&mut self, out: &mut String) {
        for slot in &mut self.pending_simple[..self.pending_len] {
            *slot = None;
        }
        self.pending_len = 0;
        self.font_color = None;
        self.font_face = None;
        self.font_size = None;
        self.font_dirty = false;
        while let Some(top) = self.stack.pop() {
            out.push_str(top.close_str());
        }
    }
}

/// Converts ASS dialogue text into SRT cue text, preserving `{\an1}`..`{\an9}`, converting
/// `\b`/`\i`/`\u`/`\s`/`\c`/`\1c`/`\fn`/`\fs`/`\r`, converting `\N`/`\n` to `nl`, and emitting
/// properly nested, closed HTML tags before end of cue.
fn push_normalized_raw_lines(out: &mut String, src: &str, nl: &str, collapse_blank: bool) {
    let bytes = src.as_bytes();
    let mut start = 0usize;
    let mut wrote_any = false;
    let mut i = 0usize;
    while i <= bytes.len() {
        let is_end = i == bytes.len();
        if is_end || bytes[i] == b'\r' || bytes[i] == b'\n' {
            let line = &src[start..i];
            if !collapse_blank || !line.trim().is_empty() {
                if wrote_any {
                    out.push_str(nl);
                }
                out.push_str(line);
                wrote_any = true;
            }
            if is_end {
                break;
            }
            if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
                i += 2;
            } else {
                i += 1;
            }
            start = i;
        } else {
            i += 1;
        }
    }
}

#[inline]
fn is_blank_srt_segment(seg: &[u8]) -> bool {
    for &b in seg {
        if matches!(b, b'!'..=b'~') {
            return false;
        }
        if b >= 0x80 || !b.is_ascii_whitespace() {
            return std::str::from_utf8(seg).is_ok_and(|s| s.trim().is_empty());
        }
    }
    true
}

#[inline]
fn find_nl_offset(haystack: &[u8], nl: &[u8]) -> Option<usize> {
    if nl.len() == 1 {
        let b0 = nl[0];
        return haystack.iter().position(|&b| b == b0);
    }
    if nl == b"\r\n" {
        let mut off = 0usize;
        while let Some(rel) = haystack[off..].iter().position(|&b| b == b'\n') {
            let pos = off + rel;
            if pos > 0 && haystack[pos - 1] == b'\r' {
                return Some(pos - 1);
            }
            off = pos + 1;
        }
        return None;
    }
    haystack.windows(nl.len()).position(|w| w == nl)
}

fn compact_srt_lines_in_place(out: &mut String, nl: &str) {
    if out.is_empty() || nl.is_empty() {
        return;
    }
    if !out.contains(nl) {
        if out.trim().is_empty() {
            out.clear();
        }
        return;
    }
    let nl_bytes = nl.as_bytes();
    let nl_len = nl_bytes.len();
    let mut buf = std::mem::take(out).into_bytes();
    let total_len = buf.len();
    let mut read = 0usize;
    let mut write = 0usize;
    let mut wrote_any = false;

    while read <= total_len {
        let rel_nl = find_nl_offset(&buf[read..], nl_bytes);
        let seg_end = rel_nl.map_or(total_len, |r| read + r);
        if !is_blank_srt_segment(&buf[read..seg_end]) {
            if wrote_any {
                if write + nl_len < read {
                    buf[write..write + nl_len].copy_from_slice(nl_bytes);
                }
                write += nl_len;
            }
            let seg_len = seg_end - read;
            if write != read && seg_len > 0 {
                buf.copy_within(read..seg_end, write);
            }
            write += seg_len;
            wrote_any = true;
        }
        if rel_nl.is_none() {
            break;
        }
        read = seg_end + nl_len;
    }

    buf.truncate(write);
    *out = match String::from_utf8(buf) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    };
}

#[inline]
const fn has_zero_byte_u64(x: u64) -> u64 {
    x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080
}

#[inline]
fn has_special_srt_bytes(bytes: &[u8]) -> bool {
    const LO_BITS: u64 = 0x0101_0101_0101_0101;
    let (chunks, rem) = bytes.as_chunks::<8>();
    for &chunk in chunks {
        let w = u64::from_ne_bytes(chunk);
        let hit = has_zero_byte_u64(w ^ (u64::from(b'{') * LO_BITS))
            | has_zero_byte_u64(w ^ (u64::from(b'\\') * LO_BITS))
            | has_zero_byte_u64(w ^ (u64::from(b'\n') * LO_BITS))
            | has_zero_byte_u64(w ^ (u64::from(b'\r') * LO_BITS));
        if hit != 0 {
            return true;
        }
    }
    rem.iter()
        .any(|&b| matches!(b, b'{' | b'\\' | b'\n' | b'\r'))
}

#[cold]
#[inline(never)]
fn is_whitespace_only_slow(text: &str) -> bool {
    text.trim().is_empty()
}

#[inline]
fn fast_plain_srt_text(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    if has_special_srt_bytes(bytes) {
        return None;
    }
    if !matches!(bytes.first(), Some(b'!'..=b'~')) && is_whitespace_only_slow(text) {
        return Some("");
    }
    Some(text)
}

#[inline]
fn ass_to_srt_append(text: &str, nl: &str, cue_buf: &mut String, out: &mut String) {
    if let Some(clean) = fast_plain_srt_text(text) {
        out.push_str(clean);
        return;
    }
    cue_buf.clear();
    ass_to_srt_slow_into(text, nl, cue_buf);
    out.push_str(cue_buf);
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_lines)]
fn ass_to_srt_slow_into(text: &str, nl: &str, out: &mut String) {
    if !text.as_bytes().iter().any(|&b| b == b'{' || b == b'\\') {
        push_normalized_raw_lines(out, text, nl, true);
        return;
    }

    let mut state = SrtWriteState::default();
    let mut alignment_prefix: Option<u8> = None;
    let mut any_non_ws_emitted = false;
    let mut pending_ws = String::new();
    let mut saw_nl = false;
    let mut line_has_non_ws = false;
    let mut needs_compact = false;
    let mut in_drawing = false;

    let emit_plain = |s: &str,
                      state: &mut SrtWriteState,
                      any_non_ws_emitted: &mut bool,
                      pending_ws: &mut String,
                      saw_nl: &mut bool,
                      line_has_non_ws: &mut bool,
                      needs_compact: &mut bool,
                      out: &mut String| {
        if s.is_empty() {
            return;
        }
        if s.as_bytes().iter().any(|&b| b == b'\n' || b == b'\r') {
            let bytes = s.as_bytes();
            let mut start = 0usize;
            let mut i = 0usize;
            while i <= bytes.len() {
                let is_end = i == bytes.len();
                if is_end || bytes[i] == b'\r' || bytes[i] == b'\n' {
                    let seg = &s[start..i];
                    let seg_blank = is_blank_srt_segment(seg.as_bytes());
                    if *any_non_ws_emitted {
                        state.sync_tags(out);
                        out.push_str(seg);
                        if seg_blank {
                            *needs_compact = true;
                        } else {
                            *line_has_non_ws = true;
                        }
                    } else if seg_blank {
                        pending_ws.clear();
                    } else {
                        state.sync_tags(out);
                        if !pending_ws.is_empty() {
                            out.push_str(pending_ws);
                            pending_ws.clear();
                        }
                        out.push_str(seg);
                        *any_non_ws_emitted = true;
                        *line_has_non_ws = true;
                    }
                    if is_end {
                        break;
                    }
                    if *any_non_ws_emitted {
                        out.push_str(nl);
                        *saw_nl = true;
                        if !*line_has_non_ws {
                            *needs_compact = true;
                        }
                        *line_has_non_ws = false;
                    }
                    if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
                        i += 2;
                    } else {
                        i += 1;
                    }
                    start = i;
                } else {
                    i += 1;
                }
            }
        } else if !*any_non_ws_emitted {
            if is_blank_srt_segment(s.as_bytes()) {
                pending_ws.push_str(s);
            } else {
                state.sync_tags(out);
                if !pending_ws.is_empty() {
                    out.push_str(pending_ws);
                    pending_ws.clear();
                }
                out.push_str(s);
                *any_non_ws_emitted = true;
                *line_has_non_ws = true;
            }
        } else {
            state.sync_tags(out);
            if !*line_has_non_ws && !is_blank_srt_segment(s.as_bytes()) {
                *line_has_non_ws = true;
            }
            out.push_str(s);
        }
    };

    let emit_nl = |state: &mut SrtWriteState,
                   any_non_ws_emitted: &mut bool,
                   pending_ws: &mut String,
                   saw_nl: &mut bool,
                   line_has_non_ws: &mut bool,
                   needs_compact: &mut bool,
                   out: &mut String| {
        if *any_non_ws_emitted {
            state.sync_tags(out);
            if !*line_has_non_ws {
                *needs_compact = true;
            }
            *saw_nl = true;
            *line_has_non_ws = false;
            out.push_str(nl);
        } else {
            pending_ws.clear();
        }
    };

    let emit_hard_space = |state: &mut SrtWriteState,
                           any_non_ws_emitted: &mut bool,
                           pending_ws: &mut String,
                           out: &mut String| {
        if *any_non_ws_emitted {
            state.sync_tags(out);
            out.push(' ');
        } else {
            pending_ws.push(' ');
        }
    };

    for block in parse_text_blocks(text) {
        match block {
            TextBlock::Plain(s) => emit_plain(
                &s,
                &mut state,
                &mut any_non_ws_emitted,
                &mut pending_ws,
                &mut saw_nl,
                &mut line_has_non_ws,
                &mut needs_compact,
                out,
            ),
            TextBlock::Escape(EscapeKind::HardNewline | EscapeKind::SoftNewline) => emit_nl(
                &mut state,
                &mut any_non_ws_emitted,
                &mut pending_ws,
                &mut saw_nl,
                &mut line_has_non_ws,
                &mut needs_compact,
                out,
            ),
            TextBlock::Escape(EscapeKind::HardSpace) => {
                emit_hard_space(&mut state, &mut any_non_ws_emitted, &mut pending_ws, out);
            }
            TextBlock::Drawing { .. } => {
                in_drawing = true;
            }
            TextBlock::Override {
                items,
                closed: false,
            } => {
                if !in_drawing {
                    // Unclosed `{` at end of line is literal text in ASS/libass (never tags).
                    let mut lit = String::with_capacity(16);
                    lit.push('{');
                    for item in items {
                        match item {
                            OverrideItem::Comment(c) => lit.push_str(&c),
                            OverrideItem::Tag(tag) => {
                                lit.push('\\');
                                lit.push_str(&tag.name);
                                lit.push_str(&tag.raw_args);
                            }
                        }
                    }
                    // Process `\N`, `\n`, `\h` escapes inside the literal tail just like plain text.
                    let b = lit.as_bytes();
                    let mut seg_start = 0usize;
                    let mut k = 0usize;
                    while k < b.len() {
                        if b[k] == b'\\' && k + 1 < b.len() {
                            match b[k + 1] {
                                b'N' | b'n' => {
                                    emit_plain(
                                        &lit[seg_start..k],
                                        &mut state,
                                        &mut any_non_ws_emitted,
                                        &mut pending_ws,
                                        &mut saw_nl,
                                        &mut line_has_non_ws,
                                        &mut needs_compact,
                                        out,
                                    );
                                    emit_nl(
                                        &mut state,
                                        &mut any_non_ws_emitted,
                                        &mut pending_ws,
                                        &mut saw_nl,
                                        &mut line_has_non_ws,
                                        &mut needs_compact,
                                        out,
                                    );
                                    k += 2;
                                    seg_start = k;
                                    continue;
                                }
                                b'h' => {
                                    emit_plain(
                                        &lit[seg_start..k],
                                        &mut state,
                                        &mut any_non_ws_emitted,
                                        &mut pending_ws,
                                        &mut saw_nl,
                                        &mut line_has_non_ws,
                                        &mut needs_compact,
                                        out,
                                    );
                                    emit_hard_space(
                                        &mut state,
                                        &mut any_non_ws_emitted,
                                        &mut pending_ws,
                                        out,
                                    );
                                    k += 2;
                                    seg_start = k;
                                    continue;
                                }
                                _ => {}
                            }
                        }
                        k += 1;
                    }
                    emit_plain(
                        &lit[seg_start..],
                        &mut state,
                        &mut any_non_ws_emitted,
                        &mut pending_ws,
                        &mut saw_nl,
                        &mut line_has_non_ws,
                        &mut needs_compact,
                        out,
                    );
                }
            }
            TextBlock::Override {
                items,
                closed: true,
            } => {
                for item in items {
                    let OverrideItem::Tag(tag) = item else {
                        continue;
                    };
                    let raw_arg = tag.raw_args.trim();
                    match tag.name.as_str() {
                        "p" => {
                            in_drawing =
                                !raw_arg.is_empty() && raw_arg.parse::<i32>().is_ok_and(|v| v > 0);
                        }
                        "an" => {
                            if alignment_prefix.is_none()
                                && let Ok(n) = raw_arg.parse::<u8>()
                                && (1..=9).contains(&n)
                            {
                                alignment_prefix = Some(n);
                            }
                        }
                        "b" => {
                            let is_bold = raw_arg == "1"
                                || raw_arg.parse::<i32>().is_ok_and(|w| !(0..600).contains(&w));
                            state.set_simple(HtmlTagKind::Bold, is_bold, out);
                        }
                        "i" => {
                            let is_italic = raw_arg.parse::<i32>().is_ok_and(|v| v != 0);
                            state.set_simple(HtmlTagKind::Italic, is_italic, out);
                        }
                        "u" => {
                            let is_underline = raw_arg.parse::<i32>().is_ok_and(|v| v != 0);
                            state.set_simple(HtmlTagKind::Underline, is_underline, out);
                        }
                        "s" => {
                            let is_strike = raw_arg.parse::<i32>().is_ok_and(|v| v != 0);
                            state.set_simple(HtmlTagKind::Strike, is_strike, out);
                        }
                        "c" | "1c" => {
                            let next_color = ass_bgr_to_html_hex(raw_arg);
                            if state.font_color != next_color {
                                state.font_color = next_color;
                                state.font_dirty = true;
                            }
                        }
                        "fn" => {
                            let next_face = (!raw_arg.is_empty()).then(|| raw_arg.to_owned());
                            if state.font_face != next_face {
                                state.font_face = next_face;
                                state.font_dirty = true;
                            }
                        }
                        "fs" => {
                            let next_size = (!raw_arg.is_empty()
                                && raw_arg.bytes().all(|b| b.is_ascii_digit()))
                            .then(|| raw_arg.to_owned());
                            if state.font_size != next_size {
                                state.font_size = next_size;
                                state.font_dirty = true;
                            }
                        }
                        "r" => {
                            in_drawing = false;
                            state.close_all(out);
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    if needs_compact || (saw_nl && !line_has_non_ws) || (!line_has_non_ws && !out.is_empty()) {
        compact_srt_lines_in_place(out, nl);
    }
    state.close_all(out);

    if let Some(an) = alignment_prefix {
        let prefix = format!("{{\\an{an}}}");
        out.insert_str(0, &prefix);
    }
}

/// Serializes all `Dialogue` events in `script` to `SubRip` (`.srt`) format.
#[must_use]
pub fn write_srt(script: &ScriptFile) -> String {
    let nl = script.line_ending.as_str();
    let dialogues = order_dialogues(script);
    let mut out = String::with_capacity(dialogues.len() * 80);
    let mut cue_buf = String::new();
    let mut cue_num = 0usize;

    for ev in dialogues.iter() {
        cue_num += 1;
        if cue_num > 1 {
            out.push_str(nl);
        }
        let _ = write!(out, "{cue_num}{nl}");
        format_srt_time(ev.start(), &mut out);
        out.push_str(" --> ");
        format_srt_time(ev.end(), &mut out);
        out.push_str(nl);
        ass_to_srt_append(ev.text(), nl, &mut cue_buf, &mut out);
        out.push_str(nl);
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::{AssEvent, AssTime, ScriptFile};

    #[test]
    fn write_srt_collapses_blank_lines_on_fast_path_plain_and_ass_newlines_for_clean_roundtrip() {
        let mut script = ScriptFile::new_default();
        let events = script.events_section_mut().expect("events section");
        events.push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            "\n\nFast\r\n   \r\nPath\n\n".to_owned(),
        ));
        events.push_event(AssEvent::dialogue(
            AssTime::from_cs(300),
            AssTime::from_cs(400),
            "{\\an8}\\N\\N{\\i1}First\\N  \\h  \\NSecond{\\i0}\\N\\N".to_owned(),
        ));
        events.push_event(AssEvent::dialogue(
            AssTime::from_cs(500),
            AssTime::from_cs(600),
            "{}Raw\n\n\r   \nLine".to_owned(),
        ));
        events.push_event(AssEvent::dialogue(
            AssTime::from_cs(700),
            AssTime::from_cs(800),
            "{\\i1}Top\\N\\NBottom\\N\\N{\\i0}\\N".to_owned(),
        ));

        let srt = write_srt(&script);
        assert!(!srt.contains("\r\n\r\n\r\n") && !srt.contains("\n\n\n"));
        let (roundtrip, warnings) = open_srt(&srt).expect("open_srt");
        assert!(warnings.is_empty(), "warnings: {warnings:?}");
        let texts: Vec<&str> = roundtrip.events().map(AssEvent::text).collect();
        assert_eq!(
            texts,
            vec![
                "Fast\\NPath",
                "{\\an8}{\\i1}First\\NSecond{\\i0}",
                "Raw\\NLine",
                "{\\i1}Top\\NBottom\\N{\\i0}",
            ]
        );
    }

    #[test]
    fn srt_export_defers_leading_blank_lines_inside_tags_and_compacts_in_linear_time() {
        let mut script = ScriptFile::new_default();
        script.line_ending = LineEnding::Lf;
        let events = script.events_section_mut().expect("events");
        events.push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            r"{\i1}\N\NHi{\i0}".to_owned(),
        ));
        events.push_event(AssEvent::dialogue(
            AssTime::from_cs(300),
            AssTime::from_cs(400),
            "{\\i1}  \\h\n\nHi{\\i0}".to_owned(),
        ));
        events.push_event(AssEvent::dialogue(
            AssTime::from_cs(500),
            AssTime::from_cs(600),
            r"{\i1}\N\N{\i0}".to_owned(),
        ));
        let srt = write_srt(&script);
        assert!(
            srt.contains("1\n00:00:01,000 --> 00:00:02,000\n<i>Hi</i>\n"),
            "{srt:?}"
        );
        assert!(
            srt.contains("2\n00:00:03,000 --> 00:00:04,000\n<i>Hi</i>\n"),
            "{srt:?}"
        );
        assert!(
            srt.contains("3\n00:00:05,000 --> 00:00:06,000\n\n"),
            "{srt:?}"
        );

        // 100k `a\N\N` must compact in single-pass O(n) (< 20 ms).
        let mut big = ScriptFile::new_default();
        big.line_ending = LineEnding::Lf;
        big.events_section_mut()
            .expect("events")
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(100),
                r"a\N\N".repeat(100_000),
            ));
        let _ = write_srt(&big);
        let min_ms = (0..3)
            .map(|_| {
                let t0 = std::time::Instant::now();
                let out = write_srt(&big);
                let dt = t0.elapsed().as_millis();
                assert!(!out.contains("\n\na\n"));
                dt
            })
            .min()
            .unwrap_or_default();
        let budget_ms = if cfg!(debug_assertions) { 500 } else { 20 };
        assert!(
            min_ms < budget_ms,
            "100k `a\\N\\N` SRT export min-of-3 took {min_ms}ms (expected < {budget_ms}ms)"
        );
        let big_srt = write_srt(&big);
        assert!(!big_srt.contains("\n\na\n"));
        assert!(big_srt.contains("a\na\n"));

        // 200k repeated `<br ` before `>` must stay linear time.
        let mut pathological = format!(
            "1\n00:00:01,000 --> 00:00:02,000\n{}>\n",
            "<br ".repeat(50_000)
        );
        pathological.push_str(&"<br ".repeat(50_000));
        let _ = open_srt(&pathological).expect("pathological br");
        let min_br_ms = (0..3)
            .map(|_| {
                let t_br = std::time::Instant::now();
                let (parsed_br, _) = open_srt(&pathological).expect("pathological br");
                assert_eq!(parsed_br.events().count(), 1);
                t_br.elapsed().as_millis()
            })
            .min()
            .unwrap_or_default();
        let br_budget_ms = if cfg!(debug_assertions) { 400 } else { 40 };
        assert!(
            min_br_ms < br_budget_ms,
            "preprocess_srt_br min-of-3 took {min_br_ms}ms (expected < {br_budget_ms}ms)"
        );
    }

    #[test]
    fn opus_46_srt_export_preserves_unclosed_brace_as_literal() {
        let mut script = ScriptFile::new_default();
        script.line_ending = LineEnding::Lf;
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(300),
                r"Note: set {x\Nnext",
            ));
        let srt = write_srt(&script);
        assert!(srt.contains("Note: set {x\nnext"), "got: {srt:?}");
    }
}
