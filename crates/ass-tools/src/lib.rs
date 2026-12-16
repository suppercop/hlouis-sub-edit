//! Pure-logic subtitle editing tools matching Aegisub 3.5.1 semantics.
//!
//! All mutating tools return `ass_core::EditCommand` batches so every operation is undoable
//! as a single atomic step through `ass_core::UndoHistory`.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

mod find_replace;
mod join_split;
pub mod karaoke;
mod resample;
mod select;
mod shift;
mod tpp;

use ass_core::RawOverrideItem;
use thiserror::Error;

pub use find_replace::{
    FindReplaceOptions, SearchField, SearchScope, find_and_replace, find_and_replace_filtering,
    find_next_matching_event,
};
pub use join_split::{JoinMode, SplitMode, join_lines, split_line, split_selected_by_karaoke};
pub use karaoke::{
    KaraokeSyllable, merge_syllables, parse_karaoke_syllables, rebuild_karaoke_line,
    rebuild_karaoke_line_into, split_syllable,
};
pub use resample::{
    AspectRatioMode, ResampleOptions, VideoResample, resample_resolution,
    resample_resolution_for_video, resample_resolution_for_video_with_display_layout,
    resample_resolution_with_source_matrix,
};
pub use select::{MatchMode, SelectField, SelectLinesOptions, SelectionAction, select_lines};
pub use shift::{
    FrameTimeBounds, ShiftAffect, ShiftAmount, ShiftDirection, ShiftOptions, ShiftTarget,
    shift_times, shift_times_with_frame_bounds, shift_times_with_timecodes,
};
pub use tpp::{
    AdjacentLinkConfig, KeyframeSnapConfig, TppOptions, timing_post_process,
    timing_post_process_selected,
};

/// Errors returned by `ass-tools` operations.
#[derive(Debug, Error)]
pub enum ToolsError {
    #[error("invalid regular expression: {0}")]
    InvalidRegex(#[from] regex::Error),
    #[error("invalid event index: {0}")]
    InvalidEventIndex(usize),
    #[error("operation requires at least two selected lines")]
    InsufficientLines,
    #[error("frame-time table cannot be empty when shifting by frames")]
    EmptyFrameTable,
    #[error("invalid target resolution {0}x{1} (must be > 0)")]
    InvalidResolution(u32, u32),
    #[error("Manual offsets must leave a positive width and height.")]
    InvalidManualCanvas,
    #[error(
        "the script's {key} is `{value}`, which is not a positive integer; set it or pass an explicit source resolution"
    )]
    InvalidSourceResolution { key: &'static str, value: String },
}

/// Updates ASS drawing mode (`\p<N>`, bare `\p`, or `\p<=0`) from a `\p` tag's `raw_args`.
#[inline]
pub(crate) fn update_drawing_level(raw_args: &str, drawing_level: &mut u32) {
    let trimmed = raw_args.trim();
    if trimmed.is_empty() {
        *drawing_level = 0;
    } else if let Ok(lvl) = trimmed.parse::<i32>() {
        *drawing_level = lvl.max(0).cast_unsigned();
    }
}

#[inline]
pub(crate) const fn swar_has_byte(word: u64, byte: u8) -> bool {
    let mask = u64::from_ne_bytes([byte; 8]);
    let x = word ^ mask;
    (x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080) != 0
}

#[inline]
pub(crate) fn contains_either_byte_swar(bytes: &[u8], b1: u8, b2: u8) -> bool {
    let (chunks, remainder) = bytes.as_chunks::<8>();
    for &chunk in chunks {
        let w = u64::from_ne_bytes(chunk);
        if swar_has_byte(w, b1) || swar_has_byte(w, b2) {
            return true;
        }
    }
    for &b in remainder {
        if b == b1 || b == b2 {
            return true;
        }
    }
    false
}

/// Fast O(1)-dispatch tag-name matcher equivalent to `ass_core::tags::match_tag_name`.
#[inline]
#[allow(clippy::too_many_lines)]
fn match_tag_name_fast(bytes: &[u8], start: usize) -> (&str, usize) {
    let rest = &bytes[start..];
    if let Some(&b0) = rest.first() {
        let matched: Option<&'static str> = match b0 {
            b'p' => {
                if rest.starts_with(b"pbo") {
                    Some("pbo")
                } else if rest.starts_with(b"pos") {
                    Some("pos")
                } else {
                    Some("p")
                }
            }
            b'f' => match rest.get(1).copied() {
                Some(b's') => {
                    if rest.starts_with(b"fscx") {
                        Some("fscx")
                    } else if rest.starts_with(b"fscy") {
                        Some("fscy")
                    } else if rest.starts_with(b"fsvp") {
                        Some("fsvp")
                    } else if rest.starts_with(b"fsc") {
                        Some("fsc")
                    } else if rest.starts_with(b"fsp") {
                        Some("fsp")
                    } else {
                        Some("fs")
                    }
                }
                Some(b'a') => {
                    if rest.starts_with(b"fade") {
                        Some("fade")
                    } else if rest.starts_with(b"fax") {
                        Some("fax")
                    } else if rest.starts_with(b"fay") {
                        Some("fay")
                    } else if rest.starts_with(b"fad") {
                        Some("fad")
                    } else {
                        None
                    }
                }
                Some(b'r') => {
                    if rest.starts_with(b"frx") {
                        Some("frx")
                    } else if rest.starts_with(b"fry") {
                        Some("fry")
                    } else if rest.starts_with(b"frz") {
                        Some("frz")
                    } else if rest.starts_with(b"frs") {
                        Some("frs")
                    } else {
                        Some("fr")
                    }
                }
                Some(b'n') => Some("fn"),
                Some(b'e') => Some("fe"),
                _ => None,
            },
            b'b' => {
                if rest.starts_with(b"blur") {
                    Some("blur")
                } else if rest.starts_with(b"bord") {
                    Some("bord")
                } else if rest.starts_with(b"be") {
                    Some("be")
                } else {
                    Some("b")
                }
            }
            b'c' => {
                if rest.starts_with(b"clip") {
                    Some("clip")
                } else {
                    Some("c")
                }
            }
            b'i' => {
                if rest.starts_with(b"iclip") {
                    Some("iclip")
                } else {
                    Some("i")
                }
            }
            b't' => Some("t"),
            b'k' => match rest.get(1).copied() {
                Some(b'f') => Some("kf"),
                Some(b'o') => Some("ko"),
                Some(b't') => Some("kt"),
                _ => Some("k"),
            },
            b'K' => Some("K"),
            b'a' => {
                if rest.starts_with(b"alpha") {
                    Some("alpha")
                } else if rest.starts_with(b"an") {
                    Some("an")
                } else {
                    Some("a")
                }
            }
            b's' => {
                if rest.starts_with(b"shad") {
                    Some("shad")
                } else {
                    Some("s")
                }
            }
            b'm' if rest.starts_with(b"move") => Some("move"),
            b'o' if rest.starts_with(b"org") => Some("org"),
            b'r' => {
                if rest.starts_with(b"rndx") {
                    Some("rndx")
                } else if rest.starts_with(b"rndy") {
                    Some("rndy")
                } else if rest.starts_with(b"rndz") {
                    Some("rndz")
                } else if rest.starts_with(b"rnd") {
                    Some("rnd")
                } else {
                    Some("r")
                }
            }
            b'q' => Some("q"),
            b'u' => Some("u"),
            b'x' => {
                if rest.starts_with(b"xbord") {
                    Some("xbord")
                } else if rest.starts_with(b"xshad") {
                    Some("xshad")
                } else {
                    None
                }
            }
            b'y' => {
                if rest.starts_with(b"ybord") {
                    Some("ybord")
                } else if rest.starts_with(b"yshad") {
                    Some("yshad")
                } else {
                    None
                }
            }
            b'1' => match_num_tag(rest, "1img", "1vc", "1va", "1c", "1a"),
            b'2' => match_num_tag(rest, "2img", "2vc", "2va", "2c", "2a"),
            b'3' => match_num_tag(rest, "3img", "3vc", "3va", "3c", "3a"),
            b'4' => match_num_tag(rest, "4img", "4vc", "4va", "4c", "4a"),
            _ => None,
        };
        if let Some(tag) = matched {
            return (tag, start + tag.len());
        }
    }

    let mut end = start;
    while end < bytes.len() && bytes[end].is_ascii_alphabetic() {
        end += 1;
    }
    let slice = std::str::from_utf8(&bytes[start..end]).unwrap_or("");
    (slice, end)
}

#[inline]
fn match_num_tag(
    rest: &[u8],
    img: &'static str,
    vc: &'static str,
    va: &'static str,
    c: &'static str,
    a: &'static str,
) -> Option<&'static str> {
    if rest.starts_with(img.as_bytes()) {
        Some(img)
    } else if rest.starts_with(vc.as_bytes()) {
        Some(vc)
    } else if rest.starts_with(va.as_bytes()) {
        Some(va)
    } else if rest.starts_with(c.as_bytes()) {
        Some(c)
    } else if rest.starts_with(a.as_bytes()) {
        Some(a)
    } else {
        None
    }
}

/// Fast zero-allocation override block scanner equivalent to `ass_core::scan_override_block`.
#[inline]
pub(crate) fn scan_override_block_fast<'a>(
    text: &'a str,
    start: usize,
    mut f: impl FnMut(RawOverrideItem<'a>),
) -> (usize, bool) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = start;

    while i < len && bytes[i] != b'}' {
        if bytes[i] != b'\\' {
            let cstart = i;
            while i < len && bytes[i] != b'}' && bytes[i] != b'\\' {
                i += 1;
            }
            f(RawOverrideItem::Comment(&text[cstart..i]));
            continue;
        }

        i += 1;
        let (tag_name, after_name) = match_tag_name_fast(bytes, i);
        i = after_name;

        let arg_start = i;
        if tag_name == "t" {
            let mut paren_depth: u32 = 0;
            let mut saw_open_paren = false;
            while i < len && bytes[i] != b'}' {
                let b = bytes[i];
                if b == b'(' {
                    paren_depth = paren_depth.saturating_add(1);
                    saw_open_paren = true;
                    i += 1;
                } else if b == b')' {
                    paren_depth = paren_depth.saturating_sub(1);
                    i += 1;
                    if saw_open_paren && paren_depth == 0 {
                        break;
                    }
                } else if b == b'\\' && paren_depth == 0 {
                    break;
                } else {
                    i += 1;
                }
            }
        } else {
            while i < len && bytes[i] != b'}' && bytes[i] != b'\\' {
                i += 1;
            }
        }

        f(RawOverrideItem::Tag {
            name: tag_name,
            raw_args: &text[arg_start..i],
        });
    }

    if i < len && bytes[i] == b'}' {
        (i + 1, true)
    } else {
        (i, false)
    }
}

/// Skips an override block starting at `open_idx` (`bytes[open_idx] == b'{'`), updating
/// `drawing_level` only if the block contains a `\p` or `\r` tag (ignoring `\pos`, `\pbo`, `\rnd*`, etc.).
#[inline]
pub(crate) fn skip_override_block_tracking_drawing(
    text: &str,
    bytes: &[u8],
    open_idx: usize,
    drawing_level: &mut u32,
) -> usize {
    let len = bytes.len();
    let mut close = open_idx + 1;
    let mut has_drawing_or_reset = false;
    while close < len {
        let b = bytes[close];
        if b == b'}' {
            break;
        }
        if b == b'\\'
            && close + 1 < len
            && ((bytes[close + 1] == b'p'
                && (close + 2 >= len || !bytes[close + 2].is_ascii_alphabetic()))
                || (bytes[close + 1] == b'r' && !bytes[close + 2..].starts_with(b"nd")))
        {
            has_drawing_or_reset = true;
        }
        close += 1;
    }
    if has_drawing_or_reset {
        let (next, _) = scan_override_block_fast(text, open_idx + 1, |item| {
            if let RawOverrideItem::Tag { name, raw_args } = item {
                match name {
                    "p" => update_drawing_level(raw_args, drawing_level),
                    "r" => *drawing_level = 0,
                    _ => {}
                }
            }
        });
        next
    } else if close < len {
        close + 1
    } else {
        len
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_override_block_fast_matches_ass_core() {
        let cases = [
            r"{comment\pos(960,540)\org(100,200)\move(10,20,30,40,0,500)\fad(150,200)\t(0,400,1.5,\frz360\alpha&HFF&)\clip(0,0,100,50)\iclip(2,m 0 0 l 10 10)\k25\kf40\K10\ko15\kt5\unknownTag42}",
            r"{\1img(a)\2vc(b)\3va(c)\4c&HFF&\1a&H00&\xbord2\ybord3\xshad1\yshad-1\fscx120\fscy80\fade(0,1,2,3,4,5,6)\blur2\bord1\shad1\fsvp1\fsc100\fsp2\frx10\fry20\frz30\fax0.1\fay0.2\pbo4\frs5\rnd1\rndx10\rndy20\rndz30\fnArial\fs40\fe1\fr15\be1\an8\a2\b1\i1\u1\s1\c&H00&\p1\q2\rDefault}",
            r"{Tiếng Việt\pos(1,2) unclosed",
            r"{\123\foo99}",
            r"{\fnFont (1\fs40}",
            r"{\rStyle (A\k30}",
            r"{\t(0,500,\fs60)note\b1}",
        ];
        for case in cases {
            let mut expected = Vec::new();
            let exp_res = ass_core::scan_override_block(case, 1, |item| expected.push(item));
            let mut actual = Vec::new();
            let act_res = scan_override_block_fast(case, 1, |item| actual.push(item));
            assert_eq!(act_res, exp_res, "result mismatch on {case}");
            assert_eq!(actual, expected, "items mismatch on {case}");
        }

        let mut level = 0u32;
        let line = r"{\p1}m 0 0{\r}Score 100";
        let next = skip_override_block_tracking_drawing(line, line.as_bytes(), 0, &mut level);
        assert_eq!(next, 5);
        assert_eq!(level, 1);
        let next2 = skip_override_block_tracking_drawing(line, line.as_bytes(), 10, &mut level);
        assert_eq!(next2, 14);
        assert_eq!(level, 0);

        level = 1;
        let _ = skip_override_block_tracking_drawing(
            r"{\rnd10}m 0 0",
            r"{\rnd10}m 0 0".as_bytes(),
            0,
            &mut level,
        );
        assert_eq!(level, 1);
    }
}
