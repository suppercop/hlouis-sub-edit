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
use ass_core::tags::{EscapeKind, OverrideItem, TextBlock, parse_text_blocks};
use ass_core::{AssEvent, AssTime, EventKind, LineEnding, ScriptFile};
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
    if m >= 60 || sec >= 60 {
        return None;
    }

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

    let total_sec = h.checked_mul(3600)?.checked_add(m * 60)?.checked_add(sec)?;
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
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<'
            && i + 3 < bytes.len()
            && bytes[i + 1].eq_ignore_ascii_case(&b'b')
            && bytes[i + 2].eq_ignore_ascii_case(&b'r')
            && let Some(rel_gt) = bytes[i + 3..].iter().position(|&b| b == b'>')
        {
            let between = input[i + 3..i + 3 + rel_gt].trim();
            if between.is_empty() || between == "/" {
                while out.ends_with([' ', '\t']) {
                    out.pop();
                }
                out.push('\n');
                i += 3 + rel_gt + 1;
                continue;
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
    if text.is_empty() {
        return Err(SubtitleFormatError::EmptyInput);
    }

    let (has_bom, body) = match text.strip_prefix('\u{FEFF}') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let line_ending = if body.contains("\r\n") {
        LineEnding::CrLf
    } else {
        LineEnding::Lf
    };

    let lines: Vec<&str> = body.split('\n').map(|l| l.trim_end_matches('\r')).collect();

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

#[derive(Clone, PartialEq, Eq)]
enum HtmlTagKind {
    Bold,
    Italic,
    Underline,
    Strike,
    Font,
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
    font_color: Option<String>,
    font_face: Option<String>,
    font_size: Option<String>,
    font_dirty: bool,
}

impl SrtWriteState {
    fn is_open(&self, kind: &HtmlTagKind) -> bool {
        self.stack.iter().any(|t| &t.kind == kind)
    }

    fn open_simple(&mut self, kind: HtmlTagKind, open_tag: &str, out: &mut String) {
        if self.is_open(&kind) {
            return;
        }
        out.push_str(open_tag);
        self.stack.push(OpenHtmlTag {
            kind,
            open_tag: open_tag.to_owned(),
        });
    }

    fn close_kind(&mut self, kind: &HtmlTagKind, out: &mut String) {
        let Some(pos) = self.stack.iter().rposition(|t| &t.kind == kind) else {
            return;
        };
        let mut reopen = Vec::with_capacity(self.stack.len().saturating_sub(pos + 1));
        while self.stack.len() > pos {
            if let Some(top) = self.stack.pop() {
                out.push_str(top.close_str());
                if &top.kind != kind {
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
        self.close_kind(&HtmlTagKind::Font, out);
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
    if !out.split(nl).any(|line| line.trim().is_empty()) {
        return;
    }

    // Step 1: strip leading blank/whitespace-only lines (or clear if every line is blank).
    let mut seg_start = 0usize;
    loop {
        if let Some(rel) = out[seg_start..].find(nl) {
            let seg_end = seg_start + rel;
            if out[seg_start..seg_end].trim().is_empty() {
                seg_start = seg_end + nl.len();
            } else {
                break;
            }
        } else if out[seg_start..].trim().is_empty() {
            out.clear();
            return;
        } else {
            break;
        }
    }
    if seg_start > 0 {
        out.drain(0..seg_start);
    }

    // Step 2: strip trailing blank/whitespace-only lines (line 0 is guaranteed non-blank).
    while let Some(pos) = out.rfind(nl) {
        if out[pos + nl.len()..].trim().is_empty() {
            out.truncate(pos);
        } else {
            break;
        }
    }

    // Step 3: strip interior blank/whitespace-only lines between non-blank lines.
    let Some(first_nl) = out.find(nl) else {
        return;
    };
    let mut cursor = first_nl + nl.len();
    while let Some(rel) = out[cursor..].find(nl) {
        let seg_end = cursor + rel;
        if out[cursor..seg_end].trim().is_empty() {
            out.drain(cursor..seg_end + nl.len());
        } else {
            cursor = seg_end + nl.len();
        }
    }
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
    let mut saw_nl = false;
    let mut line_has_non_ws = false;
    let mut needs_compact = false;

    for block in parse_text_blocks(text) {
        match block {
            TextBlock::Plain(s) => {
                if !s.is_empty() {
                    state.sync_font(out);
                    if s.as_bytes().iter().any(|&b| b == b'\n' || b == b'\r') {
                        saw_nl = true;
                        needs_compact = true;
                        push_normalized_raw_lines(out, &s, nl, false);
                    } else {
                        if !line_has_non_ws
                            && (matches!(s.as_bytes().first(), Some(b'!'..=b'~'))
                                || !s.trim().is_empty())
                        {
                            line_has_non_ws = true;
                        }
                        out.push_str(&s);
                    }
                }
            }
            TextBlock::Escape(EscapeKind::HardNewline | EscapeKind::SoftNewline) => {
                state.sync_font(out);
                if !line_has_non_ws {
                    needs_compact = true;
                }
                saw_nl = true;
                line_has_non_ws = false;
                out.push_str(nl);
            }
            TextBlock::Escape(EscapeKind::HardSpace) => {
                state.sync_font(out);
                out.push(' ');
            }
            TextBlock::Drawing { .. } => {}
            TextBlock::Override { items, closed: _ } => {
                for item in items {
                    let OverrideItem::Tag(tag) = item else {
                        continue;
                    };
                    let raw_arg = tag.raw_args.trim();
                    match tag.name.as_str() {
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
                            if is_bold {
                                state.open_simple(HtmlTagKind::Bold, "<b>", out);
                            } else {
                                state.close_kind(&HtmlTagKind::Bold, out);
                            }
                        }
                        "i" => {
                            if raw_arg.parse::<i32>().is_ok_and(|v| v != 0) {
                                state.open_simple(HtmlTagKind::Italic, "<i>", out);
                            } else {
                                state.close_kind(&HtmlTagKind::Italic, out);
                            }
                        }
                        "u" => {
                            if raw_arg.parse::<i32>().is_ok_and(|v| v != 0) {
                                state.open_simple(HtmlTagKind::Underline, "<u>", out);
                            } else {
                                state.close_kind(&HtmlTagKind::Underline, out);
                            }
                        }
                        "s" => {
                            if raw_arg.parse::<i32>().is_ok_and(|v| v != 0) {
                                state.open_simple(HtmlTagKind::Strike, "<s>", out);
                            } else {
                                state.close_kind(&HtmlTagKind::Strike, out);
                            }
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
                        "r" => state.close_all(out),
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
    let event_count = script
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);
    let mut out = String::with_capacity(event_count * 80);
    let mut cue_buf = String::new();
    let mut cue_num = 0usize;

    for ev in script.events() {
        if ev.kind() != EventKind::Dialogue {
            continue;
        }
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
}
