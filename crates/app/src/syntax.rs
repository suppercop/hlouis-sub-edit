//! ASS line syntax highlighter producing `egui::text::LayoutJob` using theme colors.

use crate::theme::ThemePalette;
use egui::text::{ByteIndex, LayoutJob, LayoutSection, TextFormat};
use egui::{Color32, FontId};

/// Token categories highlighted in the ASS edit box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Brace,
    Tag,
    KaraokeTag,
    Value,
    Escape,
    DrawingCommand,
    DrawingCoord,
    Comment,
    Text,
}

/// A contiguous UTF-8 byte span with an assigned [`TokenKind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HighlightSpan {
    pub start: usize,
    pub end: usize,
    pub kind: TokenKind,
}

impl TokenKind {
    /// Maps a token kind to its palette color.
    #[must_use]
    pub const fn color(self, palette: &ThemePalette) -> Color32 {
        match self {
            Self::Brace => palette.syn_braces,
            Self::Tag => palette.syn_tag,
            Self::KaraokeTag => palette.syn_karaoke,
            Self::Value => palette.syn_value,
            Self::Escape => palette.syn_escape,
            Self::DrawingCommand => palette.syn_drawing_cmd,
            Self::DrawingCoord => palette.syn_drawing_coord,
            Self::Comment => palette.syn_comment,
            Self::Text => palette.syn_text,
        }
    }
}

/// Tokenizes an ASS dialogue line into an existing scratch `Vec<HighlightSpan>` without
/// allocating when capacity suffices.
pub fn tokenize_ass_line_into(text: &str, spans: &mut Vec<HighlightSpan>) {
    spans.clear();
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut drawing_level: u32 = 0;

    while i < len {
        if bytes[i] == b'{' {
            push_span(spans, i, i + 1, TokenKind::Brace);
            i += 1;
            i = scan_override_block(text, i, spans, &mut drawing_level);
            if i < len && bytes[i] == b'}' {
                push_span(spans, i, i + 1, TokenKind::Brace);
                i += 1;
            }
        } else {
            let next_brace = find_byte(bytes, i, b'{').unwrap_or(len);
            if drawing_level > 0 {
                scan_drawing_segment(text, i, next_brace, spans);
            } else {
                scan_dialogue_segment(bytes, i, next_brace, spans);
            }
            i = next_brace;
        }
    }
}

/// Tokenizes an ASS dialogue line into contiguous spans covering `0..text.len()`.
#[must_use]
pub fn tokenize_ass_line(text: &str) -> Vec<HighlightSpan> {
    let mut spans = Vec::with_capacity(16);
    tokenize_ass_line_into(text, &mut spans);
    spans
}

use std::cell::RefCell;

thread_local! {
    static LAYOUT_SCRATCH: RefCell<Vec<HighlightSpan>> = const { RefCell::new(Vec::new()) };
}

/// Builds an `egui::text::LayoutJob` with syntax colors from `palette`, reusing `scratch` spans.
#[must_use]
pub fn build_layout_job_with_scratch(
    text: &str,
    font_id: &FontId,
    wrap_width: f32,
    palette: &ThemePalette,
    scratch: &mut Vec<HighlightSpan>,
) -> LayoutJob {
    if text.is_empty() {
        scratch.clear();
        let mut job =
            LayoutJob::simple(String::new(), font_id.clone(), palette.syn_text, wrap_width);
        // `LayoutJob::simple` creates one empty section covering `0..0`.
        job.wrap.max_width = wrap_width;
        return job;
    }

    tokenize_ass_line_into(text, scratch);
    let len = text.len();
    let base_fmt = TextFormat::simple(font_id.clone(), palette.syn_text);
    let colors = [
        palette.syn_braces,
        palette.syn_tag,
        palette.syn_karaoke,
        palette.syn_value,
        palette.syn_escape,
        palette.syn_drawing_cmd,
        palette.syn_drawing_coord,
        palette.syn_comment,
        palette.syn_text,
    ];
    let mut sections = Vec::with_capacity(scratch.len());
    sections.extend(scratch.iter().map(|span| {
        debug_assert!(span.start <= span.end && span.end <= len);
        let mut format = base_fmt.clone();
        format.color = colors[span.kind as usize];
        LayoutSection {
            leading_space: 0.0,
            wrap_indent: 0.0,
            byte_range: ByteIndex(span.start)..ByteIndex(span.end),
            format,
        }
    }));

    let mut job = LayoutJob {
        text: text.to_owned(),
        sections,
        ..LayoutJob::default()
    };
    job.wrap.max_width = wrap_width;
    job
}

/// Builds an `egui::text::LayoutJob` with syntax colors from `palette`.
#[must_use]
pub fn build_layout_job(
    text: &str,
    font_id: &FontId,
    wrap_width: f32,
    palette: &ThemePalette,
) -> LayoutJob {
    LAYOUT_SCRATCH.with(|cell| {
        if let Ok(mut scratch) = cell.try_borrow_mut() {
            let job =
                build_layout_job_with_scratch(text, font_id, wrap_width, palette, &mut scratch);
            if scratch.capacity() > 4096 {
                scratch.clear();
                scratch.shrink_to(256);
            }
            job
        } else {
            let mut scratch = Vec::with_capacity(64);
            build_layout_job_with_scratch(text, font_id, wrap_width, palette, &mut scratch)
        }
    })
}

#[inline]
fn push_span(spans: &mut Vec<HighlightSpan>, start: usize, end: usize, kind: TokenKind) {
    if start >= end {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.end == start
        && last.kind == kind
    {
        last.end = end;
        return;
    }
    spans.push(HighlightSpan { start, end, kind });
}

#[inline]
fn find_byte(bytes: &[u8], start: usize, needle: u8) -> Option<usize> {
    bytes[start..]
        .iter()
        .position(|&b| b == needle)
        .map(|rel| start + rel)
}

fn scan_override_block(
    text: &str,
    mut i: usize,
    spans: &mut Vec<HighlightSpan>,
    drawing_level: &mut u32,
) -> usize {
    let bytes = text.as_bytes();
    let len = bytes.len();

    while i < len && bytes[i] != b'}' {
        if bytes[i] != b'\\' {
            let start = i;
            // All delimiters (`}`, `\`) are ASCII (< 0x80), so byte-wise scanning is UTF-8 safe.
            while i < len && bytes[i] != b'}' && bytes[i] != b'\\' {
                i += 1;
            }
            push_span(spans, start, i, TokenKind::Comment);
            continue;
        }

        let tag_start = i;
        i += 1; // consume '\'
        let (tag_name, after_name) = match_tag_name(bytes, i);
        let tag_kind = if is_karaoke_tag(tag_name) {
            TokenKind::KaraokeTag
        } else {
            TokenKind::Tag
        };
        push_span(spans, tag_start, after_name, tag_kind);
        i = after_name;

        let val_start = i;
        let mut paren_depth: u32 = 0;
        let mut pending_val_start = val_start;

        while i < len && bytes[i] != b'}' {
            let b = bytes[i];
            if b == b'(' {
                paren_depth += 1;
                i += 1;
            } else if b == b')' {
                paren_depth = paren_depth.saturating_sub(1);
                i += 1;
            } else if b == b'\\' {
                if paren_depth == 0 {
                    break;
                }
                // Nested override tag inside `\t(...)` or similar parenthesized argument.
                push_span(spans, pending_val_start, i, TokenKind::Value);
                let nested_start = i;
                i += 1;
                let (nested_name, nested_after) = match_tag_name(bytes, i);
                let nested_kind = if is_karaoke_tag(nested_name) {
                    TokenKind::KaraokeTag
                } else {
                    TokenKind::Tag
                };
                push_span(spans, nested_start, nested_after, nested_kind);
                i = nested_after;
                pending_val_start = i;
            } else {
                // Non-delimiter bytes (including UTF-8 continuation bytes >= 0x80) cannot match
                // ASCII delimiters `{`, `}`, `(`, `)`, `\`.
                i += 1;
            }
        }
        push_span(spans, pending_val_start, i, TokenKind::Value);

        if tag_name == "p" {
            let val_slice = text.get(val_start..i).unwrap_or("").trim();
            *drawing_level = val_slice.parse::<u32>().unwrap_or(0);
        }
    }

    i
}

fn scan_dialogue_segment(bytes: &[u8], mut i: usize, end: usize, spans: &mut Vec<HighlightSpan>) {
    let mut text_start = i;
    while i < end {
        let Some(rel) = bytes[i..end].iter().position(|&b| b == b'\\') else {
            break;
        };
        let bs = i + rel;
        if bs + 1 < end && matches!(bytes[bs + 1], b'N' | b'n' | b'h') {
            push_span(spans, text_start, bs, TokenKind::Text);
            push_span(spans, bs, bs + 2, TokenKind::Escape);
            i = bs + 2;
            text_start = i;
        } else {
            i = bs + 1;
        }
    }
    push_span(spans, text_start, end, TokenKind::Text);
}

fn scan_drawing_segment(text: &str, mut i: usize, end: usize, spans: &mut Vec<HighlightSpan>) {
    let bytes = text.as_bytes();
    while i < end {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            let start = i;
            while i < end && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            push_span(spans, start, i, TokenKind::Text);
        } else if matches!(b, b'm' | b'n' | b'l' | b'b' | b's' | b'p' | b'c')
            && (i + 1 == end || !bytes[i + 1].is_ascii_alphabetic())
        {
            push_span(spans, i, i + 1, TokenKind::DrawingCommand);
            i += 1;
        } else if b.is_ascii_digit() || b == b'-' || b == b'.' {
            let start = i;
            i += 1;
            while i < end && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            push_span(spans, start, i, TokenKind::DrawingCoord);
        } else {
            let start = i;
            i = advance_char(text, i);
            push_span(spans, start, i, TokenKind::Text);
        }
    }
}

#[inline]
fn match_tag_name(bytes: &[u8], start: usize) -> (&str, usize) {
    let rest = &bytes[start..];
    let candidates: &[&str] = match rest.first().copied() {
        Some(b'1') => &["1img", "1vc", "1va", "1c", "1a"],
        Some(b'2') => &["2img", "2vc", "2va", "2c", "2a"],
        Some(b'3') => &["3img", "3vc", "3va", "3c", "3a"],
        Some(b'4') => &["4img", "4vc", "4va", "4c", "4a"],
        Some(b'a') => &["alpha", "an", "a"],
        Some(b'b') => &["blur", "bord", "be", "b"],
        Some(b'c') => &["clip", "c"],
        Some(b'f') => &[
            "fscx", "fscy", "fade", "fsvp", "fsc", "fsp", "frx", "fry", "frz", "fax", "fay", "fad",
            "frs", "fn", "fs", "fe", "fr",
        ],
        Some(b'i') => &["iclip", "i"],
        Some(b'k') => &["kf", "ko", "kt", "k"],
        Some(b'K') => &["K"],
        Some(b'm') => &["move"],
        Some(b'o') => &["org"],
        Some(b'p') => &["pbo", "pos", "p"],
        Some(b'q') => &["q"],
        Some(b'r') => &["rnd", "r"],
        Some(b's') => &["shad", "s"],
        Some(b't') => &["t"],
        Some(b'u') => &["u"],
        Some(b'x') => &["xbord", "xshad"],
        Some(b'y') => &["ybord", "yshad"],
        _ => &[],
    };

    for &tag in candidates {
        let tb = tag.as_bytes();
        if rest.starts_with(tb) {
            return (tag, start + tb.len());
        }
    }

    // Fallback: take leading ASCII alphabetic characters for unknown tags.
    let mut end = start;
    while end < bytes.len() && bytes[end].is_ascii_alphabetic() {
        end += 1;
    }
    let slice = std::str::from_utf8(&bytes[start..end]).unwrap_or("");
    (slice, end)
}

#[inline]
fn is_karaoke_tag(tag_name: &str) -> bool {
    matches!(tag_name, "k" | "K" | "kf" | "ko" | "kt")
}

fn advance_char(text: &str, byte_idx: usize) -> usize {
    text.get(byte_idx..)
        .and_then(|s| s.chars().next())
        .map_or(text.len(), |ch| byte_idx + ch.len_utf8())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slice_tokens(line: &str) -> Vec<(TokenKind, &str)> {
        tokenize_ass_line(line)
            .into_iter()
            .map(|s| (s.kind, &line[s.start..s.end]))
            .collect()
    }

    #[test]
    fn highlights_tags_values_karaoke_and_escapes() {
        let line = r"{\an8\pos(960,120)\k25\kf40}Xin chào\N日本語\h!";
        let tokens = slice_tokens(line);
        assert_eq!(
            tokens,
            vec![
                (TokenKind::Brace, "{"),
                (TokenKind::Tag, r"\an"),
                (TokenKind::Value, "8"),
                (TokenKind::Tag, r"\pos"),
                (TokenKind::Value, "(960,120)"),
                (TokenKind::KaraokeTag, r"\k"),
                (TokenKind::Value, "25"),
                (TokenKind::KaraokeTag, r"\kf"),
                (TokenKind::Value, "40"),
                (TokenKind::Brace, "}"),
                (TokenKind::Text, "Xin chào"),
                (TokenKind::Escape, r"\N"),
                (TokenKind::Text, "日本語"),
                (TokenKind::Escape, r"\h"),
                (TokenKind::Text, "!"),
            ]
        );
    }

    #[test]
    fn highlights_nested_transform_and_drawing_commands() {
        let line = r"{\t(0,500,\frz360)\p1}m 0 0 l 100 0 100 50{\p0}Done";
        let tokens = slice_tokens(line);
        assert!(tokens.contains(&(TokenKind::Tag, r"\t")));
        assert!(tokens.contains(&(TokenKind::Tag, r"\frz")));
        assert!(tokens.contains(&(TokenKind::DrawingCommand, "m")));
        assert!(tokens.contains(&(TokenKind::DrawingCommand, "l")));
        assert!(tokens.contains(&(TokenKind::DrawingCoord, "100")));
        assert_eq!(tokens.last().copied(), Some((TokenKind::Text, "Done")));
    }

    #[test]
    fn handles_unclosed_brace_and_multibyte_utf8_safely() {
        let line = r"{\fnSegoe UI Tiếng Việt";
        let tokens = slice_tokens(line);
        let reconstructed: String = tokens.iter().map(|(_, s)| *s).collect();
        assert_eq!(reconstructed, line);
    }

    #[test]
    fn build_layout_job_matches_with_scratch_for_empty_and_complex_lines() {
        let palette = ThemePalette::light();
        let font = FontId::monospace(15.0);
        let mut scratch = Vec::new();
        let samples = [
            "",
            r"{\an5\fs48\frz-12\t(0,400,\fscx115\c&H00FFFF&)}Xin chào Tiếng Việt\N{\k30}Ka{\kf45}raoke — 日本語テスト{\p1\pos(100,100)}m 0 0 l 120 0 120 40{\p0}",
        ];
        for sample in samples {
            let direct = build_layout_job(sample, &font, 720.0, &palette);
            let with_scratch =
                build_layout_job_with_scratch(sample, &font, 720.0, &palette, &mut scratch);
            assert_eq!(direct.text, with_scratch.text);
            assert!((direct.wrap.max_width - 720.0).abs() < f32::EPSILON);
            assert_eq!(direct.sections.len(), with_scratch.sections.len());
            for (a, b) in direct.sections.iter().zip(&with_scratch.sections) {
                assert_eq!(a.byte_range, b.byte_range);
                assert!((a.leading_space - 0.0).abs() < f32::EPSILON);
                assert!((a.wrap_indent - 0.0).abs() < f32::EPSILON);
                assert_eq!(a.format.color, b.format.color);
                assert_eq!(a.format.font_id, b.format.font_id);
            }
            if !sample.is_empty() {
                let tokens = tokenize_ass_line(sample);
                assert_eq!(direct.sections.len(), tokens.len());
                for (sec, tok) in direct.sections.iter().zip(&tokens) {
                    assert_eq!(sec.format.color, tok.kind.color(&palette));
                }
            }
        }
    }
}
