//! `SubStation` Alpha v4 (`.ssa`) reader (upgrades SSA v4 -> ASS v4+) and writer (ASS v4+ -> SSA v4).
//!
//! Matches Aegisub 3.5.1 `src/subtitle_format_ssa.cpp` for SSA v4 serialization and alignment/color
//! conversion (`AssToSsa` / `SsaToAss`).

use crate::SubtitleFormatError;
use ass_core::{
    AssEvent, AssStyle, AssTime, EventKind, EventsSection, KeyValueEntry, KeyValueSection,
    LineEnding, RawSection, ScriptFile, Section,
};
use std::fmt::Write as _;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SsaSection {
    None,
    ScriptInfo,
    Garbage,
    Styles,
    Events,
    Fonts,
    Graphics,
    Extradata,
    Other,
}

/// Converts an SSA v4 alignment code (`1..=3` bottom, `5..=7` top, `9..=11` middle)
/// to an ASS v4+ numpad alignment (`1..=9`).
#[must_use]
pub const fn ssa_to_ass_alignment(ssa: i32) -> i32 {
    match ssa {
        1 => 1,
        3 => 3,
        5 => 7,
        6 => 8,
        7 => 9,
        9 => 4,
        10 => 5,
        11 => 6,
        _ => 2,
    }
}

/// Converts an ASS v4+ numpad alignment (`1..=9`) to an SSA v4 alignment code.
#[must_use]
pub const fn ass_to_ssa_alignment(ass: i32) -> i32 {
    match ass {
        1 => 1,
        3 => 3,
        4 => 9,
        5 => 10,
        6 => 11,
        7 => 5,
        8 => 6,
        9 => 7,
        _ => 2,
    }
}

/// Converts an SSA v4 color (decimal BGR integer or `&H[AA]BBGGRR`) plus optional `AlphaLevel`
/// into a canonical ASS v4+ `&HAABBGGRR` string.
fn ssa_color_to_ass(raw: &str, alpha_level: Option<u8>) -> String {
    let trimmed = raw.trim();
    let parsed_val: Option<u32> = if let Some(hex) = trimmed
        .strip_prefix("&H")
        .or_else(|| trimmed.strip_prefix("&h"))
    {
        let hex_clean = hex.trim_end_matches('&');
        u32::from_str_radix(hex_clean, 16).ok()
    } else if let Ok(v) = trimmed.parse::<i64>() {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Some(v as u32)
    } else {
        None
    };

    if let Some(val) = parsed_val {
        let bgr = val & 0x00FF_FFFF;
        let raw_alpha = (val >> 24) & 0xFF;
        let alpha = if raw_alpha != 0 {
            raw_alpha
        } else if let Some(a) = alpha_level
            && a != 0
        {
            u32::from(a)
        } else {
            0
        };
        format!("&H{alpha:02X}{bgr:06X}")
    } else {
        trimmed.to_owned()
    }
}

/// Converts an ASS v4+ color (`&HAABBGGRR`, `&HBBGGRR`, or integer) to `(bgr_u24, alpha_u8)`,
/// matching Aegisub's `agi::Color::GetSsaFormatted()`.
fn ass_color_to_ssa_parts(raw: &str) -> (u32, u8) {
    let trimmed = raw.trim();
    let val = if let Some(hex) = trimmed
        .strip_prefix("&H")
        .or_else(|| trimmed.strip_prefix("&h"))
    {
        let hex_clean = hex.trim_end_matches('&');
        u32::from_str_radix(hex_clean, 16).unwrap_or(0)
    } else if let Ok(v) = trimmed.parse::<i64>() {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        {
            v as u32
        }
    } else {
        0
    };
    let bgr = val & 0x00FF_FFFF;
    #[allow(clippy::cast_possible_truncation)]
    let alpha = ((val >> 24) & 0xFF) as u8;
    (bgr, alpha)
}

/// Converts an ASS v4+ color (`&HAABBGGRR` or `&HBBGGRR`) to SSA v4 decimal BGR (`0..=16777215`).
fn ass_color_to_ssa(raw: &str) -> u32 {
    ass_color_to_ssa_parts(raw).0
}

fn format_ssa_float(v: f64, out: &mut String) {
    if !v.is_finite() {
        out.push('0');
        return;
    }
    if (v - v.round()).abs() < 1e-6 {
        #[allow(clippy::cast_possible_truncation)]
        let i = v.round() as i64;
        let _ = write!(out, "{i}");
    } else {
        let _ = write!(out, "{v}");
    }
}

#[inline]
fn push_no_commas(s: &str, out: &mut String) {
    if s.is_empty() {
        return;
    }
    if !s
        .as_bytes()
        .iter()
        .any(|&b| b == b',' || b == b'\r' || b == b'\n')
    {
        out.push_str(s);
        return;
    }
    for ch in s.chars() {
        if ch == '\r' || ch == '\n' {
            continue;
        }
        out.push(if ch == ',' { ';' } else { ch });
    }
}

#[inline]
fn push_i32_ascii(val: i32, out: &mut String) {
    if val == 0 {
        out.push('0');
        return;
    }
    let mut buf = [0u8; 12];
    let mut pos = buf.len();
    let neg = val < 0;
    let mut n = val.unsigned_abs();
    while n != 0 {
        pos -= 1;
        #[allow(clippy::cast_possible_truncation)]
        {
            buf[pos] = b'0' + (n % 10) as u8;
        }
        n /= 10;
    }
    if neg {
        pos -= 1;
        buf[pos] = b'-';
    }
    if let Ok(ascii) = std::str::from_utf8(&buf[pos..]) {
        out.push_str(ascii);
    }
}

fn push_no_newlines(s: &str, out: &mut String) {
    let bytes = s.as_bytes();
    if !bytes.contains(&b'\n') && !bytes.contains(&b'\r') {
        out.push_str(s);
        return;
    }
    for ch in s.chars() {
        if ch != '\r' && ch != '\n' {
            out.push(ch);
        }
    }
}

#[inline]
fn push_ssa_event_text(s: &str, out: &mut String) {
    let bytes = s.as_bytes();
    if !bytes.contains(&b'\n') && !bytes.contains(&b'\r') {
        out.push_str(s);
        return;
    }
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut chunk_start = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            out.push_str(&s[chunk_start..i]);
            out.push_str(r"\N");
            if bytes.get(i + 1) == Some(&b'\n') {
                i += 2;
            } else {
                i += 1;
            }
            chunk_start = i;
        } else if bytes[i] == b'\n' {
            out.push_str(&s[chunk_start..i]);
            out.push_str(r"\N");
            i += 1;
            chunk_start = i;
        } else {
            i += 1;
        }
    }
    out.push_str(&s[chunk_start..]);
}

fn push_kv_section_line(
    kv: &mut KeyValueSection,
    line: &str,
    trimmed: &str,
    upgrade_script_type: bool,
) {
    if trimmed.is_empty() {
        kv.entries.push(KeyValueEntry::Blank);
    } else if trimmed.starts_with(';') || trimmed.starts_with("!:") {
        kv.entries.push(KeyValueEntry::Comment(line.to_owned()));
    } else if let Some((k, v)) = line.split_once(':') {
        let key = k.trim();
        let val = v.trim();
        let out_val = if upgrade_script_type && key.eq_ignore_ascii_case("ScriptType") {
            "v4.00+".to_owned()
        } else {
            val.to_owned()
        };
        kv.entries.push(KeyValueEntry::KeyValue {
            key: key.to_owned(),
            separator: ": ".to_owned(),
            value: out_val,
        });
    } else {
        kv.entries.push(KeyValueEntry::Raw(line.to_owned()));
    }
}

/// Parses an SSA v4 script and upgrades it to a V4+ ASS [`ScriptFile`].
pub fn open_ssa(text: &str) -> Result<(ScriptFile, Vec<String>), SubtitleFormatError> {
    open_ssa_with_known_cr(text, None)
}

#[allow(clippy::too_many_lines)]
pub(crate) fn open_ssa_with_known_cr(
    text: &str,
    known_has_cr: Option<bool>,
) -> Result<(ScriptFile, Vec<String>), SubtitleFormatError> {
    if text.is_empty() {
        return Err(SubtitleFormatError::EmptyInput);
    }

    let (has_bom, body) = match text.strip_prefix('\u{FEFF}') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let has_cr = known_has_cr.unwrap_or_else(|| body.contains('\r'));
    let line_ending = if has_cr && body.contains("\r\n") {
        LineEnding::CrLf
    } else {
        LineEnding::Lf
    };

    let mut script = ScriptFile::new_default();
    script.has_bom = has_bom;
    script.line_ending = line_ending;
    script.trailing_newline = body.ends_with('\n') || body.ends_with('\r');
    script.sections.clear();

    let mut warnings = Vec::new();
    let mut script_info = KeyValueSection {
        header: "[Script Info]".to_owned(),
        entries: Vec::new(),
    };
    let mut has_script_info = false;
    let mut garbage_info = KeyValueSection {
        header: "[Aegisub Project Garbage]".to_owned(),
        entries: Vec::new(),
    };
    let mut has_garbage = false;
    let mut parsed_styles: Vec<AssStyle> = Vec::new();
    let mut style_format: Vec<String> = Vec::new();
    let mut styles_is_v4_plus = false;
    let mut events_section = EventsSection::new("[Events]".to_owned());
    let mut event_format: Vec<String> = Vec::new();
    let mut fonts_lines: Vec<String> = Vec::new();
    let mut graphics_lines: Vec<String> = Vec::new();
    let mut extradata_lines: Vec<String> = Vec::new();

    let mut sec = SsaSection::None;

    for (idx, raw_line) in crate::split_lines_any_known_cr(body, has_cr).enumerate() {
        let line_no = idx + 1;
        let line = raw_line;
        let trimmed = line.trim();

        let in_uuencoded = matches!(sec, SsaSection::Fonts | SsaSection::Graphics);
        if trimmed.starts_with('[')
            && trimmed.ends_with(']')
            && (!in_uuencoded
                || trimmed.eq_ignore_ascii_case("[Script Info]")
                || trimmed.eq_ignore_ascii_case("[Aegisub Project Garbage]")
                || trimmed.eq_ignore_ascii_case("[V4 Styles]")
                || trimmed.eq_ignore_ascii_case("[V4+ Styles]")
                || trimmed.eq_ignore_ascii_case("[Events]")
                || trimmed.eq_ignore_ascii_case("[Fonts]")
                || trimmed.eq_ignore_ascii_case("[Graphics]")
                || trimmed.eq_ignore_ascii_case("[Aegisub Extradata]")
                || trimmed.bytes().any(|b| b.is_ascii_lowercase() || b == b' '))
        {
            if trimmed.eq_ignore_ascii_case("[Script Info]") {
                sec = SsaSection::ScriptInfo;
                has_script_info = true;
            } else if trimmed.eq_ignore_ascii_case("[Aegisub Project Garbage]") {
                sec = SsaSection::Garbage;
                has_garbage = true;
            } else if trimmed.eq_ignore_ascii_case("[V4+ Styles]") {
                sec = SsaSection::Styles;
                styles_is_v4_plus = true;
                style_format.clear();
            } else if trimmed.eq_ignore_ascii_case("[V4 Styles]") {
                sec = SsaSection::Styles;
                styles_is_v4_plus = false;
                style_format.clear();
            } else if trimmed.eq_ignore_ascii_case("[Events]") {
                sec = SsaSection::Events;
            } else if trimmed.eq_ignore_ascii_case("[Fonts]") {
                sec = SsaSection::Fonts;
            } else if trimmed.eq_ignore_ascii_case("[Graphics]") {
                sec = SsaSection::Graphics;
            } else if trimmed.eq_ignore_ascii_case("[Aegisub Extradata]") {
                sec = SsaSection::Extradata;
            } else {
                sec = SsaSection::Other;
            }
            continue;
        }

        match sec {
            SsaSection::None | SsaSection::Other => {}
            SsaSection::ScriptInfo => {
                push_kv_section_line(&mut script_info, line, trimmed, true);
            }
            SsaSection::Garbage => {
                push_kv_section_line(&mut garbage_info, line, trimmed, false);
            }
            SsaSection::Styles => {
                if trimmed.is_empty() || trimmed.starts_with(';') {
                    continue;
                }
                if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "Format:") {
                    style_format = rest
                        .split(',')
                        .map(|s| s.trim().to_ascii_lowercase())
                        .collect();
                    continue;
                }
                if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "Style:") {
                    let fields: Vec<&str> = rest.split(',').map(str::trim).collect();
                    let st = parse_ssa_style(
                        &style_format,
                        &fields,
                        styles_is_v4_plus,
                        line_no,
                        &mut warnings,
                    );
                    parsed_styles.push(st);
                }
            }
            SsaSection::Events => {
                if trimmed.is_empty() || trimmed.starts_with(';') {
                    continue;
                }
                if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "Format:") {
                    event_format = rest
                        .split(',')
                        .map(|s| s.trim().to_ascii_lowercase())
                        .collect();
                    continue;
                }
                let (kind, rest) =
                    if let Some(r) = strip_prefix_ignore_ascii_case(trimmed, "Dialogue:") {
                        (EventKind::Dialogue, r)
                    } else if let Some(r) = strip_prefix_ignore_ascii_case(trimmed, "Comment:") {
                        (EventKind::Comment, r)
                    } else {
                        continue;
                    };
                if let Some(ev) = parse_ssa_event(kind, &event_format, rest, line_no, &mut warnings)
                {
                    events_section.push_event(ev);
                }
            }
            SsaSection::Fonts => {
                fonts_lines.push(line.to_owned());
            }
            SsaSection::Graphics => {
                graphics_lines.push(line.to_owned());
            }
            SsaSection::Extradata => {
                extradata_lines.push(line.to_owned());
            }
        }
    }

    if !has_script_info {
        script_info.set("Title", "Default Aegisub file");
    }
    script_info.set("ScriptType", "v4.00+");
    script.sections.push(Section::ScriptInfo(script_info));
    if has_garbage && !garbage_info.entries.is_empty() {
        script.sections.push(Section::AegisubGarbage(garbage_info));
    }

    if parsed_styles.is_empty() {
        parsed_styles.push(AssStyle::parser_fallback());
    }
    let styles_sec = script.ensure_styles_section_mut();
    for (idx, st) in parsed_styles.into_iter().enumerate() {
        styles_sec.insert_style(idx, st);
    }

    if !fonts_lines.is_empty() {
        script.sections.push(Section::Fonts(RawSection {
            header: "[Fonts]".to_owned(),
            lines: fonts_lines,
        }));
    }
    if !graphics_lines.is_empty() {
        script.sections.push(Section::Graphics(RawSection {
            header: "[Graphics]".to_owned(),
            lines: graphics_lines,
        }));
    }

    if events_section.event_count() == 0 {
        warnings.push("SSA file contains 0 subtitle events".to_owned());
    }
    script.sections.push(Section::Events(events_section));
    if !extradata_lines.is_empty() {
        script.sections.push(Section::Unknown(RawSection {
            header: "[Aegisub Extradata]".to_owned(),
            lines: extradata_lines,
        }));
    }

    Ok((script, warnings))
}

#[allow(clippy::too_many_lines)]
fn parse_ssa_style(
    format: &[String],
    fields: &[&str],
    is_v4_plus: bool,
    line_no: usize,
    warnings: &mut Vec<String>,
) -> AssStyle {
    let mut style = AssStyle::parser_fallback();
    let cols: &[&str] = if format.is_empty() {
        if is_v4_plus {
            &[
                "name",
                "fontname",
                "fontsize",
                "primarycolour",
                "secondarycolour",
                "outlinecolour",
                "backcolour",
                "bold",
                "italic",
                "underline",
                "strikeout",
                "scalex",
                "scaley",
                "spacing",
                "angle",
                "borderstyle",
                "outline",
                "shadow",
                "alignment",
                "marginl",
                "marginr",
                "marginv",
                "encoding",
            ]
        } else {
            &[
                "name",
                "fontname",
                "fontsize",
                "primarycolour",
                "secondarycolour",
                "tertiarycolour",
                "backcolour",
                "bold",
                "italic",
                "borderstyle",
                "outline",
                "shadow",
                "alignment",
                "marginl",
                "marginr",
                "marginv",
                "alphalevel",
                "encoding",
            ]
        }
    } else {
        &[]
    };

    let get_col = |i: usize| -> Option<&str> {
        if format.is_empty() {
            cols.get(i).copied()
        } else {
            format.get(i).map(String::as_str)
        }
    };

    let has_outline_col = !format.is_empty() && format.iter().any(|c| c == "outlinecolour");
    let has_back_col = format.is_empty() || format.iter().any(|c| c == "backcolour");

    let mut alpha_level: Option<u8> = None;
    let mut saw_nonzero_tertiary = false;
    for (i, &val) in fields.iter().enumerate() {
        if get_col(i) == Some("alphalevel")
            && let Ok(a) = val.parse::<i32>()
        {
            #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
            {
                alpha_level = Some(a.clamp(0, 255) as u8);
            }
        }
    }

    for (i, &val) in fields.iter().enumerate() {
        let Some(col) = get_col(i) else {
            break;
        };
        match col {
            "name" => style.set_name(val),
            "fontname" => style.set_fontname(val),
            "fontsize" => {
                if let Ok(v) = val.parse::<f64>()
                    && v.is_finite()
                {
                    style.set_fontsize(v);
                } else {
                    warnings.push(format!("line {line_no}: invalid SSA Fontsize `{val}`"));
                }
            }
            "primarycolour" => style.set_primary_colour(ssa_color_to_ass(val, alpha_level)),
            "secondarycolour" => style.set_secondary_colour(ssa_color_to_ass(val, alpha_level)),
            "outlinecolour" => {
                style.set_outline_colour(ssa_color_to_ass(val, alpha_level));
            }
            "tertiarycolour" => {
                let is_zero = val.trim() == "0" || val.trim().eq_ignore_ascii_case("&H0");
                if !has_outline_col && (!has_back_col || !is_zero) {
                    style.set_outline_colour(ssa_color_to_ass(val, alpha_level));
                    if !is_zero {
                        saw_nonzero_tertiary = true;
                    }
                }
            }
            "backcolour" => {
                let converted = ssa_color_to_ass(val, alpha_level);
                if !has_outline_col && !saw_nonzero_tertiary {
                    style.set_outline_colour(converted.clone());
                }
                style.set_back_colour(converted);
            }
            "bold" => {
                if let Ok(v) = val.parse::<i32>() {
                    style.set_bold(if v == 0 { 0 } else { -1 });
                }
            }
            "italic" => {
                if let Ok(v) = val.parse::<i32>() {
                    style.set_italic(if v == 0 { 0 } else { -1 });
                }
            }
            "underline" => {
                if let Ok(v) = val.parse::<i32>() {
                    style.set_underline(if v == 0 { 0 } else { -1 });
                }
            }
            "strikeout" => {
                if let Ok(v) = val.parse::<i32>() {
                    style.set_strike_out(if v == 0 { 0 } else { -1 });
                }
            }
            "scalex" => {
                if let Ok(v) = val.parse::<f64>()
                    && v.is_finite()
                {
                    style.set_scale_x(v);
                }
            }
            "scaley" => {
                if let Ok(v) = val.parse::<f64>()
                    && v.is_finite()
                {
                    style.set_scale_y(v);
                }
            }
            "spacing" => {
                if let Ok(v) = val.parse::<f64>()
                    && v.is_finite()
                {
                    style.set_spacing(v);
                }
            }
            "angle" => {
                if let Ok(v) = val.parse::<f64>()
                    && v.is_finite()
                {
                    style.set_angle(v);
                }
            }
            "borderstyle" => {
                if let Ok(v) = val.parse::<i32>() {
                    style.set_border_style(v);
                }
            }
            "outline" => {
                if let Ok(v) = val.parse::<f64>()
                    && v.is_finite()
                {
                    style.set_outline(v);
                }
            }
            "shadow" => {
                if let Ok(v) = val.parse::<f64>()
                    && v.is_finite()
                {
                    style.set_shadow(v);
                }
            }
            "alignment" => {
                if let Ok(v) = val.parse::<i32>() {
                    style.set_alignment(if is_v4_plus {
                        v
                    } else {
                        ssa_to_ass_alignment(v)
                    });
                } else {
                    warnings.push(format!("line {line_no}: invalid SSA Alignment `{val}`"));
                }
            }
            "marginl" => {
                if let Ok(v) = val.parse::<i32>() {
                    style.set_margin_l(v);
                }
            }
            "marginr" => {
                if let Ok(v) = val.parse::<i32>() {
                    style.set_margin_r(v);
                }
            }
            "marginv" => {
                if let Ok(v) = val.parse::<i32>() {
                    style.set_margin_v(v);
                }
            }
            "encoding" => {
                if let Ok(v) = val.parse::<i32>() {
                    style.set_encoding(v);
                }
            }
            _ => {}
        }
    }
    style
}

#[allow(clippy::too_many_lines)]
fn parse_ssa_event(
    kind: EventKind,
    format: &[String],
    rest: &str,
    line_no: usize,
    warnings: &mut Vec<String>,
) -> Option<AssEvent> {
    let default_cols = [
        "marked", "start", "end", "style", "name", "marginl", "marginr", "marginv", "effect",
        "text",
    ];
    let col_count = if format.is_empty() {
        default_cols.len()
    } else {
        format.len()
    };
    if col_count == 0 {
        return None;
    }

    let trimmed_rest = rest.strip_prefix(' ').unwrap_or(rest);
    let mut fields: Vec<&str> = Vec::with_capacity(col_count);
    let mut rem = trimmed_rest;
    for _ in 0..col_count.saturating_sub(1) {
        if let Some((head, tail)) = rem.split_once(',') {
            fields.push(head);
            rem = tail;
        } else {
            break;
        }
    }
    fields.push(rem);

    let mut layer = 0i32;
    let mut start = AssTime::ZERO;
    let mut end = AssTime::ZERO;
    let mut style = "Default";
    let mut name = "";
    let mut margin_l = 0i32;
    let mut margin_r = 0i32;
    let mut margin_v = 0i32;
    let mut effect = "";
    let mut text = "";

    for (i, &val) in fields.iter().enumerate() {
        let col = if format.is_empty() {
            default_cols.get(i).copied()
        } else {
            format.get(i).map(String::as_str)
        };
        let Some(col) = col else {
            break;
        };
        match col {
            "layer" => {
                if let Ok(v) = val.trim().parse::<i32>() {
                    layer = v;
                }
            }
            "marked" => {
                let stripped = strip_prefix_ignore_ascii_case(val.trim(), "marked=").unwrap_or(val);
                if let Ok(v) = stripped.trim().parse::<i32>() {
                    layer = v;
                }
            }
            "start" => {
                if let Some(t) = AssTime::parse_ass(val) {
                    start = t;
                } else {
                    warnings.push(format!("line {line_no}: invalid SSA Start time `{val}`"));
                }
            }
            "end" => {
                if let Some(t) = AssTime::parse_ass(val) {
                    end = t;
                } else {
                    warnings.push(format!("line {line_no}: invalid SSA End time `{val}`"));
                }
            }
            "style" => style = val.trim(),
            "name" | "actor" => name = val.trim(),
            "marginl" => {
                if let Ok(v) = val.trim().parse::<i32>() {
                    margin_l = v;
                }
            }
            "marginr" => {
                if let Ok(v) = val.trim().parse::<i32>() {
                    margin_r = v;
                }
            }
            "marginv" => {
                if let Ok(v) = val.trim().parse::<i32>() {
                    margin_v = v;
                }
            }
            "effect" => effect = val.trim(),
            "text" => text = val,
            _ => {}
        }
    }

    let mut ev = AssEvent::dialogue(start, end, text);
    ev.set_kind(kind);
    ev.set_layer(layer);
    if !style.is_empty() && style != "Default" {
        ev.set_style(style);
    }
    if !name.is_empty() {
        ev.set_name(name);
    }
    if margin_l != 0 {
        ev.set_margin_l(margin_l);
    }
    if margin_r != 0 {
        ev.set_margin_r(margin_r);
    }
    if margin_v != 0 {
        ev.set_margin_v(margin_v);
    }
    if !effect.is_empty() {
        ev.set_effect(effect);
    }
    Some(ev)
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s.is_char_boundary(prefix.len()) {
        let (head, tail) = s.split_at(prefix.len());
        if head.eq_ignore_ascii_case(prefix) {
            return Some(tail);
        }
    }
    None
}

/// Serializes a [`ScriptFile`] to SSA v4 format matching Aegisub 3.5.1 `subtitle_format_ssa.cpp`.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn write_ssa(script: &ScriptFile) -> String {
    let nl = script.line_ending.as_str();
    let event_count = script
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);
    let mut out = String::with_capacity(512 + event_count * 112);

    out.push_str("[Script Info]");
    out.push_str(nl);
    let mut wrote_script_type = false;
    if let Some(info) = script.script_info() {
        for entry in &info.entries {
            match entry {
                KeyValueEntry::KeyValue {
                    key,
                    separator,
                    value,
                } => {
                    if key.eq_ignore_ascii_case("ScriptType") {
                        out.push_str("ScriptType: v4.00");
                        out.push_str(nl);
                        wrote_script_type = true;
                    } else {
                        push_no_newlines(key, &mut out);
                        push_no_newlines(separator, &mut out);
                        push_no_newlines(value, &mut out);
                        out.push_str(nl);
                    }
                }
                KeyValueEntry::Comment(c) | KeyValueEntry::Raw(c) => {
                    push_no_newlines(c, &mut out);
                    out.push_str(nl);
                }
                KeyValueEntry::Blank => {}
            }
        }
    }
    if !wrote_script_type {
        out.push_str("ScriptType: v4.00");
        out.push_str(nl);
    }

    for section in &script.sections {
        if let Section::AegisubGarbage(kv) = section
            && !kv.entries.is_empty()
        {
            out.push_str(nl);
            out.push_str("[Aegisub Project Garbage]");
            out.push_str(nl);
            for entry in &kv.entries {
                match entry {
                    KeyValueEntry::KeyValue {
                        key,
                        separator,
                        value,
                    } => {
                        push_no_newlines(key, &mut out);
                        push_no_newlines(separator, &mut out);
                        push_no_newlines(value, &mut out);
                        out.push_str(nl);
                    }
                    KeyValueEntry::Comment(c) | KeyValueEntry::Raw(c) => {
                        push_no_newlines(c, &mut out);
                        out.push_str(nl);
                    }
                    KeyValueEntry::Blank => {}
                }
            }
        }
    }

    out.push_str(nl);
    out.push_str("[V4 Styles]");
    out.push_str(nl);
    out.push_str("Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, TertiaryColour, BackColour, Bold, Italic, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, AlphaLevel, Encoding");
    out.push_str(nl);

    for st in script.styles() {
        out.push_str("Style: ");
        push_no_commas(st.name(), &mut out);
        out.push(',');
        push_no_commas(st.fontname(), &mut out);
        out.push(',');
        format_ssa_float(st.fontsize(), &mut out);
        let (prim, alpha_level) = ass_color_to_ssa_parts(st.primary_colour());
        let sec = ass_color_to_ssa(st.secondary_colour());
        let tert = ass_color_to_ssa(st.outline_colour());
        let back = ass_color_to_ssa(st.back_colour());
        let bold_w = st.bold();
        let bold = if bold_w < 0 || bold_w == 1 || bold_w >= 700 {
            -1
        } else {
            0
        };
        let italic = if st.italic() != 0 { -1 } else { 0 };
        let align = ass_to_ssa_alignment(st.alignment());
        let _ = write!(
            out,
            ",{prim},{sec},{tert},{back},{bold},{italic},{},",
            st.border_style()
        );
        format_ssa_float(st.outline(), &mut out);
        out.push(',');
        format_ssa_float(st.shadow(), &mut out);
        let _ = write!(
            out,
            ",{align},{},{},{},{alpha_level},{}",
            st.margin_l(),
            st.margin_r(),
            st.margin_v(),
            st.encoding()
        );
        out.push_str(nl);
    }

    for section in &script.sections {
        if let Section::Fonts(raw) = section {
            out.push_str(nl);
            out.push_str("[Fonts]");
            out.push_str(nl);
            for l in &raw.lines {
                out.push_str(l);
                out.push_str(nl);
            }
        } else if let Section::Graphics(raw) = section {
            out.push_str(nl);
            out.push_str("[Graphics]");
            out.push_str(nl);
            for l in &raw.lines {
                out.push_str(l);
                out.push_str(nl);
            }
        }
    }

    out.push_str(nl);
    out.push_str("[Events]");
    out.push_str(nl);
    out.push_str(
        "Format: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text",
    );
    out.push_str(nl);

    for ev in script.events() {
        let prefix = match ev.kind() {
            EventKind::Dialogue => "Dialogue: Marked=0,",
            EventKind::Comment => "Comment: Marked=0,",
        };
        out.push_str(prefix);
        ev.start().write_ass(&mut out);
        out.push(',');
        ev.end().write_ass(&mut out);
        if ev.style() == "Default"
            && ev.name().is_empty()
            && (ev.margin_l() | ev.margin_r() | ev.margin_v()) == 0
            && ev.effect().is_empty()
        {
            out.push_str(",Default,,0,0,0,,");
        } else {
            if ev.style() == "Default" {
                out.push_str(",Default,");
            } else {
                out.push(',');
                push_no_commas(ev.style(), &mut out);
                out.push(',');
            }
            push_no_commas(ev.name(), &mut out);
            if (ev.margin_l() | ev.margin_r() | ev.margin_v()) == 0 {
                out.push_str(",0,0,0,");
            } else {
                out.push(',');
                push_i32_ascii(ev.margin_l(), &mut out);
                out.push(',');
                push_i32_ascii(ev.margin_r(), &mut out);
                out.push(',');
                push_i32_ascii(ev.margin_v(), &mut out);
                out.push(',');
            }
            push_no_commas(ev.effect(), &mut out);
            out.push(',');
        }
        push_ssa_event_text(ev.text(), &mut out);
        out.push_str(nl);
    }

    for section in &script.sections {
        if let Section::Unknown(raw) = section
            && raw
                .header
                .trim()
                .eq_ignore_ascii_case("[Aegisub Extradata]")
            && !raw.lines.is_empty()
        {
            out.push_str(nl);
            out.push_str("[Aegisub Extradata]");
            out.push_str(nl);
            for l in &raw.lines {
                push_no_newlines(l, &mut out);
                out.push_str(nl);
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_ssa_rejects_non_finite_floats_and_write_ssa_sanitizes_script_info_newlines() {
        let bad_ssa = "[Script Info]\nScriptType: v4.00\n\n[V4 Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, TertiaryColour, BackColour, Bold, Italic, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, AlphaLevel, Encoding\nStyle: Default,Arial,NaN,65535,65535,0,0,0,0,1,inf,-inf,2,10,10,10,0,1\n\n[Events]\nFormat: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: Marked=0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hi\n";
        let (mut script, warnings) = open_ssa(bad_ssa).expect("parse ssa");
        assert!(warnings.iter().any(|w| w.contains("Fontsize")));
        let st = script.styles().next().expect("style");
        assert!(st.fontsize().is_finite());
        assert!(st.outline().is_finite());
        assert!(st.shadow().is_finite());

        script
            .ensure_script_info_mut()
            .set("Title", "Hello\r\n[Events]\nInjected");
        script
            .ensure_styles_section_mut()
            .get_style_mut(0)
            .expect("st")
            .set_fontsize(f64::NAN);
        let out = write_ssa(&script);
        assert!(!out.contains("NaN"));
        assert!(!out.contains("\nInjected"));
        assert!(out.contains("Title: Hello[Events]Injected"));
    }

    #[test]
    fn ssa_roundtrip_preserves_outline_colour() {
        let mut script = ScriptFile::new_default();
        let style = script
            .ensure_styles_section_mut()
            .get_style_mut(0)
            .expect("default style");
        style.set_primary_colour("&H00FFFFFF");
        style.set_outline_colour("&H000000FF");
        style.set_back_colour("&H80808080");
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(300),
                "Outline check",
            ));

        let ssa_text = write_ssa(&script);
        let style_line = ssa_text
            .lines()
            .find(|l| l.starts_with("Style:"))
            .expect("Style line present");
        let fields: Vec<&str> = style_line["Style:".len()..].split(',').collect();
        // Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, TertiaryColour, BackColour, ...
        assert_eq!(fields[3].trim(), "16777215");
        assert_eq!(fields[5].trim(), "255");

        let (roundtrip, warnings) = open_ssa(&ssa_text).expect("roundtrip open_ssa");
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        let rt_style = roundtrip.styles().next().expect("roundtrip style");
        assert_eq!(rt_style.primary_colour(), "&H00FFFFFF");
        assert_eq!(rt_style.outline_colour(), "&H000000FF");
    }

    #[test]
    fn ssa_export_writes_alpha_level_from_primary() {
        let mut script = ScriptFile::new_default();
        let style = script
            .ensure_styles_section_mut()
            .get_style_mut(0)
            .expect("default style");
        style.set_primary_colour("&H40FFFFFF");
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(300),
                "Alpha check",
            ));

        let ssa_text = write_ssa(&script);
        let style_line = ssa_text
            .lines()
            .find(|l| l.starts_with("Style:"))
            .expect("Style line present");
        let fields: Vec<&str> = style_line["Style:".len()..].split(',').collect();
        // Format ends with ..., MarginL, MarginR, MarginV, AlphaLevel, Encoding (indices 13..17)
        assert_eq!(fields[16].trim(), "64");

        let (roundtrip, warnings) = open_ssa(&ssa_text).expect("roundtrip open_ssa");
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        let rt_style = roundtrip.styles().next().expect("roundtrip style");
        assert_eq!(rt_style.primary_colour(), "&H40FFFFFF");
    }

    #[test]
    fn ssa_distinguishes_v4_plus_alignment_preserves_garbage_extradata_and_escapes_newlines() {
        let mixed = "[Script Info]\nScriptType: v4.00+\n\n[Aegisub Project Garbage]\nAudio File: clip.mkv\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: TopMid,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,-1,0,110,100,1,0,1,2,1,8,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,TopMid,,0,0,0,,{=1}Line A\\NLine B\n\n[Aegisub Extradata]\nData: 1,k,eVal\n";
        let (mut parsed, warnings) = open_ssa(mixed).expect("open mixed v4+ ssa");
        assert!(warnings.is_empty(), "{warnings:?}");
        let st = parsed.styles().next().expect("TopMid style");
        // [V4+ Styles] alignment 8 must NOT be remapped through ssa_to_ass_alignment!
        assert_eq!(st.alignment(), 8);
        assert_eq!(st.underline(), -1);
        assert!((st.scale_x() - 110.0).abs() < 1e-6);

        // Also ensure literal '\n' / "\r\n" in in-memory event text escapes to `\N` in write_ssa.
        if let Some(ev) = parsed.events_section_mut().and_then(|s| s.get_event_mut(0)) {
            ev.set_text("{=1}Line A\nLine B\r\nLine C");
        }

        let exported = write_ssa(&parsed);
        assert!(exported.contains("[Aegisub Project Garbage]\nAudio File: clip.mkv"));
        assert!(exported.contains("[Aegisub Extradata]\nData: 1,k,eVal"));
        assert!(
            exported.contains(r"{=1}Line A\NLine B\NLine C"),
            "{exported}"
        );

        let (rt, _) = open_ssa(&exported).expect("reopen exported ssa");
        assert_eq!(rt.styles().next().unwrap().alignment(), 8);
        assert!(
            rt.sections
                .iter()
                .any(|s| matches!(s, Section::AegisubGarbage(_)))
        );
        assert!(rt.sections.iter().any(|s| matches!(
            s,
            Section::Unknown(r) if r.header.trim().eq_ignore_ascii_case("[Aegisub Extradata]") && !r.lines.is_empty()
        )));
    }

    #[test]
    fn write_ssa_fast_and_nonzero_margin_paths_match_expected_lines() {
        let mut script = ScriptFile::new_default();
        script.line_ending = LineEnding::Lf;
        let sec = script.ensure_events_section_mut();
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(250),
            "Default fast path",
        ));
        let mut custom = AssEvent::dialogue(
            AssTime::from_cs(300),
            AssTime::from_cs(450),
            "Line1\r\nLine2",
        );
        custom.set_kind(EventKind::Comment);
        custom.set_style("Alt,Style");
        custom.set_name("Alice,Bob");
        custom.set_margin_l(i32::MIN);
        custom.set_margin_r(-7);
        custom.set_margin_v(42);
        custom.set_effect("Kara,oke");
        sec.push_event(custom);

        let out = write_ssa(&script);
        assert!(out.contains(
            "Dialogue: Marked=0,0:00:01.00,0:00:02.50,Default,,0,0,0,,Default fast path\n"
        ));
        assert!(out.contains(
            "Comment: Marked=0,0:00:03.00,0:00:04.50,Alt;Style,Alice;Bob,-2147483648,-7,42,Kara;oke,Line1\\NLine2\n"
        ));
    }
}
