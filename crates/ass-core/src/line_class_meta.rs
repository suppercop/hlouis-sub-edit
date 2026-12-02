//! Per-style line-classification override metadata stored in `[Script Info]`.
//!
//! Aegisub 3.5.1 (`AssFile::Info` / `src/ass_file.cpp`) preserves all unknown `Key: Value`
//! entries in `[Script Info]` verbatim across open + save, and `libass` ignores unknown
//! `[Script Info]` keys. By contrast, `[Aegisub Project Garbage]` only serializes Aegisub's
//! fixed `ProjectProperties` struct fields and drops unknown keys on save.

use crate::model::{KeyValueEntry, KeyValueSection, ScriptFile, Section};
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// `[Script Info]` key storing manual per-style line-class overrides.
pub const LINE_CLASS_INFO_KEY: &str = "HLouis Line Class";

/// Manual classification override for a subtitle style.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum StyleClassOverride {
    /// Classify automatically via rules 1–4.
    #[default]
    Auto = 0,
    /// Force all lines with this style into the Dialogue group.
    Dialogue = 1,
    /// Force all lines with this style into the Karaoke group.
    Karaoke = 2,
}

impl StyleClassOverride {
    /// Canonical lowercase token written to `[Script Info]`.
    #[must_use]
    pub const fn as_token(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Dialogue => "dialogue",
            Self::Karaoke => "karaoke",
        }
    }

    /// Parses a stored token (ASCII case-insensitive).
    #[must_use]
    pub fn from_token(s: &str) -> Option<Self> {
        let t = s.trim();
        if t.eq_ignore_ascii_case("auto") {
            Some(Self::Auto)
        } else if t.eq_ignore_ascii_case("dialogue") {
            Some(Self::Dialogue)
        } else if t.eq_ignore_ascii_case("karaoke") {
            Some(Self::Karaoke)
        } else {
            None
        }
    }
}

fn encode_style_name(name: &str, out: &mut String) {
    let trimmed_start_len = name.len() - name.trim_start().len();
    let trimmed_end_start = name.trim_end().len();
    for (idx, ch) in name.char_indices() {
        let is_edge_ws =
            ch.is_whitespace() && (idx < trimmed_start_len || idx >= trimmed_end_start);
        if is_edge_ws || (ch.is_ascii() && matches!(ch as u8, b'%' | b';' | b'=' | b'\r' | b'\n')) {
            let mut buf = [0u8; 4];
            for &b in ch.encode_utf8(&mut buf).as_bytes() {
                let _ = write!(out, "%{b:02X}");
            }
        } else {
            out.push(ch);
        }
    }
}

fn decode_style_name(raw: &str) -> String {
    if !raw.contains('%') {
        return raw.to_owned();
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

#[inline]
const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Reads all manual per-style line-class overrides from `[Script Info]`.
///
/// Only non-`Auto` overrides are returned.
#[must_use]
pub fn read_style_class_overrides(script: &ScriptFile) -> BTreeMap<String, StyleClassOverride> {
    let mut out = BTreeMap::new();
    let Some(info) = script.script_info() else {
        return out;
    };
    for entry in &info.entries {
        if let KeyValueEntry::KeyValue { key, value, .. } = entry
            && key.trim().eq_ignore_ascii_case(LINE_CLASS_INFO_KEY)
        {
            for item in value.split(';') {
                let trimmed = item.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Some((raw_style, raw_mode)) = trimmed.rsplit_once('=')
                    && let Some(mode) = StyleClassOverride::from_token(raw_mode)
                    && mode != StyleClassOverride::Auto
                {
                    let style = decode_style_name(raw_style.trim());
                    if !style.is_empty() {
                        out.insert(style, mode);
                    }
                }
            }
        }
    }
    out
}

/// Formats a map of per-style overrides into the single-line `[Script Info]` value.
#[must_use]
pub fn format_style_class_overrides(overrides: &BTreeMap<String, StyleClassOverride>) -> String {
    let mut out = String::new();
    let mut first = true;
    for (style, &mode) in overrides {
        if mode == StyleClassOverride::Auto || style.is_empty() {
            continue;
        }
        if !first {
            out.push_str("; ");
        }
        first = false;
        encode_style_name(style, &mut out);
        out.push('=');
        out.push_str(mode.as_token());
    }
    out
}

/// Writes `overrides` into `[Script Info]` under [`LINE_CLASS_INFO_KEY`], removing the key when
/// no non-`Auto` overrides remain.
pub fn write_style_class_overrides(
    script: &mut ScriptFile,
    overrides: &BTreeMap<String, StyleClassOverride>,
) {
    let formatted = format_style_class_overrides(overrides);
    let info_idx = script
        .sections
        .iter()
        .position(|s| matches!(s, Section::ScriptInfo(_)));

    if formatted.is_empty() {
        if let Some(idx) = info_idx
            && let Section::ScriptInfo(sec) = &mut script.sections[idx]
        {
            let prev_len = sec.entries.len();
            sec.entries.retain(|e| {
                !matches!(
                    e,
                    KeyValueEntry::KeyValue { key, .. }
                        if key.trim().eq_ignore_ascii_case(LINE_CLASS_INFO_KEY)
                )
            });
            if sec.entries.len() != prev_len {
                script.line_endings = None;
            }
        }
        return;
    }

    let sec = if let Some(idx) = info_idx
        && let Section::ScriptInfo(sec) = &mut script.sections[idx]
    {
        sec
    } else {
        script.sections.insert(
            0,
            Section::ScriptInfo(KeyValueSection {
                header: "[Script Info]".to_owned(),
                entries: vec![KeyValueEntry::Blank],
            }),
        );
        script.line_endings = None;
        let Section::ScriptInfo(sec) = &mut script.sections[0] else {
            return;
        };
        sec
    };

    let mut updated_first = false;
    let mut removed_dup = false;
    sec.entries.retain_mut(|entry| {
        if let KeyValueEntry::KeyValue { key, value, .. } = entry
            && key.trim().eq_ignore_ascii_case(LINE_CLASS_INFO_KEY)
        {
            if !updated_first {
                value.clone_from(&formatted);
                updated_first = true;
                return true;
            }
            removed_dup = true;
            return false;
        }
        true
    });
    if updated_first {
        if removed_dup {
            script.line_endings = None;
        }
        return;
    }

    let insert_pos = sec
        .entries
        .iter()
        .rposition(|e| !matches!(e, KeyValueEntry::Blank))
        .map_or(0, |p| p + 1);
    sec.entries.insert(
        insert_pos,
        KeyValueEntry::KeyValue {
            key: LINE_CLASS_INFO_KEY.to_owned(),
            separator: ": ".to_owned(),
            value: formatted,
        },
    );
    script.line_endings = None;
}

/// Sets or clears (`StyleClassOverride::Auto`) a single style's override in `[Script Info]`.
pub fn set_style_class_override(script: &mut ScriptFile, style: &str, mode: StyleClassOverride) {
    let mut map = read_style_class_overrides(script);
    if mode == StyleClassOverride::Auto {
        map.remove(style);
    } else {
        map.insert(style.to_owned(), mode);
    }
    write_style_class_overrides(script, &map);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse_ass, serialize_ass};

    #[test]
    fn roundtrips_overrides_in_script_info_with_special_chars() {
        let mut script = ScriptFile::new_default();
        set_style_class_override(&mut script, "OP-Romaji", StyleClassOverride::Dialogue);
        set_style_class_override(&mut script, "Signs;1=2%3", StyleClassOverride::Karaoke);
        set_style_class_override(&mut script, "Tiếng Việt", StyleClassOverride::Karaoke);

        let raw = serialize_ass(&script);
        assert!(raw.contains("HLouis Line Class:"));

        let parsed = parse_ass(&raw).value;
        let map = read_style_class_overrides(&parsed);
        assert_eq!(map.get("OP-Romaji"), Some(&StyleClassOverride::Dialogue));
        assert_eq!(map.get("Signs;1=2%3"), Some(&StyleClassOverride::Karaoke));
        assert_eq!(map.get("Tiếng Việt"), Some(&StyleClassOverride::Karaoke));

        let mut cleared = parsed;
        set_style_class_override(&mut cleared, "OP-Romaji", StyleClassOverride::Auto);
        set_style_class_override(&mut cleared, "Signs;1=2%3", StyleClassOverride::Auto);
        set_style_class_override(&mut cleared, "Tiếng Việt", StyleClassOverride::Auto);
        let raw_cleared = serialize_ass(&cleared);
        assert!(!raw_cleared.contains("HLouis Line Class:"));
    }

    #[test]
    fn encode_style_name_preserves_existing_buffer_and_edge_whitespace() {
        let mut buf = String::from("prefix:");
        encode_style_name("Tiếng Việt", &mut buf);
        assert_eq!(buf, "prefix:Tiếng Việt");

        let mut script = ScriptFile::new_default();
        set_style_class_override(&mut script, " Leading", StyleClassOverride::Dialogue);
        set_style_class_override(&mut script, "Trailing ", StyleClassOverride::Karaoke);
        set_style_class_override(&mut script, "  Tiếng Việt  ", StyleClassOverride::Karaoke);
        set_style_class_override(&mut script, "   ", StyleClassOverride::Dialogue);

        let raw = serialize_ass(&script);
        let parsed = parse_ass(&raw).value;
        let map = read_style_class_overrides(&parsed);
        assert_eq!(map.get(" Leading"), Some(&StyleClassOverride::Dialogue));
        assert_eq!(map.get("Trailing "), Some(&StyleClassOverride::Karaoke));
        assert_eq!(
            map.get("  Tiếng Việt  "),
            Some(&StyleClassOverride::Karaoke)
        );
        assert_eq!(map.get("   "), Some(&StyleClassOverride::Dialogue));
    }
}
