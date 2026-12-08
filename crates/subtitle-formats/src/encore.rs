//! Adobe Encore DVD text script (`.txt`) writer.
//!
//! Matches Aegisub 3.5.1 `src/subtitle_format_encore.cpp`:
//! - Dialogue events sorted, comments stripped, and overlapping intervals recombined.
//! - One line per cue: `<index> HH:MM:SS:FF HH:MM:SS:FF <text>\r\n` (using `;` separator for
//!   NTSC drop-frame framerates such as `29.97` and `59.94`).
//! - ASS `{...}` override tags stripped, `\N`/`\n` -> `\r\n`, `\h` -> space.

use crate::SubtitleFormatError;
use crate::non_ass::{SmpteRate, recombine_dialogues};
use crate::txt::strip_ass_tags_into;
use ass_core::ScriptFile;
use std::fmt::Write as _;

/// Converts stripped ASS text for Encore/TranStation (`\N`/`\n` -> `\r\n`, `\h` -> `' '`).
pub(crate) fn normalize_ass_line_breaks_into(stripped: &str, out: &mut String) {
    out.clear();
    let mut chars = stripped.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.peek().copied() {
                Some('N' | 'n') => {
                    let _ = chars.next();
                    out.push_str("\r\n");
                    continue;
                }
                Some('h') => {
                    let _ = chars.next();
                    out.push(' ');
                    continue;
                }
                _ => {}
            }
        } else if ch == '\r' {
            continue;
        }
        out.push(ch);
    }
}

fn write_encore_with_rate(script: &ScriptFile, rate: SmpteRate) -> String {
    let cues = recombine_dialogues(script);
    let sep = rate.separator();
    let mut out = String::with_capacity(3 + cues.len() * 48);
    out.push('\u{FEFF}');
    let mut stripped = String::with_capacity(128);
    let mut clean = String::with_capacity(128);

    for (idx, ev) in cues.iter().enumerate() {
        let cue_num = idx + 1;
        let [sh, sm, ss, sf] = rate.frames_to_smpte(rate.time_to_frames(ev.start));
        let [eh, em, es, ef] = rate.frames_to_smpte(rate.time_to_frames(ev.end));
        strip_ass_tags_into(ev.text, &mut stripped);
        normalize_ass_line_breaks_into(&stripped, &mut clean);

        let _ = write!(
            out,
            "{cue_num} {sh:02}{sep}{sm:02}{sep}{ss:02}{sep}{sf:02} {eh:02}{sep}{em:02}{sep}{es:02}{sep}{ef:02} {clean}\r\n"
        );
    }

    out
}

/// Serializes `script` in Adobe Encore text subtitle format at `fps` (UTF-8 BOM + CRLF, SMPTE
/// drop-frame `;` for NTSC rates like `29.97` and `59.94`, non-drop `:` otherwise).
pub fn write_encore_with_fps(script: &ScriptFile, fps: f64) -> Result<String, SubtitleFormatError> {
    let rate = SmpteRate::try_from_fps(fps, true, "Encore")?;
    Ok(write_encore_with_rate(script, rate))
}

/// Serializes `script` in Adobe Encore text subtitle format at the default 25 fps PAL rate
/// (UTF-8 BOM + CRLF matching Aegisub 3.5.1).
#[must_use]
pub fn write_encore(script: &ScriptFile) -> String {
    write_encore_with_rate(script, SmpteRate::PAL_25)
}
