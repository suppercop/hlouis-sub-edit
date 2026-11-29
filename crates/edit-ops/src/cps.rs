//! Aegisub 3.5.1 character-per-second (CPS) and visual line-length metrics.
//!
//! Mirrors Aegisub `src/utils.cpp` (`CharacterCount`) and `src/subs_controller.cpp`:
//! - Strips `{...}` override blocks.
//! - Tracks `\pN` vector drawing mode (`\p1`..`\pN` suppresses visible text until `\p0`).
//! - Splits visual lines on `\N` (hard break) and optionally `\n` (soft break).
//! - Treats `\h` (hard space) as whitespace.
//! - Zero heap allocation per line (single-pass byte/UTF-8 scanner).

use ass_core::AssEvent;

/// Options controlling CPS and character counting (matches Aegisub 3.5.1 preferences).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpsOptions {
    /// Ignore whitespace characters (`' '`, `'\t'`, `\h`, etc.). Aegisub default: `true`.
    pub ignore_whitespace: bool,
    /// Ignore ASCII & Unicode punctuation characters. Aegisub default: `false`.
    pub ignore_punctuation: bool,
    /// Treat soft line break `\n` as a visual line break (when `false`, treated as whitespace).
    pub treat_soft_break_as_newline: bool,
    /// Minimum duration in centiseconds used as CPS denominator (prevents division by zero;
    /// Aegisub clamps very short/zero durations). Default: `1` (0.01 s).
    pub min_duration_cs: i64,
}

impl Default for CpsOptions {
    fn default() -> Self {
        Self {
            ignore_whitespace: true,
            ignore_punctuation: false,
            treat_soft_break_as_newline: false,
            min_duration_cs: 1,
        }
    }
}

/// Computed metrics for a single subtitle line.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LineMetrics {
    /// Total visible character count (excluding override tags, drawings, and ignored chars).
    pub char_count: usize,
    /// Longest single visual line (in counted characters) across `\N` splits.
    pub max_line_len: usize,
    /// Number of visual lines (1 + number of `\N` breaks).
    pub line_count: usize,
    /// Characters per second (`char_count / duration_seconds`), or `0.0` if `char_count == 0`.
    pub cps: f64,
}

/// Computes visible character count, max visual line length, line count, and CPS for an
/// [`AssEvent`]. Zero heap allocations.
#[must_use]
#[inline]
pub fn event_metrics(event: &AssEvent, options: CpsOptions) -> LineMetrics {
    let (char_count, max_line_len, line_count) = count_text_metrics(event.text(), options);
    let dur_cs = (i64::from(event.end().as_cs()) - i64::from(event.start().as_cs()))
        .max(options.min_duration_cs.max(1));
    #[allow(clippy::cast_precision_loss)]
    let cps = if char_count == 0 {
        0.0
    } else {
        (char_count as f64) * 100.0 / (dur_cs as f64)
    };
    LineMetrics {
        char_count,
        max_line_len,
        line_count,
        cps,
    }
}

const fn build_ascii_table(ignore_ws: bool, ignore_punct: bool) -> [u8; 128] {
    let mut t = [0u8; 128];
    let mut i = 0usize;
    while i < 128 {
        #[allow(clippy::cast_possible_truncation)]
        let b = i as u8;
        let skip =
            (ignore_ws && b.is_ascii_whitespace()) || (ignore_punct && b.is_ascii_punctuation());
        t[i] = if skip { 0 } else { 1 };
        i += 1;
    }
    t
}

const ASCII_COUNT_TABLES: [[u8; 128]; 4] = [
    build_ascii_table(false, false),
    build_ascii_table(true, false),
    build_ascii_table(false, true),
    build_ascii_table(true, true),
];

/// Computes `(char_count, max_line_len, line_count)` for raw ASS event text in a single pass
/// with zero heap allocations.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn count_text_metrics(text: &str, options: CpsOptions) -> (usize, usize, usize) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let table_idx =
        usize::from(options.ignore_whitespace) | (usize::from(options.ignore_punctuation) << 1);
    let ascii_table = &ASCII_COUNT_TABLES[table_idx];

    let mut pos = 0usize;
    let mut in_drawing = false;

    let mut total_chars = 0usize;
    let mut cur_line_len = 0usize;
    let mut max_line_len = 0usize;
    let mut line_count = 1usize;

    while pos < len {
        let b = bytes[pos];

        // Fast ASCII plain-text run (no `{`, no `\`, no UTF-8 decoding).
        if b < 0x80 && b != b'{' && b != b'\\' {
            if in_drawing {
                pos += 1;
                while pos < len {
                    let nb = bytes[pos];
                    if nb == b'{' || nb == b'\\' {
                        break;
                    }
                    pos += 1;
                }
            } else {
                cur_line_len += usize::from(ascii_table[usize::from(b)]);
                pos += 1;
                while pos < len {
                    let nb = bytes[pos];
                    if nb >= 0x80 || nb == b'{' || nb == b'\\' {
                        break;
                    }
                    cur_line_len += usize::from(ascii_table[usize::from(nb)]);
                    pos += 1;
                }
            }
            continue;
        }

        // Override tag block `{...}`
        if b == b'{' {
            let mut end = pos + 1;
            while end < len && bytes[end] != b'}' {
                end += 1;
            }
            if end < len {
                let tag_block = &bytes[pos + 1..end];
                update_drawing_mode(tag_block, &mut in_drawing);
                pos = end + 1;
                continue;
            }
            // Unclosed `{` is treated as plain text by libass/Aegisub.
            if !in_drawing {
                cur_line_len += usize::from(ascii_table[usize::from(b'{')]);
            }
            pos += 1;
            continue;
        }

        // Escape sequences `\N`, `\n`, `\h`
        if b == b'\\' {
            if pos + 1 < len {
                let next = bytes[pos + 1];
                if next == b'N' {
                    if !in_drawing {
                        total_chars += cur_line_len;
                        if cur_line_len > max_line_len {
                            max_line_len = cur_line_len;
                        }
                        cur_line_len = 0;
                        line_count += 1;
                    }
                    pos += 2;
                    continue;
                }
                if next == b'n' {
                    if !in_drawing {
                        if options.treat_soft_break_as_newline {
                            total_chars += cur_line_len;
                            if cur_line_len > max_line_len {
                                max_line_len = cur_line_len;
                            }
                            cur_line_len = 0;
                            line_count += 1;
                        } else if !options.ignore_whitespace {
                            cur_line_len += 1;
                        }
                    }
                    pos += 2;
                    continue;
                }
                if next == b'h' {
                    if !in_drawing && !options.ignore_whitespace {
                        cur_line_len += 1;
                    }
                    pos += 2;
                    continue;
                }
            }
            if !in_drawing {
                cur_line_len += usize::from(ascii_table[usize::from(b'\\')]);
            }
            pos += 1;
            continue;
        }

        // Non-ASCII UTF-8 fast paths (avoids `str` boundary checks and Unicode table lookups for
        // Latin-Extended / Vietnamese / Cyrillic / Greek / etc. letters).
        if (0xC2..=0xDF).contains(&b) && pos + 1 < len {
            // Only whitespace in U+0080..=U+07FF is U+00A0 (0xC2 0xA0); no chars in
            // `is_unicode_punctuation` live in this range.
            if !(in_drawing || options.ignore_whitespace && b == 0xC2 && bytes[pos + 1] == 0xA0) {
                cur_line_len += 1;
            }
            pos += 2;
            continue;
        }
        if b == 0xE1 && pos + 2 < len && bytes[pos + 1] != 0x9A {
            // U+1000..=U+1FFF (except 0xE1 0x9A 0x80 = U+1680 OGHAM SPACE MARK): includes all
            // Vietnamese precomposed vowels (U+1E00..=U+1EFF), no whitespace or punctuation.
            if !in_drawing {
                cur_line_len += 1;
            }
            pos += 3;
            continue;
        }

        // General UTF-8 fallback (U+2000+, U+3000+, U+FF00+, U+1680, 4-byte scalars).
        let ch = text[pos..].chars().next().unwrap_or('\0');
        if !in_drawing && should_count_unicode(ch, options) {
            cur_line_len += 1;
        }
        pos += ch.len_utf8();
    }

    total_chars += cur_line_len;
    if cur_line_len > max_line_len {
        max_line_len = cur_line_len;
    }

    (total_chars, max_line_len, line_count)
}

/// Scans an override tag block (without outer braces) for `\p<digits>` drawing toggles.
#[inline]
fn update_drawing_mode(tag_block: &[u8], in_drawing: &mut bool) {
    let mut i = 0usize;
    let len = tag_block.len();
    while i + 2 < len {
        if tag_block[i] == b'\\' && tag_block[i + 1] == b'p' && tag_block[i + 2].is_ascii_digit() {
            let mut val = 0u32;
            let mut j = i + 2;
            while j < len && tag_block[j].is_ascii_digit() {
                val = val
                    .saturating_mul(10)
                    .saturating_add(u32::from(tag_block[j] - b'0'));
                j += 1;
            }
            *in_drawing = val > 0;
            i = j;
            continue;
        }
        i += 1;
    }
}

#[inline]
fn should_count_unicode(ch: char, options: CpsOptions) -> bool {
    if options.ignore_whitespace && ch.is_whitespace() {
        return false;
    }
    if options.ignore_punctuation && is_unicode_punctuation(ch) {
        return false;
    }
    true
}

#[inline]
fn is_unicode_punctuation(ch: char) -> bool {
    ch.is_ascii_punctuation()
        || matches!(
            ch,
            '\u{2000}'..='\u{206F}'
                | '\u{3000}'..='\u{303F}'
                | '\u{FF01}'..='\u{FF0F}'
                | '\u{FF1A}'..='\u{FF20}'
                | '\u{FF3B}'..='\u{FF40}'
                | '\u{FF5B}'..='\u{FF65}'
        )
}
