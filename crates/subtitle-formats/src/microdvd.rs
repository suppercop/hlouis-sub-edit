//! `MicroDVD` (`.sub`) subtitle reader and writer.
//!
//! Matches Aegisub 3.5.1 `src/subtitle_format_microdvd.cpp` (`{start}{end}text`, `[start][end]text`,
//! `{1}{1}fps` header, `|` line breaks, START/END mid-frame rule) and upgrades it with inline
//! `MicroDVD` style tag support (`{Y:i}`/`{y:b}`/`{y:u}`/`{y:s}`, `{C:$BBGGRR}`/`{c:$BBGGRR}`,
//! `{F:font}`, `{S:size}`).

use crate::SubtitleFormatError;
use crate::non_ass::{OrderedDialogues, order_dialogues};
use ass_core::{AssEvent, AssTime, EventEntry, EventKind, ScriptFile};
use std::fmt::Write as _;

const DIGITS_2: &str = concat!(
    "0001020304050607080910111213141516171819",
    "2021222324252627282930313233343536373839",
    "4041424344454647484950515253545556575859",
    "6061626364656667686970717273747576777879",
    "8081828384858687888990919293949596979899",
);

#[inline]
#[allow(clippy::cast_possible_truncation)]
fn push_u64_ascii(out: &mut String, mut v: u64) {
    if v < 10 {
        out.push(char::from(b'0' + (v as u8)));
        return;
    }
    if v < 100 {
        let idx = (v as usize) * 2;
        out.push_str(&DIGITS_2[idx..idx + 2]);
        return;
    }
    let mut pairs = [0usize; 10];
    let mut len = 0usize;
    while v >= 100 {
        pairs[len] = ((v % 100) as usize) * 2;
        v /= 100;
        len += 1;
    }
    if v < 10 {
        out.push(char::from(b'0' + (v as u8)));
    } else {
        let idx = (v as usize) * 2;
        out.push_str(&DIGITS_2[idx..idx + 2]);
    }
    while len > 0 {
        len -= 1;
        let idx = pairs[len];
        out.push_str(&DIGITS_2[idx..idx + 2]);
    }
}

#[inline]
fn write_microdvd_event(ev: &AssEvent, fps: f64, out: &mut String) {
    let start_f = ass_time_to_frame_valid_fps(ev.start(), fps);
    let end_f = if ev.end() <= ev.start() {
        start_f
    } else {
        ass_end_time_to_frame(ev.end(), fps).max(start_f)
    };
    out.push('{');
    push_u64_ascii(out, start_f);
    out.push_str("}{");
    push_u64_ascii(out, end_f);
    out.push('}');
    write_microdvd_text(ev.text(), out);
    out.push('\n');
}

/// Default fallback framerate when a `MicroDVD` file has no `{1}{1}fps` header and none is supplied.
pub const DEFAULT_MICRODVD_FPS: f64 = 23.976;

/// Aegisub 3.5.1's 12-entry FPS selection dialog choices for `.sub` files without an FPS header.
pub const AEGISUB_FPS_CHOICES: &[(&str, Option<f64>)] = &[
    ("From video (VFR)", None),
    ("15.000 FPS", Some(15.0)),
    ("23.976 FPS (Decimated NTSC)", Some(23.976)),
    ("24.000 FPS (FILM)", Some(24.0)),
    ("25.000 FPS (PAL)", Some(25.0)),
    ("29.970 FPS (NTSC)", Some(29.97)),
    ("30.000 FPS", Some(30.0)),
    ("50.000 FPS (PAL x2)", Some(50.0)),
    ("59.940 FPS (NTSC x2)", Some(59.94)),
    ("60.000 FPS", Some(60.0)),
    ("119.880 FPS (NTSC x4)", Some(119.88)),
    ("120.000 FPS", Some(120.0)),
];

#[inline]
fn frame_to_ass_start_time(frame: u64, fps: f64) -> AssTime {
    let ms = (((frame as f64) - 0.5) * 1000.0 / fps).round();
    if ms <= 0.0 || !ms.is_finite() {
        return AssTime::ZERO;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    AssTime::from_ms_rounded(ms as u64)
}

#[inline]
fn frame_to_ass_end_time(frame: u64, fps: f64) -> AssTime {
    let ms = (((frame as f64) + 0.5) * 1000.0 / fps).round();
    if ms <= 0.0 || !ms.is_finite() {
        return AssTime::ZERO;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    AssTime::from_ms_rounded(ms as u64)
}

#[inline]
fn ass_time_to_frame_valid_fps(time: AssTime, fps: f64) -> u64 {
    if time == AssTime::ZERO {
        return 0;
    }
    // Exact inverse of `frame_to_ass_start_time` (matching Aegisub's `FrameAtTime(start, START)`):
    // smallest frame `f` whose exact PTS `>= time`, with `1e-9` epsilon so exact integer
    // frame-boundary multiples (e.g. `40ms * 25fps / 1000 == 1.0`) stay on frame `1`.
    let frame = ((time.as_ms() as f64) * fps * 0.001 - 1e-9).ceil();
    if frame <= 0.0 {
        return 0;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    {
        frame as u64
    }
}

#[cfg(test)]
#[inline]
fn ass_time_to_frame(time: AssTime, fps: f64) -> u64 {
    if time == AssTime::ZERO || !fps.is_finite() || fps <= 0.0 {
        return 0;
    }
    ass_time_to_frame_valid_fps(time, fps)
}

#[inline]
fn ass_end_time_to_frame(time: AssTime, fps: f64) -> u64 {
    // Invert `frame_to_ass_end_time`'s `+ 0.5` frame midpoint offset so inclusive MicroDVD end
    // frames round-trip without a `+1` off-by-one or 0-duration inflation.
    let frame = ((time.as_ms() as f64) * fps * 0.001 - 0.5).round();
    if frame <= 0.0 {
        return 0;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    {
        frame as u64
    }
}

/// Parses `{start}{end}text` or `[start][end]text` (matching Aegisub's `line_regex`).
fn parse_microdvd_line(line: &str) -> Option<(u64, u64, &str)> {
    let bytes = line.as_bytes();
    if bytes.is_empty() || (bytes[0] != b'{' && bytes[0] != b'[') {
        return None;
    }
    let close1 = bytes[1..]
        .iter()
        .position(|&b| b == b'}' || b == b']')
        .map(|p| p + 1)?;
    let f1_str = &line[1..close1];
    if f1_str.is_empty() || !f1_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let f1 = f1_str.parse::<u64>().ok()?;

    let open2 = close1 + 1;
    if open2 >= bytes.len() || (bytes[open2] != b'{' && bytes[open2] != b'[') {
        return None;
    }
    let close2 = bytes[open2 + 1..]
        .iter()
        .position(|&b| b == b'}' || b == b']')
        .map(|p| open2 + 1 + p)?;
    let f2_str = &line[open2 + 1..close2];
    if f2_str.is_empty() || !f2_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let f2 = f2_str.parse::<u64>().ok()?;
    Some((f1, f2, &line[close2 + 1..]))
}

fn parse_microdvd_fps_header(f1: u64, f2: u64, payload: &str) -> Option<f64> {
    if f1 != f2 || f1 > 1 {
        return None;
    }
    let fps = payload.trim().parse::<f64>().ok()?;
    if fps.is_finite() && (1.0..=1000.0).contains(&fps) {
        Some(fps)
    } else {
        None
    }
}

/// Returns `true` if `text` begins with a valid `MicroDVD` `{1}{1}<fps>` header line.
#[must_use]
pub fn has_fps_header(text: &str) -> bool {
    let body = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    for raw_line in body.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        let Some((f1, f2, payload)) = parse_microdvd_line(line) else {
            continue;
        };
        return parse_microdvd_fps_header(f1, f2, payload).is_some();
    }
    false
}

#[derive(Default)]
#[allow(clippy::struct_excessive_bools)]
struct LineLocalTags {
    italic: bool,
    bold: bool,
    underline: bool,
    strike: bool,
    color: bool,
    font: bool,
    size: bool,
}

impl LineLocalTags {
    fn reset_into(&mut self, out: &mut String) {
        if !(self.italic
            || self.bold
            || self.underline
            || self.strike
            || self.color
            || self.font
            || self.size)
        {
            return;
        }
        out.push('{');
        if self.italic {
            out.push_str(r"\i0");
            self.italic = false;
        }
        if self.bold {
            out.push_str(r"\b0");
            self.bold = false;
        }
        if self.underline {
            out.push_str(r"\u0");
            self.underline = false;
        }
        if self.strike {
            out.push_str(r"\s0");
            self.strike = false;
        }
        if self.color {
            out.push_str(r"\c");
            self.color = false;
        }
        if self.font {
            out.push_str(r"\fn");
            self.font = false;
        }
        if self.size {
            out.push_str(r"\fs");
            self.size = false;
        }
        out.push('}');
    }
}

/// Converts `MicroDVD` cue text (`|`, `{Y:i}`, `{y:b}`, `{c:$BBGGRR}`, `{f:Font}`, `{s:Size}`)
/// into ASS dialogue text, reusing `out`.
#[allow(clippy::too_many_lines)]
fn microdvd_text_to_ass_into(input: &str, out: &mut String) {
    out.clear();
    let mut local = LineLocalTags::default();
    let bytes = input.as_bytes();
    let mut cached_brace: Option<usize> = None;
    let mut no_more_brace = false;
    let mut i = 0usize;

    while i < bytes.len() {
        match bytes[i] {
            b'|' => {
                local.reset_into(out);
                out.push_str(r"\N");
                i += 1;
            }
            b'{' => {
                // Only `{y:...}`, `{c:...}`, `{f:...}`, `{s:...}` (case-insensitive) are valid
                // MicroDVD control codes, so `:` must be at `i + 2` after an ASCII letter key.
                let is_tag_candidate = bytes
                    .get(i + 1)
                    .is_some_and(|&k| matches!(k | 0x20, b'y' | b'c' | b'f' | b's'))
                    && bytes.get(i + 2) == Some(&b':');
                if !is_tag_candidate {
                    let mut run_end = i + 1;
                    while bytes.get(run_end) == Some(&b'{')
                        && !(bytes
                            .get(run_end + 1)
                            .is_some_and(|&k| matches!(k | 0x20, b'y' | b'c' | b'f' | b's'))
                            && bytes.get(run_end + 2) == Some(&b':'))
                    {
                        run_end += 1;
                    }
                    out.push_str(&input[i..run_end]);
                    i = run_end;
                    continue;
                }
                let end_opt = if no_more_brace {
                    None
                } else {
                    match cached_brace {
                        Some(end) if end > i => Some(end),
                        _ => {
                            if let Some(rel_end) = bytes[i + 1..].iter().position(|&b| b == b'}') {
                                let end = i + 1 + rel_end;
                                cached_brace = Some(end);
                                Some(end)
                            } else {
                                no_more_brace = true;
                                None
                            }
                        }
                    }
                };
                if let Some(end) = end_opt {
                    let k = bytes[i + 1];
                    let val = &input[i + 3..end];
                    let is_local = k.is_ascii_lowercase();
                    match k | 0x20 {
                        b'y' => {
                            let start_len = out.len();
                            out.push('{');
                            for b in val.bytes() {
                                match b.to_ascii_lowercase() {
                                    b'i' => {
                                        out.push_str(r"\i1");
                                        if is_local {
                                            local.italic = true;
                                        }
                                    }
                                    b'b' => {
                                        out.push_str(r"\b1");
                                        if is_local {
                                            local.bold = true;
                                        }
                                    }
                                    b'u' => {
                                        out.push_str(r"\u1");
                                        if is_local {
                                            local.underline = true;
                                        }
                                    }
                                    b's' => {
                                        out.push_str(r"\s1");
                                        if is_local {
                                            local.strike = true;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            if out.len() == start_len + 1 {
                                out.truncate(start_len);
                            } else {
                                out.push('}');
                            }
                            i = end + 1;
                            continue;
                        }
                        b'c' => {
                            let hex = val.trim().trim_start_matches('$');
                            if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                                out.push_str(r"{\c&H");
                                for b in hex.bytes() {
                                    out.push(char::from(b.to_ascii_uppercase()));
                                }
                                out.push_str("&}");
                                if is_local {
                                    local.color = true;
                                }
                                i = end + 1;
                                continue;
                            }
                        }
                        b'f' => {
                            let font = val.trim();
                            if !font.is_empty() {
                                out.push_str(r"{\fn");
                                out.push_str(font);
                                out.push('}');
                                if is_local {
                                    local.font = true;
                                }
                                i = end + 1;
                                continue;
                            }
                        }
                        b's' => {
                            let sz = val.trim();
                            if !sz.is_empty() && sz.bytes().all(|b| b.is_ascii_digit()) {
                                out.push_str(r"{\fs");
                                out.push_str(sz);
                                out.push('}');
                                if is_local {
                                    local.size = true;
                                }
                                i = end + 1;
                                continue;
                            }
                        }
                        _ => {}
                    }
                }
                out.push('{');
                i += 1;
            }
            _ => {
                let start = i;
                i += 1;
                while i < bytes.len() && bytes[i] != b'|' && bytes[i] != b'{' {
                    i += 1;
                }
                out.push_str(&input[start..i]);
            }
        }
    }
}

/// Parses a `MicroDVD` (`.sub`) file into an ASS [`ScriptFile`].
///
/// Returns [`SubtitleFormatError::MicroDvdFpsRequired`] when `fps_override` is `None` and the file
/// contains valid `MicroDVD` lines without a `{1}{1}<fps>` header, so callers can present
/// Aegisub's 12-entry FPS selection dialog ([`AEGISUB_FPS_CHOICES`]).
pub fn open_microdvd(
    text: &str,
    fps_override: Option<f64>,
) -> Result<(ScriptFile, Vec<String>), SubtitleFormatError> {
    if text.is_empty() {
        return Err(SubtitleFormatError::EmptyInput);
    }
    if let Some(fps) = fps_override
        && (!fps.is_finite() || fps <= 0.0)
    {
        return Err(SubtitleFormatError::ParseError(format!(
            "invalid MicroDVD framerate: {fps}"
        )));
    }

    let (has_bom, line_ending, body) = crate::strip_bom_and_detect_line_ending(text);
    let mut script = ScriptFile::new_default();
    script.has_bom = has_bom;
    script.line_ending = line_ending;
    let mut warnings = Vec::new();
    let mut fps = fps_override.unwrap_or(DEFAULT_MICRODVD_FPS);
    let mut is_first_valid = true;
    let mut ass_buf = String::with_capacity(128);

    let sec = script.ensure_events_section_mut();
    for (idx, raw_line) in crate::split_lines_any(body).enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((f1, f2, payload)) = parse_microdvd_line(line) else {
            warnings.push(format!(
                "line {line_no}: skipped non-MicroDVD line `{line}`"
            ));
            continue;
        };

        if is_first_valid {
            is_first_valid = false;
            if let Some(parsed_fps) = parse_microdvd_fps_header(f1, f2, payload) {
                if fps_override.is_none() {
                    fps = parsed_fps;
                }
                continue;
            }
            if fps_override.is_none() {
                return Err(SubtitleFormatError::MicroDvdFpsRequired);
            }
        }

        let start = frame_to_ass_start_time(f1, fps);
        let end_raw = frame_to_ass_end_time(f2, fps);
        let end = if end_raw < start {
            warnings.push(format!(
                "line {line_no}: MicroDVD end frame ({f2}) is earlier than start frame ({f1})"
            ));
            start
        } else {
            end_raw
        };

        microdvd_text_to_ass_into(payload, &mut ass_buf);
        sec.push_event(AssEvent::dialogue(start, end, ass_buf.as_str()));
    }

    if sec.event_count() == 0 {
        warnings.push("MicroDVD file contains 0 subtitle events".to_owned());
    }

    Ok((script, warnings))
}

/// Strips ASS `{...}` override blocks and converts `\N`/`\n` to `|` for `MicroDVD` output.
fn write_microdvd_text(text: &str, out: &mut String) {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut in_tag = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'{' {
            in_tag = true;
            i += 1;
            continue;
        }
        if b == b'}' && in_tag {
            in_tag = false;
            i += 1;
            continue;
        }
        if in_tag {
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < bytes.len() && matches!(bytes[i + 1], b'N' | b'n') {
            out.push('|');
            i += 2;
            continue;
        }
        if b == b'\r' || b == b'\n' {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        while i < bytes.len() && !matches!(bytes[i], b'{' | b'}' | b'\\' | b'\r' | b'\n') {
            i += 1;
        }
        out.push_str(&text[start..i]);
    }
}

/// Serializes `script` to `MicroDVD` (`.sub`) format with `{1}{1}<fps>` header,
/// matching Aegisub 3.5.1 `subtitle_format_microdvd.cpp`.
pub fn write_microdvd(script: &ScriptFile, fps: f64) -> Result<String, SubtitleFormatError> {
    if !fps.is_finite() || fps <= 0.0 {
        return Err(SubtitleFormatError::ParseError(format!(
            "invalid MicroDVD framerate: {fps}"
        )));
    }
    let dialogues = order_dialogues(script);
    let mut out = String::with_capacity(32 + dialogues.len() * 48);
    let _ = writeln!(out, "{{1}}{{1}}{fps:.6}");

    match dialogues {
        OrderedDialogues::InScriptOrder { script, .. } => {
            if let Some(sec) = script.events_section() {
                for entry in sec.entries() {
                    if let EventEntry::Event(ev) = entry
                        && ev.kind() == EventKind::Dialogue
                    {
                        write_microdvd_event(ev, fps, &mut out);
                    }
                }
            }
        }
        OrderedDialogues::Sorted(v) => {
            for ev in v {
                write_microdvd_event(ev, fps, &mut out);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn microdvd_repeated_unmatched_open_brace_scans_in_linear_time() {
        let mut s = "{".repeat(200_000);
        s.push('}');
        let mut out = String::new();
        microdvd_text_to_ass_into(&s, &mut out);
        let min_ms = (0..3)
            .map(|_| {
                let t0 = std::time::Instant::now();
                microdvd_text_to_ass_into(&s, &mut out);
                t0.elapsed().as_millis()
            })
            .min()
            .unwrap_or_default();
        let budget_ms = if cfg!(debug_assertions) { 250 } else { 30 };
        assert!(
            min_ms < budget_ms,
            "microdvd brace scan min-of-3 took {min_ms}ms (expected < {budget_ms}ms)"
        );
        assert_eq!(out.len(), s.len());
    }

    #[test]
    fn microdvd_roundtrips_end_frame_and_zero_duration_at_25_and_23976_fps() {
        for &fps in &[25.0_f64, 23.976_f64] {
            let input = format!("{{1}}{{1}}{fps:.3}\n{{0}}{{0}}Zero\n{{10}}{{20}}Line\n");
            let (script, _warnings) = open_microdvd(&input, Some(fps)).expect("open microdvd");
            let exported = write_microdvd(&script, fps).expect("write microdvd");
            let lines: Vec<&str> = exported.lines().collect();
            assert_eq!(lines.len(), 3, "fps={fps}: {exported}");
            assert_eq!(lines[1], "{0}{0}Zero", "fps={fps}");
            assert_eq!(lines[2], "{10}{20}Line", "fps={fps}");
        }

        // Exact zero-duration ASS event must not inflate by +1 frame on export.
        let mut zero_script = ScriptFile::new_default();
        zero_script
            .ensure_events_section_mut()
            .set_entries(vec![ass_core::EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(40),
                AssTime::from_cs(40),
                "Instant",
            ))]);
        let zero_out = write_microdvd(&zero_script, 25.0).expect("write zero");
        assert!(zero_out.contains("{10}{10}Instant\n"), "{zero_out}");
    }

    #[test]
    fn microdvd_roundtrip_all_ntsc_and_integer_framerates_1_to_5000() {
        use std::fmt::Write as _;

        let framerates = [23.976_f64, 24.0, 25.0, 29.97, 30.0, 59.94];
        for fps in framerates {
            let mut input = String::with_capacity(5000 * 24);
            for n in 1_u64..=5000 {
                let end_f = n + 3;
                let _ = writeln!(input, "{{{n}}}{{{end_f}}}L{n}");
            }
            let (opened_script, _) = open_microdvd(&input, Some(fps)).expect("open microdvd");
            let exported = write_microdvd(&opened_script, fps).expect("write microdvd");
            let mut count = 0_u64;
            for (idx, line) in exported.lines().enumerate() {
                if idx == 0 && line.starts_with("{1}{1}") {
                    // Header frame line when emitted
                    continue;
                }
                count += 1;
                let expected_start = count;
                let expected_end = count + 3;
                let (sf, ef, txt) = parse_microdvd_line(line)
                    .unwrap_or_else(|| panic!("invalid exported line at fps={fps}: {line:?}"));
                assert_eq!(
                    (sf, ef, txt),
                    (
                        expected_start,
                        expected_end,
                        format!("L{expected_start}").as_str()
                    ),
                    "roundtrip mismatch at fps={fps} frame={expected_start}"
                );
            }
            assert_eq!(count, 5000, "fps={fps}");

            // Also verify direct inverse math on single-frame subtitles 1..=5000
            for n in 1_u64..=5000 {
                let st = frame_to_ass_start_time(n, fps);
                let et = frame_to_ass_end_time(n, fps);
                assert_eq!(
                    ass_time_to_frame(st, fps),
                    n,
                    "start inverse failed at fps={fps} frame={n} ms={}",
                    st.as_ms()
                );
                assert_eq!(
                    ass_end_time_to_frame(et, fps),
                    n,
                    "end inverse failed at fps={fps} frame={n} ms={}",
                    et.as_ms()
                );
            }
        }
    }
}
