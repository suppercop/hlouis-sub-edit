//! Lossless, fault-tolerant ASS parser.

use crate::charset::{DetectedEncoding, decode_bytes_cow};
use crate::model::{
    AssEvent, AssStyle, CLEAN_CSV_FIELDS, CLEAN_TEXT_NO_CRLF, EventEntry, EventExtraField,
    EventKind, EventsSection, HAS_EXTRADATA_PREFIX, KeyValueEntry, KeyValueSection, LineEnding,
    RawSection, ScriptFile, Section, SmallStr, StyleEntry, StylesSection, extradata_prefix_flag,
};
use crate::time::AssTime;
use crate::{ParseOutcome, ParseWarning};
use std::sync::Arc;

/// Decodes raw bytes with charset detection and parses them as an ASS script.
#[must_use]
pub fn parse_ass_bytes(bytes: &[u8]) -> (ParseOutcome<ScriptFile>, DetectedEncoding) {
    let (text, encoding) = decode_bytes_cow(bytes);
    let mut outcome = parse_ass_inner(&text, !encoding.has_bom, None);
    outcome.value.has_bom = encoding.has_bom;
    if encoding.had_errors {
        outcome.warnings.push(ParseWarning {
            line: 1,
            message: format!(
                "encoding `{}` contained invalid byte sequences replaced with U+FFFD",
                encoding.name
            ),
        });
    }
    (outcome, encoding)
}

/// Parses an ASS script string losslessly while tolerating malformed lines and collecting warnings.
#[must_use]
pub fn parse_ass(input: &str) -> ParseOutcome<ScriptFile> {
    parse_ass_inner(input, true, None)
}

/// Parses an ASS script string losslessly when the caller already knows whether `input`
/// contains any `'\r'` bytes, avoiding a redundant full-buffer scan on LF-only files.
#[must_use]
pub fn parse_ass_with_known_cr(input: &str, has_cr: bool) -> ParseOutcome<ScriptFile> {
    parse_ass_inner(input, true, Some(has_cr))
}

struct EventIdBatch {
    next: u64,
    end: u64,
}

impl EventIdBatch {
    #[inline]
    const fn new() -> Self {
        Self { next: 0, end: 0 }
    }

    #[inline]
    fn alloc(&mut self) -> u64 {
        if self.next >= self.end {
            const CHUNK: u64 = 1024;
            let start = crate::model::reserve_event_ids(CHUNK);
            self.next = start;
            self.end = start + CHUNK;
        }
        let id = self.next;
        self.next += 1;
        id
    }
}

fn is_known_section_header(trimmed: &str) -> bool {
    trimmed.eq_ignore_ascii_case("[Script Info]")
        || trimmed.eq_ignore_ascii_case("[Aegisub Project Garbage]")
        || trimmed.eq_ignore_ascii_case("[V4+ Styles]")
        || trimmed.eq_ignore_ascii_case("[V4 Styles]")
        || trimmed.eq_ignore_ascii_case("[Events]")
        || trimmed.eq_ignore_ascii_case("[Fonts]")
        || trimmed.eq_ignore_ascii_case("[Graphics]")
        || trimmed.eq_ignore_ascii_case("[Aegisub Extradata]")
}

#[inline]
fn has_cr(bytes: &[u8]) -> bool {
    let (chunks, remainder) = bytes.as_chunks::<8>();
    let mut acc = 0u64;
    for chunk in chunks {
        let w = u64::from_ne_bytes(*chunk) ^ 0x0D0D_0D0D_0D0D_0D0D;
        acc |= w.wrapping_sub(0x0101_0101_0101_0101) & !w & 0x8080_8080_8080_8080;
    }
    if acc != 0 {
        return true;
    }
    let mut rem_hit = false;
    for &b in remainder {
        rem_hit |= b == b'\r';
    }
    rem_hit
}

fn maybe_section_header(raw_line: &str, current: Option<&Section>) -> Option<Section> {
    let first_byte = raw_line.as_bytes().first().copied()?;
    if first_byte != b'[' && !first_byte.is_ascii_whitespace() {
        return None;
    }
    let trimmed = raw_line.trim();
    // Inside `[Fonts]` / `[Graphics]`, ASS uuencoded payload uses ASCII 33..=96
    // (`!`..`` ` ``) which includes `[` and `]` but never lowercase ASCII or spaces.
    // Still recognize known section headers case-insensitively (e.g. `[EVENTS]`).
    let in_uuencoded = matches!(current, Some(Section::Fonts(_) | Section::Graphics(_)));
    let valid_header = trimmed.starts_with('[')
        && trimmed.ends_with(']')
        && trimmed.len() >= 2
        && (!in_uuencoded
            || is_known_section_header(trimmed)
            || trimmed.bytes().any(|b| b.is_ascii_lowercase() || b == b' '));
    valid_header.then(|| start_section(raw_line, trimmed))
}

#[derive(Default)]
struct SeenSections {
    events: bool,
    styles: bool,
}

#[inline]
fn handle_section_header(
    next_sec: &Section,
    seen: &mut SeenSections,
    ev_default_fmt: &mut bool,
    ev_cols: &mut CustomEventColumns,
    style_cols: &mut Vec<StyleCol>,
    line_no: usize,
    warnings: &mut Vec<ParseWarning>,
) {
    match next_sec {
        Section::Events(ev_sec) => {
            if seen.events {
                warnings.push(ParseWarning {
                    line: line_no,
                    message: format!(
                        "Duplicate {} section header; earlier events section will be shadowed",
                        ev_sec.header.trim()
                    ),
                });
            }
            seen.events = true;
            *ev_default_fmt = true;
            ev_cols.reset();
        }
        Section::Styles(styles_sec) => {
            if seen.styles {
                warnings.push(ParseWarning {
                    line: line_no,
                    message: format!(
                        "Duplicate {} section header; earlier styles section will be shadowed",
                        styles_sec.header.trim()
                    ),
                });
            }
            seen.styles = true;
            style_cols.clear();
        }
        _ => {}
    }
}

fn parse_ass_inner(
    input: &str,
    strip_bom: bool,
    known_has_cr: Option<bool>,
) -> ParseOutcome<ScriptFile> {
    let (has_bom, body) = if strip_bom {
        match input.strip_prefix('\u{FEFF}') {
            Some(rest) => (true, rest),
            None => (false, input),
        }
    } else {
        (false, input)
    };

    let line_ending = detect_line_ending(body);
    let trailing_newline = body.ends_with('\n') || body.ends_with('\r');
    let no_cr_in_file =
        line_ending == LineEnding::Lf && !known_has_cr.unwrap_or_else(|| has_cr(body.as_bytes()));

    let mut warnings = Vec::new();
    let mut sections: Vec<Section> = Vec::new();
    let mut current: Option<Section> = None;
    let mut mixed_endings: Option<Vec<LineEnding>> = None;
    let mut ev_default_fmt = true;
    let mut ev_cols = CustomEventColumns::default();
    let mut style_cols: Vec<StyleCol> = Vec::new();
    let mut seen_sections = SeenSections::default();
    let mut events_reserve_budget = (body.len() / 100).saturating_add(8);
    let mut id_batch = EventIdBatch::new();

    for (zero_idx, (raw_line, term)) in split_lines_with_endings(body, no_cr_in_file).enumerate() {
        if let Some(le) = term {
            if let Some(ref mut endings) = mixed_endings {
                endings.push(le);
            } else if le != line_ending {
                let mut v = vec![line_ending; zero_idx];
                v.push(le);
                mixed_endings = Some(v);
            }
        }
        let line_no = zero_idx + 1;
        if let Some(next_sec) = maybe_section_header(raw_line, current.as_ref()) {
            if let Some(sec) = current.take() {
                sections.push(sec);
            }
            handle_section_header(
                &next_sec,
                &mut seen_sections,
                &mut ev_default_fmt,
                &mut ev_cols,
                &mut style_cols,
                line_no,
                &mut warnings,
            );
            current = Some(next_sec);
            continue;
        }

        if current.is_none() {
            current = Some(Section::Preamble(Vec::new()));
        }

        match current.as_mut() {
            Some(Section::Events(sec)) => {
                parse_event_line(
                    sec,
                    raw_line,
                    line_no,
                    &mut warnings,
                    &mut ev_default_fmt,
                    &mut ev_cols,
                    &mut events_reserve_budget,
                    &mut id_batch,
                    no_cr_in_file,
                );
            }
            Some(Section::Styles(sec)) => {
                parse_style_line(sec, raw_line, line_no, &mut warnings, &mut style_cols);
            }
            Some(sec) => push_section_line(sec, raw_line),
            None => {}
        }
    }

    if let Some(sec) = current {
        sections.push(sec);
    }

    if !sections.iter().any(|s| matches!(s, Section::ScriptInfo(_))) {
        warnings.push(ParseWarning {
            line: 1,
            message: "missing [Script Info] section".to_owned(),
        });
    }
    if !sections.iter().any(|s| matches!(s, Section::Events(_))) {
        warnings.push(ParseWarning {
            line: 1,
            message: "missing [Events] section".to_owned(),
        });
    }

    ParseOutcome {
        value: ScriptFile {
            has_bom,
            line_ending,
            line_endings: mixed_endings,
            trailing_newline,
            sections,
        },
        warnings,
    }
}

fn detect_line_ending(text: &str) -> LineEnding {
    let bytes = text.as_bytes();
    for (pos, &b) in bytes.iter().enumerate() {
        if b == b'\r' {
            if bytes.get(pos + 1) == Some(&b'\n') {
                return LineEnding::CrLf;
            }
            return LineEnding::Lf;
        }
        if b == b'\n' {
            return LineEnding::Lf;
        }
    }
    LineEnding::CrLf
}

#[inline]
fn find_cr_or_lf(bytes: &[u8]) -> Option<usize> {
    const CR: u64 = 0x0D0D_0D0D_0D0D_0D0D;
    const LF: u64 = 0x0A0A_0A0A_0A0A_0A0A;
    let (chunks, remainder) = bytes.as_chunks::<8>();
    let mut offset = 0usize;
    for chunk in chunks {
        let word = u64::from_ne_bytes(*chunk);
        let xr = word ^ CR;
        let xl = word ^ LF;
        let mr = xr.wrapping_sub(0x0101_0101_0101_0101) & !xr & 0x8080_8080_8080_8080;
        let ml = xl.wrapping_sub(0x0101_0101_0101_0101) & !xl & 0x8080_8080_8080_8080;
        let mask = mr | ml;
        if mask != 0 {
            #[cfg(target_endian = "little")]
            let idx = (mask.trailing_zeros() >> 3) as usize;
            #[cfg(target_endian = "big")]
            let idx = (mask.leading_zeros() >> 3) as usize;
            return Some(offset + idx);
        }
        offset += 8;
    }
    for (j, &b) in remainder.iter().enumerate() {
        if b == b'\r' || b == b'\n' {
            return Some(offset + j);
        }
    }
    None
}

fn split_lines_with_endings(
    text: &str,
    no_cr_in_file: bool,
) -> impl Iterator<Item = (&str, Option<LineEnding>)> {
    struct LineIter<'a> {
        rest: &'a str,
        no_cr: bool,
    }
    impl<'a> Iterator for LineIter<'a> {
        type Item = (&'a str, Option<LineEnding>);
        #[inline]
        fn next(&mut self) -> Option<Self::Item> {
            if self.rest.is_empty() {
                return None;
            }
            if self.no_cr {
                if let Some(pos) = self.rest.find('\n') {
                    let line = &self.rest[..pos];
                    self.rest = &self.rest[pos + 1..];
                    return Some((line, Some(LineEnding::Lf)));
                }
                let line = self.rest;
                self.rest = "";
                return Some((line, None));
            }
            let bytes = self.rest.as_bytes();
            if let Some(pos) = find_cr_or_lf(bytes) {
                let line = &self.rest[..pos];
                let (le, advance) = if bytes[pos] == b'\r' && bytes.get(pos + 1) == Some(&b'\n') {
                    (LineEnding::CrLf, pos + 2)
                } else {
                    (LineEnding::Lf, pos + 1)
                };
                self.rest = &self.rest[advance..];
                return Some((line, Some(le)));
            }
            let line = self.rest;
            self.rest = "";
            Some((line, None))
        }
    }
    LineIter {
        rest: text,
        no_cr: no_cr_in_file,
    }
}

fn start_section(raw_header: &str, trimmed: &str) -> Section {
    if trimmed.eq_ignore_ascii_case("[Script Info]") {
        Section::ScriptInfo(KeyValueSection {
            header: raw_header.to_owned(),
            entries: Vec::new(),
        })
    } else if trimmed.eq_ignore_ascii_case("[Aegisub Project Garbage]") {
        Section::AegisubGarbage(KeyValueSection {
            header: raw_header.to_owned(),
            entries: Vec::new(),
        })
    } else if trimmed.eq_ignore_ascii_case("[V4+ Styles]")
        || trimmed.eq_ignore_ascii_case("[V4 Styles]")
    {
        Section::Styles(StylesSection::new_parsed(raw_header))
    } else if trimmed.eq_ignore_ascii_case("[Events]") {
        Section::Events(EventsSection::new_parsed(raw_header))
    } else if trimmed.eq_ignore_ascii_case("[Fonts]") {
        Section::Fonts(RawSection {
            header: raw_header.to_owned(),
            lines: Vec::new(),
        })
    } else if trimmed.eq_ignore_ascii_case("[Graphics]") {
        Section::Graphics(RawSection {
            header: raw_header.to_owned(),
            lines: Vec::new(),
        })
    } else {
        Section::Unknown(RawSection {
            header: raw_header.to_owned(),
            lines: Vec::new(),
        })
    }
}

fn push_section_line(section: &mut Section, raw_line: &str) {
    match section {
        Section::Preamble(lines) => lines.push(raw_line.to_owned()),
        Section::ScriptInfo(kv) | Section::AegisubGarbage(kv) => {
            kv.entries.push(parse_kv_entry(raw_line));
        }
        Section::Fonts(raw) | Section::Graphics(raw) | Section::Unknown(raw) => {
            raw.lines.push(raw_line.to_owned());
        }
        Section::Styles(_) | Section::Events(_) => {
            unreachable!("Section::Styles/Events are dispatched directly in parse_ass_inner")
        }
    }
}

fn parse_kv_entry(raw_line: &str) -> KeyValueEntry {
    if raw_line.is_empty() {
        return KeyValueEntry::Blank;
    }
    if raw_line.starts_with(';') || raw_line.starts_with("!:") {
        return KeyValueEntry::Comment(raw_line.to_owned());
    }
    if let Some(colon_idx) = raw_line.find(':') {
        let key = &raw_line[..colon_idx];
        let after_colon = &raw_line[colon_idx + 1..];
        let ws_len = after_colon
            .bytes()
            .take_while(|&b| b == b' ' || b == b'\t')
            .count();
        let separator = &raw_line[colon_idx..=colon_idx + ws_len];
        let value = &after_colon[ws_len..];
        return KeyValueEntry::KeyValue {
            key: key.to_owned(),
            separator: separator.to_owned(),
            value: value.to_owned(),
        };
    }
    KeyValueEntry::Raw(raw_line.to_owned())
}

#[inline]
fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let b = s.as_bytes();
    let p = prefix.as_bytes();
    if b.len() >= p.len() && b[..p.len()].eq_ignore_ascii_case(p) {
        Some(&s[p.len()..])
    } else {
        None
    }
}

fn parse_format_columns(raw_line: &str) -> Option<Vec<String>> {
    let rest = strip_prefix_ignore_ascii_case(raw_line, "Format:")?;
    let cols: Vec<String> = rest.split(',').map(|c| c.trim().to_owned()).collect();
    if cols.iter().all(String::is_empty) {
        None
    } else {
        Some(cols)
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

const DEFAULT_STYLE_COLS: [StyleCol; 23] = [
    StyleCol::Name,
    StyleCol::Fontname,
    StyleCol::Fontsize,
    StyleCol::PrimaryColour,
    StyleCol::SecondaryColour,
    StyleCol::OutlineColour,
    StyleCol::BackColour,
    StyleCol::Bold,
    StyleCol::Italic,
    StyleCol::Underline,
    StyleCol::StrikeOut,
    StyleCol::ScaleX,
    StyleCol::ScaleY,
    StyleCol::Spacing,
    StyleCol::Angle,
    StyleCol::BorderStyle,
    StyleCol::Outline,
    StyleCol::Shadow,
    StyleCol::Alignment,
    StyleCol::MarginL,
    StyleCol::MarginR,
    StyleCol::MarginV,
    StyleCol::Encoding,
];

fn map_style_col(col_name: &str) -> StyleCol {
    if col_name.eq_ignore_ascii_case("name") {
        StyleCol::Name
    } else if col_name.eq_ignore_ascii_case("fontname") {
        StyleCol::Fontname
    } else if col_name.eq_ignore_ascii_case("fontsize") {
        StyleCol::Fontsize
    } else if col_name.eq_ignore_ascii_case("primarycolour") {
        StyleCol::PrimaryColour
    } else if col_name.eq_ignore_ascii_case("secondarycolour") {
        StyleCol::SecondaryColour
    } else if col_name.eq_ignore_ascii_case("outlinecolour") {
        StyleCol::OutlineColour
    } else if col_name.eq_ignore_ascii_case("backcolour") {
        StyleCol::BackColour
    } else if col_name.eq_ignore_ascii_case("bold") {
        StyleCol::Bold
    } else if col_name.eq_ignore_ascii_case("italic") {
        StyleCol::Italic
    } else if col_name.eq_ignore_ascii_case("underline") {
        StyleCol::Underline
    } else if col_name.eq_ignore_ascii_case("strikeout") {
        StyleCol::StrikeOut
    } else if col_name.eq_ignore_ascii_case("scalex") {
        StyleCol::ScaleX
    } else if col_name.eq_ignore_ascii_case("scaley") {
        StyleCol::ScaleY
    } else if col_name.eq_ignore_ascii_case("spacing") {
        StyleCol::Spacing
    } else if col_name.eq_ignore_ascii_case("angle") {
        StyleCol::Angle
    } else if col_name.eq_ignore_ascii_case("borderstyle") {
        StyleCol::BorderStyle
    } else if col_name.eq_ignore_ascii_case("outline") {
        StyleCol::Outline
    } else if col_name.eq_ignore_ascii_case("shadow") {
        StyleCol::Shadow
    } else if col_name.eq_ignore_ascii_case("alignment") {
        StyleCol::Alignment
    } else if col_name.eq_ignore_ascii_case("marginl") {
        StyleCol::MarginL
    } else if col_name.eq_ignore_ascii_case("marginr") {
        StyleCol::MarginR
    } else if col_name.eq_ignore_ascii_case("marginv") {
        StyleCol::MarginV
    } else if col_name.eq_ignore_ascii_case("encoding") {
        StyleCol::Encoding
    } else {
        StyleCol::Unknown
    }
}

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
    TextWithSuffix(usize),
    Unknown(Option<Arc<str>>),
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum CustomEventKind {
    #[default]
    Regular,
    TextWithSuffix,
    Opaque,
}

#[derive(Default)]
struct CustomEventColumns {
    cols: Vec<EventCol>,
    kind: CustomEventKind,
}

impl CustomEventColumns {
    fn reset(&mut self) {
        self.cols.clear();
        self.kind = CustomEventKind::Regular;
    }
}

#[inline]
fn map_event_col(col_name: &str, keep_extras: bool) -> EventCol {
    if col_name.eq_ignore_ascii_case("layer") {
        EventCol::Layer
    } else if col_name.eq_ignore_ascii_case("start") {
        EventCol::Start
    } else if col_name.eq_ignore_ascii_case("end") {
        EventCol::End
    } else if col_name.eq_ignore_ascii_case("style") {
        EventCol::Style
    } else if col_name.eq_ignore_ascii_case("name") || col_name.eq_ignore_ascii_case("actor") {
        EventCol::Name
    } else if col_name.eq_ignore_ascii_case("marginl") {
        EventCol::MarginL
    } else if col_name.eq_ignore_ascii_case("marginr") {
        EventCol::MarginR
    } else if col_name.eq_ignore_ascii_case("marginv") {
        EventCol::MarginV
    } else if col_name.eq_ignore_ascii_case("effect") {
        EventCol::Effect
    } else if col_name.eq_ignore_ascii_case("text") {
        EventCol::Text
    } else {
        EventCol::Unknown(keep_extras.then(|| Arc::from(col_name)))
    }
}

// Classify once per accepted Format. When it has one Text column, Text alone
// may contain commas and the mapped column retains its fixed suffix length.
fn map_custom_event_columns(
    cols: &[String],
    mapped: &mut Vec<EventCol>,
    line_no: usize,
    warnings: &mut Vec<ParseWarning>,
) -> CustomEventKind {
    let mut text_positions = cols
        .iter()
        .enumerate()
        .filter(|(_, column)| column.eq_ignore_ascii_case("text"));
    let text_index = text_positions.next().map(|(index, _)| index);
    if text_positions.next().is_some() {
        warnings.push(ParseWarning {
            line: line_no,
            message:
                "Multiple Text columns in the event format; event rows were preserved verbatim"
                    .to_owned(),
        });
        return CustomEventKind::Opaque;
    }
    let text_with_suffix = text_index.and_then(|index| {
        let trailing = cols.len() - index - 1;
        (trailing != 0).then_some((index, trailing))
    });
    mapped.extend(cols.iter().enumerate().map(|(index, name)| {
        if let Some((text, trailing)) = text_with_suffix
            && index == text
        {
            EventCol::TextWithSuffix(trailing)
        } else {
            map_event_col(name, text_index.is_some())
        }
    }));
    if mapped.is_empty() {
        CustomEventKind::Opaque
    } else if text_with_suffix.is_some() {
        CustomEventKind::TextWithSuffix
    } else {
        CustomEventKind::Regular
    }
}

fn parse_style_line(
    sec: &mut StylesSection,
    raw_line: &str,
    line_no: usize,
    warnings: &mut Vec<ParseWarning>,
    style_cols: &mut Vec<StyleCol>,
) {
    if raw_line.is_empty() {
        sec.entries.push(StyleEntry::Blank);
        return;
    }
    if raw_line.starts_with(';') {
        sec.entries.push(StyleEntry::Comment(raw_line.to_owned()));
        return;
    }
    if sec.raw_format_line.is_none()
        && let Some(cols) = parse_format_columns(raw_line)
    {
        if !sec.entries.is_empty() {
            sec.pre_format_entries = std::mem::take(&mut sec.entries);
        }
        *style_cols = cols.iter().map(|c| map_style_col(c)).collect();
        sec.format = cols;
        sec.raw_format_line = Some(raw_line.to_owned());
        return;
    }
    let Some(rest) = strip_prefix_ignore_ascii_case(raw_line, "Style:") else {
        sec.entries.push(StyleEntry::Raw(raw_line.to_owned()));
        return;
    };

    if sec.raw_format_line.is_none() {
        warnings.push(ParseWarning {
            line: line_no,
            message: "Style line appeared before Format: line; using default V4+ style columns"
                .to_owned(),
        });
    }

    let payload = rest.strip_prefix(' ').unwrap_or(rest);
    let cols: &[StyleCol] = if style_cols.is_empty() {
        &DEFAULT_STYLE_COLS
    } else {
        style_cols
    };
    let mut style = AssStyle {
        raw_line: Some(raw_line.to_owned()),
        ..AssStyle::parser_fallback()
    };

    let mut field_count = 0usize;
    for (&col, raw_val) in cols.iter().zip(payload.split(',')) {
        field_count += 1;
        let val = raw_val.trim();
        apply_style_field_col(&mut style, col, raw_val, val, line_no, warnings);
    }
    if field_count < sec.format.len() {
        warnings.push(ParseWarning {
            line: line_no,
            message: format!(
                "Style line has {} fields, expected {}",
                field_count,
                sec.format.len()
            ),
        });
    }

    sec.entries.push(StyleEntry::Style(Box::new(style)));
}

fn apply_style_field_col(
    style: &mut AssStyle,
    col: StyleCol,
    raw_val: &str,
    val: &str,
    line_no: usize,
    warnings: &mut Vec<ParseWarning>,
) {
    match col {
        StyleCol::Name => raw_val.clone_into(&mut style.name),
        StyleCol::Fontname => raw_val.clone_into(&mut style.fontname),
        StyleCol::Fontsize => {
            parse_f64_field(val, &mut style.fontsize, "Fontsize", line_no, warnings);
        }
        StyleCol::PrimaryColour => val.clone_into(&mut style.primary_colour),
        StyleCol::SecondaryColour => val.clone_into(&mut style.secondary_colour),
        StyleCol::OutlineColour => val.clone_into(&mut style.outline_colour),
        StyleCol::BackColour => val.clone_into(&mut style.back_colour),
        StyleCol::Bold => parse_i32_field(val, &mut style.bold, "Bold", line_no, warnings),
        StyleCol::Italic => parse_i32_field(val, &mut style.italic, "Italic", line_no, warnings),
        StyleCol::Underline => {
            parse_i32_field(val, &mut style.underline, "Underline", line_no, warnings);
        }
        StyleCol::StrikeOut => {
            parse_i32_field(val, &mut style.strike_out, "StrikeOut", line_no, warnings);
        }
        StyleCol::ScaleX => parse_f64_field(val, &mut style.scale_x, "ScaleX", line_no, warnings),
        StyleCol::ScaleY => parse_f64_field(val, &mut style.scale_y, "ScaleY", line_no, warnings),
        StyleCol::Spacing => {
            parse_f64_field(val, &mut style.spacing, "Spacing", line_no, warnings);
        }
        StyleCol::Angle => parse_f64_field(val, &mut style.angle, "Angle", line_no, warnings),
        StyleCol::BorderStyle => {
            parse_i32_field(
                val,
                &mut style.border_style,
                "BorderStyle",
                line_no,
                warnings,
            );
        }
        StyleCol::Outline => {
            parse_f64_field(val, &mut style.outline, "Outline", line_no, warnings);
        }
        StyleCol::Shadow => parse_f64_field(val, &mut style.shadow, "Shadow", line_no, warnings),
        StyleCol::Alignment => {
            parse_i32_field(val, &mut style.alignment, "Alignment", line_no, warnings);
        }
        StyleCol::MarginL => {
            parse_i32_field(val, &mut style.margin_l, "MarginL", line_no, warnings);
        }
        StyleCol::MarginR => {
            parse_i32_field(val, &mut style.margin_r, "MarginR", line_no, warnings);
        }
        StyleCol::MarginV => {
            parse_i32_field(val, &mut style.margin_v, "MarginV", line_no, warnings);
        }
        StyleCol::Encoding => {
            parse_i32_field(val, &mut style.encoding, "Encoding", line_no, warnings);
        }
        StyleCol::Unknown => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_event_line(
    sec: &mut EventsSection,
    raw_line: &str,
    line_no: usize,
    warnings: &mut Vec<ParseWarning>,
    default_fmt: &mut bool,
    ev_cols: &mut CustomEventColumns,
    events_reserve_budget: &mut usize,
    id_batch: &mut EventIdBatch,
    no_cr_in_file: bool,
) {
    if raw_line.is_empty() {
        sec.push_entry_parsed(EventEntry::Blank);
        return;
    }
    if raw_line.as_bytes()[0] == b';' {
        sec.push_entry_parsed(EventEntry::Comment(raw_line.to_owned()));
        return;
    }

    let (kind, rest, prefix_canonical) = if let Some(r) = raw_line.strip_prefix("Dialogue:") {
        (EventKind::Dialogue, r, true)
    } else if let Some(r) = raw_line.strip_prefix("Comment:") {
        (EventKind::Comment, r, true)
    } else if sec.raw_format_line.is_none()
        && let Some(cols) = parse_format_columns(raw_line)
    {
        if sec.entry_count() > 0 {
            sec.move_entries_to_pre_format();
        }
        *default_fmt = is_default_event_format(&cols);
        ev_cols.reset();
        if !*default_fmt {
            ev_cols.kind = map_custom_event_columns(&cols, &mut ev_cols.cols, line_no, warnings);
        }
        sec.format = cols;
        sec.raw_format_line = Some(raw_line.to_owned());
        return;
    } else if let Some(r) = strip_prefix_ignore_ascii_case(raw_line, "Dialogue:") {
        (EventKind::Dialogue, r, false)
    } else if let Some(r) = strip_prefix_ignore_ascii_case(raw_line, "Comment:") {
        (EventKind::Comment, r, false)
    } else {
        sec.push_entry_parsed(EventEntry::Raw(raw_line.to_owned()));
        return;
    };

    if *events_reserve_budget > 0
        && sec.event_count() == 0
        && ev_cols.kind != CustomEventKind::Opaque
    {
        sec.reserve_entries(*events_reserve_budget);
        *events_reserve_budget = 0;
    }

    if sec.raw_format_line.is_none() {
        warnings.push(ParseWarning {
            line: line_no,
            message: "Event line appeared before Format: line; using default event columns"
                .to_owned(),
        });
    }

    let has_canonical_space = rest.starts_with(' ');
    let payload = if has_canonical_space {
        &rest[1..]
    } else {
        rest
    };
    let is_canonical = prefix_canonical && has_canonical_space;

    if *default_fmt
        && is_canonical
        && let Some(ev) = parse_canonical_event_fast(kind, payload, id_batch, no_cr_in_file)
    {
        sec.push_event_parsed(ev);
        return;
    }

    // The canonical fast return above must not inspect the custom schema for each row.
    if ev_cols.kind == CustomEventKind::Opaque {
        sec.push_entry_parsed(EventEntry::Raw(raw_line.to_owned()));
        return;
    }

    if let Some(event) = parse_event_slow(
        sec,
        raw_line,
        kind,
        payload,
        line_no,
        warnings,
        *default_fmt,
        ev_cols,
        is_canonical,
        id_batch,
    ) {
        sec.push_event_parsed(event);
    } else {
        sec.push_entry_parsed(EventEntry::Raw(raw_line.to_owned()));
    }
}

fn custom_event_field<'a>(
    payload: &'a str,
    col: &EventCol,
    last: bool,
) -> Option<(&'a str, Option<&'a str>)> {
    if last {
        return Some((payload, None));
    }
    if let EventCol::TextWithSuffix(trailing) = col {
        // Fixed fields following Text consume exactly this many separators from
        // the right. Taking any separator inside Text would corrupt the suffix.
        let cut = payload.rmatch_indices(',').nth(trailing.checked_sub(1)?)?.0;
        return Some((&payload[..cut], Some(&payload[cut + 1..])));
    }
    Some(
        payload
            .split_once(',')
            .map_or((payload, None), |(field, rest)| (field, Some(rest))),
    )
}

#[allow(clippy::too_many_arguments)]
fn parse_event_slow(
    sec: &EventsSection,
    raw_line: &str,
    kind: EventKind,
    payload: &str,
    line_no: usize,
    warnings: &mut Vec<ParseWarning>,
    default_fmt: bool,
    ev_cols: &CustomEventColumns,
    mut is_canonical: bool,
    id_batch: &mut EventIdBatch,
) -> Option<AssEvent> {
    let col_count = sec.format.len().max(1);
    // Only the canonical fast format establishes clean CSV for all known fields here.
    let clean_flags = if has_cr(payload.as_bytes()) {
        0
    } else {
        CLEAN_TEXT_NO_CRLF | if default_fmt { CLEAN_CSV_FIELDS } else { 0 }
    };
    let mut event = AssEvent {
        stable_id: id_batch.alloc(),
        kind,
        clean_flags,
        layer: 0,
        start: AssTime::ZERO,
        end: AssTime::ZERO,
        style: SmallStr::EMPTY,
        name: SmallStr::EMPTY,
        margin_l: 0,
        margin_r: 0,
        margin_v: 0,
        effect: SmallStr::EMPTY,
        text: String::new(),
        raw_line: None,
    };

    let parsed_fields = if default_fmt {
        parse_default_event_fields(&mut event, payload, line_no, warnings, &mut is_canonical)
    } else {
        let mut count = 0usize;
        let mut extras = None;
        let mut remaining = Some(payload);
        for col in &ev_cols.cols {
            let Some((raw_val, rest)) =
                remaining.and_then(|tail| custom_event_field(tail, col, count + 1 == col_count))
            else {
                break;
            };
            remaining = rest;
            if let EventCol::Unknown(Some(header)) = col {
                extras
                    .get_or_insert_with(|| Vec::with_capacity(1))
                    .push(EventExtraField {
                        column: count,
                        header: Arc::clone(header),
                        value: SmallStr::from_str_slice(raw_val),
                    });
            }
            count += 1;
            apply_event_field_col(
                &mut event,
                col,
                raw_val,
                line_no,
                warnings,
                &mut is_canonical,
            );
        }
        if let Some(fields) = extras {
            event.set_extra_fields(fields);
        }
        count
    };

    if parsed_fields < sec.format.len() {
        if ev_cols.kind == CustomEventKind::TextWithSuffix {
            warnings.push(ParseWarning {
                line: line_no,
                message: format!(
                    "{} line has too few fields for its nonfinal Text column; preserved verbatim",
                    kind.as_str()
                ),
            });
            return None;
        }
        is_canonical = false;
        warnings.push(ParseWarning {
            line: line_no,
            message: format!(
                "{} line has {} fields, expected {}",
                kind.as_str(),
                parsed_fields,
                sec.format.len()
            ),
        });
    }

    if !is_canonical {
        event.raw_line = Some(raw_line.into());
    }
    Some(event)
}

#[inline]
fn parse_canonical_event_fast(
    kind: EventKind,
    payload: &str,
    id_batch: &mut EventIdBatch,
    no_cr_in_file: bool,
) -> Option<AssEvent> {
    let bytes = payload.as_bytes();
    if bytes.len() < 24
        || !bytes[0].is_ascii_digit()
        || bytes[1] != b','
        || bytes[12] != b','
        || bytes[23] != b','
    {
        return None;
    }
    let (start, start_canon) = AssTime::parse_ass_10_bytes(&bytes[2..12])?;
    let (end, end_canon) = AssTime::parse_ass_10_bytes(&bytes[13..23])?;
    if !start_canon || !end_canon {
        return None;
    }
    let rest = &payload[24..];
    let base_flags = if no_cr_in_file || !has_cr(rest.as_bytes()) {
        CLEAN_TEXT_NO_CRLF | CLEAN_CSV_FIELDS
    } else {
        0
    };
    let (f_style, rest) = rest.split_once(',')?;
    let (f_name, rest) = rest.split_once(',')?;
    let f_text = rest.strip_prefix("0,0,0,,")?;
    let clean_flags = base_flags | extradata_prefix_flag(f_text);

    Some(AssEvent {
        stable_id: id_batch.alloc(),
        kind,
        clean_flags,
        layer: i32::from(bytes[0] - b'0'),
        start,
        end,
        style: SmallStr::from_str_slice(f_style),
        name: SmallStr::from_str_slice(f_name),
        margin_l: 0,
        margin_r: 0,
        margin_v: 0,
        effect: SmallStr::EMPTY,
        text: f_text.to_owned(),
        raw_line: None,
    })
}

#[inline]
fn split_default_10_fields(payload: &str) -> Option<[&str; 10]> {
    let (f0, r) = payload.split_once(',')?;
    let (f1, r) = r.split_once(',')?;
    let (f2, r) = r.split_once(',')?;
    let (f3, r) = r.split_once(',')?;
    let (f4, r) = r.split_once(',')?;
    if let Some(f9) = r.strip_prefix("0,0,0,,") {
        return Some([f0, f1, f2, f3, f4, "0", "0", "0", "", f9]);
    }
    let (f5, r) = r.split_once(',')?;
    let (f6, r) = r.split_once(',')?;
    let (f7, r) = r.split_once(',')?;
    let (f8, f9) = r.split_once(',')?;
    Some([f0, f1, f2, f3, f4, f5, f6, f7, f8, f9])
}

#[inline]
fn parse_default_event_fields(
    event: &mut AssEvent,
    payload: &str,
    line_no: usize,
    warnings: &mut Vec<ParseWarning>,
    is_canonical: &mut bool,
) -> usize {
    let Some(f) = split_default_10_fields(payload) else {
        return parse_default_event_fields_partial(event, payload, line_no, warnings, is_canonical);
    };
    parse_event_int(
        f[0],
        &mut event.layer,
        "Layer",
        line_no,
        warnings,
        is_canonical,
    );
    parse_event_time(
        f[1],
        &mut event.start,
        "Start",
        line_no,
        warnings,
        is_canonical,
    );
    parse_event_time(f[2], &mut event.end, "End", line_no, warnings, is_canonical);
    event.style = SmallStr::from_str_slice(f[3]);
    event.name = SmallStr::from_str_slice(f[4]);
    parse_event_int(
        f[5],
        &mut event.margin_l,
        "MarginL",
        line_no,
        warnings,
        is_canonical,
    );
    parse_event_int(
        f[6],
        &mut event.margin_r,
        "MarginR",
        line_no,
        warnings,
        is_canonical,
    );
    parse_event_int(
        f[7],
        &mut event.margin_v,
        "MarginV",
        line_no,
        warnings,
        is_canonical,
    );
    event.effect = SmallStr::from_str_slice(f[8]);
    f[9].clone_into(&mut event.text);
    event.clean_flags |= extradata_prefix_flag(f[9]);
    10
}

fn parse_default_event_fields_partial(
    event: &mut AssEvent,
    payload: &str,
    line_no: usize,
    warnings: &mut Vec<ParseWarning>,
    is_canonical: &mut bool,
) -> usize {
    let mut parsed_fields = 0usize;
    let mut it = payload.splitn(10, ',');
    if let Some(raw_val) = it.next() {
        parsed_fields += 1;
        parse_event_int(
            raw_val,
            &mut event.layer,
            "Layer",
            line_no,
            warnings,
            is_canonical,
        );
    }
    if let Some(raw_val) = it.next() {
        parsed_fields += 1;
        parse_event_time(
            raw_val,
            &mut event.start,
            "Start",
            line_no,
            warnings,
            is_canonical,
        );
    }
    if let Some(raw_val) = it.next() {
        parsed_fields += 1;
        parse_event_time(
            raw_val,
            &mut event.end,
            "End",
            line_no,
            warnings,
            is_canonical,
        );
    }
    if let Some(raw_val) = it.next() {
        parsed_fields += 1;
        event.style = SmallStr::from_str_slice(raw_val);
    }
    if let Some(raw_val) = it.next() {
        parsed_fields += 1;
        event.name = SmallStr::from_str_slice(raw_val);
    }
    if let Some(raw_val) = it.next() {
        parsed_fields += 1;
        parse_event_int(
            raw_val,
            &mut event.margin_l,
            "MarginL",
            line_no,
            warnings,
            is_canonical,
        );
    }
    if let Some(raw_val) = it.next() {
        parsed_fields += 1;
        parse_event_int(
            raw_val,
            &mut event.margin_r,
            "MarginR",
            line_no,
            warnings,
            is_canonical,
        );
    }
    if let Some(raw_val) = it.next() {
        parsed_fields += 1;
        parse_event_int(
            raw_val,
            &mut event.margin_v,
            "MarginV",
            line_no,
            warnings,
            is_canonical,
        );
    }
    if let Some(raw_val) = it.next() {
        parsed_fields += 1;
        event.effect = SmallStr::from_str_slice(raw_val);
    }
    if let Some(raw_val) = it.next() {
        parsed_fields += 1;
        raw_val.clone_into(&mut event.text);
        event.clean_flags |= extradata_prefix_flag(raw_val);
    }
    parsed_fields
}

fn apply_event_field_col(
    event: &mut AssEvent,
    col: &EventCol,
    raw_val: &str,
    line_no: usize,
    warnings: &mut Vec<ParseWarning>,
    is_canonical: &mut bool,
) {
    match col {
        EventCol::Layer => {
            if let Ok(v) = raw_val.parse::<i32>() {
                event.layer = v;
                if !is_canonical_int(raw_val, v) {
                    *is_canonical = false;
                }
            } else if let Ok(v) = raw_val.trim().parse::<i32>() {
                event.layer = v;
                *is_canonical = false;
            } else {
                *is_canonical = false;
                warnings.push(ParseWarning {
                    line: line_no,
                    message: format!("invalid Layer `{raw_val}`; defaulting to 0"),
                });
            }
        }
        EventCol::Start => {
            parse_event_time(
                raw_val,
                &mut event.start,
                "Start",
                line_no,
                warnings,
                is_canonical,
            );
        }
        EventCol::End => {
            parse_event_time(
                raw_val,
                &mut event.end,
                "End",
                line_no,
                warnings,
                is_canonical,
            );
        }
        EventCol::Style => event.style = SmallStr::from_str_slice(raw_val),
        EventCol::Name => event.name = SmallStr::from_str_slice(raw_val),
        EventCol::MarginL => {
            parse_event_int(
                raw_val,
                &mut event.margin_l,
                "MarginL",
                line_no,
                warnings,
                is_canonical,
            );
        }
        EventCol::MarginR => {
            parse_event_int(
                raw_val,
                &mut event.margin_r,
                "MarginR",
                line_no,
                warnings,
                is_canonical,
            );
        }
        EventCol::MarginV => {
            parse_event_int(
                raw_val,
                &mut event.margin_v,
                "MarginV",
                line_no,
                warnings,
                is_canonical,
            );
        }
        EventCol::Effect => event.effect = SmallStr::from_str_slice(raw_val),
        EventCol::Text | EventCol::TextWithSuffix(_) => {
            raw_val.clone_into(&mut event.text);
            event.clean_flags =
                (event.clean_flags & !HAS_EXTRADATA_PREFIX) | extradata_prefix_flag(raw_val);
        }
        EventCol::Unknown(_) => {
            *is_canonical = false;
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
fn parse_event_time(
    raw_val: &str,
    dest: &mut AssTime,
    field: &str,
    line_no: usize,
    warnings: &mut Vec<ParseWarning>,
    is_canonical: &mut bool,
) {
    if let Some((t, canonical)) = AssTime::parse_ass_canonical(raw_val) {
        *dest = t;
        if !canonical {
            *is_canonical = false;
        }
    } else {
        *is_canonical = false;
        warnings.push(ParseWarning {
            line: line_no,
            message: format!("invalid {field} timestamp `{raw_val}`; defaulting to 0:00:00.00"),
        });
    }
}

#[inline]
fn parse_event_int(
    raw_val: &str,
    dest: &mut i32,
    field: &str,
    line_no: usize,
    warnings: &mut Vec<ParseWarning>,
    is_canonical: &mut bool,
) {
    let b = raw_val.as_bytes();
    if b.len() == 1 && b[0].is_ascii_digit() {
        *dest = i32::from(b[0] - b'0');
        return;
    }
    if let Ok(v) = raw_val.parse::<i32>() {
        *dest = v;
        if !is_canonical_int(raw_val, v) {
            *is_canonical = false;
        }
    } else if let Ok(v) = raw_val.trim().parse::<i32>() {
        *dest = v;
        *is_canonical = false;
    } else {
        *is_canonical = false;
        warnings.push(ParseWarning {
            line: line_no,
            message: format!("invalid {field} `{raw_val}`; defaulting to 0"),
        });
    }
}

fn is_canonical_int(raw: &str, value: i32) -> bool {
    let bytes = raw.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    if value == 0 {
        return bytes == b"0";
    }
    let digits = if value < 0 {
        if bytes[0] != b'-' {
            return false;
        }
        &bytes[1..]
    } else {
        bytes
    };
    !digits.is_empty() && digits[0] != b'0' && digits.iter().all(u8::is_ascii_digit)
}

fn parse_i32_field(
    val: &str,
    dest: &mut i32,
    name: &str,
    line_no: usize,
    warnings: &mut Vec<ParseWarning>,
) {
    match val.parse::<i32>() {
        Ok(v) => *dest = v,
        Err(_) => warnings.push(ParseWarning {
            line: line_no,
            message: format!("invalid integer for style `{name}`: `{val}`"),
        }),
    }
}

fn parse_f64_field(
    val: &str,
    dest: &mut f64,
    name: &str,
    line_no: usize,
    warnings: &mut Vec<ParseWarning>,
) {
    match val.parse::<f64>() {
        Ok(v) if v.is_finite() => *dest = v,
        _ => warnings.push(ParseWarning {
            line: line_no,
            message: format!("invalid number for style `{name}`: `{val}`"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    #[test]
    fn custom_actor_and_reordered_format_columns_parse_correctly_at_scale() {
        let mut raw = String::with_capacity(2_200_000);
        raw.push_str(
            "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Fontsize, Name, Fontname, Encoding\nStyle: 42,AltStyle,Consolas,128\n\n[Events]\nFormat: Layer, Start, End, Style, Actor, MarginL, MarginR, MarginV, Effect, Text\n",
        );
        for i in 0..20_000u32 {
            let start = AssTime::from_cs(i * 10);
            let end = start.saturating_add_cs(8);
            let _ = writeln!(
                raw,
                "Dialogue: 2,{start},{end},AltStyle,Alice,1,2,3,fx,Line #{i}"
            );
        }
        let outcome = parse_ass(&raw);
        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
        let style = outcome.value.styles().next().expect("style parsed");
        assert_eq!(style.name(), "AltStyle");
        assert_eq!(style.fontname(), "Consolas");
        assert!((style.fontsize - 42.0).abs() < f64::EPSILON);
        assert_eq!(style.encoding, 128);
        assert_eq!(outcome.value.events().count(), 20_000);
        let ev0 = outcome.value.events().next().expect("ev0");
        assert_eq!(ev0.layer, 2);
        assert_eq!(ev0.style(), "AltStyle");
        assert_eq!(ev0.name(), "Alice");
        assert_eq!(ev0.effect(), "fx");
        assert_eq!(ev0.text(), "Line #0");
    }

    #[test]
    fn parses_legacy_mac_cr_only_line_endings_into_sections_and_events() {
        let cr_script = "[Script Info]\rScriptType: v4.00+\r\r[V4+ Styles]\rFormat: Name, Fontname, Fontsize\rStyle: Default,Arial,20\r\r[Events]\rFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\rDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line 1\rDialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Line 2\r";
        let outcome = parse_ass(cr_script);
        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
        assert_eq!(outcome.value.line_ending, LineEnding::Lf);
        assert!(outcome.value.trailing_newline);
        assert_eq!(outcome.value.styles().count(), 1);
        let texts: Vec<_> = outcome.value.events().map(AssEvent::text).collect();
        assert_eq!(texts, vec!["Line 1", "Line 2"]);
    }

    #[test]
    fn opus_24_parses_mac_cr_file_even_with_trailing_or_mixed_lf_and_crlf() {
        // Classic Mac `\r` script with a single trailing `\n` must still split every `\r` line
        // rather than collapsing everything before `\n` into [Script Info].
        let mac_plus_lf = "[Script Info]\rScriptType: v4.00+\r\r[V4+ Styles]\rFormat: Name, Fontname, Fontsize\rStyle: Default,Arial,24\r\r[Events]\rFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\rDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line A\rDialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Line B\n";
        let out1 = parse_ass(mac_plus_lf);
        assert!(out1.warnings.is_empty(), "{:?}", out1.warnings);
        assert_eq!(out1.value.styles().count(), 1);
        let texts1: Vec<_> = out1.value.events().map(AssEvent::text).collect();
        assert_eq!(texts1, vec!["Line A", "Line B"]);

        // CRLF file with embedded bare `\r` lines before a later `\r\n` must split cleanly.
        let crlf_with_cr = "[Script Info]\r\nScriptType: v4.00+\r\n\r\n[Events]\r\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,First\rDialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Second\r\n";
        let out2 = parse_ass(crlf_with_cr);
        assert_eq!(
            out2.value.events().map(AssEvent::text).collect::<Vec<_>>(),
            vec!["First", "Second"]
        );
    }
}
