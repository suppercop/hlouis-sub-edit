//! `WebVTT` (`.vtt`) parser and serializer for opening/saving second subtitles.
//!
//! Converts `WebVTT` cues to ASS [`ScriptFile`] with default `[V4+ Styles]` and `PlayResX/Y`,
//! reusing `mkv_import::srt_text_to_ass_into` for inline HTML tag conversion.

use ass_core::{AssEvent, AssTime, ScriptFile, decode_bytes};
use mkv_import::srt_text_to_ass_into;
use std::fmt::Write as _;

/// Parses a `WebVTT` timestamp (`HH:MM:SS.mmm` or `MM:SS.mmm`) into [`AssTime`].
fn parse_vtt_time(raw: &str) -> Option<AssTime> {
    let s = raw.trim();
    let (hms, frac) = s.split_once('.').or_else(|| s.split_once(','))?;
    let mut parts = hms.split(':');
    let first = parts.next()?.parse::<u64>().ok()?;
    let second = parts.next()?.parse::<u64>().ok()?;
    let (h, m, sec) = if let Some(third_s) = parts.next() {
        let third = third_s.parse::<u64>().ok()?;
        (first, second, third)
    } else {
        (0, first, second)
    };
    if m >= 60 || sec >= 60 {
        return None;
    }
    let frac_digits: String = frac.chars().take_while(char::is_ascii_digit).collect();
    if frac_digits.is_empty() {
        return None;
    }
    let ms: u64 = match frac_digits.len() {
        1 => frac_digits.parse::<u64>().ok()? * 100,
        2 => frac_digits.parse::<u64>().ok()? * 10,
        _ => frac_digits[..3].parse::<u64>().ok()?,
    };
    let total_ms = ((h * 3600 + m * 60 + sec) * 1000) + ms;
    Some(AssTime::from_ms_rounded(total_ms))
}

/// Parses a `WebVTT` document from UTF-8 text into a [`ScriptFile`] with default styles and
/// non-fatal parse warnings.
#[must_use]
pub fn parse_vtt(input: &str) -> (ScriptFile, Vec<String>) {
    let mut script = ScriptFile::new_default();
    let mut warnings = Vec::new();
    let text = input.strip_prefix('\u{feff}').unwrap_or(input);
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
        if trimmed.starts_with("NOTE")
            || trimmed.starts_with("STYLE")
            || trimmed.starts_with("REGION")
        {
            i += 1;
            while i < lines.len() && !lines[i].trim().is_empty() {
                i += 1;
            }
            continue;
        }

        let timing_line = if trimmed.contains("-->") {
            trimmed
        } else if i + 1 < lines.len() && lines[i + 1].contains("-->") {
            i += 1;
            lines[i].trim()
        } else {
            i += 1;
            continue;
        };

        let Some((lhs, rhs_full)) = timing_line.split_once("-->") else {
            warnings.push(format!("line {}: malformed WebVTT timing line", i + 1));
            i += 1;
            continue;
        };
        let rhs = rhs_full.split_whitespace().next().unwrap_or("");
        let (Some(start), Some(end)) = (parse_vtt_time(lhs), parse_vtt_time(rhs)) else {
            warnings.push(format!("line {}: invalid WebVTT timestamp", i + 1));
            i += 1;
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
        let idx = sec.event_count();
        sec.insert_event(
            idx,
            AssEvent::dialogue(start, end.max(start), ass_buf.clone()),
        );
    }

    (script, warnings)
}

/// Decodes bytes with charset detection and parses `WebVTT`.
#[must_use]
pub fn parse_vtt_bytes(bytes: &[u8]) -> (ScriptFile, Vec<String>) {
    let (decoded, _enc) = decode_bytes(bytes);
    parse_vtt(&decoded)
}

fn format_vtt_time(t: AssTime, out: &mut String) {
    let total_ms = t.as_ms();
    let h = total_ms / 3_600_000;
    let m = (total_ms / 60_000) % 60;
    let s = (total_ms / 1_000) % 60;
    let ms = total_ms % 1_000;
    let _ = write!(out, "{h:02}:{m:02}:{s:02}.{ms:03}");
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
        let plain = ev.text().replace(r"\N", "\n").replace(r"\n", "\n");
        out.push_str(&plain);
        out.push_str("\n\n");
    }
    out
}
