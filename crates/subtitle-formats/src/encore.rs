//! Adobe Encore DVD text script (`.txt`) writer.
//!
//! Matches Aegisub 3.5.1 `src/subtitle_format_encore.cpp`:
//! - One line per dialogue event: `<index> HH:MM:SS:FF HH:MM:SS:FF <text>\n`
//! - 25 fps SMPTE timecode, ASS `{...}` override tags stripped, `\N`/`\n` -> newline, `\h` -> space.

use crate::ebu_stl::time_to_smpte_parts;
use crate::txt::strip_ass_tags_into;
use ass_core::{EventKind, ScriptFile};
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

/// Serializes `script` in Adobe Encore text subtitle format (UTF-8 BOM + CRLF matching Aegisub 3.5.1).
#[must_use]
pub fn write_encore(script: &ScriptFile) -> String {
    let mut out = String::with_capacity(256);
    out.push('\u{FEFF}');
    let mut stripped = String::with_capacity(128);
    let mut clean = String::with_capacity(128);
    let mut idx = 0usize;

    for ev in script.events() {
        if ev.kind() != EventKind::Dialogue {
            continue;
        }
        idx += 1;
        let [sh, sm, ss, sf] = time_to_smpte_parts(ev.start(), 25);
        let [eh, em, es, ef] = time_to_smpte_parts(ev.end(), 25);
        strip_ass_tags_into(ev.text(), &mut stripped);
        normalize_ass_line_breaks_into(&stripped, &mut clean);

        let _ = write!(
            out,
            "{idx} {sh:02}:{sm:02}:{ss:02}:{sf:02} {eh:02}:{em:02}:{es:02}:{ef:02} {clean}\r\n"
        );
    }

    out
}
