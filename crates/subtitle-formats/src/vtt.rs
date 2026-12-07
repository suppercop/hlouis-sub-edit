//! `WebVTT` (`.vtt`) parser and serializer.
//!
//! Converts `WebVTT` cues to ASS [`ScriptFile`] with default `[V4+ Styles]` and `PlayResX/Y`,
//! reusing `mkv_import::srt_text_to_ass_into` for inline HTML tag conversion.

use ass_core::{AssEvent, AssTime, ScriptFile, decode_bytes};
use mkv_import::srt_text_to_ass_into;
use std::fmt::Write as _;

/// Parses a `WebVTT` timestamp (`HH:MM:SS.mmm` or `MM:SS.mmm`) into [`AssTime`].
///
/// Strict, checked, and zero-allocation: rejects extra `:` components, trailing junk after
/// fractional digits, invalid minutes/seconds (`>= 60`), and overflowing hour counts.
fn parse_vtt_time(raw: &str) -> Option<AssTime> {
    let s = raw.trim();
    let (hms, frac) = s.split_once('.').or_else(|| s.split_once(','))?;
    if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }

    let mut parts = hms.split(':');
    let first_s = parts.next()?;
    let second_s = parts.next()?;
    if first_s.is_empty()
        || second_s.is_empty()
        || !first_s.bytes().all(|b| b.is_ascii_digit())
        || !second_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let first = first_s.parse::<u64>().ok()?;
    let second = second_s.parse::<u64>().ok()?;
    let (h, m, sec) = if let Some(third_s) = parts.next() {
        if parts.next().is_some()
            || third_s.is_empty()
            || !third_s.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let third = third_s.parse::<u64>().ok()?;
        (first, second, third)
    } else {
        (0, first, second)
    };
    if m >= 60 || sec >= 60 {
        return None;
    }

    let ms: u64 = match frac.len() {
        1 => frac.parse::<u64>().ok()? * 100,
        2 => frac.parse::<u64>().ok()? * 10,
        _ => frac[..3].parse::<u64>().ok()?,
    };
    let total_sec = h.checked_mul(3600)?.checked_add(m * 60)?.checked_add(sec)?;
    let total_ms = total_sec.checked_mul(1000)?.checked_add(ms)?;
    Some(AssTime::from_ms_rounded(total_ms))
}

/// Returns `true` when `trimmed` starts a `WebVTT` non-cue block (`NOTE`, `STYLE`, or `REGION`),
/// without falsely matching cue identifiers that merely begin with those letters (e.g. `NOTE1`,
/// `STYLE_OP`, `REGION_2`).
fn is_vtt_non_cue_block(trimmed: &str, next_line: Option<&str>) -> bool {
    let is_note =
        trimmed == "NOTE" || trimmed.starts_with("NOTE ") || trimmed.starts_with("NOTE\t");
    if is_note {
        return true;
    }
    if (trimmed == "STYLE" || trimmed == "REGION") && !next_line.is_some_and(|n| n.contains("-->"))
    {
        return true;
    }
    false
}

/// Parses a `WebVTT` document from UTF-8 text into a [`ScriptFile`] with default styles and
/// non-fatal parse warnings.
#[must_use]
pub fn parse_vtt(input: &str) -> (ScriptFile, Vec<String>) {
    let mut script = ScriptFile::new_default();
    let mut warnings = Vec::new();
    let (has_bom, line_ending, text) = crate::strip_bom_and_detect_line_ending(input);
    script.has_bom = has_bom;
    script.line_ending = line_ending;
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0usize;

    while i < lines.len() && lines[i].trim().is_empty() {
        i += 1;
    }
    if i < lines.len() && lines[i].trim_start().starts_with("WEBVTT") {
        i += 1;
        while i < lines.len() && !lines[i].trim().is_empty() {
            i += 1;
        }
    } else if i < lines.len() {
        warnings.push("WebVTT file is missing the WEBVTT header".to_owned());
    }

    let mut ass_buf = String::with_capacity(128);
    let mut raw_cue = String::with_capacity(128);
    let sec = script.ensure_events_section_mut();

    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        let next_line = lines.get(i + 1).copied();
        if is_vtt_non_cue_block(trimmed, next_line) {
            i += 1;
            while i < lines.len() && !lines[i].trim().is_empty() {
                i += 1;
            }
            continue;
        }

        let timing_line = if trimmed.contains("-->") {
            trimmed
        } else if next_line.is_some_and(|n| n.contains("-->")) {
            i += 1;
            lines[i].trim()
        } else {
            i += 1;
            continue;
        };

        let Some((lhs, rhs_full)) = timing_line.split_once("-->") else {
            warnings.push(format!("line {}: malformed WebVTT timing line", i + 1));
            i += 1;
            while i < lines.len() && !lines[i].trim().is_empty() {
                i += 1;
            }
            continue;
        };
        let rhs = rhs_full.split_whitespace().next().unwrap_or("");
        let (Some(start), Some(end)) = (parse_vtt_time(lhs), parse_vtt_time(rhs)) else {
            warnings.push(format!("line {}: invalid WebVTT timestamp", i + 1));
            i += 1;
            while i < lines.len() && !lines[i].trim().is_empty() {
                i += 1;
            }
            continue;
        };

        i += 1;
        raw_cue.clear();
        while i < lines.len() && !lines[i].trim().is_empty() {
            if !raw_cue.is_empty() {
                raw_cue.push('\n');
            }
            raw_cue.push_str(lines[i]);
            i += 1;
        }

        ass_buf.clear();
        srt_text_to_ass_into(&raw_cue, &mut ass_buf);
        if end < start {
            warnings.push("WebVTT cue ends earlier than start, clamped".to_owned());
        }
        sec.push_event(AssEvent::dialogue(start, end.max(start), ass_buf.clone()));
    }

    if script.events_section().is_none_or(|e| e.event_count() == 0) {
        warnings.push("WebVTT file contains 0 subtitle cues".to_owned());
    }

    (script, warnings)
}

/// Decodes bytes with charset detection and parses `WebVTT`.
#[must_use]
pub fn parse_vtt_bytes(bytes: &[u8]) -> (ScriptFile, Vec<String>) {
    let (decoded, enc) = decode_bytes(bytes);
    let (mut script, warnings) = parse_vtt(&decoded);
    script.has_bom = enc.has_bom;
    (script, warnings)
}

fn format_vtt_time(t: AssTime, out: &mut String) {
    let total_ms = t.as_ms();
    let h = total_ms / 3_600_000;
    let m = (total_ms / 60_000) % 60;
    let s = (total_ms / 1_000) % 60;
    let ms = total_ms % 1_000;
    let _ = write!(out, "{h:02}:{m:02}:{s:02}.{ms:03}");
}

/// Streams ASS cue text into `out` as valid `WebVTT` cue payload lines:
/// converts `\N` / `\n` to single `\n` breaks and collapses consecutive or leading/trailing
/// empty lines so an empty line never splits a cue in two.
fn write_vtt_cue_text(text: &str, out: &mut String) {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut emitted_any_line = false;
    let mut pending_newline = false;
    let mut cur_line_has_non_ws = false;
    let mut cur_line_start = out.len();

    while i < bytes.len() {
        let is_ass_break =
            bytes[i] == b'\\' && i + 1 < bytes.len() && matches!(bytes[i + 1], b'N' | b'n');
        let is_raw_break = bytes[i] == b'\n' || bytes[i] == b'\r';

        if is_ass_break || is_raw_break {
            if cur_line_has_non_ws {
                emitted_any_line = true;
                pending_newline = true;
            } else {
                // Drop empty/whitespace-only line so we never emit `\n\n` inside a cue,
                // and restore `pending_newline` if we already emitted an earlier line.
                out.truncate(cur_line_start);
                if emitted_any_line {
                    pending_newline = true;
                }
            }
            cur_line_has_non_ws = false;
            let is_crlf = bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n';
            i += if is_ass_break || is_crlf { 2 } else { 1 };
            cur_line_start = out.len();
            continue;
        }

        // Advance one full UTF-8 char.
        let ch = text[i..].chars().next().unwrap_or(' ');
        if pending_newline && !cur_line_has_non_ws && out.len() == cur_line_start {
            // Defer inserting '\n' until we know this line has non-whitespace content.
            if ch.is_whitespace() {
                // Preserve leading spaces on a line only if non-whitespace follows.
                if emitted_any_line {
                    out.push('\n');
                    pending_newline = false;
                    cur_line_start = out.len() - 1;
                }
                out.push(ch);
            } else {
                if emitted_any_line {
                    out.push('\n');
                }
                pending_newline = false;
                cur_line_start = out.len();
                cur_line_has_non_ws = true;
                out.push(ch);
            }
        } else {
            if !ch.is_whitespace() {
                cur_line_has_non_ws = true;
            }
            out.push(ch);
        }
        i += ch.len_utf8();
    }

    if !cur_line_has_non_ws {
        out.truncate(cur_line_start);
    }
}

/// Serializes `script` as a `WebVTT` (`.vtt`) string.
#[must_use]
pub fn write_vtt(script: &ScriptFile) -> String {
    let mut out = String::from("WEBVTT\n\n");
    for ev in script.events() {
        if ev.kind() != ass_core::EventKind::Dialogue {
            continue;
        }
        format_vtt_time(ev.start(), &mut out);
        out.push_str(" --> ");
        format_vtt_time(ev.end(), &mut out);
        out.push('\n');
        write_vtt_cue_text(ev.text(), &mut out);
        out.push_str("\n\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_vtt_time_rejects_overflow_extra_colons_and_junk() {
        assert_eq!(parse_vtt_time("9999999999999999:00:00.000"), None);
        assert_eq!(parse_vtt_time("18446744073709551615:00:00.000"), None);
        assert_eq!(parse_vtt_time("01:02:03:04.500"), None);
        assert_eq!(parse_vtt_time("-00:00:01.000"), None);
        assert_eq!(parse_vtt_time("+00:00:01.000"), None);
        assert_eq!(parse_vtt_time("00:00:01.200abc"), None);
        assert_eq!(parse_vtt_time("00:00:01."), None);
        assert_eq!(
            parse_vtt_time("01:02:03.456"),
            Some(AssTime::from_ms_rounded(3_723_456))
        );
        assert_eq!(
            parse_vtt_time("02:03.5"),
            Some(AssTime::from_ms_rounded(123_500))
        );
    }

    #[test]
    fn parse_vtt_preserves_cue_ids_starting_with_note_style_region() {
        let vtt = "WEBVTT\n\n\
            NOTE this is a real comment\nstill comment\n\n\
            STYLE\n::cue { color: yellow; }\n\n\
            REGION\nid:r1\n\n\
            NOTE1\n00:00:01.000 --> 00:00:02.000\nFirst cue\n\n\
            STYLE_OP\n00:00:03.000 --> 00:00:04.000\nSecond cue\n\n\
            REGION_2\n00:00:05.000 --> 00:00:06.000\nThird cue\n";
        let (script, warnings) = parse_vtt(vtt);
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        assert!(!script.has_bom);
        assert_eq!(script.line_ending, ass_core::LineEnding::Lf);
        let texts: Vec<&str> = script.events().map(AssEvent::text).collect();
        assert_eq!(texts, vec!["First cue", "Second cue", "Third cue"]);
    }

    #[test]
    fn write_vtt_guards_empty_and_whitespace_only_lines_from_double_newlines() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(300),
            r"Line 1\N\NLine 2\N".to_owned(),
        ));
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(400),
            AssTime::from_cs(600),
            r"Alpha\N   \NBeta".to_owned(),
        ));
        let vtt = write_vtt(&script);
        let (reparsed, warnings) = parse_vtt(&vtt);
        assert!(warnings.is_empty(), "warnings: {warnings:?}");
        let texts: Vec<&str> = reparsed.events().map(AssEvent::text).collect();
        assert_eq!(texts, vec![r"Line 1\NLine 2", r"Alpha\NBeta"]);
    }

    #[test]
    fn parse_vtt_handles_bom_crlf_cue_settings_mmss_inverted_overlapping_and_empty_cues() {
        let vtt = "\u{feff}WEBVTT - Demo\r\nKind: captions\r\n\r\n\
            00:01.250 --> 00:03.500 align:start position:10%\r\n\
            First cue\r\n\r\n\
            00:00:05.000 --> 00:00:02.000 line:80%\r\n\
            Inverted clamped\r\n\r\n\
            00:00:02.000 --> 00:00:04.000\r\n\r\n\
            00:00:02.500 --> 00:00:04.500\r\n\
            Overlapping cue\r\n";
        let (script, warnings) = parse_vtt(vtt);
        assert_eq!(
            warnings.len(),
            1,
            "expected inverted cue warning: {warnings:?}"
        );
        assert!(
            warnings[0].contains("earlier than start"),
            "unexpected warning: {warnings:?}"
        );
        assert!(script.has_bom);
        assert_eq!(script.line_ending, ass_core::LineEnding::CrLf);
        let evs: Vec<&AssEvent> = script.events().collect();
        assert_eq!(evs.len(), 4);
        assert_eq!(evs[0].start().as_cs(), 125);
        assert_eq!(evs[0].end().as_cs(), 350);
        assert_eq!(evs[0].text(), "First cue");
        assert_eq!(evs[1].start().as_cs(), 500);
        assert_eq!(evs[1].end().as_cs(), 500);
        assert_eq!(evs[2].text(), "");
        assert_eq!(evs[3].text(), "Overlapping cue");
    }

    #[test]
    fn parse_vtt_skips_body_of_malformed_timing_cue() {
        let vtt = "WEBVTT\n\n\
            9999999999999999:00:00.000 --> 00:00:02.000\n\
            00:00:01.000 --> 00:00:02.000\n\
            Should not become a cue\n\n\
            00:00:03.000 --> 00:00:04.000\n\
            Valid cue\n";
        let (script, warnings) = parse_vtt(vtt);
        assert_eq!(warnings.len(), 1);
        let texts: Vec<&str> = script.events().map(AssEvent::text).collect();
        assert_eq!(texts, vec!["Valid cue"]);
    }
}
