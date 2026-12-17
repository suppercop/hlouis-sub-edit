//! EBU STL (`.stl`, EBU Tech 3264) binary subtitle reader and writer.
//!
//! Matches Aegisub 3.5.1's EBU STL support:
//! - 1024-byte General Subtitle Information (GSI) block using code page 850 (`850`) and `CCT = "00"`
//! - 128-byte Text and Timing Information (TTI) blocks encoded in ISO/IEC 6937 at 25 fps (`STL25.01`)
//!   or 30 fps (`STL30.01`)
//! - `\N` / `\n` converted to EBU STL newline `0x8A`, `\h` to space, ASS `{...}` override tags stripped
//! - Unused bytes in the 112-byte text field padded with `0x8F`

use crate::SubtitleFormatError;
use crate::non_ass::recombine_dialogues;
use crate::txt::strip_ass_blocks_with_breaks_into;
use ass_core::{AssEvent, AssTime, ScriptFile};
use std::fmt::Write as _;

const GSI_LEN: usize = 1024;
const TTI_LEN: usize = 128;
const TTI_TEXT_LEN: usize = 112;
const EBU_NEWLINE: u8 = 0x8A;
const EBU_UNUSED: u8 = 0x8F;

/// ISO/IEC 6937 single-byte characters outside ASCII (`0xA0..=0xFE`).
const ISO6937_HIGH_SINGLES: &[(u8, char)] = &[
    (0xA0, '\u{00A0}'), // NO-BREAK SPACE
    (0xA1, '¡'),
    (0xA2, '¢'),
    (0xA3, '£'),
    (0xA4, '¤'),
    (0xA5, '¥'),
    (0xA7, '§'),
    (0xA9, '‘'),
    (0xAA, '“'),
    (0xAB, '«'),
    (0xAC, '←'),
    (0xAD, '↑'),
    (0xAE, '→'),
    (0xAF, '↓'),
    (0xB0, '°'),
    (0xB1, '±'),
    (0xB2, '²'),
    (0xB3, '³'),
    (0xB4, '×'),
    (0xB5, 'µ'),
    (0xB6, '¶'),
    (0xB7, '·'),
    (0xB8, '÷'),
    (0xB9, '’'),
    (0xBA, '”'),
    (0xBB, '»'),
    (0xBC, '¼'),
    (0xBD, '½'),
    (0xBE, '¾'),
    (0xBF, '¿'),
    (0xD0, '―'),
    (0xD1, '¹'),
    (0xD2, '®'),
    (0xD3, '©'),
    (0xD4, '™'),
    (0xD5, '♪'),
    (0xD6, '¬'),
    (0xD7, '¦'),
    (0xDC, '⅛'),
    (0xDD, '⅜'),
    (0xDE, '⅝'),
    (0xDF, '⅞'),
    (0xE0, 'Ω'),
    (0xE1, 'Æ'),
    (0xE2, 'Ð'),
    (0xE3, 'ª'),
    (0xE4, 'Ħ'),
    (0xE6, 'Ĳ'),
    (0xE7, 'Ŀ'),
    (0xE8, 'Ł'),
    (0xE9, 'Ø'),
    (0xEA, 'Œ'),
    (0xEB, 'º'),
    (0xEC, 'Þ'),
    (0xED, 'Ŧ'),
    (0xEE, 'Ŋ'),
    (0xEF, 'ŉ'),
    (0xF0, 'ĸ'),
    (0xF1, 'æ'),
    (0xF2, 'đ'),
    (0xF3, 'ð'),
    (0xF4, 'ħ'),
    (0xF5, 'ı'),
    (0xF6, 'ĳ'),
    (0xF7, 'ŀ'),
    (0xF8, 'ł'),
    (0xF9, 'ø'),
    (0xFA, 'œ'),
    (0xFB, 'ß'),
    (0xFC, 'þ'),
    (0xFD, 'ŧ'),
    (0xFE, 'ŋ'),
];

/// ISO/IEC 6937 combining-diacritic map: `(precomposed, prefix_byte, ascii_base, combining_mark)`.
/// Shared by both encoder (NFC + NFD) and decoder so round-trips remain exact.
const ISO6937_COMPOSED: &[(char, u8, u8, char)] = &[
    // 0xC1: Grave (\u{0300})
    ('À', 0xC1, b'A', '\u{0300}'),
    ('È', 0xC1, b'E', '\u{0300}'),
    ('Ì', 0xC1, b'I', '\u{0300}'),
    ('Ò', 0xC1, b'O', '\u{0300}'),
    ('Ù', 0xC1, b'U', '\u{0300}'),
    ('à', 0xC1, b'a', '\u{0300}'),
    ('è', 0xC1, b'e', '\u{0300}'),
    ('ì', 0xC1, b'i', '\u{0300}'),
    ('ò', 0xC1, b'o', '\u{0300}'),
    ('ù', 0xC1, b'u', '\u{0300}'),
    // 0xC2: Acute (\u{0301})
    ('Á', 0xC2, b'A', '\u{0301}'),
    ('Ć', 0xC2, b'C', '\u{0301}'),
    ('É', 0xC2, b'E', '\u{0301}'),
    ('Í', 0xC2, b'I', '\u{0301}'),
    ('Ĺ', 0xC2, b'L', '\u{0301}'),
    ('Ń', 0xC2, b'N', '\u{0301}'),
    ('Ó', 0xC2, b'O', '\u{0301}'),
    ('Ŕ', 0xC2, b'R', '\u{0301}'),
    ('Ś', 0xC2, b'S', '\u{0301}'),
    ('Ú', 0xC2, b'U', '\u{0301}'),
    ('Ý', 0xC2, b'Y', '\u{0301}'),
    ('Ź', 0xC2, b'Z', '\u{0301}'),
    ('á', 0xC2, b'a', '\u{0301}'),
    ('ć', 0xC2, b'c', '\u{0301}'),
    ('é', 0xC2, b'e', '\u{0301}'),
    ('í', 0xC2, b'i', '\u{0301}'),
    ('ĺ', 0xC2, b'l', '\u{0301}'),
    ('ń', 0xC2, b'n', '\u{0301}'),
    ('ó', 0xC2, b'o', '\u{0301}'),
    ('ŕ', 0xC2, b'r', '\u{0301}'),
    ('ś', 0xC2, b's', '\u{0301}'),
    ('ú', 0xC2, b'u', '\u{0301}'),
    ('ý', 0xC2, b'y', '\u{0301}'),
    ('ź', 0xC2, b'z', '\u{0301}'),
    // 0xC3: Circumflex (\u{0302})
    ('Â', 0xC3, b'A', '\u{0302}'),
    ('Ĉ', 0xC3, b'C', '\u{0302}'),
    ('Ê', 0xC3, b'E', '\u{0302}'),
    ('Ĝ', 0xC3, b'G', '\u{0302}'),
    ('Ĥ', 0xC3, b'H', '\u{0302}'),
    ('Î', 0xC3, b'I', '\u{0302}'),
    ('Ĵ', 0xC3, b'J', '\u{0302}'),
    ('Ô', 0xC3, b'O', '\u{0302}'),
    ('Ŝ', 0xC3, b'S', '\u{0302}'),
    ('Û', 0xC3, b'U', '\u{0302}'),
    ('Ŵ', 0xC3, b'W', '\u{0302}'),
    ('Ŷ', 0xC3, b'Y', '\u{0302}'),
    ('â', 0xC3, b'a', '\u{0302}'),
    ('ĉ', 0xC3, b'c', '\u{0302}'),
    ('ê', 0xC3, b'e', '\u{0302}'),
    ('ĝ', 0xC3, b'g', '\u{0302}'),
    ('ĥ', 0xC3, b'h', '\u{0302}'),
    ('î', 0xC3, b'i', '\u{0302}'),
    ('ĵ', 0xC3, b'j', '\u{0302}'),
    ('ô', 0xC3, b'o', '\u{0302}'),
    ('ŝ', 0xC3, b's', '\u{0302}'),
    ('û', 0xC3, b'u', '\u{0302}'),
    ('ŵ', 0xC3, b'w', '\u{0302}'),
    ('ŷ', 0xC3, b'y', '\u{0302}'),
    // 0xC4: Tilde (\u{0303})
    ('Ã', 0xC4, b'A', '\u{0303}'),
    ('Ĩ', 0xC4, b'I', '\u{0303}'),
    ('Ñ', 0xC4, b'N', '\u{0303}'),
    ('Õ', 0xC4, b'O', '\u{0303}'),
    ('Ũ', 0xC4, b'U', '\u{0303}'),
    ('ã', 0xC4, b'a', '\u{0303}'),
    ('ĩ', 0xC4, b'i', '\u{0303}'),
    ('ñ', 0xC4, b'n', '\u{0303}'),
    ('õ', 0xC4, b'o', '\u{0303}'),
    ('ũ', 0xC4, b'u', '\u{0303}'),
    // 0xC5: Macron (\u{0304})
    ('Ā', 0xC5, b'A', '\u{0304}'),
    ('Ē', 0xC5, b'E', '\u{0304}'),
    ('Ī', 0xC5, b'I', '\u{0304}'),
    ('Ō', 0xC5, b'O', '\u{0304}'),
    ('Ū', 0xC5, b'U', '\u{0304}'),
    ('ā', 0xC5, b'a', '\u{0304}'),
    ('ē', 0xC5, b'e', '\u{0304}'),
    ('ī', 0xC5, b'i', '\u{0304}'),
    ('ō', 0xC5, b'o', '\u{0304}'),
    ('ū', 0xC5, b'u', '\u{0304}'),
    // 0xC6: Breve (\u{0306})
    ('Ă', 0xC6, b'A', '\u{0306}'),
    ('Ğ', 0xC6, b'G', '\u{0306}'),
    ('Ŭ', 0xC6, b'U', '\u{0306}'),
    ('ă', 0xC6, b'a', '\u{0306}'),
    ('ğ', 0xC6, b'g', '\u{0306}'),
    ('ŭ', 0xC6, b'u', '\u{0306}'),
    // 0xC7: Dot above (\u{0307})
    ('Ċ', 0xC7, b'C', '\u{0307}'),
    ('Ė', 0xC7, b'E', '\u{0307}'),
    ('Ġ', 0xC7, b'G', '\u{0307}'),
    ('İ', 0xC7, b'I', '\u{0307}'),
    ('Ż', 0xC7, b'Z', '\u{0307}'),
    ('ċ', 0xC7, b'c', '\u{0307}'),
    ('ė', 0xC7, b'e', '\u{0307}'),
    ('ġ', 0xC7, b'g', '\u{0307}'),
    ('ż', 0xC7, b'z', '\u{0307}'),
    // 0xC8: Diaeresis (\u{0308})
    ('Ä', 0xC8, b'A', '\u{0308}'),
    ('Ë', 0xC8, b'E', '\u{0308}'),
    ('Ï', 0xC8, b'I', '\u{0308}'),
    ('Ö', 0xC8, b'O', '\u{0308}'),
    ('Ü', 0xC8, b'U', '\u{0308}'),
    ('Ÿ', 0xC8, b'Y', '\u{0308}'),
    ('ä', 0xC8, b'a', '\u{0308}'),
    ('ë', 0xC8, b'e', '\u{0308}'),
    ('ï', 0xC8, b'i', '\u{0308}'),
    ('ö', 0xC8, b'o', '\u{0308}'),
    ('ü', 0xC8, b'u', '\u{0308}'),
    ('ÿ', 0xC8, b'y', '\u{0308}'),
    // 0xCA: Ring above (\u{030A})
    ('Å', 0xCA, b'A', '\u{030A}'),
    ('Ů', 0xCA, b'U', '\u{030A}'),
    ('å', 0xCA, b'a', '\u{030A}'),
    ('ů', 0xCA, b'u', '\u{030A}'),
    // 0xCB: Cedilla (\u{0327})
    ('Ç', 0xCB, b'C', '\u{0327}'),
    ('Ģ', 0xCB, b'G', '\u{0327}'),
    ('Ķ', 0xCB, b'K', '\u{0327}'),
    ('Ļ', 0xCB, b'L', '\u{0327}'),
    ('Ņ', 0xCB, b'N', '\u{0327}'),
    ('Ŗ', 0xCB, b'R', '\u{0327}'),
    ('Ş', 0xCB, b'S', '\u{0327}'),
    ('Ţ', 0xCB, b'T', '\u{0327}'),
    ('ç', 0xCB, b'c', '\u{0327}'),
    ('ģ', 0xCB, b'g', '\u{0327}'),
    ('ķ', 0xCB, b'k', '\u{0327}'),
    ('ļ', 0xCB, b'l', '\u{0327}'),
    ('ņ', 0xCB, b'n', '\u{0327}'),
    ('ŗ', 0xCB, b'r', '\u{0327}'),
    ('ş', 0xCB, b's', '\u{0327}'),
    ('ţ', 0xCB, b't', '\u{0327}'),
    // 0xCD: Double acute (\u{030B})
    ('Ő', 0xCD, b'O', '\u{030B}'),
    ('Ű', 0xCD, b'U', '\u{030B}'),
    ('ő', 0xCD, b'o', '\u{030B}'),
    ('ű', 0xCD, b'u', '\u{030B}'),
    // 0xCE: Ogonek (\u{0328})
    ('Ą', 0xCE, b'A', '\u{0328}'),
    ('Ę', 0xCE, b'E', '\u{0328}'),
    ('Į', 0xCE, b'I', '\u{0328}'),
    ('Ų', 0xCE, b'U', '\u{0328}'),
    ('ą', 0xCE, b'a', '\u{0328}'),
    ('ę', 0xCE, b'e', '\u{0328}'),
    ('į', 0xCE, b'i', '\u{0328}'),
    ('ų', 0xCE, b'u', '\u{0328}'),
    // 0xCF: Caron (\u{030C})
    ('Č', 0xCF, b'C', '\u{030C}'),
    ('Ď', 0xCF, b'D', '\u{030C}'),
    ('Ě', 0xCF, b'E', '\u{030C}'),
    ('Ľ', 0xCF, b'L', '\u{030C}'),
    ('Ň', 0xCF, b'N', '\u{030C}'),
    ('Ř', 0xCF, b'R', '\u{030C}'),
    ('Š', 0xCF, b'S', '\u{030C}'),
    ('Ť', 0xCF, b'T', '\u{030C}'),
    ('Ž', 0xCF, b'Z', '\u{030C}'),
    ('č', 0xCF, b'c', '\u{030C}'),
    ('ď', 0xCF, b'd', '\u{030C}'),
    ('ě', 0xCF, b'e', '\u{030C}'),
    ('ľ', 0xCF, b'l', '\u{030C}'),
    ('ň', 0xCF, b'n', '\u{030C}'),
    ('ř', 0xCF, b'r', '\u{030C}'),
    ('š', 0xCF, b's', '\u{030C}'),
    ('ť', 0xCF, b't', '\u{030C}'),
    ('ž', 0xCF, b'z', '\u{030C}'),
];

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

#[inline]
fn is_iso6937_diacritic(b: u8) -> bool {
    matches!(b, 0xC1..=0xC8 | 0xCA..=0xCB | 0xCD..=0xCF)
}

#[inline]
fn is_combining_mark(ch: char) -> bool {
    matches!(ch, '\u{0300}'..='\u{036F}')
}

#[inline]
fn iso6937_single_byte(ch: char) -> Option<u8> {
    match ch {
        '–' | '—' => Some(0xD0),
        '\u{2126}' => Some(0xE0),
        '♩' => Some(0xD5),
        _ => ISO6937_HIGH_SINGLES
            .iter()
            .find_map(|&(byte, mapped)| (mapped == ch).then_some(byte)),
    }
}

#[inline]
fn iso6937_composed_pair(ch: char) -> Option<(u8, u8)> {
    ISO6937_COMPOSED
        .iter()
        .find_map(|&(pre, prefix, base, _)| (pre == ch).then_some((prefix, base)))
}

#[inline]
fn iso6937_nfd_pair(base: u8, comb: char) -> Option<(u8, u8)> {
    ISO6937_COMPOSED
        .iter()
        .find_map(|&(_, prefix, b, mark)| (b == base && mark == comb).then_some((prefix, base)))
}

#[inline]
fn push_unmappable(out: &mut Vec<u8>, allow_lossy: bool) -> Result<(), SubtitleFormatError> {
    if allow_lossy {
        out.push(b'?');
        Ok(())
    } else {
        Err(SubtitleFormatError::UnmappableCharacters {
            encoding: "ISO-6937".to_owned(),
        })
    }
}

/// Converts stripped ASS dialogue text to EBU STL ISO/IEC 6937 bytes
/// (`\N`/`\n` -> `0x8A`, `\h` -> `' '`).
fn encode_ass_text_to_stl(
    stripped: &str,
    out: &mut Vec<u8>,
    allow_lossy: bool,
) -> Result<(), SubtitleFormatError> {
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
        } else if ch == '\t' {
            out.push(b' ');
            continue;
        }

        // Check for combining diacritics attached to this scalar (NFD sequences or extra marks).
        if chars.peek().copied().is_some_and(is_combining_mark) {
            let first_comb = chars.next();
            let extra_comb = chars.peek().copied().is_some_and(is_combining_mark);
            while chars.peek().copied().is_some_and(is_combining_mark) {
                let _ = chars.next();
            }
            if extra_comb {
                push_unmappable(out, allow_lossy)?;
                continue;
            }
            if ch.is_ascii()
                && let Some(comb) = first_comb
                && let Some((prefix, base)) = iso6937_nfd_pair(ch as u8, comb)
            {
                out.push(prefix);
                out.push(base);
                continue;
            }
            push_unmappable(out, allow_lossy)?;
            continue;
        }

        if (' '..='~').contains(&ch) {
            out.push(ch as u8);
        } else if let Some((prefix, base)) = iso6937_composed_pair(ch) {
            out.push(prefix);
            out.push(base);
        } else if let Some(byte) = iso6937_single_byte(ch) {
            out.push(byte);
        } else {
            push_unmappable(out, allow_lossy)?;
        }
    }
    Ok(())
}

/// Decodes an ISO/IEC 6937 TTI text byte slice into ASS text (`0x8A` -> `\N`).
#[must_use]
pub fn decode_iso6937(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        i += 1;
        if b == EBU_NEWLINE {
            out.push_str("\\N");
            continue;
        }
        if b == EBU_UNUSED || b < 0x20 || (0x7F..=0x9F).contains(&b) {
            continue;
        }
        if is_iso6937_diacritic(b) && i < bytes.len() {
            let next = bytes[i];
            i += 1;
            if let Some(&(pre, _, _, _)) = ISO6937_COMPOSED
                .iter()
                .find(|&&(_, prefix, base, _)| prefix == b && base == next)
            {
                out.push(pre);
                continue;
            }
            if next == b' ' {
                let spacing = match b {
                    0xC1 => '`',
                    0xC2 => '´',
                    0xC3 => '^',
                    0xC4 => '~',
                    0xC5 => '¯',
                    0xC6 => '˘',
                    0xC7 => '˙',
                    0xC8 => '¨',
                    0xCA => '˚',
                    0xCB => '¸',
                    0xCD => '˝',
                    0xCE => '˛',
                    0xCF => 'ˇ',
                    _ => ' ',
                };
                out.push(spacing);
                continue;
            }
            if next == EBU_NEWLINE {
                out.push_str(r"\N");
                continue;
            }
            if next == EBU_UNUSED || next < 0x20 || (0x7F..=0x9F).contains(&next) {
                continue;
            }
            if (0x20..=0x7E).contains(&next) {
                out.push(char::from(next));
            } else if let Some(&(_, mapped)) =
                ISO6937_HIGH_SINGLES.iter().find(|&&(byte, _)| byte == next)
            {
                out.push(mapped);
            }
            continue;
        }
        if (0x20..=0x7E).contains(&b) {
            out.push(char::from(b));
        } else if let Some(&(_, mapped)) = ISO6937_HIGH_SINGLES.iter().find(|&&(byte, _)| byte == b)
        {
            out.push(mapped);
        }
    }
    out
}

/// Writes ASCII `src` into `dst` (truncating or leaving trailing bytes as-is).
fn write_ascii_field(dst: &mut [u8], src: &str) {
    let bytes = src.as_bytes();
    let n = bytes.len().min(dst.len());
    dst[..n].copy_from_slice(&bytes[..n]);
}

#[inline]
fn smpte_parts_to_time(parts: &[u8], fps_int: u64) -> AssTime {
    let hh = u64::from(parts[0]);
    let mm = u64::from(parts[1]);
    let ss = u64::from(parts[2]);
    let ff = u64::from(parts[3]);
    let total_frames = ((hh * 3600 + mm * 60 + ss) * fps_int) + ff;
    let ms = (total_frames * 1000 + fps_int / 2) / fps_int;
    AssTime::from_ms_rounded(ms)
}

/// Parses an EBU STL (`.stl`, EBU Tech 3264) binary subtitle buffer into an ASS [`ScriptFile`].
pub fn open_ebu_stl(bytes: &[u8]) -> Result<(ScriptFile, Vec<String>), SubtitleFormatError> {
    if bytes.len() < GSI_LEN {
        return Err(SubtitleFormatError::ParseError(
            "EBU STL input is shorter than 1024-byte GSI header".to_owned(),
        ));
    }
    if !(bytes.len() - GSI_LEN).is_multiple_of(TTI_LEN) {
        return Err(SubtitleFormatError::ParseError(
            "EBU STL payload size is not a multiple of 128-byte TTI blocks".to_owned(),
        ));
    }
    let dfc = &bytes[3..11];
    let fps_int: u64 = if dfc.starts_with(b"STL25") {
        25
    } else if dfc.starts_with(b"STL30") {
        30
    } else {
        return Err(SubtitleFormatError::ParseError(format!(
            "unsupported EBU STL disk format code: {}",
            String::from_utf8_lossy(dfc)
        )));
    };

    let mut warnings = Vec::new();
    let cct = &bytes[12..14];
    if cct != b"00" && cct != b"  " {
        warnings.push(format!(
            "EBU STL character code table `{}` decoded as ISO-6937",
            String::from_utf8_lossy(cct)
        ));
    }

    let mut script = ScriptFile::new_default();
    let events = script.ensure_events_section_mut();
    let mut pending_text: Vec<u8> = Vec::with_capacity(TTI_TEXT_LEN);
    let mut active_sn: Option<u16> = None;
    let mut active_start = AssTime::ZERO;
    let mut active_end = AssTime::ZERO;

    for tti in bytes[GSI_LEN..].as_chunks::<TTI_LEN>().0 {
        let cf = tti[15];
        if cf != 0 {
            continue;
        }
        let sn = u16::from_le_bytes([tti[1], tti[2]]);
        let ebn = tti[3];
        if ebn == 0xFE {
            continue;
        }

        if active_sn != Some(sn) {
            if active_sn.is_some() && !pending_text.is_empty() {
                events.push_event(AssEvent::dialogue(
                    active_start,
                    active_end,
                    decode_iso6937(&pending_text),
                ));
                pending_text.clear();
            }
            active_sn = Some(sn);
            active_start = smpte_parts_to_time(&tti[5..9], fps_int);
            let raw_end = smpte_parts_to_time(&tti[9..13], fps_int);
            if raw_end < active_start {
                warnings.push(format!(
                    "TTI subtitle {sn}: end time precedes start; clamping"
                ));
                active_end = active_start;
            } else {
                active_end = raw_end;
            }
        }

        let tf = &tti[16..TTI_LEN];
        let used_end = tf.iter().position(|&b| b == EBU_UNUSED).unwrap_or(tf.len());
        pending_text.extend_from_slice(&tf[..used_end]);

        if ebn == 0xFF {
            let decoded = decode_iso6937(&pending_text);
            events.push_event(AssEvent::dialogue(active_start, active_end, decoded));
            pending_text.clear();
            active_sn = None;
        }
    }

    if active_sn.is_some() && !pending_text.is_empty() {
        events.push_event(AssEvent::dialogue(
            active_start,
            active_end,
            decode_iso6937(&pending_text),
        ));
    }

    if events.event_count() == 0 {
        warnings.push("EBU STL file contains 0 subtitle events".to_owned());
    }

    Ok((script, warnings))
}

/// Serializes `script` to an EBU STL (`.stl`) binary buffer, returning
/// [`SubtitleFormatError::UnmappableCharacters`] when characters cannot be encoded in ISO/IEC 6937.
pub fn write_ebu_stl(
    script: &ScriptFile,
    opts: &EbuStlOptions,
) -> Result<Vec<u8>, SubtitleFormatError> {
    write_ebu_stl_inner(script, opts, false)
}

/// Serializes `script` to an EBU STL (`.stl`) binary buffer, replacing unmappable characters with `'?'`.
pub fn write_ebu_stl_lossy(
    script: &ScriptFile,
    opts: &EbuStlOptions,
) -> Result<Vec<u8>, SubtitleFormatError> {
    write_ebu_stl_inner(script, opts, true)
}

#[inline]
fn emit_tti_block(
    out: &mut Vec<u8>,
    sn: u16,
    ebn: u8,
    tci: [u8; 4],
    tco: [u8; 4],
    justification: u8,
    slice: &[u8],
) {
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
    tti[14] = justification;
    tti[15] = 0; // CF
    tti[16..].fill(EBU_UNUSED);
    tti[16..16 + slice.len()].copy_from_slice(slice);
    out.extend_from_slice(&tti);
}

const MAX_STL_SUBTITLES: usize = u16::MAX as usize;
const MAX_STL_TTI_BLOCKS: usize = 99_999;

#[inline]
fn ensure_tti_capacity(total_tti: usize) -> Result<(), SubtitleFormatError> {
    if total_tti >= MAX_STL_TTI_BLOCKS {
        return Err(SubtitleFormatError::LimitExceeded(format!(
            "EBU STL supports at most {MAX_STL_TTI_BLOCKS} TTI blocks"
        )));
    }
    Ok(())
}

#[allow(clippy::cast_possible_truncation)]
pub(crate) fn write_ebu_stl_inner(
    script: &ScriptFile,
    opts: &EbuStlOptions,
    allow_lossy: bool,
) -> Result<Vec<u8>, SubtitleFormatError> {
    if !opts.fps.is_finite() || opts.fps <= 0.0 {
        return Err(SubtitleFormatError::ParseError(format!(
            "invalid EBU STL framerate: {}",
            opts.fps
        )));
    }
    let is_25 = opts.fps < 27.5;
    let fps_int: u64 = if is_25 { 25 } else { 30 };

    let cues = recombine_dialogues(script);
    if cues.len() > MAX_STL_SUBTITLES {
        return Err(SubtitleFormatError::LimitExceeded(format!(
            "EBU STL supports at most {MAX_STL_SUBTITLES} subtitles (got {})",
            cues.len()
        )));
    }

    let mut out = Vec::with_capacity(GSI_LEN + cues.len().max(1) * TTI_LEN);
    out.resize(GSI_LEN, b' ');

    let mut stripped = String::with_capacity(128);
    let mut encoded = Vec::with_capacity(128);
    let mut total_subs: usize = 0;
    let mut total_tti: usize = 0;

    for ev in cues.iter() {
        total_subs += 1;
        let sn = u16::try_from(total_subs).map_err(|_| {
            SubtitleFormatError::LimitExceeded(format!(
                "EBU STL supports at most {MAX_STL_SUBTITLES} subtitles (got {total_subs})"
            ))
        })?;
        let tci = time_to_smpte_parts(ev.start, fps_int);
        let tco = time_to_smpte_parts(ev.end, fps_int);

        strip_ass_blocks_with_breaks_into(ev.text, "\n", false, &mut stripped);
        encode_ass_text_to_stl(&stripped, &mut encoded, allow_lossy)?;

        if encoded.is_empty() {
            ensure_tti_capacity(total_tti)?;
            emit_tti_block(&mut out, sn, 0xFF, tci, tco, opts.justification, &[]);
            total_tti += 1;
            continue;
        }

        let mut pos = 0usize;
        let mut chunk_idx = 0usize;
        while pos < encoded.len() {
            let mut end = (pos + TTI_TEXT_LEN).min(encoded.len());
            if end < encoded.len() && end > pos + 1 && is_iso6937_diacritic(encoded[end - 1]) {
                end -= 1;
            }
            let slice = &encoded[pos..end];
            let is_last = end == encoded.len();
            let ebn =
                if is_last {
                    0xFF
                } else {
                    u8::try_from(chunk_idx).ok().filter(|&b| b <= 0xFD).ok_or_else(|| {
                    SubtitleFormatError::ParseError(format!(
                        "subtitle #{sn} exceeds maximum EBU STL capacity (254 extension blocks)"
                    ))
                })?
                };
            ensure_tti_capacity(total_tti)?;
            emit_tti_block(&mut out, sn, ebn, tci, tco, opts.justification, slice);
            total_tti += 1;
            chunk_idx += 1;
            pos = end;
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
    let _ = write!(&mut num_buf, "{total_tti:05}");
    write_ascii_field(&mut gsi[238..243], &num_buf);

    num_buf.clear();
    let _ = write!(&mut num_buf, "{total_subs:05}");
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
