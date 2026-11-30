//! Fast single-pass rewriter for ASS override tag timestamps during Framerate Transform
//! (mirrors Aegisub `src/export_framerate.cpp` `AssTransformFramerateFilter::TransformTimeTags`).
//!
//! Handles `\t`, `\move` (6-arg), `\fad`, `\fade`, and karaoke tags (`\k`, `\K`, `\kf`, `\ko`, `\kt`).
//! Performs zero heap allocations when a line contains no `{...}` override blocks or when no tag
//! timestamps change, and formats rewritten tags on the stack with zero per-tag `Vec`/`String`
//! allocations.

use keyframes::{TimeType, Timecodes};
use std::fmt::{self, Write as _};

/// Fixed-capacity stack buffer implementing `fmt::Write` for zero-alloc tag formatting.
struct StackBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> StackBuf<N> {
    #[inline]
    const fn new() -> Self {
        Self {
            buf: [0u8; N],
            len: 0,
        }
    }

    #[inline]
    fn as_str(&self) -> &str {
        // SAFETY: Only valid UTF-8 strings are pushed via `fmt::Write::write_str`.
        // Since `forbid(unsafe_code)` is active, we use `std::str::from_utf8` with fallback.
        std::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }

    #[inline]
    fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl<const N: usize> fmt::Write for StackBuf<N> {
    #[inline]
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let b = s.as_bytes();
        if self.len + b.len() > N {
            return Err(fmt::Error);
        }
        self.buf[self.len..self.len + b.len()].copy_from_slice(b);
        self.len += b.len();
        Ok(())
    }
}

/// Transforms an absolute timestamp in ms from `input` timecodes to `output` timecodes,
/// preserving sub-frame fractional position (matches Aegisub `ConvertTime`).
#[inline]
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
#[must_use]
pub fn convert_time_ms(t_ms: i64, input: &Timecodes, output: &Timecodes) -> i64 {
    let f = input.time_ms_to_frame(t_ms, TimeType::Exact);
    let in_f0 = input.frame_to_time_ms(f, TimeType::Exact);
    let in_f1 = input.frame_to_time_ms(f.saturating_add(1), TimeType::Exact);
    let out_f0 = output.frame_to_time_ms(f, TimeType::Exact);
    let out_f1 = output.frame_to_time_ms(f.saturating_add(1), TimeType::Exact);
    let in_dur = in_f1.saturating_sub(in_f0).max(1);
    let frac = (t_ms.saturating_sub(in_f0) as f64) / (in_dur as f64);
    out_f0.saturating_add((frac * (out_f1.saturating_sub(out_f0) as f64)).round() as i64)
}

#[inline]
#[allow(clippy::cast_possible_truncation)]
fn parse_ms_arg(s: &str) -> Option<i64> {
    let t = s.trim();
    if let Ok(v) = t.parse::<i64>() {
        return Some(v);
    }
    let f = t.parse::<f64>().ok()?;
    if !f.is_finite() {
        return None;
    }
    Some(f.round() as i64)
}

/// Rewrites `\t`, `\move`, `\fad`, `\fade`, and `\k`/`\K`/`\kf`/`\ko`/`\kt` times inside `text`.
/// Returns `None` if no time tags were modified (zero-allocation fast path).
#[must_use]
pub fn transform_text_time_tags(
    text: &str,
    old_start_ms: i64,
    old_end_ms: i64,
    new_start_ms: i64,
    new_end_ms: i64,
    input: &Timecodes,
    output: &Timecodes,
) -> Option<String> {
    let bytes = text.as_bytes();
    if !bytes.contains(&b'{') {
        return None;
    }

    let len = bytes.len();
    let mut pos = 0usize;
    let mut out: Option<String> = None;
    let mut last_copied = 0usize;
    let _ = (new_start_ms, new_end_ms);
    let mut exact_new_start_cache: Option<i64> = None;
    let mut exact_new_end_cache: Option<i64> = None;
    let mut kara_old_ms = old_start_ms;
    let mut kara_new_ms: Option<i64> = None;

    while pos < len {
        let Some(rel_open) = bytes[pos..].iter().position(|&b| b == b'{') else {
            break;
        };
        let block_start = pos + rel_open + 1;
        let Some(rel_close) = bytes[block_start..].iter().position(|&b| b == b'}') else {
            break;
        };
        let block_end = block_start + rel_close;

        let mut i = block_start;
        while i < block_end {
            if bytes[i] != b'\\' {
                i += 1;
                continue;
            }
            let tag_start = i;
            let mut j = i + 1;
            let mut parens = 0usize;
            while j < block_end {
                let c = bytes[j];
                if c == b'(' {
                    parens += 1;
                } else if c == b')' && parens > 0 {
                    parens -= 1;
                } else if parens == 0 && c == b'\\' {
                    break;
                }
                j += 1;
            }

            // If a tag had an unmatched `(`, advance only to the next `\` inside `{...}` so
            // subsequent valid tags in the same block are still processed.
            if parens > 0 {
                if let Some(next_slash) = bytes[tag_start + 1..block_end]
                    .iter()
                    .position(|&b| b == b'\\')
                {
                    i = tag_start + 1 + next_slash;
                } else {
                    i = block_end;
                }
                continue;
            }

            let raw = &text[tag_start + 1..j];
            rewrite_single_tag(
                text,
                tag_start,
                raw,
                old_start_ms,
                old_end_ms,
                &mut exact_new_start_cache,
                &mut exact_new_end_cache,
                &mut kara_old_ms,
                &mut kara_new_ms,
                input,
                output,
                &mut out,
                &mut last_copied,
            );

            i = j;
        }
        pos = block_end + 1;
    }

    if let Some(mut buf) = out {
        buf.push_str(&text[last_copied..]);
        Some(buf)
    } else {
        None
    }
}

#[inline]
fn find_matching_paren(s: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, b) in s.bytes().enumerate() {
        if b == b'(' {
            depth += 1;
        } else if b == b')' {
            if depth == 0 {
                return Some(idx);
            }
            depth -= 1;
        }
    }
    None
}

#[inline]
fn emit_stack_if_changed(
    text: &str,
    tag_start: usize,
    tag_end: usize,
    replacement: &str,
    out: &mut Option<String>,
    last_copied: &mut usize,
) {
    if &text[tag_start..tag_end] == replacement {
        return;
    }
    let buf = out.get_or_insert_with(|| String::with_capacity(text.len() + 16));
    buf.push_str(&text[*last_copied..tag_start]);
    buf.push_str(replacement);
    *last_copied = tag_end;
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn rewrite_single_tag(
    text: &str,
    tag_start: usize,
    raw: &str,
    old_start_ms: i64,
    old_end_ms: i64,
    exact_new_start_cache: &mut Option<i64>,
    exact_new_end_cache: &mut Option<i64>,
    kara_old_ms: &mut i64,
    kara_new_ms: &mut Option<i64>,
    input: &Timecodes,
    output: &Timecodes,
    out: &mut Option<String>,
    last_copied: &mut usize,
) {
    let mut get_new_start = || {
        *exact_new_start_cache.get_or_insert_with(|| convert_time_ms(old_start_ms, input, output))
    };
    let mut get_new_end =
        || *exact_new_end_cache.get_or_insert_with(|| convert_time_ms(old_end_ms, input, output));
    // 1. \fad(t1, t2) [optional trailing comment]
    if let Some(after_prefix) = raw.strip_prefix("fad(")
        && let Some(close_rel) = find_matching_paren(after_prefix)
    {
        let inner = &after_prefix[..close_rel];
        if let Some((a, b)) = inner.split_once(',')
            && let (Some(t1), Some(t2)) = (parse_ms_arg(a), parse_ms_arg(b))
        {
            let nt1 = convert_time_ms(old_start_ms.saturating_add(t1), input, output)
                .saturating_sub(get_new_start())
                .max(0);
            let nt2 = get_new_end()
                .saturating_sub(convert_time_ms(
                    old_end_ms.saturating_sub(t2),
                    input,
                    output,
                ))
                .max(0);
            let mut sb = StackBuf::<64>::new();
            if write!(sb, "\\fad({nt1},{nt2})").is_ok() {
                let tag_end = tag_start + 1 + "fad(".len() + close_rel + 1;
                emit_stack_if_changed(text, tag_start, tag_end, sb.as_str(), out, last_copied);
                return;
            }
        }
    }

    // 2. \fade(a1, a2, a3, t1, t2, t3, t4)
    if let Some(after_prefix) = raw.strip_prefix("fade(")
        && let Some(close_rel) = find_matching_paren(after_prefix)
    {
        let inner = &after_prefix[..close_rel];
        let mut parts = [""; 7];
        let mut count = 0usize;
        let mut overflow = false;
        for seg in inner.split(',') {
            if count < 7 {
                parts[count] = seg.trim();
                count += 1;
            } else {
                overflow = true;
                break;
            }
        }
        if !overflow
            && count == 7
            && let (Some(t1), Some(t2), Some(t3), Some(t4)) = (
                parse_ms_arg(parts[3]),
                parse_ms_arg(parts[4]),
                parse_ms_arg(parts[5]),
                parse_ms_arg(parts[6]),
            )
        {
            let new_s = get_new_start();
            let map = |t: i64| {
                convert_time_ms(old_start_ms.saturating_add(t), input, output)
                    .saturating_sub(new_s)
                    .max(0)
            };
            let tag_end = tag_start + 1 + "fade(".len() + close_rel + 1;
            let mut sb = StackBuf::<160>::new();
            if write!(
                sb,
                "\\fade({},{},{},{},{},{},{})",
                parts[0],
                parts[1],
                parts[2],
                map(t1),
                map(t2),
                map(t3),
                map(t4)
            )
            .is_ok()
            {
                emit_stack_if_changed(text, tag_start, tag_end, sb.as_str(), out, last_copied);
            } else {
                let buf = out.get_or_insert_with(|| String::with_capacity(text.len() + 16));
                let before_len = buf.len();
                buf.push_str(&text[*last_copied..tag_start]);
                let wrote_start = buf.len();
                let _ = write!(
                    buf,
                    "\\fade({},{},{},{},{},{},{})",
                    parts[0],
                    parts[1],
                    parts[2],
                    map(t1),
                    map(t2),
                    map(t3),
                    map(t4)
                );
                if buf[wrote_start..] == text[tag_start..tag_end] {
                    buf.truncate(before_len);
                } else {
                    *last_copied = tag_end;
                }
            }
            return;
        }
    }

    // 3. \move(x1, y1, x2, y2, t1, t2) (only 6-arg form carries timestamps)
    if let Some(after_prefix) = raw.strip_prefix("move(")
        && let Some(close_rel) = find_matching_paren(after_prefix)
    {
        let inner = &after_prefix[..close_rel];
        let mut parts = [""; 6];
        let mut count = 0usize;
        let mut overflow = false;
        for seg in inner.split(',') {
            if count < 6 {
                parts[count] = seg.trim();
                count += 1;
            } else {
                overflow = true;
                break;
            }
        }
        if !overflow
            && count == 6
            && let (Some(t1), Some(t2)) = (parse_ms_arg(parts[4]), parse_ms_arg(parts[5]))
        {
            let nt1 = convert_time_ms(old_start_ms.saturating_add(t1), input, output)
                .saturating_sub(get_new_start())
                .max(0);
            let nt2 = convert_time_ms(old_start_ms.saturating_add(t2), input, output)
                .saturating_sub(get_new_start())
                .max(0);
            let tag_end = tag_start + 1 + "move(".len() + close_rel + 1;
            let mut sb = StackBuf::<160>::new();
            if write!(
                sb,
                "\\move({},{},{},{},{nt1},{nt2})",
                parts[0], parts[1], parts[2], parts[3]
            )
            .is_ok()
            {
                emit_stack_if_changed(text, tag_start, tag_end, sb.as_str(), out, last_copied);
            } else {
                let buf = out.get_or_insert_with(|| String::with_capacity(text.len() + 16));
                let before_len = buf.len();
                buf.push_str(&text[*last_copied..tag_start]);
                let wrote_start = buf.len();
                let _ = write!(
                    buf,
                    "\\move({},{},{},{},{nt1},{nt2})",
                    parts[0], parts[1], parts[2], parts[3]
                );
                if buf[wrote_start..] == text[tag_start..tag_end] {
                    buf.truncate(before_len);
                } else {
                    *last_copied = tag_end;
                }
            }
            return;
        }
    }

    // 4. \t(t1, t2, [accel,] \tags)
    if let Some(after_prefix) = raw.strip_prefix("t(")
        && let Some(close_rel) = find_matching_paren(after_prefix)
    {
        let inner = &after_prefix[..close_rel];
        if let Some((p0, rest1)) = inner.split_once(',')
            && let Some((p1, rest2)) = rest1.split_once(',')
            && let (Some(t1), Some(t2)) = (parse_ms_arg(p0), parse_ms_arg(p1))
        {
            let nt1 = convert_time_ms(old_start_ms.saturating_add(t1), input, output)
                .saturating_sub(get_new_start())
                .max(0);
            let nt2 = convert_time_ms(old_start_ms.saturating_add(t2), input, output)
                .saturating_sub(get_new_start())
                .max(0);
            let mut sb = StackBuf::<64>::new();
            if write!(sb, "\\t({nt1},{nt2}").is_ok() {
                let prefix_len = 1 + "t(".len() + p0.len() + 1 + p1.len();
                if sb.as_bytes() != &text.as_bytes()[tag_start..tag_start + prefix_len] {
                    let tag_end = tag_start + 1 + "t(".len() + close_rel + 1;
                    let buf = out.get_or_insert_with(|| String::with_capacity(text.len() + 16));
                    buf.push_str(&text[*last_copied..tag_start]);
                    buf.push_str(sb.as_str());
                    buf.push(',');
                    buf.push_str(rest2);
                    buf.push(')');
                    *last_copied = tag_end;
                }
                return;
            }
        }
    }

    // 5. Karaoke tags: \kf, \ko, \kt, \k, \K
    for prefix in ["kf", "ko", "kt", "k", "K"] {
        if let Some(val_str) = raw.strip_prefix(prefix) {
            let num_len = val_str
                .bytes()
                .take_while(|&b| b.is_ascii_digit() || b == b'.')
                .count();
            if num_len == 0 || !val_str.as_bytes()[0].is_ascii_digit() {
                continue;
            }
            let num_slice = &val_str[..num_len];
            let Some(cs) = parse_ms_arg(num_slice) else {
                continue;
            };
            let cs_ms = cs.saturating_mul(10);
            let tag_end = tag_start + 1 + prefix.len() + num_len;
            if prefix == "kt" {
                let nt = convert_time_ms(old_start_ms.saturating_add(cs_ms), input, output)
                    .saturating_sub(get_new_start())
                    .max(0);
                let ncs = nt.saturating_add(5) / 10;
                *kara_old_ms = old_start_ms.saturating_add(cs_ms);
                *kara_new_ms = Some(get_new_start().saturating_add(ncs.saturating_mul(10)));
                let mut sb = StackBuf::<32>::new();
                if write!(sb, "\\kt{ncs}").is_ok() {
                    emit_stack_if_changed(text, tag_start, tag_end, sb.as_str(), out, last_copied);
                }
                return;
            }
            let cur_kara_new = *kara_new_ms.get_or_insert_with(&mut get_new_start);
            let next_old = kara_old_ms.saturating_add(cs_ms);
            let next_new = convert_time_ms(next_old, input, output);
            let dur_cs = next_new
                .saturating_sub(cur_kara_new)
                .max(0)
                .saturating_add(5)
                / 10;
            *kara_old_ms = next_old;
            *kara_new_ms = Some(cur_kara_new.saturating_add(dur_cs.saturating_mul(10)));
            let mut sb = StackBuf::<32>::new();
            if write!(sb, "\\{prefix}{dur_cs}").is_ok() {
                emit_stack_if_changed(text, tag_start, tag_end, sb.as_str(), out, last_copied);
            }
            return;
        }
    }
}
