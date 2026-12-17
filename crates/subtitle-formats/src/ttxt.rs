//! MPEG-4 Timed Text / GPAC XML (`.ttxt`) reader and writer.
//!
//! Matches Aegisub 3.5.1 `src/subtitle_format_ttxt.cpp` for version 1.0 and 1.1 `<TextStream>` XML
//! reading, `sampleTime` chaining, XML entity escaping/unescaping, and GPAC `<TextStreamHeader>`
//! output.

use crate::SubtitleFormatError;
use crate::non_ass::recombine_dialogues;
use ass_core::{AssEvent, AssTime, ScriptFile};
use std::fmt::Write as _;

/// Sentinel end time (`9:59:59.99`, matching Aegisub's `36000000 - 10` ms) assigned to a
/// `<TextSample>` until the following `<TextSample>` closes it.
const TTXT_DEFAULT_END: AssTime = AssTime::from_cs(3_599_999);

fn parse_ttxt_time(raw: &str) -> Option<AssTime> {
    let s = raw.trim();
    let mut parts = s.split(':');
    let h_str = parts.next()?;
    let m_str = parts.next()?;
    let rest = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let h = h_str.parse::<u64>().ok()?;
    let m = m_str.parse::<u64>().ok()?;
    let (sec_str, frac_opt) = rest
        .split_once('.')
        .or_else(|| rest.split_once(','))
        .map_or((rest, None), |(a, b)| (a, Some(b)));
    let sec = sec_str.parse::<u64>().ok()?;
    if m >= 60 || sec >= 60 {
        return None;
    }
    let ms: u64 = match frac_opt {
        None => 0,
        Some("") => return None,
        Some(f) => {
            if !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            match f.len() {
                1 => f.parse::<u64>().ok()? * 100,
                2 => f.parse::<u64>().ok()? * 10,
                _ => f[..3].parse::<u64>().ok()?,
            }
        }
    };
    let total_sec = h.checked_mul(3600)?.checked_add(m * 60)?.checked_add(sec)?;
    let total_ms = total_sec.checked_mul(1000)?.checked_add(ms)?;
    Some(AssTime::from_ms_rounded(total_ms))
}

fn format_ttxt_time(t: AssTime, out: &mut String) {
    let total_ms = t.as_ms();
    let h = total_ms / 3_600_000;
    let m = (total_ms / 60_000) % 60;
    let s = (total_ms / 1_000) % 60;
    let ms = total_ms % 1_000;
    let _ = write!(out, "{h:02}:{m:02}:{s:02}.{ms:03}");
}

#[inline]
fn is_xml_entity_start(bytes: &[u8], i: usize) -> bool {
    bytes[i] == b'&' && matches!(bytes.get(i + 1), Some(b'a' | b'l' | b'g' | b'q' | b'#'))
}

/// Unescapes standard XML entities (`&amp;`, `&lt;`, `&gt;`, `&quot;`, `&apos;`, `&#NNN;`, `&#xHHH;`).
fn xml_unescape_into(input: &str, out: &mut String) {
    out.clear();
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if is_xml_entity_start(bytes, i) {
            let max_end = (i + 14).min(bytes.len());
            let mut k = i + 1;
            let mut semi_pos = None;
            while k < max_end {
                let b = bytes[k];
                if b == b';' {
                    semi_pos = Some(k);
                    break;
                }
                if b == b'&' {
                    break;
                }
                k += 1;
            }
            if let Some(semi) = semi_pos {
                let entity = &input[i + 1..semi];
                let decoded = match entity {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                        u32::from_str_radix(&entity[2..], 16)
                            .ok()
                            .and_then(char::from_u32)
                    }
                    _ if entity.starts_with('#') => {
                        entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                    }
                    _ => None,
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    i = semi + 1;
                    continue;
                }
            }
        }
        let start = i;
        i += 1;
        while i < bytes.len() && !is_xml_entity_start(bytes, i) {
            i += 1;
        }
        out.push_str(&input[start..i]);
    }
}

/// Escapes XML special characters into `out`.
fn xml_escape_into(input: &str, out: &mut String) {
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'&' => {
                out.push_str("&amp;");
                i += 1;
            }
            b'<' => {
                out.push_str("&lt;");
                i += 1;
            }
            b'>' => {
                out.push_str("&gt;");
                i += 1;
            }
            b'"' => {
                out.push_str("&quot;");
                i += 1;
            }
            b'\'' => {
                out.push_str("&apos;");
                i += 1;
            }
            _ => {
                let start = i;
                i += 1;
                while i < bytes.len() && !matches!(bytes[i], b'&' | b'<' | b'>' | b'"' | b'\'') {
                    i += 1;
                }
                out.push_str(&input[start..i]);
            }
        }
    }
}

/// Extracts an XML attribute value by exact name from an attribute slice (e.g. `sampleTime="00:00:01.000"`).
fn extract_xml_attr<'a>(attrs: &'a str, name: &str) -> Option<&'a str> {
    let bytes = attrs.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        let key = &attrs[key_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let quote = bytes[i];
        if quote != b'"' && quote != b'\'' {
            let val_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if key == name {
                return Some(&attrs[val_start..i]);
            }
            continue;
        }
        i += 1;
        let val_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        let val = &attrs[val_start..i];
        if i < bytes.len() {
            i += 1;
        }
        if key == name {
            return Some(val);
        }
    }
    None
}

/// Finds the end `>` of an XML opening tag, skipping quoted attribute values.
fn find_tag_end(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = start;
    let mut quote: u8 = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if quote != 0 {
            if b == quote {
                quote = 0;
            }
        } else if b == b'"' || b == b'\'' {
            quote = b;
        } else if b == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Parses a GPAC MPEG-4 Timed Text (`.ttxt`) XML document into an ASS [`ScriptFile`].
#[allow(clippy::too_many_lines)]
pub fn open_ttxt(text: &str) -> Result<(ScriptFile, Vec<String>), SubtitleFormatError> {
    open_ttxt_with_known_cr(text, None)
}

#[allow(clippy::too_many_lines)]
pub(crate) fn open_ttxt_with_known_cr(
    text: &str,
    known_has_cr: Option<bool>,
) -> Result<(ScriptFile, Vec<String>), SubtitleFormatError> {
    if text.is_empty() {
        return Err(SubtitleFormatError::EmptyInput);
    }

    let (has_bom, line_ending, body) =
        crate::strip_bom_and_detect_line_ending_known_cr(text, known_has_cr);
    let mut script = ScriptFile::new_default();
    script.has_bom = has_bom;
    script.line_ending = line_ending;
    let mut warnings = Vec::new();

    // Locate `<TextStream ...>` root tag.
    let mut pos = 0usize;
    let mut version: Option<u8> = None;
    let bytes = body.as_bytes();

    while pos < bytes.len() {
        let Some(rel_lt) = body[pos..].find('<') else {
            break;
        };
        let lt = pos + rel_lt;
        if body[lt..].starts_with("<!--") {
            let Some(end_c) = body[lt + 4..].find("-->") else {
                return Err(SubtitleFormatError::ParseError(
                    "unterminated XML comment in TTXT file".to_owned(),
                ));
            };
            pos = lt + 4 + end_c + 3;
            continue;
        }
        if body[lt..].starts_with("<?") {
            let Some(end_pi) = body[lt + 2..].find("?>") else {
                return Err(SubtitleFormatError::ParseError(
                    "unterminated XML declaration in TTXT file".to_owned(),
                ));
            };
            pos = lt + 2 + end_pi + 2;
            continue;
        }
        let Some(gt) = find_tag_end(body, lt + 1) else {
            return Err(SubtitleFormatError::ParseError(
                "unterminated XML tag in TTXT file".to_owned(),
            ));
        };
        let tag_inner = body[lt + 1..gt].trim();
        let name_end = tag_inner
            .find(|c: char| c.is_ascii_whitespace() || c == '/')
            .unwrap_or(tag_inner.len());
        let tag_name = &tag_inner[..name_end];
        if tag_name != "TextStream" {
            return Err(SubtitleFormatError::ParseError(format!(
                "invalid TTXT root element `<{tag_name}>` (expected `<TextStream>`)"
            )));
        }
        let attrs = &tag_inner[name_end..];
        let ver_str = extract_xml_attr(attrs, "version").unwrap_or("");
        version = match ver_str {
            "1.0" => Some(0),
            "1.1" => Some(1),
            other => {
                return Err(SubtitleFormatError::ParseError(format!(
                    "unknown TTXT version: `{other}`"
                )));
            }
        };
        pos = gt + 1;
        break;
    }

    let Some(ver) = version else {
        return Err(SubtitleFormatError::ParseError(
            "invalid TTXT file: missing `<TextStream>` root element".to_owned(),
        ));
    };

    let sec = script.ensure_events_section_mut();
    let mut unescaped = String::with_capacity(128);
    let mut formatted = String::with_capacity(128);
    let mut prev_closed = false;

    while pos < bytes.len() {
        let Some(rel_lt) = body[pos..].find('<') else {
            break;
        };
        let lt = pos + rel_lt;
        if body[lt..].starts_with("<!--") {
            let Some(end_c) = body[lt + 4..].find("-->") else {
                return Err(SubtitleFormatError::ParseError(
                    "unterminated XML comment in TTXT file".to_owned(),
                ));
            };
            pos = lt + 4 + end_c + 3;
            continue;
        }
        let Some(gt) = find_tag_end(body, lt + 1) else {
            return Err(SubtitleFormatError::ParseError(
                "unterminated XML tag in TTXT file".to_owned(),
            ));
        };
        let tag_inner = body[lt + 1..gt].trim();
        pos = gt + 1;

        if tag_inner.starts_with('/') {
            continue;
        }

        let self_closing = tag_inner.ends_with('/');
        let clean_inner = if self_closing {
            tag_inner[..tag_inner.len() - 1].trim_end()
        } else {
            tag_inner
        };
        let name_end = clean_inner
            .find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(clean_inner.len());
        let tag_name = &clean_inner[..name_end];
        if tag_name != "TextSample" {
            continue;
        }

        let attrs = &clean_inner[name_end..];
        let time_str = extract_xml_attr(attrs, "sampleTime").unwrap_or("00:00:00.000");
        let sample_time = if let Some(t) = parse_ttxt_time(time_str) {
            t
        } else {
            warnings.push(format!("invalid TTXT sampleTime `{time_str}`"));
            AssTime::ZERO
        };

        // Close previous open event's end time (Aegisub TTXT chaining).
        // Do not overwrite an event already closed by an empty clearing sample.
        let prev_count = sec.event_count();
        if !prev_closed
            && prev_count > 0
            && let Some(prev) = sec.get_event_mut(prev_count - 1)
        {
            prev.set_end(sample_time.max(prev.start()));
        }

        let raw_text = if ver == 0 {
            if !self_closing && let Some(rel_close) = body[pos..].find("</TextSample>") {
                pos += rel_close + "</TextSample>".len();
            }
            extract_xml_attr(attrs, "text").unwrap_or("")
        } else if self_closing {
            extract_xml_attr(attrs, "text").unwrap_or("")
        } else if let Some(rel_close) = body[pos..].find("</TextSample>") {
            let content = &body[pos..pos + rel_close];
            pos += rel_close + "</TextSample>".len();
            content
        } else {
            return Err(SubtitleFormatError::ParseError(
                "unterminated `<TextSample>` element in TTXT file".to_owned(),
            ));
        };

        xml_unescape_into(raw_text, &mut unescaped);
        if unescaped.is_empty() {
            prev_closed = true;
            continue;
        }

        formatted.clear();
        if ver == 0 {
            // TTXT 1.0: `'line 1''line 2'` -> `line 1\Nline 2`.
            let mut inside = false;
            let mut first = true;
            for ch in unescaped.chars() {
                if ch == '\'' {
                    if !inside && !first {
                        formatted.push_str(r"\N");
                    }
                    first = false;
                    inside = !inside;
                } else if inside {
                    formatted.push(ch);
                }
            }
        } else {
            for ch in unescaped.chars() {
                match ch {
                    '\r' => {}
                    '\n' => formatted.push_str(r"\N"),
                    other => formatted.push(other),
                }
            }
        }

        sec.push_event(AssEvent::dialogue(
            sample_time,
            TTXT_DEFAULT_END.max(sample_time),
            formatted.as_str(),
        ));
        prev_closed = false;
    }

    if sec.event_count() == 0 {
        warnings.push("TTXT file contains 0 subtitle samples".to_owned());
    }

    Ok((script, warnings))
}

/// Strips ASS `{...}` override blocks and converts `\N`/`\n` to `\n`, `\h` to `' '` into `out`.
fn ass_to_ttxt_plain_into(text: &str, out: &mut String) {
    crate::txt::strip_ass_blocks_with_breaks_into(text, "\n", false, out);
}

// Only ASCII-compatible inputs start with a literal "<?xml". UTF-8 with a BOM
// and UTF-16/32 go through the Unicode detector; never scan cue contents for a label.
pub(crate) fn declared_encoding(bytes: &[u8]) -> Option<&str> {
    let header = bytes.strip_prefix(b"<?xml")?;
    if !header.first().is_some_and(u8::is_ascii_whitespace) {
        return None;
    }
    let end = header[..header.len().min(256)]
        .windows(2)
        .position(|w| w == b"?>")?;
    let attrs = std::str::from_utf8(&header[..end]).ok()?;
    let label = extract_xml_attr(attrs, "encoding")?;
    if !label.is_ascii() || label.eq_ignore_ascii_case("UTF-8") {
        // Keep legacy files mislabeled as UTF-8 readable by the normal fallback.
        return None;
    }
    Some(label)
}

/// Serializes `script` to GPAC MPEG-4 Timed Text (`.ttxt` v1.1) XML,
/// matching Aegisub 3.5.1 `subtitle_format_ttxt.cpp`.
#[must_use]
pub fn write_ttxt(script: &ScriptFile) -> String {
    write_ttxt_with_encoding(script, "UTF-8")
}

pub(crate) fn write_ttxt_with_encoding(script: &ScriptFile, encoding: &str) -> String {
    let cues = recombine_dialogues(script);

    let mut out = String::with_capacity(640 + cues.len() * 96);
    let _ = writeln!(out, "<?xml version=\"1.0\" encoding=\"{encoding}\"?>");
    out.push_str("<TextStream version=\"1.1\">\n");
    out.push_str("  <TextStreamHeader width=\"400\" height=\"60\" layer=\"0\" translation_x=\"0\" translation_y=\"0\">\n");
    out.push_str("    <TextSampleDescription horizontalJustification=\"center\" verticalJustification=\"bottom\" backColor=\"0 0 0 0\" verticalText=\"no\" fillTextRegion=\"no\" continuousKaraoke=\"no\" scroll=\"None\">\n");
    out.push_str("      <FontTable>\n");
    out.push_str("        <FontTableEntry fontName=\"Sans\" fontID=\"1\"/>\n");
    out.push_str("      </FontTable>\n");
    out.push_str("      <TextBox top=\"0\" left=\"0\" bottom=\"60\" right=\"400\"/>\n");
    out.push_str(
        "      <Style styles=\"Normal\" fontID=\"1\" fontSize=\"18\" color=\"ff ff ff ff\"/>\n",
    );
    out.push_str("    </TextSampleDescription>\n");
    out.push_str("  </TextStreamHeader>\n");

    let mut plain = String::with_capacity(128);
    let mut prev_end: Option<AssTime> = None;

    for ev in cues.iter() {
        if let Some(pe) = prev_end
            && pe < ev.start
        {
            out.push_str("  <TextSample sampleTime=\"");
            format_ttxt_time(pe, &mut out);
            out.push_str("\" xml:space=\"preserve\"></TextSample>\n");
        }
        out.push_str("  <TextSample sampleTime=\"");
        format_ttxt_time(ev.start, &mut out);
        out.push_str("\" xml:space=\"preserve\">");
        ass_to_ttxt_plain_into(ev.text, &mut plain);
        xml_escape_into(&plain, &mut out);
        out.push_str("</TextSample>\n");
        prev_end = Some(ev.end);
    }

    if let Some(last_end) = prev_end {
        out.push_str("  <TextSample sampleTime=\"");
        format_ttxt_time(last_end, &mut out);
        out.push_str("\" xml:space=\"preserve\"></TextSample>\n");
    }

    out.push_str("</TextStream>\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn g01_parse_ttxt_time_rejects_multibyte_fraction_without_panic() {
        assert_eq!(parse_ttxt_time("00:00:01.12é"), None);
        assert_eq!(parse_ttxt_time("00:00:01.é12"), None);
        assert_eq!(parse_ttxt_time("00:00:01.5"), Some(AssTime::from_cs(150)));
        assert_eq!(
            parse_ttxt_time("00:00:01.2509"),
            Some(AssTime::from_cs(125))
        );
    }

    #[test]
    fn xml_unescape_bounded_lookahead_scans_in_linear_time() {
        let mut s = "&".repeat(200_000);
        s.push(';');
        let mut out = String::new();
        xml_unescape_into(&s, &mut out);
        let min_ms = (0..3)
            .map(|_| {
                let t0 = std::time::Instant::now();
                xml_unescape_into(&s, &mut out);
                t0.elapsed().as_millis()
            })
            .min()
            .unwrap_or_default();
        let budget_ms = if cfg!(debug_assertions) { 250 } else { 30 };
        assert!(
            min_ms < budget_ms,
            "xml_unescape_into min-of-3 took {min_ms}ms (expected < {budget_ms}ms)"
        );
        assert_eq!(out.len(), s.len());
    }
}
