//! EBU STL (`.stl`, EBU Tech 3264) binary subtitle writer.
//!
//! Matches Aegisub 3.5.1's EBU STL export (`src/subtitle_format_ebu_stl.cpp`):
//! - 1024-byte General Subtitle Information (GSI) block using code page 850 (`850`)
//! - 128-byte Text and Timing Information (TTI) blocks at 25 fps (`STL25.01`) or 30 fps (`STL30.01`)
//! - `\N` / `\n` converted to EBU STL newline `0x8A`, `\h` to space, ASS `{...}` override tags stripped
//! - Unused bytes in the 112-byte text field padded with `0x8F`

use crate::SubtitleFormatError;
use crate::txt::strip_ass_tags_into;
use ass_core::{AssTime, EventKind, ScriptFile};
use std::fmt::Write as _;

const GSI_LEN: usize = 1024;
const TTI_LEN: usize = 128;
const TTI_TEXT_LEN: usize = 112;
const EBU_NEWLINE: u8 = 0x8A;
const EBU_UNUSED: u8 = 0x8F;

/// Options controlling EBU STL serialization.
#[derive(Debug, Clone, PartialEq)]
pub struct EbuStlOptions {
    /// Target framerate (`25.0` selects `STL25.01`; `30.0` selects `STL30.01`).
    pub fps: f64,
    /// Maximum displayable characters per row (written to GSI MNC).
    pub max_line_length: u8,
    /// Display standard code (`b'1'` = open subtitling, `b'0'` = teletext level 1).
    pub display_standard: u8,
    /// Justification code (`1` = left, `2` = centre, `3` = right).
    pub justification: u8,
}

impl Default for EbuStlOptions {
    fn default() -> Self {
        Self {
            fps: 25.0,
            max_line_length: 40,
            display_standard: b'1',
            justification: 2,
        }
    }
}

/// Converts [`AssTime`] centiseconds to `[hours, minutes, seconds, frames]` at `fps_int` frames/s.
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn time_to_smpte_parts(time: AssTime, fps_int: u64) -> [u8; 4] {
    let cs = u64::from(time.as_cs());
    let total_frames = (cs * fps_int + 50) / 100;
    let ff = (total_frames % fps_int) as u8;
    let total_secs = total_frames / fps_int;
    let ss = (total_secs % 60) as u8;
    let total_mins = total_secs / 60;
    let mm = (total_mins % 60) as u8;
    let hh = (total_mins / 60).min(99) as u8;
    [hh, mm, ss, ff]
}

/// Encodes a single Unicode scalar to IBM PC Code Page 850, falling back to `b'?'` for unmappable chars.
fn char_to_cp850(ch: char) -> u8 {
    if ch.is_ascii() {
        return ch as u8;
    }
    match ch {
        '\u{00C7}' => 0x80,
        '\u{00FC}' => 0x81,
        '\u{00E9}' => 0x82,
        '\u{00E2}' => 0x83,
        '\u{00E4}' => 0x84,
        '\u{00E0}' => 0x85,
        '\u{00E5}' => 0x86,
        '\u{00E7}' => 0x87,
        '\u{00EA}' => 0x88,
        '\u{00EB}' => 0x89,
        '\u{00E8}' => 0x8A,
        '\u{00EF}' => 0x8B,
        '\u{00EE}' => 0x8C,
        '\u{00EC}' => 0x8D,
        '\u{00C4}' => 0x8E,
        '\u{00C5}' => 0x8F,
        '\u{00C9}' => 0x90,
        '\u{00E6}' => 0x91,
        '\u{00C6}' => 0x92,
        '\u{00F4}' => 0x93,
        '\u{00F6}' => 0x94,
        '\u{00F2}' => 0x95,
        '\u{00FB}' => 0x96,
        '\u{00F9}' => 0x97,
        '\u{00FF}' => 0x98,
        '\u{00D6}' => 0x99,
        '\u{00DC}' => 0x9A,
        '\u{00F8}' => 0x9B,
        '\u{00A3}' => 0x9C,
        '\u{00D8}' => 0x9D,
        '\u{00D7}' => 0x9E,
        '\u{0192}' => 0x9F,
        '\u{00E1}' => 0xA0,
        '\u{00ED}' => 0xA1,
        '\u{00F3}' => 0xA2,
        '\u{00FA}' => 0xA3,
        '\u{00F1}' => 0xA4,
        '\u{00D1}' => 0xA5,
        '\u{00AA}' => 0xA6,
        '\u{00BA}' => 0xA7,
        '\u{00BF}' => 0xA8,
        '\u{00AE}' => 0xA9,
        '\u{00AC}' => 0xAA,
        '\u{00BD}' => 0xAB,
        '\u{00BC}' => 0xAC,
        '\u{00A1}' => 0xAD,
        '\u{00AB}' => 0xAE,
        '\u{00BB}' => 0xAF,
        '\u{00C1}' => 0xB5,
        '\u{00C2}' => 0xB6,
        '\u{00C0}' => 0xB7,
        '\u{00A9}' => 0xB8,
        '\u{00E3}' => 0xC6,
        '\u{00C3}' => 0xC7,
        '\u{00D0}' => 0xD1,
        '\u{00CA}' => 0xD2,
        '\u{00CB}' => 0xD3,
        '\u{00C8}' => 0xD4,
        '\u{00CD}' => 0xD6,
        '\u{00CE}' => 0xD7,
        '\u{00CF}' => 0xD8,
        '\u{00D3}' => 0xE0,
        '\u{00DF}' => 0xE1,
        '\u{00D4}' => 0xE2,
        '\u{00D2}' => 0xE3,
        '\u{00F5}' => 0xE4,
        '\u{00D5}' => 0xE5,
        '\u{00B5}' => 0xE6,
        '\u{00FE}' => 0xE7,
        '\u{00DE}' => 0xE8,
        '\u{00DA}' => 0xE9,
        '\u{00DB}' => 0xEA,
        '\u{00D9}' => 0xEB,
        '\u{00FD}' => 0xEC,
        '\u{00DD}' => 0xED,
        '\u{00B0}' => 0xF8,
        '\u{00A0}' => b' ',
        _ => b'?',
    }
}

/// Converts stripped ASS dialogue text to EBU STL CP850 bytes (`\N`/`\n` -> `0x8A`, `\h` -> `' '`).
fn encode_ass_text_to_stl(stripped: &str, out: &mut Vec<u8>) {
    out.clear();
    let mut chars = stripped.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.peek().copied() {
                Some('N' | 'n') => {
                    let _ = chars.next();
                    out.push(EBU_NEWLINE);
                    continue;
                }
                Some('h') => {
                    let _ = chars.next();
                    out.push(b' ');
                    continue;
                }
                _ => {}
            }
        } else if ch == '\n' {
            out.push(EBU_NEWLINE);
            continue;
        } else if ch == '\r' {
            continue;
        }
        out.push(char_to_cp850(ch));
    }
}

/// Writes ASCII `src` into `dst` (truncating or leaving trailing bytes as-is).
fn write_ascii_field(dst: &mut [u8], src: &str) {
    let bytes = src.as_bytes();
    let n = bytes.len().min(dst.len());
    dst[..n].copy_from_slice(&bytes[..n]);
}

/// Serializes `script` to an EBU STL (`.stl`) binary buffer.
#[allow(clippy::cast_possible_truncation)]
pub fn write_ebu_stl(
    script: &ScriptFile,
    opts: &EbuStlOptions,
) -> Result<Vec<u8>, SubtitleFormatError> {
    if !opts.fps.is_finite() || opts.fps <= 0.0 {
        return Err(SubtitleFormatError::ParseError(format!(
            "invalid EBU STL framerate: {}",
            opts.fps
        )));
    }
    let is_25 = (opts.fps - 25.0).abs() < 1.0;
    let fps_int: u64 = if is_25 { 25 } else { 30 };

    let dialogue_count = script
        .events()
        .filter(|ev| ev.kind() == EventKind::Dialogue)
        .count();

    let mut out = Vec::with_capacity(GSI_LEN + dialogue_count.max(1) * TTI_LEN);
    out.resize(GSI_LEN, b' ');

    let mut stripped = String::with_capacity(128);
    let mut encoded = Vec::with_capacity(128);
    let mut total_subs: usize = 0;
    let mut total_tti: usize = 0;

    for ev in script.events() {
        if ev.kind() != EventKind::Dialogue {
            continue;
        }
        total_subs += 1;
        let sn = u16::try_from(total_subs).unwrap_or(u16::MAX);
        let tci = time_to_smpte_parts(ev.start(), fps_int);
        let tco = time_to_smpte_parts(ev.end(), fps_int);

        strip_ass_tags_into(ev.text(), &mut stripped);
        encode_ass_text_to_stl(&stripped, &mut encoded);

        let chunk_count = encoded.len().div_ceil(TTI_TEXT_LEN).max(1);
        for chunk_idx in 0..chunk_count {
            let start = chunk_idx * TTI_TEXT_LEN;
            let end = (start + TTI_TEXT_LEN).min(encoded.len());
            let slice = if start < encoded.len() {
                &encoded[start..end]
            } else {
                &[]
            };
            let is_last = chunk_idx + 1 == chunk_count;
            let ebn = if is_last {
                0xFF
            } else {
                u8::try_from(chunk_idx).unwrap_or(0xFE)
            };

            let mut tti = [0u8; TTI_LEN];
            tti[0] = 0; // SGN
            let sn_bytes = sn.to_le_bytes();
            tti[1] = sn_bytes[0];
            tti[2] = sn_bytes[1];
            tti[3] = ebn;
            tti[4] = 0; // CS
            tti[5..9].copy_from_slice(&tci);
            tti[9..13].copy_from_slice(&tco);
            tti[13] = 20; // VP (bottom area row)
            tti[14] = opts.justification;
            tti[15] = 0; // CF
            tti[16..].fill(EBU_UNUSED);
            tti[16..16 + slice.len()].copy_from_slice(slice);

            out.extend_from_slice(&tti);
            total_tti += 1;
        }
    }

    // Populate GSI header fields.
    let gsi = &mut out[..GSI_LEN];
    write_ascii_field(&mut gsi[0..3], "850");
    write_ascii_field(&mut gsi[3..11], if is_25 { "STL25.01" } else { "STL30.01" });
    gsi[11] = opts.display_standard;
    write_ascii_field(&mut gsi[12..14], "00");
    write_ascii_field(&mut gsi[14..16], "00");

    let mut num_buf = String::with_capacity(8);
    let _ = write!(&mut num_buf, "{:05}", total_tti.min(99_999));
    write_ascii_field(&mut gsi[238..243], &num_buf);

    num_buf.clear();
    let _ = write!(&mut num_buf, "{:05}", total_subs.min(99_999));
    write_ascii_field(&mut gsi[243..248], &num_buf);

    write_ascii_field(&mut gsi[248..251], "001");
    num_buf.clear();
    let _ = write!(&mut num_buf, "{:02}", opts.max_line_length.min(99));
    write_ascii_field(&mut gsi[251..253], &num_buf);
    write_ascii_field(&mut gsi[253..255], "23");
    gsi[255] = b'1';
    write_ascii_field(&mut gsi[256..264], "00000000");
    write_ascii_field(&mut gsi[264..272], "00000000");
    gsi[272] = b'1';
    gsi[273] = b'1';

    Ok(out)
}
