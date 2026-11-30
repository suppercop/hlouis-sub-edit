//! Fast lossless ASS serializer preserving BOM, CRLF/LF, trailing newline, section order,
//! custom `Format:` column orders, pre-`Format:` comments/blanks, missing `Format:` lines on
//! untouched sections, and verbatim `[Fonts]`/`[Graphics]`/unknown sections.

use crate::model::{
    AssEvent, AssStyle, EventEntry, EventsSection, KeyValueEntry, KeyValueSection, RawSection,
    ScriptFile, Section, StyleEntry, StylesSection,
};
use std::fmt::Write as _;

/// Serializes `script` to a UTF-8 `String` (including leading `\u{FEFF}` if `script.has_bom`).
#[must_use]
pub fn serialize_ass(script: &ScriptFile) -> String {
    let estimated = estimate_capacity(script);
    let mut out = String::with_capacity(estimated);
    if script.has_bom {
        out.push('\u{FEFF}');
    }

    let mut nl = NewlineWriter {
        default: script.line_ending,
        per_line: script.line_endings.as_deref(),
        line_idx: 0,
    };

    for section in &script.sections {
        match section {
            Section::Preamble(lines) => {
                for line in lines {
                    nl.start_line(&mut out);
                    out.push_str(line);
                }
            }
            Section::ScriptInfo(kv) | Section::AegisubGarbage(kv) => {
                write_kv_section(&mut out, kv, &mut nl);
            }
            Section::Styles(sec) => {
                write_styles_section(&mut out, sec, &mut nl);
            }
            Section::Events(sec) => {
                write_events_section(&mut out, sec, &mut nl);
            }
            Section::Fonts(raw) | Section::Graphics(raw) | Section::Unknown(raw) => {
                write_raw_section(&mut out, raw, &mut nl);
            }
        }
    }

    if script.trailing_newline && nl.line_idx > 0 {
        nl.finish(&mut out);
    }

    out
}

/// Serializes `script` to UTF-8 bytes (including UTF-8 BOM `EF BB BF` if `script.has_bom`).
#[must_use]
pub fn serialize_ass_bytes(script: &ScriptFile) -> Vec<u8> {
    serialize_ass(script).into_bytes()
}

fn estimate_capacity(script: &ScriptFile) -> usize {
    let mut cap = 512usize;
    for sec in &script.sections {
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
                out.push_str(key);
                out.push_str(separator);
                out.push_str(value);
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

fn write_styles_section(out: &mut String, sec: &StylesSection, nl: &mut NewlineWriter<'_>) {
    nl.start_line(out);
    out.push_str(&sec.header);

    for entry in &sec.pre_format_entries {
        nl.start_line(out);
        match entry {
            StyleEntry::Style(style) => write_style_line(out, style, &sec.format),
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
            StyleEntry::Style(style) => write_style_line(out, style, &sec.format),
            StyleEntry::Comment(line) | StyleEntry::Raw(line) => out.push_str(line),
            StyleEntry::Blank => {}
        }
    }
}

fn write_style_line(out: &mut String, style: &AssStyle, format: &[String]) {
    if let Some(raw) = &style.raw_line {
        out.push_str(raw);
        return;
    }
    out.push_str("Style: ");
    for (i, col) in format.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match col.to_ascii_lowercase().as_str() {
            "name" => out.push_str(&style.name),
            "fontname" => out.push_str(&style.fontname),
            "fontsize" => write_ass_number(out, style.fontsize),
            "primarycolour" => out.push_str(&style.primary_colour),
            "secondarycolour" => out.push_str(&style.secondary_colour),
            "outlinecolour" => out.push_str(&style.outline_colour),
            "backcolour" => out.push_str(&style.back_colour),
            "bold" => {
                let _ = write!(out, "{}", style.bold);
            }
            "italic" => {
                let _ = write!(out, "{}", style.italic);
            }
            "underline" => {
                let _ = write!(out, "{}", style.underline);
            }
            "strikeout" => {
                let _ = write!(out, "{}", style.strike_out);
            }
            "scalex" => write_ass_number(out, style.scale_x),
            "scaley" => write_ass_number(out, style.scale_y),
            "spacing" => write_ass_number(out, style.spacing),
            "angle" => write_ass_number(out, style.angle),
            "borderstyle" => {
                let _ = write!(out, "{}", style.border_style);
            }
            "outline" => write_ass_number(out, style.outline),
            "shadow" => write_ass_number(out, style.shadow),
            "alignment" => {
                let _ = write!(out, "{}", style.alignment);
            }
            "marginl" => {
                let _ = write!(out, "{}", style.margin_l);
            }
            "marginr" => {
                let _ = write!(out, "{}", style.margin_r);
            }
            "marginv" => {
                let _ = write!(out, "{}", style.margin_v);
            }
            "encoding" => {
                let _ = write!(out, "{}", style.encoding);
            }
            _ => {}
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

fn write_events_section(out: &mut String, sec: &EventsSection, nl: &mut NewlineWriter<'_>) {
    nl.start_line(out);
    out.push_str(&sec.header);

    let is_standard_order = is_default_event_format(&sec.format);

    for entry in sec.pre_format_entries() {
        nl.start_line(out);
        match entry {
            EventEntry::Event(ev) => {
                if let Some(raw) = &ev.raw_line {
                    out.push_str(raw);
                } else if is_standard_order {
                    write_standard_event(out, ev);
                } else {
                    write_custom_event(out, ev, &sec.format);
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
        let mut last_clean_style = "";
        let mut last_clean_name = "";
        for entry in sec.entries() {
            out.push_str(default_nl);
            match entry {
                EventEntry::Event(ev) => {
                    if let Some(raw) = &ev.raw_line {
                        out.push_str(raw);
                    } else if is_standard_order {
                        write_standard_event_cached(
                            out,
                            ev,
                            &mut last_clean_style,
                            &mut last_clean_name,
                        );
                    } else {
                        write_custom_event(out, ev, &sec.format);
                    }
                }
                EventEntry::Comment(line) | EventEntry::Raw(line) => out.push_str(line),
                EventEntry::Blank => {}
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
                        write_custom_event(out, ev, &sec.format);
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
fn has_csv_forbidden(bytes: &[u8]) -> bool {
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
fn has_crlf(bytes: &[u8]) -> bool {
    // Fast single-mask check for any byte <= 0x0D (which includes `\n`=0x0A and `\r`=0x0D,
    // and excludes all printable ASCII >= 0x20 and all UTF-8 multibyte bytes >= 0x80).
    // False positives on other control bytes (e.g. `\t`) fall through to the exact char loop.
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
    write_standard_event_cached(out, ev, &mut s, &mut n);
}

fn write_standard_event_cached<'a>(
    out: &mut String,
    ev: &'a AssEvent,
    last_clean_style: &mut &'a str,
    last_clean_name: &mut &'a str,
) {
    if ev.layer == 0 {
        match ev.kind {
            crate::model::EventKind::Dialogue => out.push_str("Dialogue: 0,"),
            crate::model::EventKind::Comment => out.push_str("Comment: 0,"),
        }
    } else {
        match ev.kind {
            crate::model::EventKind::Dialogue => out.push_str("Dialogue: "),
            crate::model::EventKind::Comment => out.push_str("Comment: "),
        }
        write_i32_ascii(out, ev.layer);
        out.push(',');
    }
    ev.start.write_ass(out);
    out.push(',');
    ev.end.write_ass(out);
    out.push(',');
    write_sanitized_csv_field_cached(out, &ev.style, last_clean_style);
    out.push(',');
    write_sanitized_csv_field_cached(out, &ev.name, last_clean_name);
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
        write_sanitized_csv_field(out, &ev.effect);
        out.push(',');
    }
    write_sanitized_event_text(out, &ev.text);
}

fn write_custom_event(out: &mut String, ev: &AssEvent, format: &[String]) {
    out.push_str(ev.kind.as_str());
    out.push_str(": ");
    for (i, col) in format.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match col.to_ascii_lowercase().as_str() {
            "layer" => {
                let _ = write!(out, "{}", ev.layer);
            }
            "start" => ev.start.write_ass(out),
            "end" => ev.end.write_ass(out),
            "style" => write_sanitized_csv_field(out, &ev.style),
            "name" | "actor" => write_sanitized_csv_field(out, &ev.name),
            "marginl" => {
                let _ = write!(out, "{}", ev.margin_l);
            }
            "marginr" => {
                let _ = write!(out, "{}", ev.margin_r);
            }
            "marginv" => {
                let _ = write!(out, "{}", ev.margin_v);
            }
            "effect" => write_sanitized_csv_field(out, &ev.effect),
            "text" => write_sanitized_event_text(out, &ev.text),
            _ => {}
        }
    }
}
