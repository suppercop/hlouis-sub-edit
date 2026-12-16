//! Fast single-pass rewriter for ASS override tag timestamps during Framerate Transform
//! (mirrors Aegisub `src/export_framerate.cpp` `AssTransformFramerateFilter::TransformTimeTags`).
//!
//! Handles `\t`, `\move` (6-arg), `\fad`, `\fade`, and karaoke tags (`\k`, `\K`, `\kf`, `\ko`, `\kt`).
//! Performs zero heap allocations when a line contains no `{...}` override blocks or when no tag
//! timestamps change, and formats rewritten tags on the stack with zero per-tag `Vec`/`String`
//! allocations.

use keyframes::timecodes::CfrFast;
use keyframes::{TimeType, Timecodes};
use std::fmt::Write as _;

const DIGIT_PAIRS: &[u8; 200] = b"\
0001020304050607080910111213141516171819\
2021222324252627282930313233343536373839\
4041424344454647484950515253545556575859\
6061626364656667686970717273747576777879\
8081828384858687888990919293949596979899";

/// Fixed-capacity stack buffer for zero-alloc, zero-`core::fmt` tag formatting.
struct StackBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
}

fn push_bytes_slice(buf: &mut [u8], len: &mut usize, s: &[u8]) -> bool {
    if *len + s.len() > buf.len() {
        return false;
    }
    buf[*len..*len + s.len()].copy_from_slice(s);
    *len += s.len();
    true
}

#[allow(clippy::cast_possible_truncation)]
fn push_i64_slice(buf: &mut [u8], len: &mut usize, v: i64) -> bool {
    if v < 0 {
        if *len >= buf.len() {
            return false;
        }
        buf[*len] = b'-';
        *len += 1;
    }
    let mut n = v.unsigned_abs();
    if n < 10 {
        if *len >= buf.len() {
            return false;
        }
        buf[*len] = b'0' + (n as u8);
        *len += 1;
        return true;
    }
    let mut tmp = [0u8; 20];
    let mut pos = tmp.len();
    while n >= 100 {
        let idx = ((n % 100) as usize) * 2;
        n /= 100;
        pos -= 2;
        tmp[pos] = DIGIT_PAIRS[idx];
        tmp[pos + 1] = DIGIT_PAIRS[idx + 1];
    }
    if n >= 10 {
        let idx = (n as usize) * 2;
        pos -= 2;
        tmp[pos] = DIGIT_PAIRS[idx];
        tmp[pos + 1] = DIGIT_PAIRS[idx + 1];
    } else {
        pos -= 1;
        tmp[pos] = b'0' + (n as u8);
    }
    push_bytes_slice(buf, len, &tmp[pos..])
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
    fn push_byte(&mut self, b: u8) -> bool {
        if self.len >= N {
            return false;
        }
        self.buf[self.len] = b;
        self.len += 1;
        true
    }

    #[inline]
    fn push_bytes(&mut self, s: &[u8]) -> bool {
        push_bytes_slice(&mut self.buf, &mut self.len, s)
    }

    #[inline]
    fn push_i64(&mut self, v: i64) -> bool {
        push_i64_slice(&mut self.buf, &mut self.len, v)
    }

    #[inline]
    fn as_str(&self) -> &str {
        // SAFETY: Only valid UTF-8 strings and ASCII digits/punctuation are pushed.
        // Since `forbid(unsafe_code)` is active, we use `std::str::from_utf8` with fallback.
        std::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }

    #[inline]
    fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

/// Transforms an absolute timestamp in ms from `input` timecodes to `output` timecodes,
/// preserving sub-frame fractional position (matches Aegisub `ConvertTime`).
#[inline]
#[allow(clippy::cast_possible_truncation)]
#[must_use]
pub fn convert_time_ms(t_ms: i64, input: &Timecodes, output: &Timecodes) -> i64 {
    if let (Some(in_fc), Some(out_fc)) = (input.fast_cfr(), output.fast_cfr())
        && let Some(converted) = in_fc.convert_time_ms_fast(out_fc, t_ms)
    {
        return converted;
    }
    convert_time_ms_slow(t_ms, input, output)
}

#[cold]
#[inline(never)]
#[allow(clippy::cast_possible_truncation)]
fn convert_time_ms_slow(t_ms: i64, input: &Timecodes, output: &Timecodes) -> i64 {
    if std::ptr::eq(input, output) || input == output {
        return t_ms;
    }
    let f = input.time_ms_to_frame(t_ms, TimeType::Exact);
    let in_f0 = input.frame_to_time_ms(f, TimeType::Exact);
    let in_f1 = input.frame_to_time_ms(f.saturating_add(1), TimeType::Exact);
    let out_f0 = output.frame_to_time_ms(f, TimeType::Exact);
    let out_f1 = output.frame_to_time_ms(f.saturating_add(1), TimeType::Exact);
    let in_dur = in_f1.saturating_sub(in_f0).max(1);
    let frac = (t_ms.saturating_sub(in_f0) as f64) / (in_dur as f64);
    out_f0.saturating_add((frac * (out_f1.saturating_sub(out_f0) as f64)).round() as i64)
}

#[inline(always)]
#[allow(clippy::inline_always)]
fn convert_time_ms_cached(
    t_ms: i64,
    fast_cfr: Option<(CfrFast, CfrFast)>,
    input: &Timecodes,
    output: &Timecodes,
) -> i64 {
    if let Some((in_fc, out_fc)) = fast_cfr
        && let Some(converted) = in_fc.convert_time_ms_fast(out_fc, t_ms)
    {
        return converted;
    }
    convert_time_ms_slow(t_ms, input, output)
}

#[cold]
#[inline(never)]
#[allow(clippy::cast_possible_truncation)]
fn parse_ms_arg_slow(t: &str) -> Option<i64> {
    if let Ok(v) = t.parse::<i64>() {
        return Some(v);
    }
    let f = t.parse::<f64>().ok()?;
    if !f.is_finite() {
        return None;
    }
    Some(f.round() as i64)
}

#[inline]
fn parse_ms_arg(s: &str) -> Option<i64> {
    let t = s.trim();
    let b = t.as_bytes();
    if b.is_empty() {
        return None;
    }
    let (neg, digits) = if b[0] == b'-' {
        (true, &b[1..])
    } else {
        (false, b)
    };
    if !digits.is_empty() && digits.len() <= 18 {
        let mut acc = 0i64;
        let mut ok = true;
        for &ch in digits {
            let d = ch.wrapping_sub(b'0');
            if d > 9 {
                ok = false;
                break;
            }
            acc = acc * 10 + i64::from(d);
        }
        if ok {
            return Some(if neg { -acc } else { acc });
        }
    }
    parse_ms_arg_slow(t)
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
    if old_start_ms == new_start_ms
        && old_end_ms == new_end_ms
        && (input.cfr_rational().is_none() || output.cfr_rational().is_none())
        && (std::ptr::eq(input, output) || input == output)
    {
        return None;
    }
    let bytes = text.as_bytes();
    let mut rel_open = bytes.iter().position(|&b| b == b'{')?;

    let len = bytes.len();
    let mut pos = 0usize;
    let mut out: Option<String> = None;
    let mut last_copied = 0usize;
    let _ = (new_start_ms, new_end_ms);
    let fast_cfr = input.fast_cfr().zip(output.fast_cfr());
    let mut exact_new_start_cache: Option<i64> = None;
    let mut exact_new_end_cache: Option<i64> = None;
    let mut kara_old_ms = old_start_ms;
    let mut kara_new_ms: Option<i64> = None;

    loop {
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
                fast_cfr,
                input,
                output,
                &mut out,
                &mut last_copied,
            );

            i = j;
        }
        pos = block_end + 1;
        if pos >= len {
            break;
        }
        let Some(next_open) = bytes[pos..].iter().position(|&b| b == b'{') else {
            break;
        };
        rel_open = next_open;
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
fn emit_stack_if_changed_bytes(
    text: &str,
    tag_start: usize,
    tag_end: usize,
    replacement: &[u8],
    out: &mut Option<String>,
    last_copied: &mut usize,
) {
    if &text.as_bytes()[tag_start..tag_end] == replacement {
        return;
    }
    let Ok(rep_str) = std::str::from_utf8(replacement) else {
        return;
    };
    let buf = out.get_or_insert_with(|| String::with_capacity(text.len() + 16));
    buf.push_str(&text[*last_copied..tag_start]);
    buf.push_str(rep_str);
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
    fast_cfr: Option<(CfrFast, CfrFast)>,
    input: &Timecodes,
    output: &Timecodes,
    out: &mut Option<String>,
    last_copied: &mut usize,
) {
    let Some(&first) = raw.as_bytes().first() else {
        return;
    };
    let mut get_new_start = || {
        *exact_new_start_cache
            .get_or_insert_with(|| convert_time_ms_cached(old_start_ms, fast_cfr, input, output))
    };
    let mut get_new_end = || {
        *exact_new_end_cache
            .get_or_insert_with(|| convert_time_ms_cached(old_end_ms, fast_cfr, input, output))
    };

    match first {
        b'f' => {
            // 1. \fad(t1, t2)
            if let Some(after_prefix) = raw.strip_prefix("fad(")
                && let Some(close_rel) = find_matching_paren(after_prefix)
            {
                let inner = &after_prefix[..close_rel];
                if let Some((a, b)) = inner.split_once(',')
                    && let (Some(t1), Some(t2)) = (parse_ms_arg(a), parse_ms_arg(b))
                {
                    let nt1 = convert_time_ms_cached(
                        old_start_ms.saturating_add(t1),
                        fast_cfr,
                        input,
                        output,
                    )
                    .saturating_sub(get_new_start())
                    .max(0);
                    let nt2 = get_new_end()
                        .saturating_sub(convert_time_ms_cached(
                            old_end_ms.saturating_sub(t2),
                            fast_cfr,
                            input,
                            output,
                        ))
                        .max(0);
                    let mut sb = StackBuf::<64>::new();
                    if sb.push_bytes(b"\\fad(")
                        && sb.push_i64(nt1)
                        && sb.push_byte(b',')
                        && sb.push_i64(nt2)
                        && sb.push_byte(b')')
                    {
                        let tag_end = tag_start + 1 + "fad(".len() + close_rel + 1;
                        emit_stack_if_changed_bytes(
                            text,
                            tag_start,
                            tag_end,
                            sb.as_bytes(),
                            out,
                            last_copied,
                        );
                    }
                }
                return;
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
                        convert_time_ms_cached(
                            old_start_ms.saturating_add(t),
                            fast_cfr,
                            input,
                            output,
                        )
                        .saturating_sub(new_s)
                        .max(0)
                    };
                    let nt1 = map(t1);
                    let nt2 = map(t2);
                    let nt3 = map(t3);
                    let nt4 = map(t4);
                    let tag_end = tag_start + 1 + "fade(".len() + close_rel + 1;
                    let mut sb = StackBuf::<160>::new();
                    if sb.push_bytes(b"\\fade(")
                        && sb.push_bytes(parts[0].as_bytes())
                        && sb.push_byte(b',')
                        && sb.push_bytes(parts[1].as_bytes())
                        && sb.push_byte(b',')
                        && sb.push_bytes(parts[2].as_bytes())
                        && sb.push_byte(b',')
                        && sb.push_i64(nt1)
                        && sb.push_byte(b',')
                        && sb.push_i64(nt2)
                        && sb.push_byte(b',')
                        && sb.push_i64(nt3)
                        && sb.push_byte(b',')
                        && sb.push_i64(nt4)
                        && sb.push_byte(b')')
                    {
                        emit_stack_if_changed_bytes(
                            text,
                            tag_start,
                            tag_end,
                            sb.as_bytes(),
                            out,
                            last_copied,
                        );
                    } else {
                        let mut fallback = String::with_capacity(tag_end - tag_start + 16);
                        let _ = write!(
                            fallback,
                            "\\fade({},{},{},{nt1},{nt2},{nt3},{nt4})",
                            parts[0], parts[1], parts[2]
                        );
                        emit_stack_if_changed_bytes(
                            text,
                            tag_start,
                            tag_end,
                            fallback.as_bytes(),
                            out,
                            last_copied,
                        );
                    }
                }
            }
        }
        b'm' => {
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
                    let new_s = get_new_start();
                    let nt1 = convert_time_ms_cached(
                        old_start_ms.saturating_add(t1),
                        fast_cfr,
                        input,
                        output,
                    )
                    .saturating_sub(new_s)
                    .max(0);
                    let nt2 = convert_time_ms_cached(
                        old_start_ms.saturating_add(t2),
                        fast_cfr,
                        input,
                        output,
                    )
                    .saturating_sub(new_s)
                    .max(0);
                    let tag_end = tag_start + 1 + "move(".len() + close_rel + 1;
                    let mut sb = StackBuf::<160>::new();
                    if sb.push_bytes(b"\\move(")
                        && sb.push_bytes(parts[0].as_bytes())
                        && sb.push_byte(b',')
                        && sb.push_bytes(parts[1].as_bytes())
                        && sb.push_byte(b',')
                        && sb.push_bytes(parts[2].as_bytes())
                        && sb.push_byte(b',')
                        && sb.push_bytes(parts[3].as_bytes())
                        && sb.push_byte(b',')
                        && sb.push_i64(nt1)
                        && sb.push_byte(b',')
                        && sb.push_i64(nt2)
                        && sb.push_byte(b')')
                    {
                        emit_stack_if_changed_bytes(
                            text,
                            tag_start,
                            tag_end,
                            sb.as_bytes(),
                            out,
                            last_copied,
                        );
                    } else {
                        let mut fallback = String::with_capacity(tag_end - tag_start + 16);
                        let _ = write!(
                            fallback,
                            "\\move({},{},{},{},{nt1},{nt2})",
                            parts[0], parts[1], parts[2], parts[3]
                        );
                        emit_stack_if_changed_bytes(
                            text,
                            tag_start,
                            tag_end,
                            fallback.as_bytes(),
                            out,
                            last_copied,
                        );
                    }
                }
            }
        }
        b't' => {
            // 4. \t(t1, t2, [accel,] \tags)
            if let Some(after_prefix) = raw.strip_prefix("t(")
                && let Some(close_rel) = find_matching_paren(after_prefix)
            {
                let inner = &after_prefix[..close_rel];
                if let Some((p0, rest1)) = inner.split_once(',')
                    && let Some((p1, rest2)) = rest1.split_once(',')
                    && let (Some(t1), Some(t2)) = (parse_ms_arg(p0), parse_ms_arg(p1))
                {
                    let new_s = get_new_start();
                    let nt1 = convert_time_ms_cached(
                        old_start_ms.saturating_add(t1),
                        fast_cfr,
                        input,
                        output,
                    )
                    .saturating_sub(new_s)
                    .max(0);
                    let nt2 = convert_time_ms_cached(
                        old_start_ms.saturating_add(t2),
                        fast_cfr,
                        input,
                        output,
                    )
                    .saturating_sub(new_s)
                    .max(0);
                    let mut sb = StackBuf::<64>::new();
                    if sb.push_bytes(b"\\t(")
                        && sb.push_i64(nt1)
                        && sb.push_byte(b',')
                        && sb.push_i64(nt2)
                    {
                        let prefix_len = 1 + "t(".len() + p0.len() + 1 + p1.len();
                        if sb.as_bytes() != &text.as_bytes()[tag_start..tag_start + prefix_len] {
                            let tag_end = tag_start + 1 + "t(".len() + close_rel + 1;
                            let buf =
                                out.get_or_insert_with(|| String::with_capacity(text.len() + 16));
                            buf.push_str(&text[*last_copied..tag_start]);
                            buf.push_str(sb.as_str());
                            buf.push(',');
                            buf.push_str(rest2);
                            buf.push(')');
                            *last_copied = tag_end;
                        }
                    }
                }
            }
        }
        b'k' | b'K' => {
            // 5. Karaoke tags: \kf, \ko, \kt, \k, \K
            let (prefix, val_str): (&str, &str) = if first == b'K' {
                ("K", &raw[1..])
            } else {
                match raw.as_bytes().get(1).copied() {
                    Some(b'f') => ("kf", &raw[2..]),
                    Some(b'o') => ("ko", &raw[2..]),
                    Some(b't') => ("kt", &raw[2..]),
                    _ => ("k", &raw[1..]),
                }
            };
            let val_bytes = val_str.as_bytes();
            if val_bytes.is_empty() || !val_bytes[0].is_ascii_digit() {
                return;
            }
            let mut num_len = 1usize;
            while num_len < val_bytes.len()
                && (val_bytes[num_len].is_ascii_digit() || val_bytes[num_len] == b'.')
            {
                num_len += 1;
            }
            let num_slice = &val_str[..num_len];
            let Some(cs) = parse_ms_arg(num_slice) else {
                return;
            };
            let cs_ms = cs.saturating_mul(10);
            let tag_end = tag_start + 1 + prefix.len() + num_len;
            if prefix == "kt" {
                let new_s = get_new_start();
                let nt = convert_time_ms_cached(
                    old_start_ms.saturating_add(cs_ms),
                    fast_cfr,
                    input,
                    output,
                )
                .saturating_sub(new_s)
                .max(0);
                let ncs = nt.saturating_add(5) / 10;
                *kara_old_ms = old_start_ms.saturating_add(cs_ms);
                *kara_new_ms = Some(new_s.saturating_add(ncs.saturating_mul(10)));
                let mut sb = StackBuf::<32>::new();
                if sb.push_bytes(b"\\kt") && sb.push_i64(ncs) {
                    emit_stack_if_changed_bytes(
                        text,
                        tag_start,
                        tag_end,
                        sb.as_bytes(),
                        out,
                        last_copied,
                    );
                }
                return;
            }
            let cur_kara_new = *kara_new_ms.get_or_insert_with(&mut get_new_start);
            let next_old = kara_old_ms.saturating_add(cs_ms);
            let next_new = convert_time_ms_cached(next_old, fast_cfr, input, output);
            let dur_cs = next_new
                .saturating_sub(cur_kara_new)
                .max(0)
                .saturating_add(5)
                / 10;
            *kara_old_ms = next_old;
            *kara_new_ms = Some(cur_kara_new.saturating_add(dur_cs.saturating_mul(10)));
            let mut sb = StackBuf::<32>::new();
            if sb.push_byte(b'\\') && sb.push_bytes(prefix.as_bytes()) && sb.push_i64(dur_cs) {
                emit_stack_if_changed_bytes(
                    text,
                    tag_start,
                    tag_end,
                    sb.as_bytes(),
                    out,
                    last_copied,
                );
            }
        }
        _ => {}
    }
}
