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

fn collect_srt_cue_text<'a>(lines: &[&'a str], mut i: usize) -> (Vec<&'a str>, usize) {
    let mut text_lines = Vec::new();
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
        if cur_trim.bytes().all(|b| b.is_ascii_digit())
            && i + 1 < lines.len()
            && parse_srt_timing_line(lines[i + 1].trim()).is_some()
        {
            break;
        }
        text_lines.push(cur);
        i += 1;
    }
    (text_lines, i)
}

/// Parses an SRT subtitle string into an ASS [`ScriptFile`].
///
/// Tolerates UTF-8 BOM, CRLF/LF, missing blank lines between cues, and inline HTML formatting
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

    let lines: Vec<&str> = body
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();

    let mut script = ScriptFile::new_default();
    script.has_bom = has_bom;
    script.line_ending = line_ending;
    let mut warnings = Vec::new();
    let mut events = Vec::new();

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

        let (text_lines, next_i) = collect_srt_cue_text(&lines, timing_idx + 1);
        i = next_i;
        let joined = text_lines.join(r"\N");
        let ass_text = srt_html_to_ass(&joined);
        events.push(EventEntry::Event(AssEvent {
            stable_id: crate::model::next_event_id(),
            kind: EventKind::Dialogue,
            clean_flags: CLEAN_TEXT_NO_CRLF | CLEAN_CSV_FIELDS,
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

#[derive(Default)]
struct FontFrame {
    color: Option<String>,
    face: Option<String>,
    size: Option<String>,
}

fn srt_html_to_ass(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let mut font_stack: Vec<FontFrame> = Vec::new();

    while let Some(lt) = rest.find('<') {
        out.push_str(&rest[..lt]);
        let after_lt = &rest[lt + 1..];
        let Some(gt) = after_lt.find('>') else {
            out.push_str(&rest[lt..]);
            return out;
        };
        let tag_content = after_lt[..gt].trim();
        let lower = tag_content.to_ascii_lowercase();

        match lower.as_str() {
            "i" => out.push_str(r"{\i1}"),
            "/i" => out.push_str(r"{\i0}"),
            "b" => out.push_str(r"{\b1}"),
            "/b" => out.push_str(r"{\b0}"),
            "u" => out.push_str(r"{\u1}"),
            "/u" => out.push_str(r"{\u0}"),
            "s" => out.push_str(r"{\s1}"),
            "/s" => out.push_str(r"{\s0}"),
            "br" | "br/" | "br /" => out.push_str(r"\N"),
            "/font" => {
                // Match Aegisub: ignore unmatched `</font>` when the font stack is empty.
                if let Some(popped) = font_stack.pop() {
                    let mut tags = String::new();
                    if popped.color.is_some() {
                        if let Some(prev) = font_stack.iter().rev().find_map(|f| f.color.as_deref())
                        {
                            let _ = write!(tags, r"\c&H{prev}&");
                        } else {
                            tags.push_str(r"\c");
                        }
                    }
                    if popped.face.is_some() {
                        if let Some(prev) = font_stack.iter().rev().find_map(|f| f.face.as_deref())
                        {
                            let _ = write!(tags, r"\fn{prev}");
                        } else {
                            tags.push_str(r"\fn");
                        }
                    }
                    if popped.size.is_some() {
                        if let Some(prev) = font_stack.iter().rev().find_map(|f| f.size.as_deref())
                        {
                            let _ = write!(tags, r"\fs{prev}");
                        } else {
                            tags.push_str(r"\fs");
                        }
                    }
                    if !tags.is_empty() {
                        let _ = write!(out, "{{{tags}}}");
                    }
                }
            }
            _ if lower == "font"
                || (lower.starts_with("font")
                    && lower.as_bytes().get(4).is_some_and(u8::is_ascii_whitespace)) =>
            {
                let color = extract_font_color_bgr(tag_content);
                let face = extract_html_attr(tag_content, "face")
                    .map(|s| s.replace(['{', '}', '\\'], ""))
                    .filter(|s| !s.is_empty());
                let size = extract_html_attr(tag_content, "size")
                    .map(str::trim)
                    .filter(|s| {
                        !s.is_empty()
                            && s.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                            && s.parse::<f64>().is_ok_and(|v| v.is_finite() && v > 0.0)
                    })
                    .map(str::to_owned);
                let mut tags = String::new();
                if let Some(ref bgr) = color {
                    let _ = write!(tags, r"\c&H{bgr}&");
                }
                if let Some(ref f) = face {
                    let _ = write!(tags, r"\fn{f}");
                }
                if let Some(ref s) = size {
                    let _ = write!(tags, r"\fs{s}");
                }
                if !tags.is_empty() {
                    let _ = write!(out, "{{{tags}}}");
                }
                font_stack.push(FontFrame { color, face, size });
            }
            _ => {
                // Unknown HTML-like tag (or literal `<...>`): keep verbatim.
                out.push('<');
                out.push_str(&after_lt[..=gt]);
            }
        }
        rest = &after_lt[gt + 1..];
    }
    out.push_str(rest);
    out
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

fn extract_font_color_bgr(tag_content: &str) -> Option<String> {
    let val = extract_html_attr(tag_content, "color")?;
    let lowered = val.trim().to_ascii_lowercase();
    let hex = match lowered.as_str() {
        "white" => "FFFFFF",
        "black" => "000000",
        "red" => "FF0000",
        "green" => "008000",
        "blue" => "0000FF",
        "yellow" => "FFFF00",
        "cyan" | "aqua" => "00FFFF",
        "magenta" | "fuchsia" => "FF00FF",
        "orange" => "FFA500",
        "gray" | "grey" => "808080",
        "silver" => "C0C0C0",
        "purple" => "800080",
        "lime" => "00FF00",
        "navy" => "000080",
        "teal" => "008080",
        "maroon" => "800000",
        "olive" => "808000",
        other => other.strip_prefix('#').unwrap_or(other),
    };

    if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        let r = &hex[0..2];
        let g = &hex[2..4];
        let b = &hex[4..6];
        Some(format!("{b}{g}{r}").to_ascii_uppercase())
    } else if hex.len() == 3 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        let hb = hex.as_bytes();
        let r = hb[0] as char;
        let g = hb[1] as char;
        let b = hb[2] as char;
        Some(format!("{b}{b}{g}{g}{r}{r}").to_ascii_uppercase())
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

fn ass_to_srt_html(text: &str, nl: &str) -> String {
    let blocks = parse_text_blocks(text);
    let mut out = String::with_capacity(text.len());
    let mut tags = SrtTagState::default();
    let mut last_was_newline = false;

    for block in &blocks {
        match block {
            TextBlock::Plain(s) => {
                if !s.is_empty() {
                    out.push_str(s);
                    last_was_newline = false;
                }
            }
            TextBlock::Escape(EscapeKind::HardNewline | EscapeKind::SoftNewline) => {
                if !last_was_newline && !out.is_empty() {
                    out.push_str(nl);
                    last_was_newline = true;
                }
            }
            TextBlock::Escape(EscapeKind::HardSpace) => {
                out.push(' ');
                last_was_newline = false;
            }
            TextBlock::Drawing { .. } => {}
            TextBlock::Override { items, .. } => {
                for item in items {
                    let OverrideItem::Tag(tag) = item else {
                        continue;
                    };
                    match tag.name.as_str() {
                        "r" => tags.close_all(&mut out),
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
    }
}
