//! `SubRip` (`.srt`) reader and writer with HTML-style formatting <-> ASS override conversion.

use crate::charset::{DetectedEncoding, decode_bytes};
use crate::model::{
    AssEvent, CLEAN_CSV_FIELDS, CLEAN_TEXT_NO_CRLF, EventEntry, EventKind, LineEnding, ScriptFile,
    SmallStr,
};
use crate::tags::{EscapeKind, OverrideItem, TextBlock, parse_text_blocks};
use crate::time::AssTime;
use crate::{ParseOutcome, ParseWarning};
use std::fmt::Write as _;

/// Decodes raw bytes with charset detection and parses them as an SRT file into a [`ScriptFile`].
#[must_use]
pub fn parse_srt_bytes(bytes: &[u8]) -> (ParseOutcome<ScriptFile>, DetectedEncoding) {
    let (text, encoding) = decode_bytes(bytes);
    let mut outcome = parse_srt(&text);
    outcome.value.has_bom = encoding.has_bom;
    if encoding.had_errors {
        outcome.warnings.push(ParseWarning {
            line: 1,
            message: format!(
                "encoding `{}` contained invalid byte sequences replaced with U+FFFD",
                encoding.name
            ),
        });
    }
    (outcome, encoding)
}

fn split_srt_lines<'a>(body: &'a str, lines: &mut Vec<&'a str>) {
    lines.clear();
    let bytes = body.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                lines.push(&body[start..i]);
                i += 1;
                start = i;
            }
            b'\r' => {
                lines.push(&body[start..i]);
                i += 1;
                if i < bytes.len() && bytes[i] == b'\n' {
                    i += 1;
                }
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < body.len() {
        lines.push(&body[start..]);
    }
}

fn collect_srt_cue_text(lines: &[&str], mut i: usize) -> (usize, usize, usize) {
    let start = i;
    while i < lines.len() {
        let cur = lines[i];
        let cur_trim = cur.trim();
        if cur_trim.is_empty() {
            let end = i;
            i += 1;
            return (start, end, i);
        }
        if parse_srt_timing_line(cur_trim).is_some() {
            break;
        }
        if cur_trim.bytes().all(|b| b.is_ascii_digit())
            && i + 1 < lines.len()
            && parse_srt_timing_line(lines[i + 1].trim()).is_some()
        {
            break;
        }
        i += 1;
    }
    (start, i, i)
}

/// Parses an SRT subtitle string into an ASS [`ScriptFile`].
///
/// Tolerates UTF-8 BOM, CRLF/LF/CR, missing blank lines between cues, and inline HTML formatting
/// (`<i>`, `<b>`, `<u>`, `<s>`, `<br>`, `<font color="..." face="..." size="...">`).
#[must_use]
pub fn parse_srt(input: &str) -> ParseOutcome<ScriptFile> {
    let (has_bom, body) = match input.strip_prefix('\u{FEFF}') {
        Some(rest) => (true, rest),
        None => (false, input),
    };

    let line_ending = if let Some(pos) = body.find('\n') {
        if pos > 0 && body.as_bytes()[pos - 1] == b'\r' {
            LineEnding::CrLf
        } else {
            LineEnding::Lf
        }
    } else {
        LineEnding::Lf
    };

    let mut lines = Vec::new();
    split_srt_lines(body, &mut lines);

    let mut script = ScriptFile::new_default();
    script.has_bom = has_bom;
    script.line_ending = line_ending;
    let mut warnings = Vec::new();
    let mut events = Vec::new();
    let mut joined_buf = String::new();
    let mut out_buf = String::new();
    let mut scratch = SrtHtmlScratch::default();

    let mut i = 0usize;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        let timing_idx = if parse_srt_timing_line(trimmed).is_some() {
            i
        } else if trimmed.bytes().all(|b| b.is_ascii_digit())
            && i + 1 < lines.len()
            && parse_srt_timing_line(lines[i + 1].trim()).is_some()
        {
            i + 1
        } else {
            warnings.push(ParseWarning {
                line: i + 1,
                message: format!("unexpected SRT line outside cue: `{trimmed}`"),
            });
            i += 1;
            continue;
        };

        let Some((start, end)) = parse_srt_timing_line(lines[timing_idx].trim()) else {
            i = timing_idx + 1;
            continue;
        };
        if end < start {
            warnings.push(ParseWarning {
                line: timing_idx + 1,
                message: format!("SRT cue end timestamp ({end}) is earlier than start ({start})"),
            });
        }

        let (text_start, text_end, next_i) = collect_srt_cue_text(&lines, timing_idx + 1);
        i = next_i;
        joined_buf.clear();
        for (idx, line) in lines[text_start..text_end].iter().enumerate() {
            if idx > 0 {
                joined_buf.push_str(r"\N");
            }
            joined_buf.push_str(line);
        }
        srt_html_to_ass_into(&joined_buf, &mut out_buf, &mut scratch);
        let clean_flags = (if out_buf.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
            CLEAN_CSV_FIELDS
        } else {
            CLEAN_TEXT_NO_CRLF | CLEAN_CSV_FIELDS
        }) | crate::model::extradata_prefix_flag(&out_buf);
        let ass_text = out_buf.clone();
        events.push(EventEntry::Event(AssEvent {
            stable_id: crate::model::next_event_id(),
            kind: EventKind::Dialogue,
            clean_flags,
            layer: 0,
            start,
            end,
            style: SmallStr::DEFAULT_STYLE,
            name: SmallStr::EMPTY,
            margin_l: 0,
            margin_r: 0,
            margin_v: 0,
            effect: SmallStr::EMPTY,
            text: ass_text,
            raw_line: None,
            extra_fields: None,
        }));
    }

    if events.is_empty() {
        warnings.push(ParseWarning {
            line: 1,
            message: "SRT file contains 0 subtitle cues".to_owned(),
        });
    }

    script.ensure_events_section_mut().set_entries(events);
    ParseOutcome {
        value: script,
        warnings,
    }
}

/// Serializes all `Dialogue` events in `script` to SRT format, converting basic ASS tags
/// (`\i`, `\b`, `\u`, `\s`, `\c`/`\1c`, `\r`, `\N`/`\n`) back to SRT HTML formatting.
#[must_use]
pub fn write_srt(script: &ScriptFile) -> String {
    let nl = script.line_ending.as_str();
    let mut out = String::new();
    let mut cue_num = 0usize;

    for ev in script.events() {
        if ev.kind != EventKind::Dialogue {
            continue;
        }
        cue_num += 1;
        if cue_num > 1 {
            out.push_str(nl);
        }
        let _ = write!(
            out,
            "{cue_num}{nl}{} --> {}{nl}{}{nl}",
            ev.start.to_srt_string(),
            ev.end.to_srt_string(),
            ass_to_srt_html(&ev.text, nl)
        );
    }

    out
}

fn parse_srt_timing_line(line: &str) -> Option<(AssTime, AssTime)> {
    let (lhs, rhs) = line.split_once("-->")?;
    let start = AssTime::parse_srt(lhs)?;
    // Ignore optional trailing positioning coordinates (e.g. "X1:...").
    let end_token = rhs.split_whitespace().next()?;
    let end = AssTime::parse_srt(end_token)?;
    Some((start, end))
}

#[derive(Clone, Copy, Default)]
struct FontFrame {
    color: Option<[u8; 6]>,
    face: Option<(usize, usize)>,
    size: Option<(usize, usize)>,
}

#[derive(Default)]
struct SrtHtmlScratch {
    font_stack: Vec<FontFrame>,
    tags: String,
    arena: String,
}

fn push_arena_slice(arena: &mut String, text: &str, strip_ass_delims: bool) -> (usize, usize) {
    let start = arena.len();
    if strip_ass_delims {
        for ch in text.chars() {
            if !matches!(ch, '{' | '}' | '\\') {
                arena.push(ch);
            }
        }
    } else {
        arena.push_str(text);
    }
    (start, arena.len())
}

fn emit_font_close_tag(out: &mut String, scratch: &mut SrtHtmlScratch) {
    // Match Aegisub: ignore unmatched `</font>` when the font stack is empty.
    let Some(popped) = scratch.font_stack.pop() else {
        return;
    };
    scratch.tags.clear();
    if popped.color.is_some() {
        if let Some(prev) = scratch.font_stack.iter().rev().find_map(|f| f.color) {
            scratch.tags.push_str(r"\c&H");
            if let Ok(hex) = std::str::from_utf8(&prev) {
                scratch.tags.push_str(hex);
            }
            scratch.tags.push('&');
        } else {
            scratch.tags.push_str(r"\c");
        }
    }
    if popped.face.is_some() {
        if let Some((s, e)) = scratch.font_stack.iter().rev().find_map(|f| f.face) {
            scratch.tags.push_str(r"\fn");
            scratch.tags.push_str(&scratch.arena[s..e]);
        } else {
            scratch.tags.push_str(r"\fn");
        }
    }
    if popped.size.is_some() {
        if let Some((s, e)) = scratch.font_stack.iter().rev().find_map(|f| f.size) {
            scratch.tags.push_str(r"\fs");
            scratch.tags.push_str(&scratch.arena[s..e]);
        } else {
            scratch.tags.push_str(r"\fs");
        }
    }
    if !scratch.tags.is_empty() {
        out.push('{');
        out.push_str(&scratch.tags);
        out.push('}');
    }
}

fn emit_font_open_tag(tag_content: &str, out: &mut String, scratch: &mut SrtHtmlScratch) {
    let color = extract_font_color_bgr(tag_content);
    let face = extract_html_attr(tag_content, "face")
        .map(|s| push_arena_slice(&mut scratch.arena, s, true))
        .filter(|(s, e)| s < e);
    let size = extract_html_attr(tag_content, "size")
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && s.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                && s.parse::<f64>().is_ok_and(|v| v.is_finite() && v > 0.0)
        })
        .map(|s| push_arena_slice(&mut scratch.arena, s, false));
    scratch.tags.clear();
    if let Some(bgr) = color {
        scratch.tags.push_str(r"\c&H");
        if let Ok(hex) = std::str::from_utf8(&bgr) {
            scratch.tags.push_str(hex);
        }
        scratch.tags.push('&');
    }
    if let Some((s, e)) = face {
        scratch.tags.push_str(r"\fn");
        scratch.tags.push_str(&scratch.arena[s..e]);
    }
    if let Some((s, e)) = size {
        scratch.tags.push_str(r"\fs");
        scratch.tags.push_str(&scratch.arena[s..e]);
    }
    if !scratch.tags.is_empty() {
        out.push('{');
        out.push_str(&scratch.tags);
        out.push('}');
    }
    scratch.font_stack.push(FontFrame { color, face, size });
}

fn srt_html_to_ass_into(input: &str, out: &mut String, scratch: &mut SrtHtmlScratch) {
    out.clear();
    if !input.as_bytes().contains(&b'<') {
        out.push_str(input);
        return;
    }
    scratch.font_stack.clear();
    scratch.arena.clear();
    let mut pos = 0usize;
    let mut cached_gt: Option<usize> = None;

    let bytes = input.as_bytes();
    while let Some(rel_lt) = input[pos..].find('<') {
        let lt = pos + rel_lt;
        out.push_str(&input[pos..lt]);
        let after_lt = lt + 1;
        // Fast-skip contiguous `<` runs (`<<<...<tag>`): no valid HTML tag begins with `'<'`,
        // so all leading `'<'` except the last in a contiguous run are guaranteed literal.
        if bytes.get(after_lt) == Some(&b'<') {
            let mut run_end = after_lt + 1;
            while bytes.get(run_end) == Some(&b'<') {
                run_end += 1;
            }
            out.push_str(&input[lt..run_end - 1]);
            pos = run_end - 1;
            continue;
        }
        let gt = match cached_gt {
            Some(g) if g >= after_lt => g,
            _ => {
                if let Some(rel_gt) = input[after_lt..].find('>') {
                    let g = after_lt + rel_gt;
                    cached_gt = Some(g);
                    g
                } else {
                    out.push_str(&input[lt..]);
                    return;
                }
            }
        };
        let tag_content = input[after_lt..gt].trim();
        let can_match_tag = tag_content.as_bytes().first().is_some_and(|&b| {
            matches!(
                b,
                b'i' | b'I' | b'b' | b'B' | b'u' | b'U' | b's' | b'S' | b'f' | b'F' | b'/'
            )
        });

        if !can_match_tag {
            out.push('<');
            pos = after_lt;
            continue;
        } else if tag_content.eq_ignore_ascii_case("i") {
            out.push_str(r"{\i1}");
        } else if tag_content.eq_ignore_ascii_case("/i") {
            out.push_str(r"{\i0}");
        } else if tag_content.eq_ignore_ascii_case("b") {
            out.push_str(r"{\b1}");
        } else if tag_content.eq_ignore_ascii_case("/b") {
            out.push_str(r"{\b0}");
        } else if tag_content.eq_ignore_ascii_case("u") {
            out.push_str(r"{\u1}");
        } else if tag_content.eq_ignore_ascii_case("/u") {
            out.push_str(r"{\u0}");
        } else if tag_content.eq_ignore_ascii_case("s") {
            out.push_str(r"{\s1}");
        } else if tag_content.eq_ignore_ascii_case("/s") {
            out.push_str(r"{\s0}");
        } else if tag_content.eq_ignore_ascii_case("br")
            || tag_content.eq_ignore_ascii_case("br/")
            || tag_content.eq_ignore_ascii_case("br /")
        {
            out.push_str(r"\N");
        } else if tag_content.eq_ignore_ascii_case("/font") {
            emit_font_close_tag(out, scratch);
        } else if tag_content
            .as_bytes()
            .get(..4)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"font"))
            && tag_content
                .as_bytes()
                .get(4)
                .is_none_or(u8::is_ascii_whitespace)
        {
            emit_font_open_tag(tag_content, out, scratch);
        } else {
            // Unrecognized `<...`: emit literal `'<'` and advance by 1 byte so a stray `<`
            // never swallows a following valid HTML tag (e.g. `"a < b <b>hi</b>"`).
            out.push('<');
            pos = after_lt;
            continue;
        }
        pos = gt + 1;
    }
    out.push_str(&input[pos..]);
}

/// Parses HTML attributes from `tag_content` (e.g. `font color="#F00" face="Arial"`), skipping
/// quoted attribute values so `attr=` inside another attribute's value is never matched.
fn extract_html_attr<'a>(tag_content: &'a str, attr: &str) -> Option<&'a str> {
    let bytes = tag_content.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    // Skip tag name (e.g. "font").
    while i < len && !bytes[i].is_ascii_whitespace() {
        i += 1;
    }

    while i < len {
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= len {
            break;
        }
        let name_start = i;
        while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' && bytes[i] != b'/' {
            i += 1;
        }
        let name = &tag_content[name_start..i];
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len || bytes[i] != b'=' {
            continue;
        }
        i += 1; // consume '='
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        let val = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            i += 1;
            let val_start = i;
            while i < len && bytes[i] != quote {
                i += 1;
            }
            let v = &tag_content[val_start..i];
            if i < len {
                i += 1; // consume closing quote
            }
            v
        } else {
            let val_start = i;
            while i < len && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            &tag_content[val_start..i]
        };

        if name.eq_ignore_ascii_case(attr) {
            return Some(val);
        }
    }
    None
}

fn extract_font_color_bgr(tag_content: &str) -> Option<[u8; 6]> {
    let val = extract_html_attr(tag_content, "color")?.trim();
    let named = if val.eq_ignore_ascii_case("white") {
        Some(*b"FFFFFF")
    } else if val.eq_ignore_ascii_case("black") {
        Some(*b"000000")
    } else if val.eq_ignore_ascii_case("red") {
        Some(*b"0000FF")
    } else if val.eq_ignore_ascii_case("green") {
        Some(*b"008000")
    } else if val.eq_ignore_ascii_case("blue") {
        Some(*b"FF0000")
    } else if val.eq_ignore_ascii_case("yellow") {
        Some(*b"00FFFF")
    } else if val.eq_ignore_ascii_case("cyan") || val.eq_ignore_ascii_case("aqua") {
        Some(*b"FFFF00")
    } else if val.eq_ignore_ascii_case("magenta") || val.eq_ignore_ascii_case("fuchsia") {
        Some(*b"FF00FF")
    } else if val.eq_ignore_ascii_case("orange") {
        Some(*b"00A5FF")
    } else if val.eq_ignore_ascii_case("gray") || val.eq_ignore_ascii_case("grey") {
        Some(*b"808080")
    } else if val.eq_ignore_ascii_case("silver") {
        Some(*b"C0C0C0")
    } else if val.eq_ignore_ascii_case("purple") {
        Some(*b"800080")
    } else if val.eq_ignore_ascii_case("lime") {
        Some(*b"00FF00")
    } else if val.eq_ignore_ascii_case("navy") {
        Some(*b"800000")
    } else if val.eq_ignore_ascii_case("teal") {
        Some(*b"808000")
    } else if val.eq_ignore_ascii_case("maroon") {
        Some(*b"000080")
    } else if val.eq_ignore_ascii_case("olive") {
        Some(*b"008080")
    } else {
        None
    };
    if let Some(bgr) = named {
        return Some(bgr);
    }

    let hex = val.strip_prefix('#').unwrap_or(val);
    let hb = hex.as_bytes();
    if hb.len() == 6 && hb.iter().all(u8::is_ascii_hexdigit) {
        Some([
            hb[4].to_ascii_uppercase(),
            hb[5].to_ascii_uppercase(),
            hb[2].to_ascii_uppercase(),
            hb[3].to_ascii_uppercase(),
            hb[0].to_ascii_uppercase(),
            hb[1].to_ascii_uppercase(),
        ])
    } else if hb.len() == 3 && hb.iter().all(u8::is_ascii_hexdigit) {
        let r = hb[0].to_ascii_uppercase();
        let g = hb[1].to_ascii_uppercase();
        let b = hb[2].to_ascii_uppercase();
        Some([b, b, g, g, r, r])
    } else {
        None
    }
}

#[derive(Default)]
struct SrtTagState(u8);

impl SrtTagState {
    const ITALIC: u8 = 1 << 0;
    const BOLD: u8 = 1 << 1;
    const UNDERLINE: u8 = 1 << 2;
    const STRIKE: u8 = 1 << 3;
    const FONT: u8 = 1 << 4;

    #[inline]
    fn toggle(&mut self, out: &mut String, bit: u8, on: bool, open: &str, close: &str) {
        let is_on = (self.0 & bit) != 0;
        if on && !is_on {
            out.push_str(open);
            self.0 |= bit;
        } else if !on && is_on {
            out.push_str(close);
            self.0 &= !bit;
        }
    }

    fn close_all(&mut self, out: &mut String) {
        if (self.0 & Self::FONT) != 0 {
            out.push_str("</font>");
        }
        if (self.0 & Self::STRIKE) != 0 {
            out.push_str("</s>");
        }
        if (self.0 & Self::UNDERLINE) != 0 {
            out.push_str("</u>");
        }
        if (self.0 & Self::BOLD) != 0 {
            out.push_str("</b>");
        }
        if (self.0 & Self::ITALIC) != 0 {
            out.push_str("</i>");
        }
        self.0 = 0;
    }
}

fn push_srt_literal_with_escapes(
    lit: &str,
    nl: &str,
    out: &mut String,
    last_was_newline: &mut bool,
) {
    let bytes = lit.as_bytes();
    let mut seg_start = 0usize;
    let mut k = 0usize;
    while k < bytes.len() {
        if bytes[k] == b'\\' && k + 1 < bytes.len() {
            match bytes[k + 1] {
                b'N' | b'n' => {
                    let seg = &lit[seg_start..k];
                    if !seg.is_empty() {
                        out.push_str(seg);
                        *last_was_newline = false;
                    }
                    if !*last_was_newline && !out.is_empty() {
                        out.push_str(nl);
                        *last_was_newline = true;
                    }
                    k += 2;
                    seg_start = k;
                    continue;
                }
                b'h' => {
                    let seg = &lit[seg_start..k];
                    if !seg.is_empty() {
                        out.push_str(seg);
                    }
                    out.push(' ');
                    *last_was_newline = false;
                    k += 2;
                    seg_start = k;
                    continue;
                }
                _ => {}
            }
        }
        k += 1;
    }
    let tail = &lit[seg_start..];
    if !tail.is_empty() {
        out.push_str(tail);
        *last_was_newline = false;
    }
}

#[allow(clippy::too_many_lines)]
fn ass_to_srt_html(text: &str, nl: &str) -> String {
    let blocks = parse_text_blocks(text);
    let mut out = String::with_capacity(text.len());
    let mut tags = SrtTagState::default();
    let mut last_was_newline = false;
    let mut in_drawing = false;

    for block in &blocks {
        match block {
            TextBlock::Plain(s) => {
                if !in_drawing && !s.is_empty() {
                    out.push_str(s);
                    last_was_newline = false;
                }
            }
            TextBlock::Escape(EscapeKind::HardNewline | EscapeKind::SoftNewline) => {
                if !in_drawing && !last_was_newline && !out.is_empty() {
                    out.push_str(nl);
                    last_was_newline = true;
                }
            }
            TextBlock::Escape(EscapeKind::HardSpace) => {
                if !in_drawing {
                    out.push(' ');
                    last_was_newline = false;
                }
            }
            TextBlock::Drawing { .. } => {
                in_drawing = true;
            }
            TextBlock::Override {
                items,
                closed: false,
            } => {
                if !in_drawing {
                    let mut lit = String::with_capacity(16);
                    lit.push('{');
                    for item in items {
                        match item {
                            OverrideItem::Comment(c) => lit.push_str(c),
                            OverrideItem::Tag(tag) => {
                                lit.push('\\');
                                lit.push_str(&tag.name);
                                lit.push_str(&tag.raw_args);
                            }
                        }
                    }
                    push_srt_literal_with_escapes(&lit, nl, &mut out, &mut last_was_newline);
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
                    match tag.name.as_str() {
                        "p" => {
                            let arg = tag.raw_args.trim();
                            if arg.is_empty() {
                                in_drawing = false;
                            } else if let Ok(v) = arg.parse::<i64>() {
                                in_drawing = v > 0;
                            }
                        }
                        "r" => {
                            in_drawing = false;
                            tags.close_all(&mut out);
                        }
                        "i" => {
                            let on = tag.raw_args.trim().parse::<i32>().is_ok_and(|v| v != 0);
                            tags.toggle(&mut out, SrtTagState::ITALIC, on, "<i>", "</i>");
                        }
                        "b" => {
                            let arg = tag.raw_args.trim();
                            let on = arg == "1"
                                || arg.parse::<i32>().is_ok_and(|w| !(0..600).contains(&w));
                            tags.toggle(&mut out, SrtTagState::BOLD, on, "<b>", "</b>");
                        }
                        "u" => {
                            let on = tag.raw_args.trim().parse::<i32>().is_ok_and(|v| v != 0);
                            tags.toggle(&mut out, SrtTagState::UNDERLINE, on, "<u>", "</u>");
                        }
                        "s" => {
                            let on = tag.raw_args.trim().parse::<i32>().is_ok_and(|v| v != 0);
                            tags.toggle(&mut out, SrtTagState::STRIKE, on, "<s>", "</s>");
                        }
                        "c" | "1c" => {
                            if let Some(rgb) = ass_bgr_to_hex_rgb(&tag.raw_args) {
                                if (tags.0 & SrtTagState::FONT) != 0 {
                                    out.push_str("</font>");
                                }
                                let _ = write!(out, "<font color=\"#{rgb}\">");
                                tags.0 |= SrtTagState::FONT;
                            } else if (tags.0 & SrtTagState::FONT) != 0 {
                                out.push_str("</font>");
                                tags.0 &= !SrtTagState::FONT;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    tags.close_all(&mut out);
    out
}

fn ass_bgr_to_hex_rgb(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim()
        .trim_start_matches("&H")
        .trim_start_matches("&h")
        .trim_end_matches('&');
    if trimmed.is_empty() || trimmed.len() > 8 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let val = u32::from_str_radix(trimmed, 16).ok()?;
    let b = (val >> 16) & 0xFF;
    let g = (val >> 8) & 0xFF;
    let r = val & 0xFF;
    Some(format!("{r:02X}{g:02X}{b:02X}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_srt_with_bom_missing_blank_lines_and_html_tags() {
        let srt = "\u{FEFF}1\r\n00:00:01,000 --> 00:00:03,500\r\n<i>Hello</i> <b>World</b>\r\n2\r\n00:00:04,000 --> 00:00:06,250\r\n<font color=\"#FF8000\">Orange</font> <u>line</u>\r\nSecond row\r\n";
        let outcome = parse_srt(srt);
        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
        let events: Vec<&AssEvent> = outcome.value.events().collect();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].start, AssTime::from_cs(100));
        assert_eq!(events[0].end, AssTime::from_cs(350));
        assert_eq!(events[0].text, r"{\i1}Hello{\i0} {\b1}World{\b0}");
        assert_eq!(
            events[1].text,
            r"{\c&H0080FF&}Orange{\c} {\u1}line{\u0}\NSecond row"
        );

        let written = write_srt(&outcome.value);
        assert!(written.contains("00:00:01,000 --> 00:00:03,500"));
        assert!(written.contains("<i>Hello</i> <b>World</b>"));
        assert!(
            written.contains("<font color=\"#FF8000\">Orange</font> <u>line</u>\r\nSecond row")
        );
    }

    #[test]
    fn nested_font_face_size_reset_and_empty_srt_warnings() {
        let srt = "1\n00:00:01,000 --> 00:00:02,000\n<font color=\"#F00\" face=\"Arial\" size=\"24\">A<font color=\"blue\">B</font>C</font><br/>D\n";
        let outcome = parse_srt(srt);
        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
        let text = outcome.value.events().next().unwrap().text();
        assert_eq!(
            text,
            r"{\c&H0000FF&\fnArial\fs24}A{\c&HFF0000&}B{\c&H0000FF&}C{\c\fn\fs}\ND"
        );

        // Reset tag closes open HTML tags and consecutive \N\N never creates blank lines inside a cue.
        let mut script = ScriptFile::new_default();
        script.line_ending = LineEnding::Lf;
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(200),
                r"{\i-1\b1}Hi{\r}Plain\N\NNext",
            ));
        let out = write_srt(&script);
        assert!(out.contains("<i><b>Hi</b></i>Plain\nNext"));
        assert!(!out.contains("Plain\n\nNext"));

        // Empty SRT emits explicit warning.
        let empty = parse_srt("   \n\n");
        assert_eq!(empty.warnings.len(), 1);
    }

    #[test]
    fn font_attr_ignores_quoted_matches_handles_tabs_and_unmatched_close_font() {
        // Quoted attribute containing `color=red` must not shadow the real `color` attribute.
        let srt = "1\n00:00:01,000 --> 00:00:02,000\n<font face=\"My color=red Font\" color=\"#00FF00\">A</font>\n";
        let text = parse_srt(srt)
            .value
            .events()
            .next()
            .unwrap()
            .text()
            .to_owned();
        assert_eq!(text, r"{\c&H00FF00&\fnMy color=red Font}A{\c\fn}");

        // Tab whitespace after `<font` must be recognized.
        let srt_tab =
            "1\n00:00:01,000 --> 00:00:02,000\n<font\tcolor=\"#FF0000\" size=\"20\">Tab</font>\n";
        let text_tab = parse_srt(srt_tab)
            .value
            .events()
            .next()
            .unwrap()
            .text()
            .to_owned();
        assert_eq!(text_tab, r"{\c&H0000FF&\fs20}Tab{\c\fs}");

        // Unmatched `</font>` must be ignored (matching Aegisub), never emitting `{\c}`.
        let srt_unmatched = "1\n00:00:01,000 --> 00:00:02,000\nPlain</font> text</font>\n";
        let text_unmatched = parse_srt(srt_unmatched)
            .value
            .events()
            .next()
            .unwrap()
            .text()
            .to_owned();
        assert_eq!(text_unmatched, "Plain text");

        // Stray `<` before an HTML tag must emit literal `<` without swallowing `<b>hi</b>`.
        let srt_lt = "1\n00:00:01,000 --> 00:00:02,000\na < b <b>hi</b> & <unknown>x</unknown>\n";
        let text_lt = parse_srt(srt_lt)
            .value
            .events()
            .next()
            .unwrap()
            .text()
            .to_owned();
        assert_eq!(text_lt, r"a < b {\b1}hi{\b0} & <unknown>x</unknown>");
    }

    #[test]
    fn issue_96_multibyte_utf8_in_srt_angle_brackets_does_not_panic() {
        for tag in [
            "<chữ>",
            "<音楽>",
            "<♪♪>",
            "<font字>",
            "<font color=\"#FF0000\">字</font>",
        ] {
            let srt = format!("1\n00:00:01,000 --> 00:00:02,000\n{tag}\n");
            let outcome = parse_srt(&srt);
            assert_eq!(outcome.value.events().count(), 1, "tag={tag}");
        }
        let non_ascii_tag = parse_srt("1\n00:00:01,000 --> 00:00:02,000\n<chữ>ok\n");
        assert_eq!(
            non_ascii_tag.value.events().next().expect("ev").text(),
            "<chữ>ok"
        );

        // Invalid UTF-8 bytes decoded to U+FFFD at byte offset <= 4 inside `<...>`.
        let raw_bad = b"1\n00:00:01,000 --> 00:00:02,000\n<ab\xFFc>hi\n";
        let (bad_outcome, _) = parse_srt_bytes(raw_bad);
        assert_eq!(bad_outcome.value.events().count(), 1);
        let text = bad_outcome.value.events().next().expect("ev").text();
        assert!(text.starts_with('<') && text.ends_with(">hi"), "{text:?}");
    }

    #[test]
    fn repeated_unrecognized_lt_before_distant_gt_is_linear_time() {
        let mut payload = "<".repeat(100_000);
        payload.push_str("<b>ok</b>");
        let srt = format!("1\n00:00:01,000 --> 00:00:02,000\n{payload}\n");
        let _ = parse_srt(&srt);
        let min_elapsed = (0..3)
            .map(|_| {
                let start = std::time::Instant::now();
                let outcome = parse_srt(&srt);
                let dt = start.elapsed();
                assert_eq!(outcome.value.events().count(), 1);
                dt
            })
            .min()
            .unwrap_or_default();
        let budget_ms = if cfg!(debug_assertions) { 250 } else { 20 };
        assert!(
            min_elapsed.as_millis() < budget_ms,
            "100k `<` before `>` min-of-3 took {min_elapsed:?} (expected < {budget_ms} ms)"
        );
        let outcome = parse_srt(&srt);
        let text = outcome.value.events().next().expect("ev").text();
        assert!(text.ends_with(r"{\b1}ok{\b0}"));
        assert!(text.starts_with(&"<".repeat(100_000)));
    }
}
