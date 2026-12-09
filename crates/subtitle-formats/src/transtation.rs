//! `TranStation` text subtitle (`.txt`) writer.
//!
//! Matches Aegisub 3.5.1 `src/subtitle_format_transtation.cpp`:
//! - Dialogue events sorted, comments stripped, and overlapping intervals recombined.
//! - UTF-8 BOM + CRLF, `SUB[<valign><halign><italic> HH:MM:SS:FF>HH:MM:SS:FF]\r\n` per cue,
//!   blank line between blocks, and trailing `SUB[\r\n` terminator.
//! - Subtracts 1 frame from `End` when `End == next.Start` (provided `End > Start`).
//! - ASS `{...}` override tags stripped, `\N`/`\n` -> `\r\n`, `\h` -> space.

use crate::SubtitleFormatError;
use crate::encore::normalize_ass_line_breaks_into;
use crate::non_ass::{SmpteRate, recombine_dialogues};
use crate::txt::strip_ass_tags_into;
use ass_core::ScriptFile;
use ass_core::tags::{OverrideItem, TextBlock, parse_text_blocks};
use std::fmt::Write as _;

fn map_legacy_alignment(a: u8) -> u8 {
    match a {
        1 => 1,
        3 => 3,
        5 => 7,
        6 => 8,
        7 => 9,
        9 => 4,
        10 => 5,
        11 => 6,
        _ => 2,
    }
}

fn transtation_flags(script: &ScriptFile, style_name: &str, text: &str) -> (u8, char, char) {
    let clean_style = style_name.trim_start_matches('*');
    let style = script
        .styles()
        .find(|s| s.name().eq_ignore_ascii_case(clean_style));
    let mut align = style.map_or(2, ass_core::AssStyle::alignment);
    let mut is_italic = style.is_some_and(|s| s.italic() != 0);
    let mut found_inline_align = false;

    if text.as_bytes().contains(&b'{') {
        for block in parse_text_blocks(text) {
            let TextBlock::Override { items, .. } = block else {
                continue;
            };
            for item in items {
                let OverrideItem::Tag(tag) = item else {
                    continue;
                };
                let arg = tag.raw_args.trim();
                if !found_inline_align {
                    if tag.name == "an"
                        && let Ok(n) = arg.parse::<u8>()
                        && (1..=9).contains(&n)
                    {
                        align = i32::from(n);
                        found_inline_align = true;
                    } else if tag.name == "a"
                        && let Ok(n) = arg.parse::<u8>()
                    {
                        align = i32::from(map_legacy_alignment(n));
                        found_inline_align = true;
                    }
                }
                if !is_italic && tag.name == "i" && arg == "1" {
                    is_italic = true;
                }
            }
        }
    }

    let valign = match align {
        7..=9 => 9,
        4..=6 => 4,
        _ => 0,
    };
    let halign = match align {
        1 | 4 | 7 => 'L',
        3 | 6 | 9 => 'R',
        _ => ' ',
    };
    let italic = if is_italic { 'I' } else { 'N' };
    (valign, halign, italic)
}

fn write_transtation_with_rate(script: &ScriptFile, rate: SmpteRate) -> String {
    let cues = recombine_dialogues(script);
    let mut out = String::with_capacity(16 + cues.len() * 64);
    out.push('\u{FEFF}');
    let mut stripped = String::with_capacity(128);
    let mut clean = String::with_capacity(128);
    let mut wrote_any = false;
    let mut iter = cues.iter().peekable();

    while let Some(ev) = iter.next() {
        if wrote_any {
            out.push_str("\r\n");
        }
        wrote_any = true;

        let is_adjacent = iter.peek().is_some_and(|next| next.start == ev.end);
        let start_frame = rate.time_to_frames(ev.start);
        let mut end_frame = rate.time_to_frames(ev.end);
        if is_adjacent && end_frame > start_frame {
            end_frame -= 1;
        }

        let [sh, sm, ss, sf] = rate.frames_to_smpte(start_frame);
        let [eh, em, es, ef] = rate.frames_to_smpte(end_frame);
        let (valign, halign, italic) = transtation_flags(script, ev.style, ev.text);

        strip_ass_tags_into(ev.text, &mut stripped);
        normalize_ass_line_breaks_into(&stripped, &mut clean);

        let _ = write!(
            out,
            "SUB[{valign}{halign}{italic} {sh:02}:{sm:02}:{ss:02}:{sf:02}>{eh:02}:{em:02}:{es:02}:{ef:02}]\r\n{clean}\r\n"
        );
    }

    if wrote_any {
        out.push_str("SUB[\r\n");
    }

    out
}

/// Serializes `script` in `TranStation` subtitle format at `fps` (non-drop SMPTE `:`, matching
/// Aegisub 3.5.1's `subtitle_format_transtation.cpp`).
pub fn write_transtation_with_fps(
    script: &ScriptFile,
    fps: f64,
) -> Result<String, SubtitleFormatError> {
    let rate = SmpteRate::try_from_fps(fps, false, "TranStation")?;
    Ok(write_transtation_with_rate(script, rate))
}

/// Serializes `script` in `TranStation` subtitle format at 25 fps (matching Aegisub 3.5.1).
#[must_use]
pub fn write_transtation(script: &ScriptFile) -> String {
    write_transtation_with_rate(script, SmpteRate::PAL_25)
}
