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
//!    entities on read, and emits properly closed `<b>`/`<i>`/`<u>`/`<s>`/`<font>` tags on write
//!    (preventing tag bleed across cues, Aegisub bug #809).

use crate::SubtitleFormatError;
use ass_core::tags::{EscapeKind, OverrideItem, TextBlock, parse_text_blocks};
use ass_core::{AssEvent, AssTime, EventKind, LineEnding, ScriptFile};
use mkv_import::srt_text_to_ass_into;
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

/// Converts `<br>`, `<br/>`, `<br />` (case-insensitive) to `\n` before feeding `srt_text_to_ass_into`.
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

    let lines: Vec<&str> = body
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();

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
            raw_buf.push_str(cur);
            i += 1;
        }

        preprocess_srt_br(&raw_buf, &mut pre_buf);
        srt_text_to_ass_into(&pre_buf, &mut ass_buf);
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

#[derive(Default)]
#[allow(clippy::struct_excessive_bools)]
struct SrtWriteState {
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    font_open: bool,
}

impl SrtWriteState {
    fn close_all(&mut self, out: &mut String) {
        if self.font_open {
            out.push_str("</font>");
            self.font_open = false;
        }
        if self.strike {
            out.push_str("</s>");
            self.strike = false;
        }
        if self.underline {
            out.push_str("</u>");
            self.underline = false;
        }
        if self.italic {
            out.push_str("</i>");
            self.italic = false;
        }
        if self.bold {
            out.push_str("</b>");
            self.bold = false;
        }
    }
}

/// Converts ASS dialogue text into SRT cue text, preserving `{\an1}`..`{\an9}`, converting
/// `\b`/`\i`/`\u`/`\s`/`\c`/`\1c`/`\fn`/`\fs`/`\r`, converting `\N`/`\n` to `nl`, and closing
/// all opened HTML tags before end of cue.
#[allow(clippy::too_many_lines)]
fn ass_to_srt_into(text: &str, nl: &str, out: &mut String) {
    out.clear();
    if !text.as_bytes().iter().any(|&b| b == b'{' || b == b'\\') {
        out.push_str(text);
        return;
    }

    let mut state = SrtWriteState::default();
    let mut alignment_prefix: Option<u8> = None;

    for block in parse_text_blocks(text) {
        match block {
            TextBlock::Plain(s) => out.push_str(&s),
            TextBlock::Escape(EscapeKind::HardNewline | EscapeKind::SoftNewline) => {
                out.push_str(nl);
            }
            TextBlock::Escape(EscapeKind::HardSpace) => out.push(' '),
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
                            let on = raw_arg.parse::<i32>().is_ok_and(|v| v != 0);
                            if on && !state.bold {
                                out.push_str("<b>");
                                state.bold = true;
                            } else if !on && state.bold {
                                out.push_str("</b>");
                                state.bold = false;
                            }
                        }
                        "i" => {
                            let on = raw_arg.parse::<i32>().is_ok_and(|v| v != 0);
                            if on && !state.italic {
                                out.push_str("<i>");
                                state.italic = true;
                            } else if !on && state.italic {
                                out.push_str("</i>");
                                state.italic = false;
                            }
                        }
                        "u" => {
                            let on = raw_arg.parse::<i32>().is_ok_and(|v| v != 0);
                            if on && !state.underline {
                                out.push_str("<u>");
                                state.underline = true;
                            } else if !on && state.underline {
                                out.push_str("</u>");
                                state.underline = false;
                            }
                        }
                        "s" => {
                            let on = raw_arg.parse::<i32>().is_ok_and(|v| v != 0);
                            if on && !state.strike {
                                out.push_str("<s>");
                                state.strike = true;
                            } else if !on && state.strike {
                                out.push_str("</s>");
                                state.strike = false;
                            }
                        }
                        "c" | "1c" => {
                            if state.font_open {
                                out.push_str("</font>");
                                state.font_open = false;
                            }
                            if let Some(hex) = ass_bgr_to_html_hex(raw_arg) {
                                let _ = write!(out, "<font color=\"{hex}\">");
                                state.font_open = true;
                            }
                        }
                        "fn" => {
                            if state.font_open {
                                out.push_str("</font>");
                                state.font_open = false;
                            }
                            if !raw_arg.is_empty() {
                                let _ = write!(out, "<font face=\"{raw_arg}\">");
                                state.font_open = true;
                            }
                        }
                        "fs" => {
                            if state.font_open {
                                out.push_str("</font>");
                                state.font_open = false;
                            }
                            if !raw_arg.is_empty() && raw_arg.bytes().all(|b| b.is_ascii_digit()) {
                                let _ = write!(out, "<font size=\"{raw_arg}\">");
                                state.font_open = true;
                            }
                        }
                        "r" => state.close_all(out),
                        _ => {}
                    }
                }
            }
        }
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
    let mut out = String::with_capacity(event_count * 64);
    let mut cue_buf = String::with_capacity(128);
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
        ass_to_srt_into(ev.text(), nl, &mut cue_buf);
        out.push_str(&cue_buf);
        out.push_str(nl);
    }

    out
}
