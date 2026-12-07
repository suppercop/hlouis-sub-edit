//! Shared zero-regex ASS override block utilities for pure-Rust automation tools.

use ass_core::{RawOverrideItem, ScriptFile, scan_override_block};
use std::fmt::Write as _;

/// Returns sorted, deduplicated logical event row indices within `script`.
pub(crate) fn sorted_unique_valid_rows(script: &ScriptFile, selected_rows: &[usize]) -> Vec<usize> {
    let Some(sec) = script.events_section() else {
        return Vec::new();
    };
    let count = sec.event_count();
    let mut rows: Vec<usize> = selected_rows
        .iter()
        .copied()
        .filter(|&i| i < count)
        .collect();
    rows.sort_unstable();
    rows.dedup();
    rows
}

/// Inserts `tags` (e.g. `\fad(100,100)`) inside the leading `{...}` override block when one
/// starts with tags (or is empty `{}`), otherwise prepends `{<tags>}` without corrupting
/// leading `{=...}` extradata prefixes or pure `{comment}` blocks.
pub(crate) fn inject_leading_tags(text: &str, tags: &str) -> String {
    if tags.is_empty() {
        return text.to_owned();
    }
    let prefix_len = if text.as_bytes().starts_with(b"{=") {
        ass_core::extradata::event_extradata_prefix_len(text)
    } else {
        0
    };
    let (extradata, rest) = text.split_at(prefix_len);
    if (rest.starts_with("{\\") || rest.starts_with("{}"))
        && let Some(close) = rest.find('}')
    {
        let mut out = String::with_capacity(text.len() + tags.len());
        out.push_str(extradata);
        out.push('{');
        out.push_str(tags);
        out.push_str(&rest[1..=close]);
        out.push_str(&rest[close + 1..]);
        return out;
    }
    let mut out = String::with_capacity(text.len() + tags.len() + 2);
    out.push_str(extradata);
    out.push('{');
    out.push_str(tags);
    out.push('}');
    out.push_str(rest);
    out
}

/// Formats `[r, g, b]` as ASS hexadecimal color `&HBBGGRR&`.
pub(crate) fn write_ass_color_rgb(out: &mut String, rgb: [u8; 3]) {
    let _ = write!(out, "&H{:02X}{:02X}{:02X}&", rgb[2], rgb[1], rgb[0]);
}

/// Formats a finite `f32` cleanly with up to 2 decimal places, trimming trailing zeros.
pub(crate) fn write_f32_compact(out: &mut String, val: f32) {
    let clean = if val.is_finite() { val } else { 0.0 };
    let rounded = (clean * 100.0).round() / 100.0;
    let abs_diff = (rounded - rounded.round()).abs();
    if abs_diff < 0.005 {
        #[allow(clippy::cast_possible_truncation)]
        let iv = rounded.round() as i64;
        let _ = write!(out, "{iv}");
    } else {
        let mut buf = String::new();
        let _ = write!(buf, "{rounded:.2}");
        while buf.ends_with('0') {
            let _ = buf.pop();
        }
        if buf.ends_with('.') {
            let _ = buf.pop();
        }
        out.push_str(&buf);
    }
}

/// Strips override tags whose bare names satisfy `should_strip`, dropping any resulting empty `{}`.
pub(crate) fn strip_matching_tags(
    text: &str,
    mut should_strip: impl FnMut(&str) -> bool,
) -> String {
    if !text.contains('{') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut block_buf = String::with_capacity(64);
    let mut i = 0usize;
    let bytes = text.as_bytes();
    let len = bytes.len();

    while i < len {
        let Some(rel_open) = text[i..].find('{') else {
            out.push_str(&text[i..]);
            break;
        };
        out.push_str(&text[i..i + rel_open]);
        let brace_pos = i + rel_open;

        block_buf.clear();
        let (after, closed) = scan_override_block(text, brace_pos + 1, |item| match item {
            RawOverrideItem::Comment(c) => {
                if !c.is_empty() {
                    block_buf.push_str(c);
                }
            }
            RawOverrideItem::Tag { name, raw_args } => {
                if !should_strip(name) {
                    block_buf.push('\\');
                    block_buf.push_str(name);
                    block_buf.push_str(raw_args);
                }
            }
        });

        if !closed {
            out.push_str(&text[brace_pos..after]);
            i = after;
            continue;
        }
        if !block_buf.is_empty() {
            out.push('{');
            out.push_str(&block_buf);
            out.push('}');
        }
        i = after;
    }
    out
}

/// Parses an integer token from the start of `s`, clamping negative values safely.
pub(crate) fn parse_leading_f32(s: &str) -> Option<(f32, &str)> {
    let trimmed = s.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ',');
    if trimmed.is_empty() {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut idx = 0usize;
    if idx < bytes.len() && (bytes[idx] == b'+' || bytes[idx] == b'-') {
        idx += 1;
    }
    let mut has_digits = false;
    while idx < bytes.len() && bytes[idx].is_ascii_digit() {
        has_digits = true;
        idx += 1;
    }
    if idx < bytes.len() && bytes[idx] == b'.' {
        idx += 1;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            has_digits = true;
            idx += 1;
        }
    }
    if !has_digits {
        return None;
    }
    let num = trimmed[..idx].parse::<f32>().ok()?;
    Some((num, &trimmed[idx..]))
}
