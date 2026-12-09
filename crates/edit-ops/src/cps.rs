//! Aegisub 3.5.1 character-per-second (CPS) and visual line-length metrics.
//!
//! Mirrors Aegisub `src/utils.cpp` (`CharacterCount`) and `src/subs_controller.cpp`:
//! - Strips `{...}` override blocks.
//! - Tracks `\pN` vector drawing mode (`\p1`..`\pN` suppresses visible text until `\p0`, bare `\p`, or `\r`).
//! - Splits visual lines on `\N` (hard break) and optionally `\n` (soft break).
//! - Treats `\h` (hard space) as whitespace.
//! - Returns `0.0` CPS for zero/negative-duration lines (matching Aegisub `BaseGrid::GetCPS`).
//! - Zero heap allocation per line (single-pass byte/UTF-8 scanner).

use ass_core::AssEvent;
use unicode_segmentation::UnicodeSegmentation;

/// Options controlling CPS and character counting (matches Aegisub 3.5.1 preferences).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpsOptions {
    /// Ignore whitespace characters (`' '`, `'\t'`, `\h`, etc.). Aegisub default: `true`.
    pub ignore_whitespace: bool,
    /// Ignore ASCII & Unicode punctuation characters. Aegisub default: `false`.
    pub ignore_punctuation: bool,
    /// Treat soft line break `\n` as a visual line break (when `false`, treated as whitespace).
    pub treat_soft_break_as_newline: bool,
    /// Minimum positive duration in centiseconds used as CPS denominator. Default: `1` (0.01 s).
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
    /// Characters per second (`char_count / duration_seconds`), or `0.0` if `char_count == 0`
    /// or duration `<= 0`.
    pub cps: f64,
}

/// Computes visible character count, max visual line length, line count, and CPS for an
/// [`AssEvent`]. Zero heap allocations.
#[must_use]
#[inline]
pub fn event_metrics(event: &AssEvent, options: CpsOptions) -> LineMetrics {
    let (char_count, max_line_len, line_count) = count_text_metrics(event.text(), options);
    let raw_dur_cs = i64::from(event.end().as_cs()) - i64::from(event.start().as_cs());
    #[allow(clippy::cast_precision_loss)]
    let cps = if char_count == 0 || raw_dur_cs <= 0 {
        0.0
    } else {
        let dur_cs = raw_dur_cs.max(options.min_duration_cs.max(1));
        (char_count as f64) * 100.0 / (dur_cs as f64)
    };
    LineMetrics {
        char_count,
        max_line_len,
        line_count,
        cps,
    }
}

/// 256-entry classification table:
/// - `0` = ignored ASCII byte (whitespace or punctuation per options)
/// - `1` = counted ASCII byte
/// - `2` = special byte requiring slow-path handling (`{`, `\`, or non-ASCII `>= 0x80`)
const fn build_byte_table(ignore_ws: bool, ignore_punct: bool) -> [u8; 256] {
    let mut t = [2u8; 256];
    let mut i = 0usize;
    while i < 128 {
        #[allow(clippy::cast_possible_truncation)]
        let b = i as u8;
        if b == b'{' || b == b'\\' {
            t[i] = 2;
        } else {
            let skip = (ignore_ws && b.is_ascii_whitespace())
                || (ignore_punct && b.is_ascii_punctuation());
            t[i] = if skip { 0 } else { 1 };
        }
        i += 1;
    }
    t
}

const BYTE_CLASS_TABLES: [[u8; 256]; 4] = [
    build_byte_table(false, false),
    build_byte_table(true, false),
    build_byte_table(false, true),
    build_byte_table(true, true),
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
    let table = &BYTE_CLASS_TABLES[table_idx];

    let mut pos = 0usize;
    let mut in_drawing = false;

    let mut total_chars = 0usize;
    let mut cur_line_len = 0usize;
    let mut max_line_len = 0usize;
    let mut line_count = 1usize;

    while pos < len {
        let b = bytes[pos];
        let cls = table[usize::from(b)];

        // Fast ASCII plain-text run (no `{`, no `\`, no UTF-8 decoding).
        if cls <= 1 {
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
                let run_start = pos;
                cur_line_len += usize::from(cls);
                pos += 1;
                // 4x unrolled inner loop: 1 branch per 4 ASCII bytes, zero unsafe.
                while pos + 4 <= len {
                    let v0 = table[usize::from(bytes[pos])];
                    let v1 = table[usize::from(bytes[pos + 1])];
                    let v2 = table[usize::from(bytes[pos + 2])];
                    let v3 = table[usize::from(bytes[pos + 3])];
                    if (v0 | v1 | v2 | v3) > 1 {
                        break;
                    }
                    cur_line_len +=
                        usize::from(v0) + usize::from(v1) + usize::from(v2) + usize::from(v3);
                    pos += 4;
                }
                while pos < len {
                    let v = table[usize::from(bytes[pos])];
                    if v > 1 {
                        break;
                    }
                    cur_line_len += usize::from(v);
                    pos += 1;
                }
                if pos < len && bytes[pos] >= 0x80 {
                    // Back up one non-control ASCII byte so NFD combining marks or joiners
                    // immediately following it (e.g. `e\u{0301}`) stay in one grapheme cluster.
                    if pos > run_start && !bytes[pos - 1].is_ascii_control() {
                        pos -= 1;
                        cur_line_len -= usize::from(table[usize::from(bytes[pos])]);
                    }
                    let run_end = find_plain_run_end(bytes, pos + 1);
                    cur_line_len += count_grapheme_run(&text[pos..run_end], options);
                    pos = run_end;
                }
            }
            continue;
        }

        // Override tag block `{...}`
        if b == b'{' {
            let mut end = pos + 1;
            let mut saw_p_or_r = false;
            while end < len {
                let cb = bytes[end];
                if cb == b'}' {
                    break;
                }
                if cb == b'p' || (in_drawing && cb == b'r') {
                    saw_p_or_r = true;
                }
                end += 1;
            }
            if end < len {
                if saw_p_or_r {
                    update_drawing_mode(&bytes[pos + 1..end], &mut in_drawing);
                }
                pos = end + 1;
                continue;
            }
            // Unclosed `{` is treated as plain text by libass/Aegisub.
            if !in_drawing && !options.ignore_punctuation {
                cur_line_len += 1;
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
            if !in_drawing && !options.ignore_punctuation {
                cur_line_len += 1;
            }
            pos += 1;
            continue;
        }

        // Non-ASCII UTF-8 plain-text run up to the next `{`, `\`, or EOF: count extended
        // grapheme clusters (UAX #29, zero heap allocation).
        let run_end = find_plain_run_end(bytes, pos + 1);
        if !in_drawing {
            cur_line_len += count_grapheme_run(&text[pos..run_end], options);
        }
        pos = run_end;
    }

    total_chars += cur_line_len;
    if cur_line_len > max_line_len {
        max_line_len = cur_line_len;
    }

    (total_chars, max_line_len, line_count)
}

#[inline]
fn find_plain_run_end(bytes: &[u8], mut end: usize) -> usize {
    let len = bytes.len();
    while end < len {
        let b = bytes[end];
        if b == b'{' || b == b'\\' {
            break;
        }
        end += 1;
    }
    end
}

#[inline]
fn count_grapheme_run(run: &str, options: CpsOptions) -> usize {
    let mut count = 0usize;
    for grapheme in run.graphemes(true) {
        if should_count_grapheme(grapheme, options) {
            count += 1;
        }
    }
    count
}

/// Scans an override tag block (without outer braces) for `\p<digits>`, bare `\p`, and `\r`
/// drawing toggles.
#[inline]
fn update_drawing_mode(tag_block: &[u8], in_drawing: &mut bool) {
    let mut i = 0usize;
    let len = tag_block.len();
    let mut t_parens = 0usize;
    while i < len {
        let ch = tag_block[i];
        if t_parens > 0 {
            if ch == b'(' {
                t_parens += 1;
            } else if ch == b')' {
                t_parens -= 1;
            }
            i += 1;
            continue;
        }
        if ch == b'\\' && i + 1 < len {
            let tag_ch = tag_block[i + 1];
            if tag_ch == b't' && (i + 2 >= len || !tag_block[i + 2].is_ascii_alphabetic()) {
                let mut k = i + 2;
                while k < len && tag_block[k].is_ascii_whitespace() {
                    k += 1;
                }
                if k < len && tag_block[k] == b'(' {
                    t_parens = 1;
                    i = k + 1;
                    continue;
                }
            } else if tag_ch == b'p' {
                let next_is_alpha = i + 2 < len && tag_block[i + 2].is_ascii_alphabetic();
                if !next_is_alpha {
                    let mut j = i + 2;
                    while j < len && tag_block[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < len && tag_block[j] == b'+' {
                        j += 1;
                    }
                    let mut val = 0u32;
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
            } else if tag_ch == b'r' {
                // `\r` resets drawing mode to 0 in libass/Aegisub (skip `\rnd`).
                let is_rnd = i + 3 < len && tag_block[i + 2] == b'n' && tag_block[i + 3] == b'd';
                if !is_rnd {
                    *in_drawing = false;
                }
            }
        }
        i += 1;
    }
}

#[inline]
fn should_count_grapheme(grapheme: &str, options: CpsOptions) -> bool {
    if options.ignore_whitespace && grapheme.chars().all(char::is_whitespace) {
        return false;
    }
    if options.ignore_punctuation
        && let Some(first) = grapheme.chars().next()
        && is_unicode_punctuation(first)
        && !grapheme.chars().any(char::is_alphanumeric)
    {
        return false;
    }
    true
}

#[inline]
fn is_unicode_punctuation(ch: char) -> bool {
    ch.is_ascii_punctuation()
        || matches!(
            ch,
            '\u{00A1}'
                | '\u{00A7}'
                | '\u{00AB}'
                | '\u{00B6}'..='\u{00B7}'
                | '\u{00BB}'
                | '\u{00BF}'
                | '\u{037E}'
                | '\u{0387}'
                | '\u{060C}'
                | '\u{061B}'
                | '\u{061F}'
                | '\u{2010}'..='\u{2027}'
                | '\u{2030}'..='\u{205E}'
                | '\u{3001}'..='\u{303F}'
                | '\u{FF01}'..='\u{FF0F}'
                | '\u{FF1A}'..='\u{FF20}'
                | '\u{FF3B}'..='\u{FF40}'
                | '\u{FF5B}'..='\u{FF65}'
        )
}
