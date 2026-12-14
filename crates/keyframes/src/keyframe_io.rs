//! Keyframe file reader/writer supporting Aegisub v1, `XviD` pass-1 logs, x264/x265 `--stats`,
//! x264/x265 `.qpfile`, and plain frame-number lists (Lavf / WWXD-style) with automatic format
//! detection.

use crate::KeyframeError;
use std::fmt::Write as _;

/// Detected keyframe file format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyframeFormat {
    /// `# keyframe format v1` (Aegisub).
    AegisubV1,
    /// `XviD` 2-pass `.pass` log (`i`/`p`/`b` frame lines).
    XvidPassLog,
    /// x264 / x265 `--stats` log (`in:N ... type:I`).
    X264Stats,
    /// x264 / x265 `.qpfile` (`<frame> <I|i|K|P|B|b> [qp]`).
    Qpfile,
    /// Plain one-frame-number-per-line list (Lavf / WWXD).
    PlainFrameList,
}

impl KeyframeFormat {
    /// Human-readable format name used in error messages.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::AegisubV1 => "an Aegisub keyframe file",
            Self::XvidPassLog => "an XviD pass log",
            Self::X264Stats => "an x264/x265 stats log",
            Self::Qpfile => "an x264/x265 qpfile",
            Self::PlainFrameList => "a plain frame list",
        }
    }
}

/// Auto-detects the format of `input` and parses sorted, deduplicated 0-based keyframe indices.
///
/// # Errors
/// Returns [`KeyframeError`] if the keyframe file format is unrecognized or contains invalid frame numbers.
pub fn parse_keyframes(input: &str) -> Result<(Vec<u32>, KeyframeFormat), KeyframeError> {
    let body = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    let format = detect_format(body)?;
    let (mut keyframes, strictly_sorted) = match format {
        KeyframeFormat::AegisubV1 => parse_aegisub_v1(body)?,
        KeyframeFormat::XvidPassLog => (parse_xvid(body)?, true),
        KeyframeFormat::X264Stats => (parse_x264_stats(body)?, false),
        KeyframeFormat::Qpfile => parse_qpfile(body)?,
        KeyframeFormat::PlainFrameList => parse_plain_list(body)?,
    };

    if !strictly_sorted {
        keyframes.sort_unstable();
        keyframes.dedup();
    }
    if keyframes.is_empty() {
        // "Success with 0 keyframes" would silently disable keyframe snapping; report it instead.
        return Err(KeyframeError::NoKeyframes {
            format: format.label(),
        });
    }
    Ok((keyframes, format))
}

/// Serializes keyframes in Aegisub `# keyframe format v1` format.
///
/// Non-finite, subnormal, or non-positive `fps` values are normalized to `0` (unspecified).
#[must_use]
pub fn write_aegisub_keyframes(keyframes: &[u32], fps: Option<f64>) -> String {
    let mut out = String::with_capacity(64 + keyframes.len() * 8);
    out.push_str("# keyframe format v1\n");
    let fps_val = match fps {
        Some(f) if f.is_normal() && f > 0.0 => f,
        _ => 0.0,
    };
    let _ = writeln!(out, "fps {fps_val}");
    push_frame_numbers(&mut out, keyframes);
    out
}

/// Serializes keyframes as a plain one-frame-per-line list (Lavf / WWXD-compatible).
#[must_use]
pub fn write_plain_keyframes(keyframes: &[u32]) -> String {
    let mut out = String::with_capacity(keyframes.len() * 8);
    push_frame_numbers(&mut out, keyframes);
    out
}

fn push_frame_numbers(out: &mut String, keyframes: &[u32]) {
    let mut digits = std::fmt::NumBuffer::new();
    for &kf in keyframes {
        out.push_str(kf.format_into(&mut digits));
        out.push('\n');
    }
}

fn detect_format(body: &str) -> Result<KeyframeFormat, KeyframeError> {
    for raw in body.lines() {
        let t = raw.trim();
        if t.is_empty() {
            continue;
        }
        if t.eq_ignore_ascii_case("# keyframe format v1") {
            return Ok(KeyframeFormat::AegisubV1);
        }
        if t.starts_with("# XviD 2pass stat file") || t.starts_with("# `XviD` 2pass stat file") {
            return Ok(KeyframeFormat::XvidPassLog);
        }
        if t.starts_with("#options:") || (t.contains("in:") && t.contains("type:")) {
            return Ok(KeyframeFormat::X264Stats);
        }
        if t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        if is_xvid_frame_line(t, true) {
            return Ok(KeyframeFormat::XvidPassLog);
        }
        if is_qpfile_line(t) {
            return Ok(KeyframeFormat::Qpfile);
        }
        if is_plain_frame_line(t) {
            return Ok(KeyframeFormat::PlainFrameList);
        }
        return Err(KeyframeError::UnrecognizedFormat);
    }
    Err(KeyframeError::UnrecognizedFormat)
}

#[inline]
fn is_xvid_frame_line(trimmed: &str, require_second_token: bool) -> bool {
    let mut parts = trimmed.split_whitespace();
    let Some(first) = parts.next() else {
        return false;
    };
    let valid_type = matches!(
        first,
        "i" | "p" | "b" | "s" | "d" | "I" | "P" | "B" | "S" | "D"
    );
    valid_type && (!require_second_token || parts.next().is_some())
}

#[inline]
fn is_qpfile_kind(tok: &str) -> bool {
    matches!(tok, "I" | "i" | "K" | "k" | "P" | "p" | "B" | "b")
}

#[inline]
fn is_inline_comment(tok: &str) -> bool {
    tok.starts_with('#') || tok.starts_with(';')
}

fn is_qpfile_line(trimmed: &str) -> bool {
    let mut parts = trimmed.split_whitespace();
    let (Some(frame_tok), Some(kind_tok)) = (parts.next(), parts.next()) else {
        return false;
    };
    if frame_tok.parse::<u32>().is_err() || !is_qpfile_kind(kind_tok) {
        return false;
    }
    match parts.next() {
        None => true,
        Some(tok) if is_inline_comment(tok) => true,
        Some(tok) if tok.parse::<i32>().is_ok() => match parts.next() {
            None => true,
            Some(rest) => is_inline_comment(rest),
        },
        Some(_) => false,
    }
}

fn is_plain_frame_line(trimmed: &str) -> bool {
    let mut parts = trimmed.split_whitespace();
    let Some(first) = parts.next() else {
        return false;
    };
    if first.parse::<u32>().is_err() {
        return false;
    }
    match parts.next() {
        None => true,
        Some(rest) => rest.starts_with('#') || rest.starts_with(';'),
    }
}

/// Fast ASCII `u32` parser for lines containing a plain unsigned frame index (no sign, no spaces).
#[inline]
fn parse_ascii_u32(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() || bytes.len() > 10 {
        return None;
    }
    let mut acc = 0u64;
    for &b in bytes {
        let d = b.wrapping_sub(b'0');
        if d > 9 {
            return None;
        }
        acc = acc * 10 + u64::from(d);
    }
    u32::try_from(acc).ok()
}

/// Parses a single frame-number line (tolerating optional leading/trailing whitespace and inline
/// `#` / `;` comments, rejecting non-comment trailing tokens).
#[inline]
fn parse_frame_number_line(
    raw: &str,
    line_no: usize,
    trailing_err_ctx: &str,
    expected_err_ctx: &str,
) -> Result<u32, KeyframeError> {
    let b = raw.as_bytes();
    // Fast path: pure ASCII digits (the 99.9% case in Aegisub v1 and plain frame lists).
    if let Some(frame) = parse_ascii_u32(b) {
        return Ok(frame);
    }
    let t = raw.trim();
    if let Some(frame) = parse_ascii_u32(t.as_bytes()) {
        return Ok(frame);
    }
    let mut parts = t.split_whitespace();
    let token = parts.next().unwrap_or("");
    if let Some(rest) = parts.next()
        && !rest.starts_with('#')
        && !rest.starts_with(';')
    {
        return Err(KeyframeError::InvalidKeyframeLine {
            line: line_no,
            message: format!("unexpected trailing token `{rest}` in {trailing_err_ctx}"),
        });
    }
    token
        .parse::<u32>()
        .map_err(|_| KeyframeError::InvalidKeyframeLine {
            line: line_no,
            message: format!("expected {expected_err_ctx}, got `{t}`"),
        })
}

fn parse_aegisub_v1(body: &str) -> Result<(Vec<u32>, bool), KeyframeError> {
    let est_cap = (body.len() / 6).clamp(16, 1_000_000);
    let mut out = Vec::with_capacity(est_cap);
    let mut strictly_sorted = true;
    let mut prev: Option<u32> = None;

    for (idx, raw) in body.lines().enumerate() {
        // Fast path: raw line is pure ASCII digits (skips trim, comment, and fps checks).
        if let Some(frame) = parse_ascii_u32(raw.as_bytes()) {
            if let Some(p) = prev
                && frame <= p
            {
                strictly_sorted = false;
            }
            prev = Some(frame);
            out.push(frame);
            continue;
        }
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        let tb = t.as_bytes();
        if tb.get(..3).is_some_and(|p| p.eq_ignore_ascii_case(b"fps"))
            && tb.get(3).is_none_or(u8::is_ascii_whitespace)
        {
            let rest = t[3..].trim();
            let fps = rest
                .parse::<f64>()
                .map_err(|_| KeyframeError::InvalidKeyframeLine {
                    line: idx + 1,
                    message: format!("invalid fps value `{rest}`"),
                })?;
            if !(fps == 0.0 || (fps.is_normal() && fps > 0.0)) {
                return Err(KeyframeError::InvalidKeyframeLine {
                    line: idx + 1,
                    message: format!("invalid fps value `{rest}`"),
                });
            }
            continue;
        }
        let frame =
            parse_frame_number_line(t, idx + 1, "Aegisub keyframe file", "integer frame index")?;
        if let Some(p) = prev
            && frame <= p
        {
            strictly_sorted = false;
        }
        prev = Some(frame);
        out.push(frame);
    }
    Ok((out, strictly_sorted))
}

fn parse_xvid(body: &str) -> Result<Vec<u32>, KeyframeError> {
    let mut out = Vec::new();
    let mut frame_idx = 0u32;
    for (idx, raw) in body.lines().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        if !is_xvid_frame_line(t, false) {
            return Err(KeyframeError::InvalidKeyframeLine {
                line: idx + 1,
                message: format!("invalid XviD pass log line `{t}`"),
            });
        }
        if t.starts_with('i') || t.starts_with('I') {
            out.push(frame_idx);
        }
        frame_idx = frame_idx.saturating_add(1);
    }
    Ok(out)
}

fn parse_x264_stats(body: &str) -> Result<Vec<u32>, KeyframeError> {
    let mut out = Vec::new();
    let mut fallback_idx = 0u32;
    for (line_no, raw) in body.lines().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        let mut frame_in: Option<u32> = None;
        let mut is_key = false;
        let mut saw_type = false;

        for tok in t.split_whitespace() {
            if let Some(num) = tok.strip_prefix("in:") {
                let n = num
                    .parse::<u32>()
                    .map_err(|_| KeyframeError::InvalidKeyframeLine {
                        line: line_no + 1,
                        message: format!("expected integer after `in:`, got `{tok}`"),
                    })?;
                frame_in = Some(n);
            } else if let Some(kind) = tok.strip_prefix("type:") {
                saw_type = true;
                // x264 uses `type:I` (IDR) and `type:i` (non-IDR I); x265 uses `type:I` / `type:K`.
                if matches!(kind, "I" | "i" | "K" | "k") {
                    is_key = true;
                } else if !matches!(kind, "P" | "p" | "B" | "b") {
                    return Err(KeyframeError::InvalidKeyframeLine {
                        line: line_no + 1,
                        message: format!("unknown x264/x265 frame type `{kind}`"),
                    });
                }
            }
        }

        if !saw_type {
            return Err(KeyframeError::InvalidKeyframeLine {
                line: line_no + 1,
                message: format!("missing `type:` field in x264/x265 stats line `{t}`"),
            });
        }

        if is_key {
            out.push(frame_in.unwrap_or(fallback_idx));
        }
        fallback_idx = fallback_idx.saturating_add(1);
    }
    Ok(out)
}

fn parse_qpfile(body: &str) -> Result<(Vec<u32>, bool), KeyframeError> {
    let mut out = Vec::new();
    let mut strictly_sorted = true;
    let mut prev: Option<u32> = None;
    for (idx, raw) in body.lines().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        let mut parts = t.split_whitespace();
        let frame_tok = parts.next().unwrap_or("");
        let kind_tok = parts
            .next()
            .ok_or_else(|| KeyframeError::InvalidKeyframeLine {
                line: idx + 1,
                message: format!("missing frame type in qpfile line `{t}`"),
            })?;
        let frame = frame_tok
            .parse::<u32>()
            .map_err(|_| KeyframeError::InvalidKeyframeLine {
                line: idx + 1,
                message: format!("expected frame number in qpfile, got `{t}`"),
            })?;
        if !is_qpfile_kind(kind_tok) {
            return Err(KeyframeError::InvalidKeyframeLine {
                line: idx + 1,
                message: format!("invalid qpfile frame type `{kind_tok}`"),
            });
        }
        if let Some(third) = parts.next()
            && !is_inline_comment(third)
        {
            if third.parse::<i32>().is_err() {
                return Err(KeyframeError::InvalidKeyframeLine {
                    line: idx + 1,
                    message: format!("invalid qpfile quantizer `{third}`"),
                });
            }
            if let Some(rest) = parts.next()
                && !is_inline_comment(rest)
            {
                return Err(KeyframeError::InvalidKeyframeLine {
                    line: idx + 1,
                    message: format!("unexpected trailing token `{rest}` in qpfile"),
                });
            }
        }
        if matches!(kind_tok, "I" | "i" | "K" | "k") {
            if let Some(p) = prev
                && frame <= p
            {
                strictly_sorted = false;
            }
            prev = Some(frame);
            out.push(frame);
        }
    }
    Ok((out, strictly_sorted))
}

fn parse_plain_list(body: &str) -> Result<(Vec<u32>, bool), KeyframeError> {
    let est_cap = (body.len() / 6).clamp(16, 1_000_000);
    let mut out = Vec::with_capacity(est_cap);
    let mut strictly_sorted = true;
    let mut prev: Option<u32> = None;
    for (idx, raw) in body.lines().enumerate() {
        if let Some(frame) = parse_ascii_u32(raw.as_bytes()) {
            if let Some(p) = prev
                && frame <= p
            {
                strictly_sorted = false;
            }
            prev = Some(frame);
            out.push(frame);
            continue;
        }
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        // Tolerate inline comments after the frame number (e.g. "48 # scene cut"), but reject
        // non-comment trailing tokens so qpfiles are never misparsed as plain lists.
        let frame = parse_frame_number_line(t, idx + 1, "plain frame list", "frame number")?;
        if let Some(p) = prev
            && frame <= p
        {
            strictly_sorted = false;
        }
        prev = Some(frame);
        out.push(frame);
    }
    Ok((out, strictly_sorted))
}
