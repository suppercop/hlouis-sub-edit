//! `TranStation` text subtitle (`.txt`) writer.
//!
//! Matches Aegisub 3.5.1 `src/subtitle_format_transtation.cpp`:
//! - UTF-8 BOM + CRLF, `SUB[<pos> N HH:MM:SS:FF>HH:MM:SS:FF]\r\n` per dialogue event,
//!   blank line between blocks, and trailing `SUB[\r\n` terminator.
//! - 25 fps SMPTE timecode, ASS `{...}` override tags stripped, `\N`/`\n` -> `\r\n`, `\h` -> space.

use crate::ebu_stl::time_to_smpte_parts;
use crate::encore::normalize_ass_line_breaks_into;
use crate::txt::strip_ass_tags_into;
use ass_core::tags::{OverrideItem, TextBlock, parse_text_blocks};
use ass_core::{AssEvent, EventKind, ScriptFile};
use std::fmt::Write as _;

fn transtation_pos_code(script: &ScriptFile, ev: &AssEvent) -> u8 {
    let text = ev.text();
    if text.as_bytes().contains(&b'{') {
        for block in parse_text_blocks(text) {
            if let TextBlock::Override { items, .. } = block {
                for item in items {
                    let OverrideItem::Tag(tag) = item else {
                        continue;
                    };
                    let arg = tag.raw_args.trim();
                    if tag.name == "an"
                        && let Ok(n) = arg.parse::<u8>()
                        && (1..=9).contains(&n)
                    {
                        return match n {
                            7..=9 => 9,
                            4..=6 => 5,
                            _ => 0,
                        };
                    }
                    if tag.name == "a"
                        && let Ok(n) = arg.parse::<u8>()
                    {
                        return match n {
                            5..=7 => 9,
                            9..=11 => 5,
                            _ => 0,
                        };
                    }
                }
            }
        }
    }
    let style_name = ev.style().trim_start_matches('*');
    let align = script
        .styles()
        .find(|s| s.name().eq_ignore_ascii_case(style_name))
        .map_or(2, ass_core::AssStyle::alignment);
    match align {
        7..=9 => 9,
        4..=6 => 5,
        _ => 0,
    }
}

/// Serializes `script` in `TranStation` subtitle format (matching Aegisub 3.5.1 byte layout).
#[must_use]
pub fn write_transtation(script: &ScriptFile) -> String {
    let mut out = String::with_capacity(256);
    out.push('\u{FEFF}');
    let mut stripped = String::with_capacity(128);
    let mut clean = String::with_capacity(128);
    let mut wrote_any = false;

    for ev in script.events() {
        if ev.kind() != EventKind::Dialogue {
            continue;
        }
        if wrote_any {
            out.push_str("\r\n");
        }
        wrote_any = true;
        let pos = transtation_pos_code(script, ev);
        let [sh, sm, ss, sf] = time_to_smpte_parts(ev.start(), 25);
        let [eh, em, es, ef] = time_to_smpte_parts(ev.end(), 25);
        strip_ass_tags_into(ev.text(), &mut stripped);
        normalize_ass_line_breaks_into(&stripped, &mut clean);

        let _ = write!(
            out,
            "SUB[{pos} N {sh:02}:{sm:02}:{ss:02}:{sf:02}>{eh:02}:{em:02}:{es:02}:{ef:02}]\r\n{clean}\r\n"
        );
    }

    if wrote_any {
        out.push_str("SUB[\r\n");
    }

    out
}
