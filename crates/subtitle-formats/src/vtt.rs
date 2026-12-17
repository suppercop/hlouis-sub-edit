//! `WebVTT` (`.vtt`) parser and serializer.
//!
//! Converts `WebVTT` cues to ASS [`ScriptFile`] with default `[V4+ Styles]` and `PlayResX/Y`,
//! reusing `mkv_import::srt_text_to_ass_into` for inline HTML tag conversion.

use ass_core::{
    AssEvent, AssTime, RawOverrideItem, RawSection, ScriptFile, Section, decode_bytes_cow,
    scan_override_block,
};
use mkv_import::srt_text_to_ass_into;
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;

/// Parses a `WebVTT` timestamp (`HH:MM:SS.mmm` or `MM:SS.mmm`) into [`AssTime`].
///
/// Strict, checked, and zero-allocation: rejects extra `:` components, trailing junk after
/// fractional digits, invalid minutes/seconds (`>= 60`), and overflowing hour counts.
fn parse_vtt_time(raw: &str) -> Option<AssTime> {
    let s = raw.trim();
    let (hms, frac) = s.split_once('.').or_else(|| s.split_once(','))?;
    if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }

    let mut parts = hms.split(':');
    let first_s = parts.next()?;
    let second_s = parts.next()?;
    if first_s.is_empty()
        || second_s.is_empty()
        || !first_s.bytes().all(|b| b.is_ascii_digit())
        || !second_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let first = first_s.parse::<u64>().ok()?;
    let second = second_s.parse::<u64>().ok()?;
    let (h, m, sec) = if let Some(third_s) = parts.next() {
        if parts.next().is_some()
            || third_s.is_empty()
            || !third_s.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let third = third_s.parse::<u64>().ok()?;
        (first, second, third)
    } else {
        (0, first, second)
    };
    if m >= 60 || sec >= 60 {
        return None;
    }

    let ms: u64 = match frac.len() {
        1 => frac.parse::<u64>().ok()? * 100,
        2 => frac.parse::<u64>().ok()? * 10,
        _ => frac[..3].parse::<u64>().ok()?,
    };
    let total_sec = h.checked_mul(3600)?.checked_add(m * 60)?.checked_add(sec)?;
    let total_ms = total_sec.checked_mul(1000)?.checked_add(ms)?;
    Some(AssTime::from_ms_rounded(total_ms))
}

const VTT_META_SECTION: &str = "[WebVTT Metadata]";

fn is_vtt_header_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed == "WEBVTT" || trimmed.starts_with("WEBVTT ") || trimmed.starts_with("WEBVTT\t")
}

fn is_vtt_timing_line(line: &str) -> bool {
    let Some((lhs, rhs_full)) = line.trim().split_once("-->") else {
        return false;
    };
    let rhs = rhs_full.split_whitespace().next().unwrap_or("");
    parse_vtt_time(lhs).is_some() && parse_vtt_time(rhs).is_some()
}

fn is_vtt_note_line(trimmed: &str) -> bool {
    trimmed == "NOTE" || trimmed.starts_with("NOTE ") || trimmed.starts_with("NOTE\t")
}

/// Returns `true` when `trimmed` starts a `WebVTT` non-cue block (`NOTE`, `STYLE`, or `REGION`),
/// without falsely matching cue identifiers that merely begin with those letters (e.g. `NOTE1`,
/// `STYLE_OP`, `REGION_2`).
fn is_vtt_non_cue_block(trimmed: &str, next_line: Option<&str>) -> bool {
    if is_vtt_note_line(trimmed) {
        return true;
    }
    if (trimmed == "STYLE" || trimmed == "REGION") && !next_line.is_some_and(is_vtt_timing_line) {
        return true;
    }
    false
}

fn escape_vtt_meta_field(s: &str, out: &mut String) {
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(ch),
        }
    }
}

fn unescape_vtt_meta_field(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('\\') | None => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

#[derive(Default)]
struct VttMetadataBuilder {
    header_line: Option<String>,
    header_meta: Vec<String>,
    pre_blocks: Vec<String>,
    pending_notes: Vec<String>,
    notes: Vec<(Option<u64>, String)>,
    cues: Vec<(u64, String, String)>,
    seen_any_cue: bool,
}

impl VttMetadataBuilder {
    fn has_any(&self) -> bool {
        self.header_line.is_some()
            || !self.header_meta.is_empty()
            || !self.pre_blocks.is_empty()
            || !self.pending_notes.is_empty()
            || !self.notes.is_empty()
            || !self.cues.is_empty()
    }

    fn push_non_cue_block(&mut self, is_note: bool, block: String) {
        if is_note && self.seen_any_cue {
            self.pending_notes.push(block);
        } else {
            self.pre_blocks.push(block);
        }
    }

    fn bind_cue(&mut self, stable_id: u64, cue_id: &str, cue_settings: &str) {
        self.seen_any_cue = true;
        for note in self.pending_notes.drain(..) {
            self.notes.push((Some(stable_id), note));
        }
        if !cue_id.is_empty() || !cue_settings.is_empty() {
            self.cues
                .push((stable_id, cue_id.to_owned(), cue_settings.to_owned()));
        }
    }

    fn into_section(mut self) -> Section {
        for note in self.pending_notes.drain(..) {
            self.notes.push((None, note));
        }
        let mut lines = Vec::new();
        if let Some(hdr) = &self.header_line {
            let mut line = String::from("H\t");
            escape_vtt_meta_field(hdr, &mut line);
            lines.push(line);
        }
        for hm in &self.header_meta {
            let mut line = String::from("HM\t");
            escape_vtt_meta_field(hm, &mut line);
            lines.push(line);
        }
        for block in &self.pre_blocks {
            let mut line = String::from("PRE\t");
            escape_vtt_meta_field(block, &mut line);
            lines.push(line);
        }
        for (anchor, note) in &self.notes {
            let mut line = match anchor {
                Some(id) => format!("NOTE\t{id}\t"),
                None => String::from("NOTE\tEND\t"),
            };
            escape_vtt_meta_field(note, &mut line);
            lines.push(line);
        }
        for (id, cue_id, settings) in &self.cues {
            let mut line = format!("CUE\t{id}\t");
            escape_vtt_meta_field(cue_id, &mut line);
            line.push('\t');
            escape_vtt_meta_field(settings, &mut line);
            lines.push(line);
        }
        Section::Unknown(RawSection {
            header: VTT_META_SECTION.to_owned(),
            lines,
        })
    }
}

struct ParsedVttMetadata {
    header_line: Option<String>,
    header_meta: Vec<String>,
    pre_blocks: Vec<String>,
    notes_by_cue: HashMap<u64, Vec<String>>,
    trailing_notes: Vec<String>,
    cues: HashMap<u64, (String, String)>,
}

fn parse_vtt_meta_cue_line(rest: &str) -> Option<(u64, String, String)> {
    let (id_str, pair) = rest.split_once('\t')?;
    let Ok(id) = id_str.parse::<u64>() else {
        return None;
    };
    let (cue_id, settings) = pair.split_once('\t')?;
    Some((
        id,
        unescape_vtt_meta_field(cue_id),
        unescape_vtt_meta_field(settings),
    ))
}

fn extract_vtt_metadata(script: &ScriptFile) -> Option<ParsedVttMetadata> {
    let raw = script.sections.iter().rev().find_map(|s| match s {
        Section::Unknown(r) if r.header.trim() == VTT_META_SECTION => Some(r),
        _ => None,
    })?;
    let mut meta = ParsedVttMetadata {
        header_line: None,
        header_meta: Vec::new(),
        pre_blocks: Vec::new(),
        notes_by_cue: HashMap::new(),
        trailing_notes: Vec::new(),
        cues: HashMap::new(),
    };
    for line in &raw.lines {
        if let Some(rest) = line.strip_prefix("H\t") {
            meta.header_line = Some(unescape_vtt_meta_field(rest));
        } else if let Some(rest) = line.strip_prefix("HM\t") {
            meta.header_meta.push(unescape_vtt_meta_field(rest));
        } else if let Some(rest) = line.strip_prefix("PRE\t") {
            meta.pre_blocks.push(unescape_vtt_meta_field(rest));
        } else if let Some((anchor, body)) =
            line.strip_prefix("NOTE\t").and_then(|r| r.split_once('\t'))
        {
            let note = unescape_vtt_meta_field(body);
            if anchor == "END" {
                meta.trailing_notes.push(note);
            } else if let Ok(id) = anchor.parse::<u64>() {
                meta.notes_by_cue.entry(id).or_default().push(note);
            }
        } else if let Some((id, cue_id, settings)) =
            line.strip_prefix("CUE\t").and_then(parse_vtt_meta_cue_line)
        {
            meta.cues.insert(id, (cue_id, settings));
        }
    }
    Some(meta)
}

fn collect_vtt_block(lines: &[&str], i: &mut usize) -> String {
    let start_idx = *i;
    *i += 1;
    while *i < lines.len() && !lines[*i].trim().is_empty() {
        *i += 1;
    }
    let mut block = String::new();
    for line in &lines[start_idx..*i] {
        if !block.is_empty() {
            block.push('\n');
        }
        block.push_str(line.trim_end());
    }
    block
}

fn parse_vtt_header(
    lines: &[&str],
    i: &mut usize,
    meta: &mut VttMetadataBuilder,
    warnings: &mut Vec<String>,
) {
    while *i < lines.len() && lines[*i].trim().is_empty() {
        *i += 1;
    }
    if *i < lines.len() && is_vtt_header_line(lines[*i]) {
        let hdr = lines[*i].trim_start().trim_end();
        if hdr != "WEBVTT" {
            meta.header_line = Some(hdr.to_owned());
        }
        *i += 1;
        while *i < lines.len() && !lines[*i].trim().is_empty() {
            if is_vtt_timing_line(lines[*i]) {
                warnings.push("WebVTT header is missing blank line before first cue".to_owned());
                break;
            }
            meta.header_meta.push(lines[*i].trim_end().to_owned());
            *i += 1;
        }
    } else if *i < lines.len() {
        warnings.push("WebVTT file is missing the WEBVTT header".to_owned());
    }
}

fn parse_vtt_timing_fields<'a>(
    timing_line: &'a str,
    lines: &[&str],
    i: &mut usize,
    warnings: &mut Vec<String>,
) -> Option<(AssTime, AssTime, &'a str)> {
    let Some((lhs, rhs_full)) = timing_line.split_once("-->") else {
        warnings.push(format!("line {}: malformed WebVTT timing line", *i + 1));
        *i += 1;
        while *i < lines.len() && !lines[*i].trim().is_empty() {
            *i += 1;
        }
        return None;
    };
    let rhs_trimmed = rhs_full.trim_start();
    let (rhs, cue_settings) = match rhs_trimmed.find(char::is_whitespace) {
        Some(pos) => (&rhs_trimmed[..pos], rhs_trimmed[pos..].trim()),
        None => (rhs_trimmed, ""),
    };
    let (Some(start), Some(end)) = (parse_vtt_time(lhs), parse_vtt_time(rhs)) else {
        warnings.push(format!("line {}: invalid WebVTT timestamp", *i + 1));
        *i += 1;
        while *i < lines.len() && !lines[*i].trim().is_empty() {
            *i += 1;
        }
        return None;
    };
    Some((start, end, cue_settings))
}

/// Parses a `WebVTT` document from UTF-8 text into a [`ScriptFile`] with default styles and
/// non-fatal parse warnings.
#[must_use]
pub fn parse_vtt(input: &str) -> (ScriptFile, Vec<String>) {
    parse_vtt_known_cr(input, None)
}

pub(crate) fn parse_vtt_known_cr(
    input: &str,
    known_has_cr: Option<bool>,
) -> (ScriptFile, Vec<String>) {
    let mut script = ScriptFile::new_default();
    let mut warnings = Vec::new();
    let (has_bom, line_ending, text) =
        crate::strip_bom_and_detect_line_ending_known_cr(input, known_has_cr);
    let has_cr = known_has_cr.unwrap_or_else(|| text.contains('\r'));
    script.has_bom = has_bom;
    script.line_ending = line_ending;
    let lines: Vec<&str> = crate::split_lines_any_known_cr(text, has_cr).collect();
    let mut i = 0usize;
    let mut meta = VttMetadataBuilder::default();
    parse_vtt_header(&lines, &mut i, &mut meta, &mut warnings);

    let mut ass_buf = String::with_capacity(128);
    let mut raw_cue = String::with_capacity(128);
    let sec = script.ensure_events_section_mut();

    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        let next_line = lines.get(i + 1).copied();
        if is_vtt_non_cue_block(trimmed, next_line) {
            let block = collect_vtt_block(&lines, &mut i);
            meta.push_non_cue_block(is_vtt_note_line(trimmed), block);
            continue;
        }

        let (cue_id, timing_line) = if trimmed.contains("-->") {
            ("", trimmed)
        } else if next_line.is_some_and(|n| n.contains("-->")) {
            i += 1;
            (trimmed, lines[i].trim())
        } else {
            i += 1;
            continue;
        };

        let Some((start, end, cue_settings)) =
            parse_vtt_timing_fields(timing_line, &lines, &mut i, &mut warnings)
        else {
            continue;
        };

        i += 1;
        raw_cue.clear();
        while i < lines.len() && !lines[i].trim().is_empty() {
            if matches!(
                lines[i].as_bytes().first(),
                Some(b'0'..=b'9' | b' ' | b'\t')
            ) && is_vtt_timing_line(lines[i])
            {
                break;
            }
            if !raw_cue.is_empty() {
                raw_cue.push('\n');
            }
            raw_cue.push_str(lines[i]);
            i += 1;
        }

        ass_buf.clear();
        srt_text_to_ass_into(&raw_cue, &mut ass_buf);
        if end < start {
            warnings.push("WebVTT cue ends earlier than start, clamped".to_owned());
        }
        let ev = AssEvent::dialogue(start, end.max(start), ass_buf.clone());
        let stable_id = ev.stable_id();
        sec.push_event(ev);
        if !cue_id.is_empty() || !cue_settings.is_empty() || !meta.pending_notes.is_empty() {
            meta.bind_cue(stable_id, cue_id, cue_settings);
        } else {
            meta.seen_any_cue = true;
        }
    }

    if meta.has_any() {
        script.sections.push(meta.into_section());
    }

    if script.events_section().is_none_or(|e| e.event_count() == 0) {
        warnings.push("WebVTT file contains 0 subtitle cues".to_owned());
    }

    (script, warnings)
}

/// Decodes `WebVTT` bytes as UTF-8 (honoring explicit Unicode BOMs when present).
pub(crate) fn decode_vtt_bytes(bytes: &[u8]) -> (Cow<'_, str>, &'static str, bool, Option<String>) {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        if let Ok(s) = std::str::from_utf8(rest) {
            return (Cow::Borrowed(s), "UTF-8", true, None);
        }
        let (cow, had_errors) = encoding_rs::UTF_8.decode_without_bom_handling(rest);
        return (
            cow,
            "UTF-8",
            true,
            crate::replacement_warning("UTF-8", had_errors),
        );
    }
    if bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF])
        || bytes.starts_with(&[0xFF, 0xFE, 0x00, 0x00])
        || bytes.starts_with(&[0xFF, 0xFE])
        || bytes.starts_with(&[0xFE, 0xFF])
    {
        let (cow, enc) = decode_bytes_cow(bytes);
        return (
            cow,
            enc.name,
            enc.has_bom,
            crate::replacement_warning(enc.name, enc.had_errors),
        );
    }
    if let Some((cow, enc)) = ass_core::charset::decode_bomless_wide(bytes) {
        return (
            cow,
            enc.name,
            enc.has_bom,
            crate::replacement_warning(enc.name, enc.had_errors),
        );
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return (Cow::Borrowed(s), "UTF-8", false, None);
    }
    let (cow, had_errors) = encoding_rs::UTF_8.decode_without_bom_handling(bytes);
    (
        cow,
        "UTF-8",
        false,
        crate::replacement_warning("UTF-8", had_errors),
    )
}

/// Decodes bytes as `WebVTT` UTF-8 (with BOM handling) and parses `WebVTT`.
#[must_use]
pub fn parse_vtt_bytes(bytes: &[u8]) -> (ScriptFile, Vec<String>) {
    let (decoded, _enc_name, has_bom, enc_warning) = decode_vtt_bytes(bytes);
    let (mut script, mut warnings) = parse_vtt(&decoded);
    script.has_bom = has_bom;
    if let Some(w) = enc_warning {
        warnings.push(w);
    }
    (script, warnings)
}

fn format_vtt_time(t: AssTime, out: &mut String) {
    let total_ms = t.as_ms();
    let h = total_ms / 3_600_000;
    let m = (total_ms / 60_000) % 60;
    let s = (total_ms / 1_000) % 60;
    let ms = total_ms % 1_000;
    let _ = write!(out, "{h:02}:{m:02}:{s:02}.{ms:03}");
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VttTag {
    Bold,
    Italic,
    Underline,
}

impl VttTag {
    const fn bit(self) -> u8 {
        match self {
            Self::Bold => 1 << 0,
            Self::Italic => 1 << 1,
            Self::Underline => 1 << 2,
        }
    }

    const fn open(self) -> &'static str {
        match self {
            Self::Bold => "<b>",
            Self::Italic => "<i>",
            Self::Underline => "<u>",
        }
    }

    const fn close(self) -> &'static str {
        match self {
            Self::Bold => "</b>",
            Self::Italic => "</i>",
            Self::Underline => "</u>",
        }
    }
}

#[derive(Default)]
struct VttCueWriter {
    emitted_any_line: bool,
    cur_line_has_content: bool,
    pending_newline: bool,
    pending_ws: String,
    open_stack: [Option<VttTag>; 3],
    open_len: usize,
    want_mask: u8,
}

impl VttCueWriter {
    fn is_open(&self, tag: VttTag) -> bool {
        self.open_stack[..self.open_len].contains(&Some(tag))
    }

    const fn want(&self, tag: VttTag) -> bool {
        (self.want_mask & tag.bit()) != 0
    }

    const fn set_want(&mut self, tag: VttTag, on: bool) {
        if on {
            self.want_mask |= tag.bit();
        } else {
            self.want_mask &= !tag.bit();
        }
    }

    fn close_unwanted(&mut self, out: &mut String) {
        let mut idx = self.open_len;
        while idx > 0 {
            idx -= 1;
            let Some(tag) = self.open_stack[idx] else {
                continue;
            };
            if !self.want(tag) {
                for j in (idx..self.open_len).rev() {
                    if let Some(t) = self.open_stack[j] {
                        out.push_str(t.close());
                    }
                }
                let prev_len = self.open_len;
                self.open_len = idx;
                for j in (idx + 1)..prev_len {
                    if let Some(t) = self.open_stack[j]
                        && self.want(t)
                        && self.open_len < self.open_stack.len()
                    {
                        out.push_str(t.open());
                        self.open_stack[self.open_len] = Some(t);
                        self.open_len += 1;
                    }
                }
            }
        }
    }

    fn open_wanted(&mut self, out: &mut String) {
        for tag in [VttTag::Bold, VttTag::Italic, VttTag::Underline] {
            if self.want(tag) && !self.is_open(tag) && self.open_len < self.open_stack.len() {
                out.push_str(tag.open());
                self.open_stack[self.open_len] = Some(tag);
                self.open_len += 1;
            }
        }
    }

    fn push_break(&mut self) {
        if self.cur_line_has_content {
            self.emitted_any_line = true;
            self.pending_newline = true;
        }
        self.pending_ws.clear();
        self.cur_line_has_content = false;
    }

    fn flush_line_prefix_and_open(&mut self, out: &mut String) {
        if self.pending_newline && !self.cur_line_has_content {
            if self.emitted_any_line {
                out.push('\n');
            }
            self.pending_newline = false;
        }
        if !self.pending_ws.is_empty() {
            out.push_str(&self.pending_ws);
            self.pending_ws.clear();
        }
        self.close_unwanted(out);
        self.open_wanted(out);
        self.cur_line_has_content = true;
    }

    fn push_plain_segment(&mut self, seg: &str, out: &mut String) {
        let mut cursor = 0usize;
        while cursor < seg.len() {
            let chunk = &seg[cursor..];
            let next_break = chunk
                .as_bytes()
                .iter()
                .position(|&b| b == b'\r' || b == b'\n');
            let line = match next_break {
                Some(rel) => &chunk[..rel],
                None => chunk,
            };
            self.push_single_line_text(line, out);
            let Some(rel) = next_break else {
                break;
            };
            let br_idx = cursor + rel;
            let bytes = seg.as_bytes();
            let step = if bytes[br_idx] == b'\r' && bytes.get(br_idx + 1) == Some(&b'\n') {
                2
            } else {
                1
            };
            self.push_break();
            cursor = br_idx + step;
        }
    }

    fn push_single_line_text(&mut self, s: &str, out: &mut String) {
        if s.is_empty() {
            return;
        }
        if self.cur_line_has_content {
            self.close_unwanted(out);
            self.open_wanted(out);
            push_vtt_escaped(s, out);
        } else {
            let trimmed_start = s.trim_start();
            let ws_len = s.len() - trimmed_start.len();
            if trimmed_start.is_empty() {
                self.pending_ws.push_str(s);
                return;
            }
            if ws_len > 0 {
                self.pending_ws.push_str(&s[..ws_len]);
            }
            self.flush_line_prefix_and_open(out);
            push_vtt_escaped(trimmed_start, out);
        }
    }

    fn close_all(&mut self, out: &mut String) {
        self.want_mask = 0;
        while self.open_len > 0 {
            self.open_len -= 1;
            if let Some(t) = self.open_stack[self.open_len] {
                out.push_str(t.close());
            }
        }
    }
}

#[inline]
fn push_vtt_escaped(s: &str, out: &mut String) {
    let bytes = s.as_bytes();
    let mut last = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let esc = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            _ => continue,
        };
        out.push_str(&s[last..i]);
        out.push_str(esc);
        last = i + 1;
    }
    out.push_str(&s[last..]);
}

#[inline]
const fn has_zero_byte_u64(x: u64) -> u64 {
    x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080
}

#[inline]
fn has_vtt_special_bytes(bytes: &[u8]) -> bool {
    const LO: u64 = 0x0101_0101_0101_0101;
    let (chunks, rem) = bytes.as_chunks::<8>();
    for &chunk in chunks {
        let w = u64::from_ne_bytes(chunk);
        let hit = has_zero_byte_u64(w ^ (u64::from(b'{') * LO))
            | has_zero_byte_u64(w ^ (u64::from(b'\\') * LO))
            | has_zero_byte_u64(w ^ (u64::from(b'&') * LO))
            | has_zero_byte_u64(w ^ (u64::from(b'<') * LO))
            | has_zero_byte_u64(w ^ (u64::from(b'>') * LO))
            | has_zero_byte_u64(w ^ (u64::from(b'\n') * LO))
            | has_zero_byte_u64(w ^ (u64::from(b'\r') * LO));
        if hit != 0 {
            return true;
        }
    }
    rem.iter()
        .any(|&b| matches!(b, b'{' | b'\\' | b'&' | b'<' | b'>' | b'\n' | b'\r'))
}

fn apply_vtt_override_block(
    body: &str,
    block_start: usize,
    w: &mut VttCueWriter,
    drawing_level: &mut u32,
    out: &mut String,
) -> usize {
    let (next_i, _) = scan_override_block(body, block_start, |item| {
        let RawOverrideItem::Tag { name, raw_args } = item else {
            return;
        };
        let raw_arg = raw_args.trim();
        match name {
            "b" => {
                let on =
                    raw_arg == "1" || raw_arg.parse::<i32>().is_ok_and(|v| !(0..600).contains(&v));
                w.set_want(VttTag::Bold, on);
            }
            "i" => {
                w.set_want(VttTag::Italic, raw_arg.parse::<i32>().is_ok_and(|v| v != 0));
            }
            "u" => {
                w.set_want(
                    VttTag::Underline,
                    raw_arg.parse::<i32>().is_ok_and(|v| v != 0),
                );
            }
            "p" => {
                if raw_arg.is_empty() {
                    *drawing_level = 0;
                } else if let Ok(v) = raw_arg.parse::<i32>() {
                    *drawing_level = v.max(0).cast_unsigned();
                }
            }
            "r" => {
                *drawing_level = 0;
                w.close_all(out);
            }
            _ => {}
        }
    });
    w.close_unwanted(out);
    next_i
}

/// Streams ASS cue text into `out` as valid `WebVTT` cue payload lines:
/// converts `\b`/`\i`/`\u` into `<b>`/`<i>`/`<u>`, `\h` into `' '`, `\N`/`\n` into `\n`,
/// drops `{=id}` extradata prefixes, unsupported ASS tags, and `\p>0` drawings, escapes `-->`
/// as `--&gt;`, and collapses consecutive or leading/trailing empty lines.
fn write_vtt_cue_text(text: &str, out: &mut String) {
    let prefix_len = if text.starts_with("{=") {
        ass_core::extradata::event_extradata_prefix_len(text)
    } else {
        0
    };
    let body = &text[prefix_len..];
    if body.is_empty() {
        return;
    }
    let bytes = body.as_bytes();
    if !has_vtt_special_bytes(bytes) && (!bytes[0].is_ascii_whitespace() || !body.trim().is_empty())
    {
        out.push_str(body);
        return;
    }

    let mut w = VttCueWriter::default();
    let mut drawing_level = 0u32;
    let mut i = 0usize;
    let len = bytes.len();

    while i < len {
        if bytes[i] == b'{' {
            if !bytes[i + 1..].contains(&b'}') {
                // Unclosed `{`: ASS/libass renders literal text (unless inside drawing mode).
                if drawing_level > 0 {
                    break;
                }
                w.push_single_line_text("{", out);
                i += 1;
                continue;
            }
            i = apply_vtt_override_block(body, i + 1, &mut w, &mut drawing_level, out);
            continue;
        }
        if drawing_level > 0 {
            let next_brace = bytes[i..].iter().position(|&b| b == b'{');
            i = next_brace.map_or(len, |rel| i + rel);
            continue;
        }
        if bytes[i] == b'\\' && i + 1 < len {
            match bytes[i + 1] {
                b'N' | b'n' => {
                    w.push_break();
                    i += 2;
                    continue;
                }
                b'h' => {
                    w.push_single_line_text(" ", out);
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        let start = i;
        i += 1;
        while i < len {
            let b = bytes[i];
            if b == b'{' {
                break;
            }
            if b == b'\\' && i + 1 < len && matches!(bytes[i + 1], b'N' | b'n' | b'h') {
                break;
            }
            i += 1;
        }
        w.push_plain_segment(&body[start..i], out);
    }

    w.close_all(out);
}

fn write_vtt_with_meta(
    dialogues: &crate::non_ass::OrderedDialogues<'_>,
    meta: &ParsedVttMetadata,
    out: &mut String,
) {
    out.push_str(meta.header_line.as_deref().unwrap_or("WEBVTT"));
    out.push('\n');
    for hm in &meta.header_meta {
        out.push_str(hm);
        out.push('\n');
    }
    out.push('\n');
    for block in &meta.pre_blocks {
        out.push_str(block);
        out.push_str("\n\n");
    }
    for ev in dialogues.iter() {
        let sid = ev.stable_id();
        if let Some(notes) = meta.notes_by_cue.get(&sid) {
            for note in notes {
                out.push_str(note);
                out.push_str("\n\n");
            }
        }
        let cue_meta = meta.cues.get(&sid);
        if let Some(cue_id) = cue_meta
            .map(|(id, _)| id.as_str())
            .filter(|id| !id.is_empty())
        {
            out.push_str(cue_id);
            out.push('\n');
        }
        format_vtt_time(ev.start(), out);
        out.push_str(" --> ");
        format_vtt_time(ev.end(), out);
        if let Some(settings) = cue_meta.map(|(_, s)| s.as_str()).filter(|s| !s.is_empty()) {
            out.push(' ');
            out.push_str(settings);
        }
        out.push('\n');
        write_vtt_cue_text(ev.text(), out);
        out.push_str("\n\n");
    }
    for note in &meta.trailing_notes {
        out.push_str(note);
        out.push_str("\n\n");
    }
}

/// Serializes `script` as a `WebVTT` (`.vtt`) string.
#[must_use]
pub fn write_vtt(script: &ScriptFile) -> String {
    let dialogues = crate::non_ass::order_dialogues(script);
    let mut out = String::with_capacity(dialogues.len() * 64 + 16);
    if let Some(meta) = extract_vtt_metadata(script) {
        write_vtt_with_meta(&dialogues, &meta, &mut out);
        return out;
    }
    out.push_str("WEBVTT\n\n");
    for ev in dialogues.iter() {
        format_vtt_time(ev.start(), &mut out);
        out.push_str(" --> ");
        format_vtt_time(ev.end(), &mut out);
        out.push('\n');
        write_vtt_cue_text(ev.text(), &mut out);
        out.push_str("\n\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_vtt_time_rejects_overflow_extra_colons_and_junk() {
        assert_eq!(parse_vtt_time("9999999999999999:00:00.000"), None);
        assert_eq!(parse_vtt_time("18446744073709551615:00:00.000"), None);
        assert_eq!(parse_vtt_time("01:02:03:04.500"), None);
        assert_eq!(parse_vtt_time("-00:00:01.000"), None);
        assert_eq!(parse_vtt_time("+00:00:01.000"), None);
        assert_eq!(parse_vtt_time("00:00:01.200abc"), None);
        assert_eq!(parse_vtt_time("00:00:01."), None);
        assert_eq!(
            parse_vtt_time("01:02:03.456"),
            Some(AssTime::from_ms_rounded(3_723_456))
        );
        assert_eq!(
            parse_vtt_time("02:03.5"),
            Some(AssTime::from_ms_rounded(123_500))
        );
    }

    #[test]
    fn parse_vtt_preserves_cue_ids_starting_with_note_style_region() {
        let vtt = "WEBVTT\n\n\
            NOTE this is a real comment\nstill comment\n\n\
            STYLE\n::cue { color: yellow; }\n\n\
            REGION\nid:r1\n\n\
            NOTE1\n00:00:01.000 --> 00:00:02.000\nFirst cue\n\n\
            STYLE_OP\n00:00:03.000 --> 00:00:04.000\nSecond cue\n\n\
            REGION_2\n00:00:05.000 --> 00:00:06.000\nThird cue\n";
        let (script, warnings) = parse_vtt(vtt);
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        assert!(!script.has_bom);
        assert_eq!(script.line_ending, ass_core::LineEnding::Lf);
        let texts: Vec<&str> = script.events().map(AssEvent::text).collect();
        assert_eq!(texts, vec!["First cue", "Second cue", "Third cue"]);
    }

    #[test]
    fn write_vtt_guards_empty_and_whitespace_only_lines_from_double_newlines() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(300),
            r"Line 1\N\NLine 2\N".to_owned(),
        ));
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(400),
            AssTime::from_cs(600),
            r"Alpha\N   \NBeta".to_owned(),
        ));
        let vtt = write_vtt(&script);
        let (reparsed, warnings) = parse_vtt(&vtt);
        assert!(warnings.is_empty(), "warnings: {warnings:?}");
        let texts: Vec<&str> = reparsed.events().map(AssEvent::text).collect();
        assert_eq!(texts, vec![r"Line 1\NLine 2", r"Alpha\NBeta"]);
    }

    #[test]
    fn parse_vtt_handles_bom_crlf_cue_settings_mmss_inverted_overlapping_and_empty_cues() {
        let vtt = "\u{feff}WEBVTT - Demo\r\nKind: captions\r\n\r\n\
            00:01.250 --> 00:03.500 align:start position:10%\r\n\
            First cue\r\n\r\n\
            00:00:05.000 --> 00:00:02.000 line:80%\r\n\
            Inverted clamped\r\n\r\n\
            00:00:02.000 --> 00:00:04.000\r\n\r\n\
            00:00:02.500 --> 00:00:04.500\r\n\
            Overlapping cue\r\n";
        let (script, warnings) = parse_vtt(vtt);
        assert_eq!(
            warnings.len(),
            1,
            "expected inverted cue warning: {warnings:?}"
        );
        assert!(
            warnings[0].contains("earlier than start"),
            "unexpected warning: {warnings:?}"
        );
        assert!(script.has_bom);
        assert_eq!(script.line_ending, ass_core::LineEnding::CrLf);
        let evs: Vec<&AssEvent> = script.events().collect();
        assert_eq!(evs.len(), 4);
        assert_eq!(evs[0].start().as_cs(), 125);
        assert_eq!(evs[0].end().as_cs(), 350);
        assert_eq!(evs[0].text(), "First cue");
        assert_eq!(evs[1].start().as_cs(), 500);
        assert_eq!(evs[1].end().as_cs(), 500);
        assert_eq!(evs[2].text(), "");
        assert_eq!(evs[3].text(), "Overlapping cue");
    }

    #[test]
    fn parse_vtt_skips_body_of_malformed_timing_cue() {
        let vtt = "WEBVTT\n\n\
            9999999999999999:00:00.000 --> 00:00:02.000\n\
            00:00:01.000 --> 00:00:02.000\n\
            Should not become a cue\n\n\
            00:00:03.000 --> 00:00:04.000\n\
            Valid cue\n";
        let (script, warnings) = parse_vtt(vtt);
        assert_eq!(warnings.len(), 1);
        let texts: Vec<&str> = script.events().map(AssEvent::text).collect();
        assert_eq!(texts, vec!["Valid cue"]);
    }

    #[test]
    fn write_vtt_converts_ass_tags_strips_drawings_extradata_and_escapes_arrow() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            r"{=1}{\an8\pos(100,200)\b1\i1\u1}Hi\hA-->B{\r}{\p1}m 0 0 l 10 10{\p0}".to_owned(),
        ));
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(300),
            AssTime::from_cs(400),
            r"{\i1}\N\NClean\N\N{\i0}".to_owned(),
        ));
        let vtt = write_vtt(&script);
        assert!(
            vtt.contains("00:00:01.000 --> 00:00:02.000\n<b><i><u>Hi A--&gt;B</u></i></b>\n\n"),
            "{vtt:?}"
        );
        assert!(
            vtt.contains("00:00:03.000 --> 00:00:04.000\n<i>Clean</i>\n\n"),
            "{vtt:?}"
        );
        assert!(!vtt.contains("{=1}"));
        assert!(!vtt.contains("\\an8"));
        assert!(!vtt.contains("m 0 0"));
    }

    #[test]
    fn vtt_roundtrip_preserves_angle_brackets_and_ampersand() {
        let mut script = ScriptFile::new_default();
        let events = script.ensure_events_section_mut();
        events.push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(300),
            "1 < 2 & 3 > 1; <tag> &amp; arrow -->",
        ));
        // Tail alignment < 8 bytes + leading plain ASCII before special chars at different offsets
        events.push_event(AssEvent::dialogue(
            AssTime::from_cs(400),
            AssTime::from_cs(600),
            r"{\i1}A & <B> > C{\i0}",
        ));
        events.push_event(AssEvent::dialogue(
            AssTime::from_cs(700),
            AssTime::from_cs(900),
            "xy&z",
        ));

        let vtt = write_vtt(&script);
        assert!(
            vtt.contains("1 &lt; 2 &amp; 3 &gt; 1; &lt;tag&gt; &amp;amp; arrow --&gt;"),
            "VTT must escape <, >, &: {vtt}"
        );
        assert!(
            vtt.contains("<i>A &amp; &lt;B&gt; &gt; C</i>"),
            "VTT must escape inside styled cues: {vtt}"
        );
        assert!(
            vtt.contains("xy&amp;z"),
            "VTT must escape short tail bytes < 8 bytes: {vtt}"
        );

        let (parsed, _) = parse_vtt(&vtt);
        let texts: Vec<_> = parsed.events().map(|ev| ev.text().to_owned()).collect();
        assert_eq!(
            texts,
            vec![
                "1 < 2 & 3 > 1; <tag> &amp; arrow -->",
                r"{\i1}A & <B> > C{\i0}",
                "xy&z",
            ]
        );
    }

    #[test]
    fn parse_vtt_bytes_emits_warning_on_encoding_replacement_errors() {
        let invalid_utf8 = b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nBad\xFF\xFEbytes\n";
        let (_script, warnings) = parse_vtt_bytes(invalid_utf8);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("U+FFFD") || w.contains("invalid")),
            "expected invalid UTF-8 warning, got: {warnings:?}"
        );
    }

    #[test]
    fn opus_46_vtt_export_preserves_unclosed_brace_as_literal() {
        let mut script = ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(300),
                r"Note: set {x\Nnext",
            ));
        let vtt = write_vtt(&script);
        assert!(vtt.contains("Note: set {x\nnext"), "got: {vtt:?}");
    }
}
