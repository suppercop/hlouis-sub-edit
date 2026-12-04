//! `TranStation` text subtitle (`.txt`) writer.
//!
//! Matches Aegisub 3.5.1 `src/subtitle_format_transtation.cpp`:
//! - Header `SUB[0 N HH:MM:SS:FF>HH:MM:SS:FF]\n` per dialogue event, followed by text and blank line
//! - 25 fps SMPTE timecode, ASS `{...}` override tags stripped, `\N`/`\n` -> newline, `\h` -> space.

use crate::ebu_stl::time_to_smpte_parts;
use crate::encore::normalize_ass_line_breaks_into;
use crate::txt::strip_ass_tags_into;
use ass_core::{EventKind, ScriptFile};
use std::fmt::Write as _;

/// Serializes `script` in `TranStation` subtitle format.
#[must_use]
pub fn write_transtation(script: &ScriptFile) -> String {
    let mut out = String::with_capacity(256);
    let mut stripped = String::with_capacity(128);
    let mut clean = String::with_capacity(128);

    for ev in script.events() {
        if ev.kind() != EventKind::Dialogue {
            continue;
        }
        let [sh, sm, ss, sf] = time_to_smpte_parts(ev.start(), 25);
        let [eh, em, es, ef] = time_to_smpte_parts(ev.end(), 25);
        strip_ass_tags_into(ev.text(), &mut stripped);
        normalize_ass_line_breaks_into(&stripped, &mut clean);

        let _ = writeln!(
            out,
            "SUB[0 N {sh:02}:{sm:02}:{ss:02}:{sf:02}>{eh:02}:{em:02}:{es:02}:{ef:02}]\n{clean}\n"
        );
    }

    out
}
