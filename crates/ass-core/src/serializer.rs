//! Fast lossless ASS serializer preserving BOM, CRLF/LF, trailing newline, section order,
//! custom `Format:` column orders, pre-`Format:` comments/blanks, missing `Format:` lines on
//! untouched sections, and verbatim `[Fonts]`/`[Graphics]`/unknown sections.

use crate::model::{
    AssEvent, AssStyle, CLEAN_CSV_FIELDS, CLEAN_TEXT_NO_CRLF, EventEntry, EventKind, EventsSection,
    KeyValueEntry, KeyValueSection, RawSection, ScriptFile, Section, StyleEntry, StylesSection,
};
use std::fmt::Write as _;

/// Serializes `script` to a UTF-8 `String` (including leading `\u{FEFF}` if `script.has_bom`).
#[must_use]
pub fn serialize_ass(script: &ScriptFile) -> String {
    let mut out = String::with_capacity(estimate_capacity(script));
    serialize_ass_into(script, &mut out);
    out
}

/// Serializes `script` into a caller-provided reusable buffer (cleared first).
pub fn serialize_ass_into(script: &ScriptFile, out: &mut String) {
    serialize_sections_impl(
        script.has_bom,
        script.line_ending,
        script.line_endings.as_deref(),
        script.trailing_newline,
        estimate_capacity(script),
        script.sections.iter(),
        out,
    );
}

/// Serializes `script`'s metadata with caller-provided sections (for zero-clone section overrides).
#[must_use]
pub fn serialize_ass_with_sections(
    script: &ScriptFile,
    sections: &[&Section],
    line_endings_valid: bool,
) -> String {
    let mut out = String::with_capacity(estimate_sections_capacity(sections.iter().copied()));
    serialize_ass_with_sections_into(script, sections, line_endings_valid, &mut out);
    out
}

/// Serializes `script`'s metadata with caller-provided sections into UTF-8 bytes.
#[must_use]
pub fn serialize_ass_with_sections_bytes(
    script: &ScriptFile,
    sections: &[&Section],
    line_endings_valid: bool,
) -> Vec<u8> {
    serialize_ass_with_sections(script, sections, line_endings_valid).into_bytes()
}

/// Serializes `script`'s metadata with caller-provided sections into a reusable buffer.
pub fn serialize_ass_with_sections_into(
    script: &ScriptFile,
    sections: &[&Section],
    line_endings_valid: bool,
    out: &mut String,
) {
    serialize_sections_impl(
        script.has_bom,
        script.line_ending,
        script
            .line_endings
            .as_deref()
            .filter(|_| line_endings_valid),
        script.trailing_newline,
        estimate_sections_capacity(sections.iter().copied()),
        sections.iter().copied(),
        out,
    );
}

fn serialize_sections_impl<'a, I>(
    has_bom: bool,
    default_line_ending: crate::model::LineEnding,
    per_line_endings: Option<&[crate::model::LineEnding]>,
    trailing_newline: bool,
    cap: usize,
    sections: I,
    out: &mut String,
) where
    I: IntoIterator<Item = &'a Section>,
{
    out.clear();
    out.reserve(cap);
    if has_bom {
        out.push('\u{FEFF}');
    }

    let mut nl = NewlineWriter {
        default: default_line_ending,
        per_line: per_line_endings,
        line_idx: 0,
    };

    for section in sections {
        match section {
            Section::Preamble(lines) => {
                for line in lines {
                    nl.start_line(out);
                    out.push_str(line);
                }
            }
            Section::ScriptInfo(kv) | Section::AegisubGarbage(kv) => {
                write_kv_section(out, kv, &mut nl);
            }
            Section::Styles(sec) => {
                write_styles_section(out, sec, &mut nl);
            }
            Section::Events(sec) => {
                write_events_section(out, sec, &mut nl);
            }
            Section::Fonts(raw) | Section::Graphics(raw) | Section::Unknown(raw) => {
                write_raw_section(out, raw, &mut nl);
            }
        }
    }

    if trailing_newline && nl.line_idx > 0 {
        nl.finish(out);
    }
}

/// Serializes `script` to UTF-8 bytes (including UTF-8 BOM `EF BB BF` if `script.has_bom`).
#[must_use]
pub fn serialize_ass_bytes(script: &ScriptFile) -> Vec<u8> {
    serialize_ass(script).into_bytes()
}

fn estimate_capacity(script: &ScriptFile) -> usize {
    estimate_sections_capacity(&script.sections)
}

fn estimate_sections_capacity<'a, I>(sections: I) -> usize
where
    I: IntoIterator<Item = &'a Section>,
{
    let mut cap = 512usize;
    for sec in sections {
        match sec {
            Section::Events(ev) => {
                cap = cap.saturating_add(
                    ev.entry_count()
                        .saturating_add(ev.pre_format_entries().len())
                        .saturating_mul(152),
                );
            }
            Section::Styles(st) => {
                cap = cap.saturating_add(
                    st.entries
                        .len()
                        .saturating_add(st.pre_format_entries.len())
                        .saturating_mul(128),
                );
            }
            Section::Fonts(r) | Section::Graphics(r) | Section::Unknown(r) => {
                cap = cap.saturating_add(r.lines.len().saturating_mul(84));
            }
            Section::ScriptInfo(kv) | Section::AegisubGarbage(kv) => {
                cap = cap.saturating_add(kv.entries.len().saturating_mul(40));
            }
            Section::Preamble(lines) => {
                cap = cap.saturating_add(lines.len().saturating_mul(40));
            }
        }
    }
    cap
}

struct NewlineWriter<'a> {
    default: crate::model::LineEnding,
    per_line: Option<&'a [crate::model::LineEnding]>,
    line_idx: usize,
}

impl NewlineWriter<'_> {
    #[inline]
    fn start_line(&mut self, out: &mut String) {
        if self.line_idx > 0 {
            let le = self
                .per_line
                .and_then(|v| v.get(self.line_idx - 1).copied())
                .unwrap_or(self.default);
            out.push_str(le.as_str());
        }
        self.line_idx += 1;
    }

    #[inline]
    fn finish(&self, out: &mut String) {
        let le = self
            .per_line
            .and_then(|v| v.get(self.line_idx - 1).copied())
            .unwrap_or(self.default);
        out.push_str(le.as_str());
    }
}

#[inline]
fn write_sanitized_single_line(out: &mut String, s: &str) {
    if !has_crlf(s.as_bytes()) {
        out.push_str(s);
        return;
    }
    for ch in s.chars() {
        if !matches!(ch, '\r' | '\n') {
            out.push(ch);
        }
    }
}

fn write_kv_section(out: &mut String, sec: &KeyValueSection, nl: &mut NewlineWriter<'_>) {
    nl.start_line(out);
    out.push_str(&sec.header);

    for entry in &sec.entries {
        nl.start_line(out);
        match entry {
            KeyValueEntry::KeyValue {
                key,
                separator,
                value,
            } => {
                write_sanitized_single_line(out, key);
                out.push_str(separator);
                write_sanitized_single_line(out, value);
            }
            KeyValueEntry::Comment(line) | KeyValueEntry::Raw(line) => out.push_str(line),
            KeyValueEntry::Blank => {}
        }
    }
}

fn write_raw_section(out: &mut String, sec: &RawSection, nl: &mut NewlineWriter<'_>) {
    nl.start_line(out);
    out.push_str(&sec.header);
    for line in &sec.lines {
        nl.start_line(out);
        out.push_str(line);
    }
}

#[derive(Clone, Copy)]
enum StyleCol {
    Name,
    Fontname,
    Fontsize,
    PrimaryColour,
    SecondaryColour,
    OutlineColour,
    BackColour,
    Bold,
    Italic,
    Underline,
    StrikeOut,
    ScaleX,
    ScaleY,
    Spacing,
    Angle,
    BorderStyle,
    Outline,
    Shadow,
    Alignment,
    MarginL,
    MarginR,
    MarginV,
    Encoding,
    Unknown,
}

fn map_style_format(format: &[String]) -> Vec<StyleCol> {
    format
        .iter()
        .map(|col| {
            if col.eq_ignore_ascii_case("name") {
                StyleCol::Name
            } else if col.eq_ignore_ascii_case("fontname") {
                StyleCol::Fontname
            } else if col.eq_ignore_ascii_case("fontsize") {
                StyleCol::Fontsize
            } else if col.eq_ignore_ascii_case("primarycolour") {
                StyleCol::PrimaryColour
            } else if col.eq_ignore_ascii_case("secondarycolour") {
                StyleCol::SecondaryColour
            } else if col.eq_ignore_ascii_case("outlinecolour") {
                StyleCol::OutlineColour
            } else if col.eq_ignore_ascii_case("backcolour") {
                StyleCol::BackColour
            } else if col.eq_ignore_ascii_case("bold") {
                StyleCol::Bold
            } else if col.eq_ignore_ascii_case("italic") {
                StyleCol::Italic
            } else if col.eq_ignore_ascii_case("underline") {
                StyleCol::Underline
            } else if col.eq_ignore_ascii_case("strikeout") {
                StyleCol::StrikeOut
            } else if col.eq_ignore_ascii_case("scalex") {
                StyleCol::ScaleX
            } else if col.eq_ignore_ascii_case("scaley") {
                StyleCol::ScaleY
            } else if col.eq_ignore_ascii_case("spacing") {
                StyleCol::Spacing
            } else if col.eq_ignore_ascii_case("angle") {
                StyleCol::Angle
            } else if col.eq_ignore_ascii_case("borderstyle") {
                StyleCol::BorderStyle
            } else if col.eq_ignore_ascii_case("outline") {
                StyleCol::Outline
            } else if col.eq_ignore_ascii_case("shadow") {
                StyleCol::Shadow
            } else if col.eq_ignore_ascii_case("alignment") {
                StyleCol::Alignment
            } else if col.eq_ignore_ascii_case("marginl") {
                StyleCol::MarginL
            } else if col.eq_ignore_ascii_case("marginr") {
                StyleCol::MarginR
            } else if col.eq_ignore_ascii_case("marginv") {
                StyleCol::MarginV
            } else if col.eq_ignore_ascii_case("encoding") {
                StyleCol::Encoding
            } else {
                StyleCol::Unknown
            }
        })
        .collect()
}

fn write_styles_section(out: &mut String, sec: &StylesSection, nl: &mut NewlineWriter<'_>) {
    nl.start_line(out);
    out.push_str(&sec.header);

    let mapped_cols = map_style_format(&sec.format);

    for entry in &sec.pre_format_entries {
        nl.start_line(out);
        match entry {
            StyleEntry::Style(style) => write_style_line(out, style, &mapped_cols),
            StyleEntry::Comment(line) | StyleEntry::Raw(line) => out.push_str(line),
            StyleEntry::Blank => {}
        }
    }

    if let Some(raw_fmt) = &sec.raw_format_line {
        nl.start_line(out);
        out.push_str(raw_fmt);
    } else if sec.should_emit_format_if_missing() && !sec.format.is_empty() {
        nl.start_line(out);
        out.push_str("Format: ");
        for (i, col) in sec.format.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(col);
        }
    }

    for entry in &sec.entries {
        nl.start_line(out);
        match entry {
            StyleEntry::Style(style) => write_style_line(out, style, &mapped_cols),
            StyleEntry::Comment(line) | StyleEntry::Raw(line) => out.push_str(line),
            StyleEntry::Blank => {}
        }
    }
}

fn write_style_line(out: &mut String, style: &AssStyle, cols: &[StyleCol]) {
    if let Some(raw) = &style.raw_line {
        out.push_str(raw);
        return;
    }
    out.push_str("Style: ");
    for (i, &col) in cols.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match col {
            StyleCol::Name => write_sanitized_csv_field(out, style.name.as_str()),
            StyleCol::Fontname => write_sanitized_csv_field(out, style.fontname.as_str()),
            StyleCol::Fontsize => write_ass_number(out, style.fontsize),
            StyleCol::PrimaryColour => {
                write_sanitized_csv_field(out, style.primary_colour.as_str());
            }
            StyleCol::SecondaryColour => {
                write_sanitized_csv_field(out, style.secondary_colour.as_str());
            }
            StyleCol::OutlineColour => {
                write_sanitized_csv_field(out, style.outline_colour.as_str());
            }
            StyleCol::BackColour => write_sanitized_csv_field(out, style.back_colour.as_str()),
            StyleCol::Bold => write_i32_ascii(out, style.bold),
            StyleCol::Italic => write_i32_ascii(out, style.italic),
            StyleCol::Underline => write_i32_ascii(out, style.underline),
            StyleCol::StrikeOut => write_i32_ascii(out, style.strike_out),
            StyleCol::ScaleX => write_ass_number(out, style.scale_x),
            StyleCol::ScaleY => write_ass_number(out, style.scale_y),
            StyleCol::Spacing => write_ass_number(out, style.spacing),
            StyleCol::Angle => write_ass_number(out, style.angle),
            StyleCol::BorderStyle => write_i32_ascii(out, style.border_style),
            StyleCol::Outline => write_ass_number(out, style.outline),
            StyleCol::Shadow => write_ass_number(out, style.shadow),
            StyleCol::Alignment => write_i32_ascii(out, style.alignment),
            StyleCol::MarginL => write_i32_ascii(out, style.margin_l),
            StyleCol::MarginR => write_i32_ascii(out, style.margin_r),
            StyleCol::MarginV => write_i32_ascii(out, style.margin_v),
            StyleCol::Encoding => write_i32_ascii(out, style.encoding),
            StyleCol::Unknown => {}
        }
    }
}

fn write_ass_number(out: &mut String, val: f64) {
    if !val.is_finite() {
        out.push('0');
        return;
    }
    if val.fract() == 0.0 && val.abs() < 1e15 {
        #[allow(clippy::cast_possible_truncation)]
        let int_val = val as i64;
        let _ = write!(out, "{int_val}");
    } else {
        let _ = write!(out, "{val}");
    }
}

#[derive(Clone, Copy)]
enum EventCol {
    Layer,
    Start,
    End,
    Style,
    Name,
    MarginL,
    MarginR,
    MarginV,
    Effect,
    Text,
    Unknown,
}

fn map_event_format(format: &[String]) -> Vec<EventCol> {
    format
        .iter()
        .map(|col| {
            if col.eq_ignore_ascii_case("layer") {
                EventCol::Layer
            } else if col.eq_ignore_ascii_case("start") {
                EventCol::Start
            } else if col.eq_ignore_ascii_case("end") {
                EventCol::End
            } else if col.eq_ignore_ascii_case("style") {
                EventCol::Style
            } else if col.eq_ignore_ascii_case("name") || col.eq_ignore_ascii_case("actor") {
                EventCol::Name
            } else if col.eq_ignore_ascii_case("marginl") {
                EventCol::MarginL
            } else if col.eq_ignore_ascii_case("marginr") {
                EventCol::MarginR
            } else if col.eq_ignore_ascii_case("marginv") {
                EventCol::MarginV
            } else if col.eq_ignore_ascii_case("effect") {
                EventCol::Effect
            } else if col.eq_ignore_ascii_case("text") {
                EventCol::Text
            } else {
                EventCol::Unknown
            }
        })
        .collect()
}

fn write_standard_events_fast(
    out: &mut String,
    entries: &[EventEntry],
    default_nl: &str,
    is_crlf: bool,
) {
    let mut last_clean_style = "";
    let mut last_clean_name = "";
    // Reusable prefix template for `\r\nDialogue: 0,H:MM:SS.cc,H:MM:SS.cc,<style>,<name>,0,0,0,,`.
    // Avoids zeroing a 96-byte buffer and re-copying unchanged style/name across consecutive lines.
    let mut fast_buf = [0u8; 96];
    let nl_len = if is_crlf {
        fast_buf[0] = b'\r';
        fast_buf[1] = b'\n';
        2
    } else {
        fast_buf[0] = b'\n';
        1
    };
    let start_off = nl_len + 12;
    let end_off = start_off + 11;
    let tail_off = end_off + 11;
    fast_buf[nl_len..start_off].copy_from_slice(b"Dialogue: 0,");
    fast_buf[start_off + 10] = b',';
    fast_buf[end_off + 10] = b',';
    let mut cached_style_len = usize::MAX;
    let mut cached_name_len = usize::MAX;
    let mut cached_pos = 0usize;

    for entry in entries {
        match entry {
            EventEntry::Event(ev) => {
                if let Some(raw) = &ev.raw_line {
                    out.push_str(default_nl);
                    out.push_str(raw);
                } else if ev.kind == EventKind::Dialogue
                    && ev.layer == 0
                    && ev.start.as_cs() < 3_600_000
                    && ev.end.as_cs() < 3_600_000
                    && (ev.clean_flags & CLEAN_CSV_FIELDS) != 0
                    && ev.margin_l == 0
                    && ev.margin_r == 0
                    && ev.margin_v == 0
                    && ev.effect.is_empty()
                    && let (
                        crate::model::SmallStr::Inline {
                            len: raw_style_len,
                            buf: style_buf,
                        },
                        crate::model::SmallStr::Inline {
                            len: raw_name_len,
                            buf: name_buf,
                        },
                    ) = (&ev.style, &ev.name)
                {
                    let style_len = usize::from(*raw_style_len);
                    let name_len = usize::from(*raw_name_len);
                    let _ = ev
                        .start
                        .write_ass_10_bytes(&mut fast_buf[start_off..start_off + 10]);
                    let _ = ev
                        .end
                        .write_ass_10_bytes(&mut fast_buf[end_off..end_off + 10]);
                    if style_len != cached_style_len
                        || name_len != cached_name_len
                        || fast_buf[tail_off..tail_off + style_len] != style_buf[..style_len]
                        || fast_buf[tail_off + style_len + 1..tail_off + style_len + 1 + name_len]
                            != name_buf[..name_len]
                    {
                        let mut p = tail_off;
                        fast_buf[p..p + style_len].copy_from_slice(&style_buf[..style_len]);
                        p += style_len;
                        fast_buf[p] = b',';
                        p += 1;
                        fast_buf[p..p + name_len].copy_from_slice(&name_buf[..name_len]);
                        p += name_len;
                        fast_buf[p..p + 8].copy_from_slice(b",0,0,0,,");
                        cached_style_len = style_len;
                        cached_name_len = name_len;
                        cached_pos = p + 8;
                    }
                    if let Ok(full_prefix) = std::str::from_utf8(&fast_buf[..cached_pos]) {
                        out.push_str(full_prefix);
                    }
                    if (ev.clean_flags & CLEAN_TEXT_NO_CRLF) != 0 {
                        out.push_str(&ev.text);
                    } else {
                        write_sanitized_event_text(out, &ev.text);
                    }
                } else {
                    write_standard_event_with_nl(
                        out,
                        ev,
                        is_crlf,
                        &mut last_clean_style,
                        &mut last_clean_name,
                    );
                }
            }
            EventEntry::Comment(line) | EventEntry::Raw(line) => {
                out.push_str(default_nl);
                out.push_str(line);
            }
            EventEntry::Blank => {
                out.push_str(default_nl);
            }
        }
    }
}

fn write_events_section(out: &mut String, sec: &EventsSection, nl: &mut NewlineWriter<'_>) {
    nl.start_line(out);
    out.push_str(&sec.header);

    let is_standard_order = is_default_event_format(&sec.format);
    let custom_cols = if is_standard_order {
        Vec::new()
    } else {
        map_event_format(&sec.format)
    };

    for entry in sec.pre_format_entries() {
        nl.start_line(out);
        match entry {
            EventEntry::Event(ev) => {
                if let Some(raw) = &ev.raw_line {
                    out.push_str(raw);
                } else if is_standard_order {
                    write_standard_event(out, ev);
                } else {
                    write_custom_event(out, ev, &custom_cols);
                }
            }
            EventEntry::Comment(line) | EventEntry::Raw(line) => out.push_str(line),
            EventEntry::Blank => {}
        }
    }

    if let Some(raw_fmt) = &sec.raw_format_line {
        nl.start_line(out);
        out.push_str(raw_fmt);
    } else if sec.should_emit_format_if_missing() && !sec.format.is_empty() {
        nl.start_line(out);
        out.push_str("Format: ");
        for (i, col) in sec.format.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(col);
        }
    }

    if nl.per_line.is_none() && nl.line_idx > 0 {
        let default_nl = nl.default.as_str();
        let is_crlf = matches!(nl.default, crate::model::LineEnding::CrLf);
        if is_standard_order {
            write_standard_events_fast(out, sec.entries(), default_nl, is_crlf);
        } else {
            for entry in sec.entries() {
                match entry {
                    EventEntry::Event(ev) => {
                        out.push_str(default_nl);
                        if let Some(raw) = &ev.raw_line {
                            out.push_str(raw);
                        } else {
                            write_custom_event(out, ev, &custom_cols);
                        }
                    }
                    EventEntry::Comment(line) | EventEntry::Raw(line) => {
                        out.push_str(default_nl);
                        out.push_str(line);
                    }
                    EventEntry::Blank => {
                        out.push_str(default_nl);
                    }
                }
            }
        }
        nl.line_idx += sec.entries().len();
    } else {
        for entry in sec.entries() {
            nl.start_line(out);
            match entry {
                EventEntry::Event(ev) => {
                    if let Some(raw) = &ev.raw_line {
                        out.push_str(raw);
                    } else if is_standard_order {
                        write_standard_event(out, ev);
                    } else {
                        write_custom_event(out, ev, &custom_cols);
                    }
                }
                EventEntry::Comment(line) | EventEntry::Raw(line) => out.push_str(line),
                EventEntry::Blank => {}
            }
        }
    }
}

fn is_default_event_format(format: &[String]) -> bool {
    format.len() == 10
        && format[0] == "Layer"
        && format[1] == "Start"
        && format[2] == "End"
        && format[3] == "Style"
        && format[4] == "Name"
        && format[5] == "MarginL"
        && format[6] == "MarginR"
        && format[7] == "MarginV"
        && format[8] == "Effect"
        && format[9] == "Text"
}

#[inline]
fn write_i32_ascii(out: &mut String, val: i32) {
    if val == 0 {
        out.push('0');
        return;
    }
    let mut abs = val.unsigned_abs();
    let mut buf = [0u8; 12];
    let mut pos = buf.len();
    while abs > 0 {
        pos -= 1;
        #[allow(clippy::cast_possible_truncation)]
        {
            buf[pos] = b'0' + (abs % 10) as u8;
        }
        abs /= 10;
    }
    if val < 0 {
        pos -= 1;
        buf[pos] = b'-';
    }
    if let Ok(s) = std::str::from_utf8(&buf[pos..]) {
        out.push_str(s);
    }
}

#[inline]
pub(crate) fn has_csv_forbidden(bytes: &[u8]) -> bool {
    let (chunks, remainder) = bytes.as_chunks::<8>();
    let mut acc = 0u64;
    for chunk in chunks {
        let w = u64::from_ne_bytes(*chunk);
        let c = w ^ 0x2C2C_2C2C_2C2C_2C2C;
        let r = w ^ 0x0D0D_0D0D_0D0D_0D0D;
        let n = w ^ 0x0A0A_0A0A_0A0A_0A0A;
        acc |= ((c.wrapping_sub(0x0101_0101_0101_0101) & !c)
            | (r.wrapping_sub(0x0101_0101_0101_0101) & !r)
            | (n.wrapping_sub(0x0101_0101_0101_0101) & !n))
            & 0x8080_8080_8080_8080;
    }
    if acc != 0 {
        return true;
    }
    let mut rem_hit = false;
    for &b in remainder {
        rem_hit |= b == b',' || b == b'\r' || b == b'\n';
    }
    rem_hit
}

#[inline]
pub(crate) fn has_crlf(bytes: &[u8]) -> bool {
    let (chunks, remainder) = bytes.as_chunks::<8>();
    let mut acc = 0u64;
    for chunk in chunks {
        let w = u64::from_ne_bytes(*chunk);
        acc |= w.wrapping_sub(0x0E0E_0E0E_0E0E_0E0E) & !w & 0x8080_8080_8080_8080;
    }
    if acc != 0 {
        return true;
    }
    let mut rem_hit = false;
    for &b in remainder {
        rem_hit |= b <= b'\r';
    }
    rem_hit
}

#[inline]
fn write_sanitized_csv_field(out: &mut String, s: &str) {
    if s.is_empty() {
        return;
    }
    if !has_csv_forbidden(s.as_bytes()) {
        out.push_str(s);
        return;
    }
    for ch in s.chars() {
        if !matches!(ch, ',' | '\r' | '\n') {
            out.push(ch);
        }
    }
}

#[inline]
fn write_sanitized_event_text(out: &mut String, s: &str) {
    if s.is_empty() {
        return;
    }
    if !has_crlf(s.as_bytes()) {
        out.push_str(s);
        return;
    }
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            out.push_str("\\N");
        } else if ch == '\n' {
            out.push_str("\\N");
        } else {
            out.push(ch);
        }
    }
}

#[inline]
fn write_sanitized_csv_field_cached<'a>(out: &mut String, s: &'a str, last_clean: &mut &'a str) {
    if s.is_empty() {
        return;
    }
    if s == *last_clean {
        out.push_str(s);
        return;
    }
    if !has_csv_forbidden(s.as_bytes()) {
        *last_clean = s;
        out.push_str(s);
        return;
    }
    for ch in s.chars() {
        if !matches!(ch, ',' | '\r' | '\n') {
            out.push(ch);
        }
    }
}

fn write_standard_event(out: &mut String, ev: &AssEvent) {
    let mut s = "";
    let mut n = "";
    write_standard_event_body(out, ev, &mut s, &mut n);
}

#[inline]
fn ev_csv_clean<'a>(
    ev: &'a AssEvent,
    last_clean_style: &mut &'a str,
    last_clean_name: &mut &'a str,
) -> bool {
    if (ev.clean_flags & CLEAN_CSV_FIELDS) != 0 {
        return true;
    }
    let style_s = ev.style.as_str();
    let name_s = ev.name.as_str();
    if style_s == *last_clean_style && name_s == *last_clean_name {
        return true;
    }
    if !has_csv_forbidden(style_s.as_bytes()) && !has_csv_forbidden(name_s.as_bytes()) {
        *last_clean_style = style_s;
        *last_clean_name = name_s;
        return true;
    }
    false
}

#[inline]
fn write_standard_event_with_nl<'a>(
    out: &mut String,
    ev: &'a AssEvent,
    is_crlf: bool,
    last_clean_style: &mut &'a str,
    last_clean_name: &mut &'a str,
) {
    // Fast single-buffer write for `\r\nDialogue: 0,H:MM:SS.cc,H:MM:SS.cc,<style>,<name>,0,0,0,,`
    // reducing 8+ `out.push_str` calls to just 2 (prefix + text).
    if ev.layer == 0 && ev.start.as_cs() < 3_600_000 && ev.end.as_cs() < 3_600_000 {
        let zero_margins_empty_eff =
            ev.margin_l == 0 && ev.margin_r == 0 && ev.margin_v == 0 && ev.effect.is_empty();
        if zero_margins_empty_eff
            && ev_csv_clean(ev, last_clean_style, last_clean_name)
            && let (
                crate::model::SmallStr::Inline { len: sl, buf: sb },
                crate::model::SmallStr::Inline {
                    len: nl_len,
                    buf: nb,
                },
            ) = (&ev.style, &ev.name)
        {
            let sl = usize::from(*sl);
            let nl_len = usize::from(*nl_len);
            // Max bytes: 2 (CRLF) + 12 (Dialogue: 0,) + 10 + 1 + 10 + 1 + 22 + 1 + 22 + 8 (,0,0,0,,) = 89 <= 96
            let mut buf = [0u8; 96];
            let mut pos = if is_crlf {
                buf[0] = b'\r';
                buf[1] = b'\n';
                2
            } else {
                buf[0] = b'\n';
                1
            };
            let prefix: &[u8] = match ev.kind {
                EventKind::Dialogue => b"Dialogue: 0,",
                EventKind::Comment => b"Comment: 0,",
            };
            buf[pos..pos + prefix.len()].copy_from_slice(prefix);
            pos += prefix.len();
            let _ = ev.start.write_ass_10_bytes(&mut buf[pos..pos + 10]);
            pos += 10;
            buf[pos] = b',';
            pos += 1;
            let _ = ev.end.write_ass_10_bytes(&mut buf[pos..pos + 10]);
            pos += 10;
            buf[pos] = b',';
            pos += 1;
            buf[pos..pos + sl].copy_from_slice(&sb[..sl]);
            pos += sl;
            buf[pos] = b',';
            pos += 1;
            buf[pos..pos + nl_len].copy_from_slice(&nb[..nl_len]);
            pos += nl_len;
            buf[pos..pos + 8].copy_from_slice(b",0,0,0,,");
            pos += 8;
            if let Ok(full_prefix) = std::str::from_utf8(&buf[..pos]) {
                out.push_str(full_prefix);
            }
            if (ev.clean_flags & CLEAN_TEXT_NO_CRLF) != 0 {
                out.push_str(&ev.text);
            } else {
                write_sanitized_event_text(out, &ev.text);
            }
            return;
        }

        let mut buf = [0u8; 36];
        let mut pos = if is_crlf {
            buf[0] = b'\r';
            buf[1] = b'\n';
            2
        } else {
            buf[0] = b'\n';
            1
        };
        let prefix: &[u8] = match ev.kind {
            EventKind::Dialogue => b"Dialogue: 0,",
            EventKind::Comment => b"Comment: 0,",
        };
        buf[pos..pos + prefix.len()].copy_from_slice(prefix);
        pos += prefix.len();
        let _ = ev.start.write_ass_10_bytes(&mut buf[pos..pos + 10]);
        pos += 10;
        buf[pos] = b',';
        pos += 1;
        let _ = ev.end.write_ass_10_bytes(&mut buf[pos..pos + 10]);
        pos += 10;
        buf[pos] = b',';
        pos += 1;
        if let Ok(header_str) = std::str::from_utf8(&buf[..pos]) {
            out.push_str(header_str);
        }
        write_standard_event_tail(out, ev, last_clean_style, last_clean_name);
        return;
    }

    out.push_str(if is_crlf { "\r\n" } else { "\n" });
    write_standard_event_body(out, ev, last_clean_style, last_clean_name);
}

fn write_standard_event_body<'a>(
    out: &mut String,
    ev: &'a AssEvent,
    last_clean_style: &mut &'a str,
    last_clean_name: &mut &'a str,
) {
    if ev.layer == 0 {
        match ev.kind {
            EventKind::Dialogue => out.push_str("Dialogue: 0,"),
            EventKind::Comment => out.push_str("Comment: 0,"),
        }
    } else {
        match ev.kind {
            EventKind::Dialogue => out.push_str("Dialogue: "),
            EventKind::Comment => out.push_str("Comment: "),
        }
        write_i32_ascii(out, ev.layer);
        out.push(',');
    }
    ev.start.write_ass(out);
    out.push(',');
    ev.end.write_ass(out);
    out.push(',');
    write_standard_event_tail(out, ev, last_clean_style, last_clean_name);
}

#[inline]
fn write_standard_event_tail<'a>(
    out: &mut String,
    ev: &'a AssEvent,
    last_clean_style: &mut &'a str,
    last_clean_name: &mut &'a str,
) {
    let csv_clean = (ev.clean_flags & CLEAN_CSV_FIELDS) != 0;
    let style_s = ev.style.as_str();
    let name_s = ev.name.as_str();
    if csv_clean {
        out.push_str(style_s);
        out.push(',');
        out.push_str(name_s);
    } else {
        write_sanitized_csv_field_cached(out, style_s, last_clean_style);
        out.push(',');
        write_sanitized_csv_field_cached(out, name_s, last_clean_name);
    }
    if ev.margin_l == 0 && ev.margin_r == 0 && ev.margin_v == 0 && ev.effect.is_empty() {
        out.push_str(",0,0,0,,");
    } else {
        out.push(',');
        write_i32_ascii(out, ev.margin_l);
        out.push(',');
        write_i32_ascii(out, ev.margin_r);
        out.push(',');
        write_i32_ascii(out, ev.margin_v);
        out.push(',');
        if csv_clean {
            out.push_str(ev.effect.as_str());
        } else {
            write_sanitized_csv_field(out, ev.effect.as_str());
        }
        out.push(',');
    }
    if (ev.clean_flags & CLEAN_TEXT_NO_CRLF) != 0 {
        out.push_str(&ev.text);
    } else {
        write_sanitized_event_text(out, &ev.text);
    }
}

fn write_custom_event(out: &mut String, ev: &AssEvent, cols: &[EventCol]) {
    out.push_str(ev.kind.as_str());
    out.push_str(": ");
    let csv_clean = (ev.clean_flags & CLEAN_CSV_FIELDS) != 0;
    for (i, &col) in cols.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match col {
            EventCol::Layer => write_i32_ascii(out, ev.layer),
            EventCol::Start => ev.start.write_ass(out),
            EventCol::End => ev.end.write_ass(out),
            EventCol::Style => {
                if csv_clean {
                    out.push_str(ev.style.as_str());
                } else {
                    write_sanitized_csv_field(out, ev.style.as_str());
                }
            }
            EventCol::Name => {
                if csv_clean {
                    out.push_str(ev.name.as_str());
                } else {
                    write_sanitized_csv_field(out, ev.name.as_str());
                }
            }
            EventCol::MarginL => write_i32_ascii(out, ev.margin_l),
            EventCol::MarginR => write_i32_ascii(out, ev.margin_r),
            EventCol::MarginV => write_i32_ascii(out, ev.margin_v),
            EventCol::Effect => {
                if csv_clean {
                    out.push_str(ev.effect.as_str());
                } else {
                    write_sanitized_csv_field(out, ev.effect.as_str());
                }
            }
            EventCol::Text => {
                if (ev.clean_flags & CLEAN_TEXT_NO_CRLF) != 0 {
                    out.push_str(&ev.text);
                } else {
                    write_sanitized_event_text(out, &ev.text);
                }
            }
            EventCol::Unknown => {}
        }
    }
}

/// Serializes a single [`AssEvent`] directly into `out` (without a leading or trailing newline),
/// optionally substituting `text_override` for `ev.text` (for example, an un-flushed edit-box
/// amend buffer) without cloning the event or allocating an intermediate [`ScriptFile`].
// One flat match over every event column, kept together to mirror the full event serializer.
#[allow(clippy::too_many_lines)]
pub fn write_event_line_into(
    out: &mut String,
    ev: &AssEvent,
    text_override: Option<&str>,
    format: &[String],
) {
    if text_override.is_none()
        && let Some(raw) = &ev.raw_line
    {
        out.push_str(raw);
        return;
    }

    if format.is_empty() || is_default_event_format(format) {
        if ev.layer == 0 {
            match ev.kind {
                EventKind::Dialogue => out.push_str("Dialogue: 0,"),
                EventKind::Comment => out.push_str("Comment: 0,"),
            }
        } else {
            match ev.kind {
                EventKind::Dialogue => out.push_str("Dialogue: "),
                EventKind::Comment => out.push_str("Comment: "),
            }
            write_i32_ascii(out, ev.layer);
            out.push(',');
        }
        ev.start.write_ass(out);
        out.push(',');
        ev.end.write_ass(out);
        out.push(',');
        let csv_clean = (ev.clean_flags & CLEAN_CSV_FIELDS) != 0;
        if csv_clean {
            out.push_str(ev.style.as_str());
            out.push(',');
            out.push_str(ev.name.as_str());
        } else {
            write_sanitized_csv_field(out, ev.style.as_str());
            out.push(',');
            write_sanitized_csv_field(out, ev.name.as_str());
        }
        if ev.margin_l == 0 && ev.margin_r == 0 && ev.margin_v == 0 && ev.effect.is_empty() {
            out.push_str(",0,0,0,,");
        } else {
            out.push(',');
            write_i32_ascii(out, ev.margin_l);
            out.push(',');
            write_i32_ascii(out, ev.margin_r);
            out.push(',');
            write_i32_ascii(out, ev.margin_v);
            out.push(',');
            if csv_clean {
                out.push_str(ev.effect.as_str());
            } else {
                write_sanitized_csv_field(out, ev.effect.as_str());
            }
            out.push(',');
        }
        if let Some(txt) = text_override {
            write_sanitized_event_text(out, txt);
        } else if (ev.clean_flags & CLEAN_TEXT_NO_CRLF) != 0 {
            out.push_str(&ev.text);
        } else {
            write_sanitized_event_text(out, &ev.text);
        }
        return;
    }

    let cols = map_event_format(format);
    out.push_str(ev.kind.as_str());
    out.push_str(": ");
    let csv_clean = (ev.clean_flags & CLEAN_CSV_FIELDS) != 0;
    for (i, &col) in cols.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match col {
            EventCol::Layer => write_i32_ascii(out, ev.layer),
            EventCol::Start => ev.start.write_ass(out),
            EventCol::End => ev.end.write_ass(out),
            EventCol::Style => {
                if csv_clean {
                    out.push_str(ev.style.as_str());
                } else {
                    write_sanitized_csv_field(out, ev.style.as_str());
                }
            }
            EventCol::Name => {
                if csv_clean {
                    out.push_str(ev.name.as_str());
                } else {
                    write_sanitized_csv_field(out, ev.name.as_str());
                }
            }
            EventCol::MarginL => write_i32_ascii(out, ev.margin_l),
            EventCol::MarginR => write_i32_ascii(out, ev.margin_r),
            EventCol::MarginV => write_i32_ascii(out, ev.margin_v),
            EventCol::Effect => {
                if csv_clean {
                    out.push_str(ev.effect.as_str());
                } else {
                    write_sanitized_csv_field(out, ev.effect.as_str());
                }
            }
            EventCol::Text => {
                if let Some(txt) = text_override {
                    write_sanitized_event_text(out, txt);
                } else if (ev.clean_flags & CLEAN_TEXT_NO_CRLF) != 0 {
                    out.push_str(&ev.text);
                } else {
                    write_sanitized_event_text(out, &ev.text);
                }
            }
            EventCol::Unknown => {}
        }
    }
}
