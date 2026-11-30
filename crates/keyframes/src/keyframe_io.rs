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
    let lines: Vec<&str> = body.lines().collect();

    let format = detect_format(&lines)?;
    let mut keyframes = match format {
        KeyframeFormat::AegisubV1 => parse_aegisub_v1(&lines)?,
        KeyframeFormat::XvidPassLog => parse_xvid(&lines),
        KeyframeFormat::X264Stats => parse_x264_stats(&lines)?,
        KeyframeFormat::Qpfile => parse_qpfile(&lines)?,
        KeyframeFormat::PlainFrameList => parse_plain_list(&lines)?,
    };

    keyframes.sort_unstable();
    keyframes.dedup();
    if keyframes.is_empty() {
        // "Success with 0 keyframes" would silently disable keyframe snapping; report it instead.
        return Err(KeyframeError::NoKeyframes {
            format: format.label(),
        });
    }
    Ok((keyframes, format))
}

/// Serializes keyframes in Aegisub `# keyframe format v1` format.
#[must_use]
pub fn write_aegisub_keyframes(keyframes: &[u32], fps: Option<f64>) -> String {
    let mut out = String::with_capacity(64 + keyframes.len() * 8);
    out.push_str("# keyframe format v1\n");
    let fps_val = fps.unwrap_or(0.0);
    let _ = writeln!(out, "fps {fps_val}");
    for &kf in keyframes {
        let _ = writeln!(out, "{kf}");
    }
    out
}

/// Serializes keyframes as a plain one-frame-per-line list (Lavf / WWXD-compatible).
#[must_use]
pub fn write_plain_keyframes(keyframes: &[u32]) -> String {
    let mut out = String::with_capacity(keyframes.len() * 8);
    for &kf in keyframes {
        let _ = writeln!(out, "{kf}");
    }
    out
}

fn detect_format(lines: &[&str]) -> Result<KeyframeFormat, KeyframeError> {
    for &raw in lines {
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
        if is_xvid_frame_line(t) {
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

fn is_xvid_frame_line(trimmed: &str) -> bool {
    let mut parts = trimmed.split_whitespace();
    let Some(first) = parts.next() else {
        return false;
    };
    matches!(
        first,
        "i" | "p" | "b" | "s" | "d" | "I" | "P" | "B" | "S" | "D"
    ) && parts.next().is_some()
}

fn is_xvid_frame_token(trimmed: &str) -> bool {
    let Some(first) = trimmed.split_whitespace().next() else {
        return false;
    };
    matches!(
        first,
        "i" | "p" | "b" | "s" | "d" | "I" | "P" | "B" | "S" | "D"
    )
}

fn is_qpfile_line(trimmed: &str) -> bool {
    let mut parts = trimmed.split_whitespace();
    let (Some(frame_tok), Some(kind_tok)) = (parts.next(), parts.next()) else {
        return false;
    };
    frame_tok.parse::<u32>().is_ok() && matches!(kind_tok, "I" | "i" | "K" | "P" | "B" | "b")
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

fn parse_aegisub_v1(lines: &[&str]) -> Result<Vec<u32>, KeyframeError> {
    let mut out = Vec::new();
    for (idx, &raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty()
            || t.starts_with('#')
            || t.starts_with(';')
            || t.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("fps"))
        {
            continue;
        }
        let token = t.split_whitespace().next().unwrap_or("");
        let frame = token
            .parse::<u32>()
            .map_err(|_| KeyframeError::InvalidKeyframeLine {
                line: idx + 1,
                message: format!("expected integer frame index, got `{t}`"),
            })?;
        out.push(frame);
    }
    Ok(out)
}

fn parse_xvid(lines: &[&str]) -> Vec<u32> {
    let mut out = Vec::new();
    let mut frame_idx = 0u32;
    for &raw in lines {
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        if is_xvid_frame_token(t) {
            if t.starts_with('i') || t.starts_with('I') {
                out.push(frame_idx);
            }
            frame_idx = frame_idx.saturating_add(1);
        }
    }
    out
}

fn parse_x264_stats(lines: &[&str]) -> Result<Vec<u32>, KeyframeError> {
    let mut out = Vec::new();
    let mut fallback_idx = 0u32;
    for (line_no, &raw) in lines.iter().enumerate() {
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
                if matches!(kind, "I" | "i" | "K") {
                    is_key = true;
                }
            }
        }

        if saw_type {
            if is_key {
                out.push(frame_in.unwrap_or(fallback_idx));
            }
            fallback_idx = fallback_idx.saturating_add(1);
        }
    }
    Ok(out)
}

fn parse_qpfile(lines: &[&str]) -> Result<Vec<u32>, KeyframeError> {
    let mut out = Vec::new();
    for (idx, &raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        let mut parts = t.split_whitespace();
        let frame_tok = parts.next().unwrap_or("");
        let kind_tok = parts.next().unwrap_or("");
        let frame = frame_tok
            .parse::<u32>()
            .map_err(|_| KeyframeError::InvalidKeyframeLine {
                line: idx + 1,
                message: format!("expected frame number in qpfile, got `{t}`"),
            })?;
        if matches!(kind_tok, "I" | "i" | "K") {
            out.push(frame);
        }
    }
    Ok(out)
}

fn parse_plain_list(lines: &[&str]) -> Result<Vec<u32>, KeyframeError> {
    let mut out = Vec::new();
    for (idx, &raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        // Tolerate inline comments after the frame number (e.g. "48 # scene cut"), but reject
        // non-comment trailing tokens so qpfiles are never misparsed as plain lists.
        let mut parts = t.split_whitespace();
        let token = parts.next().unwrap_or("");
        if let Some(rest) = parts.next()
            && !rest.starts_with('#')
            && !rest.starts_with(';')
        {
            return Err(KeyframeError::InvalidKeyframeLine {
                line: idx + 1,
                message: format!("unexpected trailing token `{rest}` in plain frame list"),
            });
        }
        let frame = token
            .parse::<u32>()
            .map_err(|_| KeyframeError::InvalidKeyframeLine {
                line: idx + 1,
                message: format!("expected frame number, got `{t}`"),
            })?;
        out.push(frame);
    }
    Ok(out)
}
