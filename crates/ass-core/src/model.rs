//! Lossless ASS/SSA document data model preserving section order, unknown sections,
//! `[Fonts]`/`[Graphics]` verbatim payloads, custom `Format:` orders, mixed line endings,
//! and original numeric formatting via private `raw_line` caches invalidated by setters.

use crate::time::AssTime;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_EVENT_ID: AtomicU64 = AtomicU64::new(1);

#[inline]
pub(crate) fn next_event_id() -> u64 {
    NEXT_EVENT_ID.fetch_add(1, Ordering::Relaxed)
}

#[inline]
pub(crate) fn reserve_event_ids(count: u64) -> u64 {
    NEXT_EVENT_ID.fetch_add(count, Ordering::Relaxed)
}

/// Clean-field bitflags on [`AssEvent`] allowing the serializer and undo hot paths to skip redundant byte scans.
pub(crate) const CLEAN_TEXT_NO_CRLF: u8 = 1 << 0;
pub(crate) const CLEAN_CSV_FIELDS: u8 = 1 << 1;
pub(crate) const HAS_EXTRADATA_PREFIX: u8 = 1 << 2;

#[inline]
pub(crate) fn extradata_prefix_flag(text: &str) -> u8 {
    u8::from(text.as_bytes().starts_with(b"{=")) << 2
}

/// Compact inline string (24 bytes, stores up to 22 UTF-8 bytes inline with zero heap allocations).
#[derive(Eq)]
pub(crate) enum SmallStr {
    Inline { len: u8, buf: [u8; 22] },
    Heap(Box<str>),
    // Only the Effect cell of an event with custom columns uses this variant.
    // Reuse the cell's inline storage instead of widening every event.
    Extended(Arc<EventExtension>),
}

impl SmallStr {
    pub(crate) const EMPTY: Self = Self::Inline {
        len: 0,
        buf: [0; 22],
    };

    pub(crate) const DEFAULT_STYLE: Self = Self::Inline {
        len: 7,
        buf: *b"Default\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
    };

    pub(crate) const FX: Self = Self::Inline {
        len: 2,
        buf: *b"fx\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
    };

    #[inline]
    pub(crate) fn from_str_slice(s: &str) -> Self {
        let bytes = s.as_bytes();
        if bytes.is_empty() {
            return Self::EMPTY;
        }
        if bytes.len() <= 22 {
            let mut buf = [0u8; 22];
            buf[..bytes.len()].copy_from_slice(bytes);
            #[allow(clippy::cast_possible_truncation)]
            Self::Inline {
                len: bytes.len() as u8,
                buf,
            }
        } else {
            Self::Heap(s.into())
        }
    }

    #[inline]
    pub(crate) fn from_string(s: String) -> Self {
        if s.len() <= 22 {
            Self::from_str_slice(&s)
        } else {
            Self::Heap(s.into_boxed_str())
        }
    }

    #[inline]
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Inline { len, buf } => {
                let n = usize::from(*len);
                if n == 0 {
                    ""
                } else {
                    std::str::from_utf8(&buf[..n]).unwrap_or("")
                }
            }
            Self::Heap(s) => s,
            Self::Extended(data) => data.effect.as_str(),
        }
    }

    #[inline]
    pub(crate) fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Inline { len, buf } => &buf[..usize::from(*len)],
            Self::Heap(s) => s.as_bytes(),
            Self::Extended(data) => data.effect.as_bytes(),
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        match self {
            Self::Extended(data) => data.effect.is_empty(),
            _ => matches!(self, Self::Inline { len: 0, .. }),
        }
    }

    #[inline]
    pub(crate) fn heap_bytes(&self) -> usize {
        match self {
            Self::Inline { .. } => 0,
            Self::Heap(s) => s.len(),
            Self::Extended(data) => {
                // Conservatively charge the shared payload to each history snapshot.
                std::mem::size_of::<EventExtension>()
                    + std::mem::size_of::<Vec<EventExtraField>>()
                    + data.effect.heap_bytes()
                    + data.fields.capacity() * std::mem::size_of::<EventExtraField>()
                    + data
                        .fields
                        .iter()
                        .map(|field| field.header.len() + field.value.heap_bytes())
                        .sum::<usize>()
            }
        }
    }
}

impl Clone for SmallStr {
    #[inline]
    fn clone(&self) -> Self {
        match self {
            Self::Inline { len, buf } => Self::Inline {
                len: *len,
                buf: *buf,
            },
            Self::Heap(s) => Self::Heap(s.clone()),
            Self::Extended(data) => Self::Extended(Arc::clone(data)),
        }
    }
}

impl Default for SmallStr {
    #[inline]
    fn default() -> Self {
        Self::EMPTY
    }
}

impl PartialEq for SmallStr {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Inline {
                    len: l1, buf: b1, ..
                },
                Self::Inline {
                    len: l2, buf: b2, ..
                },
            ) => l1 == l2 && b1[..usize::from(*l1)] == b2[..usize::from(*l2)],
            (Self::Heap(a), Self::Heap(b)) => a == b,
            (Self::Extended(a), Self::Extended(b)) => a == b,
            _ => false,
        }
    }
}

impl std::fmt::Debug for SmallStr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.as_str(), f)
    }
}

/// Default V4+ Styles `Format:` column order as written by Aegisub.
pub const DEFAULT_STYLE_FORMAT: &[&str] = &[
    "Name",
    "Fontname",
    "Fontsize",
    "PrimaryColour",
    "SecondaryColour",
    "OutlineColour",
    "BackColour",
    "Bold",
    "Italic",
    "Underline",
    "StrikeOut",
    "ScaleX",
    "ScaleY",
    "Spacing",
    "Angle",
    "BorderStyle",
    "Outline",
    "Shadow",
    "Alignment",
    "MarginL",
    "MarginR",
    "MarginV",
    "Encoding",
];

/// Default Events `Format:` column order as written by Aegisub.
pub const DEFAULT_EVENT_FORMAT: &[&str] = &[
    "Layer", "Start", "End", "Style", "Name", "MarginL", "MarginR", "MarginV", "Effect", "Text",
];

/// Line-ending convention preserved across parse/serialize round-trips.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LineEnding {
    /// Windows `\r\n`.
    #[default]
    CrLf,
    /// Unix `\n`.
    Lf,
}

impl LineEnding {
    /// Returns the string representation (`"\r\n"` or `"\n"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CrLf => "\r\n",
            Self::Lf => "\n",
        }
    }
}

/// Complete ASS subtitle file model.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptFile {
    /// Whether the file began with a UTF-8 BOM (`\u{FEFF}`).
    pub has_bom: bool,
    /// Dominant line-ending convention detected during parsing (used for uniform files and new lines).
    pub line_ending: LineEnding,
    /// Per-line terminators populated *only* when the input mixes `\r\n` and `\n` (stays `None`
    /// on uniform files for zero-overhead fast-path parsing and serialization).
    pub line_endings: Option<Vec<LineEnding>>,
    /// Whether the original file ended with a trailing newline.
    pub trailing_newline: bool,
    /// Ordered list of sections (including preamble, known sections, and unknown sections).
    pub sections: Vec<Section>,
}

impl Default for ScriptFile {
    fn default() -> Self {
        Self::new_default()
    }
}

impl ScriptFile {
    /// Creates a minimal valid V4+ ASS script with `[Script Info]`, `[V4+ Styles]`, and `[Events]`.
    #[must_use]
    pub fn new_default() -> Self {
        let script_info = KeyValueSection {
            header: "[Script Info]".to_owned(),
            entries: vec![
                KeyValueEntry::KeyValue {
                    key: "Title".to_owned(),
                    separator: ": ".to_owned(),
                    value: "Default Aegisub file".to_owned(),
                },
                KeyValueEntry::KeyValue {
                    key: "ScriptType".to_owned(),
                    separator: ": ".to_owned(),
                    value: "v4.00+".to_owned(),
                },
                KeyValueEntry::KeyValue {
                    key: "PlayResX".to_owned(),
                    separator: ": ".to_owned(),
                    value: "1920".to_owned(),
                },
                KeyValueEntry::KeyValue {
                    key: "PlayResY".to_owned(),
                    separator: ": ".to_owned(),
                    value: "1080".to_owned(),
                },
                KeyValueEntry::Blank,
            ],
        };
        let styles = StylesSection {
            header: "[V4+ Styles]".to_owned(),
            format: DEFAULT_STYLE_FORMAT
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            raw_format_line: None,
            pre_format_entries: Vec::new(),
            entries: vec![StyleEntry::Style(Box::default()), StyleEntry::Blank],
            emit_format_if_missing: true,
        };
        let events = EventsSection::new("[Events]".to_owned());

        Self {
            has_bom: true,
            line_ending: LineEnding::CrLf,
            line_endings: None,
            trailing_newline: true,
            sections: vec![
                Section::ScriptInfo(script_info),
                Section::Styles(styles),
                Section::Events(events),
            ],
        }
    }

    /// Returns a reference to the `[Script Info]` section, if present.
    #[must_use]
    pub fn script_info(&self) -> Option<&KeyValueSection> {
        self.sections.iter().rev().find_map(|s| match s {
            Section::ScriptInfo(sec) => Some(sec),
            _ => None,
        })
    }

    /// Returns a mutable reference to the `[Script Info]` section, if present.
    pub fn script_info_mut(&mut self) -> Option<&mut KeyValueSection> {
        self.sections.iter_mut().rev().find_map(|s| match s {
            Section::ScriptInfo(sec) => Some(sec),
            _ => None,
        })
    }

    /// Ensures a `[Script Info]` section exists and returns a mutable reference to it.
    pub fn ensure_script_info_mut(&mut self) -> &mut KeyValueSection {
        let pos = self
            .sections
            .iter()
            .rposition(|s| matches!(s, Section::ScriptInfo(_)));
        let idx = if let Some(i) = pos {
            i
        } else {
            let insert_at =
                usize::from(matches!(self.sections.first(), Some(Section::Preamble(_))));
            self.sections.insert(
                insert_at,
                Section::ScriptInfo(KeyValueSection {
                    header: "[Script Info]".to_owned(),
                    entries: Vec::new(),
                }),
            );
            insert_at
        };
        match &mut self.sections[idx] {
            Section::ScriptInfo(sec) => sec,
            _ => unreachable!(),
        }
    }

    /// Returns a reference to the `[Aegisub Project Garbage]` section, if present.
    #[must_use]
    pub fn aegisub_garbage(&self) -> Option<&KeyValueSection> {
        self.sections.iter().rev().find_map(|s| match s {
            Section::AegisubGarbage(sec) => Some(sec),
            _ => None,
        })
    }

    /// Returns a reference to the `[V4+ Styles]` section, if present.
    #[must_use]
    pub fn styles_section(&self) -> Option<&StylesSection> {
        self.sections.iter().rev().find_map(|s| match s {
            Section::Styles(sec) => Some(sec),
            _ => None,
        })
    }

    /// Returns a mutable reference to the `[V4+ Styles]` section, if present.
    pub fn styles_section_mut(&mut self) -> Option<&mut StylesSection> {
        self.sections.iter_mut().rev().find_map(|s| match s {
            Section::Styles(sec) => Some(sec),
            _ => None,
        })
    }

    /// Returns a reference to the `[Events]` section, if present.
    #[must_use]
    #[inline]
    pub fn events_section(&self) -> Option<&EventsSection> {
        self.sections.iter().rev().find_map(|s| match s {
            Section::Events(sec) => Some(sec),
            _ => None,
        })
    }

    /// Returns a mutable reference to the `[Events]` section, if present.
    #[inline]
    pub fn events_section_mut(&mut self) -> Option<&mut EventsSection> {
        self.sections.iter_mut().rev().find_map(|s| match s {
            Section::Events(sec) => Some(sec),
            _ => None,
        })
    }

    /// Ensures an `[Events]` section exists and returns a mutable reference to it.
    pub fn ensure_events_section_mut(&mut self) -> &mut EventsSection {
        let pos = self
            .sections
            .iter()
            .rposition(|s| matches!(s, Section::Events(_)));
        let idx = if let Some(i) = pos {
            i
        } else {
            self.sections
                .push(Section::Events(EventsSection::new("[Events]".to_owned())));
            self.sections.len() - 1
        };
        match &mut self.sections[idx] {
            Section::Events(sec) => sec,
            _ => unreachable!(),
        }
    }

    /// Ensures a `[V4+ Styles]` section exists and returns a mutable reference to it.
    pub fn ensure_styles_section_mut(&mut self) -> &mut StylesSection {
        let pos = self
            .sections
            .iter()
            .rposition(|s| matches!(s, Section::Styles(_)));
        let idx = if let Some(i) = pos {
            i
        } else {
            self.sections.push(Section::Styles(StylesSection {
                header: "[V4+ Styles]".to_owned(),
                format: DEFAULT_STYLE_FORMAT
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect(),
                raw_format_line: None,
                pre_format_entries: Vec::new(),
                entries: Vec::new(),
                emit_format_if_missing: true,
            }));
            self.sections.len() - 1
        };
        match &mut self.sections[idx] {
            Section::Styles(sec) => sec,
            _ => unreachable!(),
        }
    }

    /// Iterates over all parsed `AssEvent`s in document order.
    pub fn events(&self) -> impl Iterator<Item = &AssEvent> {
        self.events_section()
            .into_iter()
            .flat_map(EventsSection::events)
    }

    /// Iterates over all parsed `AssStyle`s in document order.
    pub fn styles(&self) -> impl Iterator<Item = &AssStyle> {
        self.styles_section()
            .into_iter()
            .flat_map(StylesSection::styles)
    }
}

/// Top-level sections in an ASS file, kept in exact original order.
#[derive(Debug, Clone, PartialEq)]
pub enum Section {
    /// Any lines appearing before the first `[Section]` header.
    Preamble(Vec<String>),
    /// `[Script Info]` section.
    ScriptInfo(KeyValueSection),
    /// `[Aegisub Project Garbage]` section.
    AegisubGarbage(KeyValueSection),
    /// `[V4+ Styles]` section.
    Styles(StylesSection),
    /// `[Events]` section.
    Events(EventsSection),
    /// `[Fonts]` uuencoded attachment section kept verbatim.
    Fonts(RawSection),
    /// `[Graphics]` uuencoded attachment section kept verbatim.
    Graphics(RawSection),
    /// Any unrecognized `[Section]` kept verbatim.
    Unknown(RawSection),
}

/// Ordered key/value section (`[Script Info]` or `[Aegisub Project Garbage]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyValueSection {
    /// Exact header line (e.g. `"[Script Info]"`).
    pub header: String,
    /// Ordered entries including unknown keys, comments, and blank lines.
    pub entries: Vec<KeyValueEntry>,
}

impl KeyValueSection {
    /// Looks up the first value for `key` (case-insensitive).
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries.iter().find_map(|e| match e {
            KeyValueEntry::KeyValue { key: k, value, .. } if k.eq_ignore_ascii_case(key) => {
                Some(value.as_str())
            }
            _ => None,
        })
    }

    /// Sets `key` to `value` (updating the first matching key in-place, or appending before trailing blanks).
    pub fn set(&mut self, key: impl Into<String>, value: impl Into<String>) {
        let key_s = key.into();
        let val_s = value.into();
        for entry in &mut self.entries {
            if let KeyValueEntry::KeyValue {
                key: k,
                value: existing,
                ..
            } = entry
                && k.eq_ignore_ascii_case(&key_s)
            {
                *existing = val_s;
                return;
            }
        }
        let insert_pos = self
            .entries
            .iter()
            .rposition(|e| !matches!(e, KeyValueEntry::Blank))
            .map_or(0, |i| i + 1);
        self.entries.insert(
            insert_pos,
            KeyValueEntry::KeyValue {
                key: key_s,
                separator: ": ".to_owned(),
                value: val_s,
            },
        );
    }

    /// Removes the first entry matching `key` (case-insensitive), returning its previous value.
    pub fn remove(&mut self, key: &str) -> Option<String> {
        let pos = self.entries.iter().position(
            |e| matches!(e, KeyValueEntry::KeyValue { key: k, .. } if k.eq_ignore_ascii_case(key)),
        )?;
        match self.entries.remove(pos) {
            KeyValueEntry::KeyValue { value, .. } => Some(value),
            _ => None,
        }
    }
}

/// Single line inside a key/value section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyValueEntry {
    /// Standard `Key: Value` pair preserving exact separator (e.g. `": "` or `":"`).
    KeyValue {
        key: String,
        separator: String,
        value: String,
    },
    /// Comment line starting with `;` or `!:`.
    Comment(String),
    /// Empty line.
    Blank,
    /// Unrecognized raw line kept verbatim.
    Raw(String),
}

/// Verbatim section used for `[Fonts]`, `[Graphics]`, and unknown `[Section]` blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawSection {
    /// Exact header line (e.g. `"[Fonts]"`).
    pub header: String,
    /// Raw body lines kept verbatim.
    pub lines: Vec<String>,
}

/// `[V4+ Styles]` section preserving custom `Format:` order and raw non-style lines.
#[derive(Debug, Clone)]
pub struct StylesSection {
    pub header: String,
    pub format: Vec<String>,
    /// Original `Format: ...` line if present, for byte-identical serialization.
    pub raw_format_line: Option<String>,
    /// Comments, blank lines, or raw lines that appeared before the `Format:` line.
    pub pre_format_entries: Vec<StyleEntry>,
    pub entries: Vec<StyleEntry>,
    pub(crate) emit_format_if_missing: bool,
}

impl PartialEq for StylesSection {
    fn eq(&self, other: &Self) -> bool {
        self.header == other.header
            && self.format == other.format
            && self.raw_format_line == other.raw_format_line
            && self.pre_format_entries == other.pre_format_entries
            && self.entries == other.entries
    }
}

impl StylesSection {
    pub(crate) fn new_parsed(header: impl Into<String>) -> Self {
        Self {
            header: header.into(),
            format: DEFAULT_STYLE_FORMAT
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            raw_format_line: None,
            pre_format_entries: Vec::new(),
            entries: Vec::new(),
            emit_format_if_missing: false,
        }
    }

    /// Returns `true` if a missing `Format:` line should be synthesized during serialization.
    #[inline]
    #[must_use]
    pub const fn should_emit_format_if_missing(&self) -> bool {
        self.emit_format_if_missing
    }

    /// Iterates over parsed `AssStyle` items.
    pub fn styles(&self) -> impl Iterator<Item = &AssStyle> {
        self.entries.iter().filter_map(|e| match e {
            StyleEntry::Style(s) => Some(s.as_ref()),
            _ => None,
        })
    }

    /// Returns the number of `AssStyle` items.
    #[must_use]
    pub fn style_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|e| matches!(e, StyleEntry::Style(_)))
            .count()
    }

    /// Maps logical style index `idx` to its entry index inside `self.entries`.
    #[must_use]
    pub fn entry_index_of_style(&self, idx: usize) -> Option<usize> {
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, e)| matches!(e, StyleEntry::Style(_)))
            .nth(idx)
            .map(|(i, _)| i)
    }

    /// Gets a style by logical style index.
    #[must_use]
    pub fn get_style(&self, idx: usize) -> Option<&AssStyle> {
        self.entry_index_of_style(idx)
            .and_then(|i| match &self.entries[i] {
                StyleEntry::Style(s) => Some(s.as_ref()),
                _ => None,
            })
    }

    /// Gets a mutable style by logical style index.
    pub fn get_style_mut(&mut self, idx: usize) -> Option<&mut AssStyle> {
        let i = self.entry_index_of_style(idx)?;
        self.emit_format_if_missing = true;
        match &mut self.entries[i] {
            StyleEntry::Style(s) => Some(s.as_mut()),
            _ => None,
        }
    }

    /// Inserts a style at logical index `idx` (clamped to `style_count()`).
    pub fn insert_style(&mut self, idx: usize, style: AssStyle) {
        self.emit_format_if_missing = true;
        let entry_pos = self.entry_index_of_style(idx).unwrap_or_else(|| {
            self.entries
                .iter()
                .rposition(|e| !matches!(e, StyleEntry::Blank))
                .map_or(0, |i| i + 1)
        });
        self.entries
            .insert(entry_pos, StyleEntry::Style(Box::new(style)));
    }

    /// Removes and returns the style at logical index `idx`.
    pub fn remove_style(&mut self, idx: usize) -> Option<AssStyle> {
        let entry_pos = self.entry_index_of_style(idx)?;
        self.emit_format_if_missing = true;
        match self.entries.remove(entry_pos) {
            StyleEntry::Style(s) => Some(*s),
            _ => None,
        }
    }
}

/// Single line inside `[V4+ Styles]`.
#[derive(Debug, Clone, PartialEq)]
pub enum StyleEntry {
    Style(Box<AssStyle>),
    Comment(String),
    Blank,
    Raw(String),
}

/// Complete V4+ Style definition.
///
/// All fields are mutated exclusively through setters (or `EditCommand`), which automatically
/// invalidate the private `raw_line` cache so serialization always reflects edits while
/// preserving exact original numeric formatting on untouched styles.
#[derive(Debug, Clone, PartialEq)]
pub struct AssStyle {
    pub(crate) name: String,
    pub(crate) fontname: String,
    pub(crate) fontsize: f64,
    pub(crate) primary_colour: String,
    pub(crate) secondary_colour: String,
    pub(crate) outline_colour: String,
    pub(crate) back_colour: String,
    pub(crate) bold: i32,
    pub(crate) italic: i32,
    pub(crate) underline: i32,
    pub(crate) strike_out: i32,
    pub(crate) scale_x: f64,
    pub(crate) scale_y: f64,
    pub(crate) spacing: f64,
    pub(crate) angle: f64,
    pub(crate) border_style: i32,
    pub(crate) outline: f64,
    pub(crate) shadow: f64,
    pub(crate) alignment: i32,
    pub(crate) margin_l: i32,
    pub(crate) margin_r: i32,
    pub(crate) margin_v: i32,
    pub(crate) encoding: i32,
    pub(crate) raw_line: Option<String>,
}

impl Default for AssStyle {
    fn default() -> Self {
        Self {
            name: "Default".to_owned(),
            fontname: "Arial".to_owned(),
            fontsize: 68.0,
            primary_colour: "&H00FFFFFF".to_owned(),
            secondary_colour: "&H000000FF".to_owned(),
            outline_colour: "&H00000000".to_owned(),
            back_colour: "&H00000000".to_owned(),
            bold: 0,
            italic: 0,
            underline: 0,
            strike_out: 0,
            scale_x: 100.0,
            scale_y: 100.0,
            spacing: 0.0,
            angle: 0.0,
            border_style: 1,
            outline: 3.5,
            shadow: 1.5,
            alignment: 2,
            margin_l: 96,
            margin_r: 96,
            margin_v: 55,
            encoding: 1,
            raw_line: None,
        }
    }
}

impl AssStyle {
    /// Legacy ASS/SSA parser fallback used when an imported `Style:` line omits columns.
    #[must_use]
    pub fn parser_fallback() -> Self {
        Self {
            fontsize: 48.0,
            outline: 2.0,
            shadow: 2.0,
            margin_l: 10,
            margin_r: 10,
            margin_v: 10,
            ..Self::default()
        }
    }
}

#[allow(missing_docs)]
impl AssStyle {
    #[inline]
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
    #[inline]
    pub fn set_name(&mut self, value: impl Into<String>) {
        self.name = value.into();
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub fn fontname(&self) -> &str {
        &self.fontname
    }
    #[inline]
    pub fn set_fontname(&mut self, value: impl Into<String>) {
        self.fontname = value.into();
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub const fn fontsize(&self) -> f64 {
        self.fontsize
    }
    #[inline]
    pub fn set_fontsize(&mut self, value: f64) {
        self.fontsize = value;
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub fn primary_colour(&self) -> &str {
        &self.primary_colour
    }
    #[inline]
    pub fn set_primary_colour(&mut self, value: impl Into<String>) {
        self.primary_colour = value.into();
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub fn secondary_colour(&self) -> &str {
        &self.secondary_colour
    }
    #[inline]
    pub fn set_secondary_colour(&mut self, value: impl Into<String>) {
        self.secondary_colour = value.into();
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub fn outline_colour(&self) -> &str {
        &self.outline_colour
    }
    #[inline]
    pub fn set_outline_colour(&mut self, value: impl Into<String>) {
        self.outline_colour = value.into();
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub fn back_colour(&self) -> &str {
        &self.back_colour
    }
    #[inline]
    pub fn set_back_colour(&mut self, value: impl Into<String>) {
        self.back_colour = value.into();
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub const fn bold(&self) -> i32 {
        self.bold
    }
    #[inline]
    pub fn set_bold(&mut self, value: i32) {
        self.bold = value;
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub const fn italic(&self) -> i32 {
        self.italic
    }
    #[inline]
    pub fn set_italic(&mut self, value: i32) {
        self.italic = value;
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub const fn underline(&self) -> i32 {
        self.underline
    }
    #[inline]
    pub fn set_underline(&mut self, value: i32) {
        self.underline = value;
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub const fn strike_out(&self) -> i32 {
        self.strike_out
    }
    #[inline]
    pub fn set_strike_out(&mut self, value: i32) {
        self.strike_out = value;
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub const fn scale_x(&self) -> f64 {
        self.scale_x
    }
    #[inline]
    pub fn set_scale_x(&mut self, value: f64) {
        self.scale_x = value;
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub const fn scale_y(&self) -> f64 {
        self.scale_y
    }
    #[inline]
    pub fn set_scale_y(&mut self, value: f64) {
        self.scale_y = value;
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub const fn spacing(&self) -> f64 {
        self.spacing
    }
    #[inline]
    pub fn set_spacing(&mut self, value: f64) {
        self.spacing = value;
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub const fn angle(&self) -> f64 {
        self.angle
    }
    #[inline]
    pub fn set_angle(&mut self, value: f64) {
        self.angle = value;
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub const fn border_style(&self) -> i32 {
        self.border_style
    }
    #[inline]
    pub fn set_border_style(&mut self, value: i32) {
        self.border_style = value;
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub const fn outline(&self) -> f64 {
        self.outline
    }
    #[inline]
    pub fn set_outline(&mut self, value: f64) {
        self.outline = value;
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub const fn shadow(&self) -> f64 {
        self.shadow
    }
    #[inline]
    pub fn set_shadow(&mut self, value: f64) {
        self.shadow = value;
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub const fn alignment(&self) -> i32 {
        self.alignment
    }
    #[inline]
    pub fn set_alignment(&mut self, value: i32) {
        self.alignment = value;
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub const fn margin_l(&self) -> i32 {
        self.margin_l
    }
    #[inline]
    pub fn set_margin_l(&mut self, value: i32) {
        self.margin_l = value;
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub const fn margin_r(&self) -> i32 {
        self.margin_r
    }
    #[inline]
    pub fn set_margin_r(&mut self, value: i32) {
        self.margin_r = value;
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub const fn margin_v(&self) -> i32 {
        self.margin_v
    }
    #[inline]
    pub fn set_margin_v(&mut self, value: i32) {
        self.margin_v = value;
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub const fn encoding(&self) -> i32 {
        self.encoding
    }
    #[inline]
    pub fn set_encoding(&mut self, value: i32) {
        self.encoding = value;
        self.raw_line = None;
    }

    /// Returns `true` if this style still holds an uninvalidated verbatim source line.
    #[inline]
    #[must_use]
    pub const fn has_cached_raw_line(&self) -> bool {
        self.raw_line.is_some()
    }
}

/// `[Events]` section preserving custom `Format:` order and raw non-event lines.
///
/// Maintains a private `event_positions` index mapping each logical event index to its position in
/// `entries`, guaranteeing O(1) `get_event`, `get_event_mut`, `event_count`, and
/// `entry_index_of_event` even when comments, blank lines, or raw lines are interleaved.
#[derive(Debug, Clone)]
pub struct EventsSection {
    pub header: String,
    pub format: Vec<String>,
    /// Original `Format: ...` line if present, for byte-identical serialization.
    pub raw_format_line: Option<String>,
    /// Comments, blank lines, or raw lines that appeared before the `Format:` line.
    pre_format_entries: Vec<EventEntry>,
    entries: Vec<EventEntry>,
    /// Strictly-ascending entry indices of every `EventEntry::Event(_)` in `entries` (32-bit for L2 cache density).
    event_positions: Vec<u32>,
    emit_format_if_missing: bool,
}

impl PartialEq for EventsSection {
    fn eq(&self, other: &Self) -> bool {
        self.header == other.header
            && self.format == other.format
            && self.raw_format_line == other.raw_format_line
            && self.pre_format_entries == other.pre_format_entries
            && self.entries == other.entries
    }
}

impl Eq for EventsSection {}

#[inline]
fn to_u32_pos(pos: usize) -> u32 {
    u32::try_from(pos).unwrap_or(u32::MAX)
}

impl EventsSection {
    /// Creates an empty `[Events]` section with default V4+ columns.
    #[must_use]
    pub fn new(header: impl Into<String>) -> Self {
        Self {
            header: header.into(),
            format: DEFAULT_EVENT_FORMAT
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            raw_format_line: None,
            pre_format_entries: Vec::new(),
            entries: Vec::new(),
            event_positions: Vec::new(),
            emit_format_if_missing: true,
        }
    }

    pub(crate) fn new_parsed(header: impl Into<String>) -> Self {
        Self {
            header: header.into(),
            format: DEFAULT_EVENT_FORMAT
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            raw_format_line: None,
            pre_format_entries: Vec::new(),
            entries: Vec::new(),
            event_positions: Vec::new(),
            emit_format_if_missing: false,
        }
    }

    /// Borrows entries (comments, blank lines, or raw lines) that appeared before `Format:`.
    #[inline]
    #[must_use]
    pub fn pre_format_entries(&self) -> &[EventEntry] {
        &self.pre_format_entries
    }

    /// Returns `true` if a missing `Format:` line should be synthesized during serialization.
    #[inline]
    #[must_use]
    pub const fn should_emit_format_if_missing(&self) -> bool {
        self.emit_format_if_missing
    }

    pub(crate) fn move_entries_to_pre_format(&mut self) {
        self.pre_format_entries = std::mem::take(&mut self.entries);
        self.event_positions.clear();
    }

    #[inline]
    pub(crate) fn push_entry_parsed(&mut self, entry: EventEntry) {
        if matches!(entry, EventEntry::Event(_)) {
            self.event_positions.push(to_u32_pos(self.entries.len()));
        }
        self.entries.push(entry);
    }

    #[inline]
    pub(crate) fn push_event_parsed(&mut self, event: AssEvent) {
        self.event_positions.push(to_u32_pos(self.entries.len()));
        self.entries.push(EventEntry::Event(event));
    }

    fn rebuild_event_positions(&mut self) {
        self.event_positions.clear();
        for (i, entry) in self.entries.iter().enumerate() {
            if matches!(entry, EventEntry::Event(_)) {
                self.event_positions.push(to_u32_pos(i));
            }
        }
    }

    /// Borrows all raw and parsed entries in serialization order.
    #[inline]
    #[must_use]
    pub fn entries(&self) -> &[EventEntry] {
        &self.entries
    }

    /// Returns the total number of entries (events + comments + blank + raw lines).
    #[inline]
    #[must_use]
    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    /// Reserves capacity for at least `additional` more entries.
    pub fn reserve_entries(&mut self, additional: usize) {
        self.entries.reserve(additional);
        self.event_positions.reserve(additional);
    }

    /// Appends a single entry (event, comment, blank, or raw line), keeping the O(1) index valid.
    #[inline]
    pub fn push_entry(&mut self, entry: EventEntry) {
        self.emit_format_if_missing = true;
        if matches!(entry, EventEntry::Event(_)) {
            self.event_positions.push(to_u32_pos(self.entries.len()));
        }
        self.entries.push(entry);
    }

    /// Appends a parsed `AssEvent` to the end of `[Events]`, keeping the O(1) index valid.
    #[inline]
    pub fn push_event(&mut self, event: AssEvent) {
        self.emit_format_if_missing = true;
        self.event_positions.push(to_u32_pos(self.entries.len()));
        self.entries.push(EventEntry::Event(event));
    }

    /// Appends a batch of `AssEvent` items to the end of `[Events]` in one reservation pass.
    pub fn extend_events(&mut self, events: Vec<AssEvent>) {
        if events.is_empty() {
            return;
        }
        self.emit_format_if_missing = true;
        let base = self.entries.len();
        let count = events.len();
        self.event_positions.reserve(count);
        self.entries.reserve(count);
        self.event_positions
            .extend((base..base + count).map(to_u32_pos));
        self.entries
            .extend(events.into_iter().map(EventEntry::Event));
    }

    /// Removes all entries and clears the event index.
    pub fn clear(&mut self) {
        self.emit_format_if_missing = true;
        self.entries.clear();
        self.event_positions.clear();
    }

    /// Replaces all entries and rebuilds the O(1) event index.
    pub fn set_entries(&mut self, entries: Vec<EventEntry>) {
        self.emit_format_if_missing = true;
        self.entries = entries;
        self.rebuild_event_positions();
    }

    /// Retains only entries matching `f`, preserving order and rebuilding the O(1) event index.
    pub fn retain_entries<F>(&mut self, f: F)
    where
        F: FnMut(&EventEntry) -> bool,
    {
        self.emit_format_if_missing = true;
        self.entries.retain(f);
        self.rebuild_event_positions();
    }

    /// Iterates over parsed `AssEvent` items.
    pub fn events(&self) -> impl Iterator<Item = &AssEvent> {
        self.entries.iter().filter_map(|e| match e {
            EventEntry::Event(ev) => Some(ev),
            _ => None,
        })
    }

    /// Iterates mutably over parsed `AssEvent` items (never alters entry kinds or index validity).
    pub fn events_mut(&mut self) -> impl Iterator<Item = &mut AssEvent> {
        self.emit_format_if_missing = true;
        self.entries.iter_mut().filter_map(|e| match e {
            EventEntry::Event(ev) => Some(ev),
            _ => None,
        })
    }

    /// Returns the number of `AssEvent` items in O(1).
    #[inline]
    #[must_use]
    pub fn event_count(&self) -> usize {
        self.event_positions.len()
    }

    /// Maps logical event index `idx` to its position in `entries()` in O(1).
    #[inline]
    #[must_use]
    pub fn entry_index_of_event(&self, idx: usize) -> Option<usize> {
        self.event_positions.get(idx).map(|&p| p as usize)
    }

    /// Gets an event by logical event index in O(1).
    #[inline]
    #[must_use]
    pub fn get_event(&self, idx: usize) -> Option<&AssEvent> {
        let entry_idx = *self.event_positions.get(idx)? as usize;
        match self.entries.get(entry_idx)? {
            EventEntry::Event(ev) => Some(ev),
            _ => None,
        }
    }

    /// Returns mutable access to raw entries only when every entry in `entries` is a parsed
    /// `EventEntry::Event` in 1-to-1 order (`entries.len() == event_positions.len()`).
    #[inline]
    pub fn entries_mut_dense(&mut self) -> Option<&mut [EventEntry]> {
        if self.entries.len() == self.event_positions.len() {
            self.emit_format_if_missing = true;
            Some(&mut self.entries)
        } else {
            None
        }
    }

    /// Compacts events in a single pass, retaining every event for which `keep(&mut ev)` returns
    /// `true` and updating `event_positions` in place. Returns the number of removed events.
    #[inline]
    pub fn retain_events_in_place(&mut self, mut keep: impl FnMut(&mut AssEvent) -> bool) -> usize {
        self.emit_format_if_missing = true;
        if self.entries.len() == self.event_positions.len() {
            let before = self.entries.len();
            self.entries.retain_mut(|entry| match entry {
                EventEntry::Event(ev) => keep(ev),
                _ => true,
            });
            let after = self.entries.len();
            let removed = before - after;
            if removed > 0 {
                self.event_positions.truncate(after);
            }
            return removed;
        }
        let mut w = 0usize;
        let mut removed = 0usize;
        let n = self.entries.len();
        self.event_positions.clear();
        for r in 0..n {
            let keep_it = match &mut self.entries[r] {
                EventEntry::Event(ev) => {
                    let ok = keep(ev);
                    if ok {
                        self.event_positions.push(to_u32_pos(w));
                    } else {
                        removed += 1;
                    }
                    ok
                }
                _ => true,
            };
            if keep_it {
                if w != r {
                    self.entries.swap(w, r);
                }
                w += 1;
            }
        }
        if removed > 0 {
            self.entries.truncate(w);
        }
        removed
    }

    /// Gets a mutable event by logical event index in O(1).
    #[inline]
    pub fn get_event_mut(&mut self, idx: usize) -> Option<&mut AssEvent> {
        let entry = if self.entries.len() == self.event_positions.len() {
            self.entries.get_mut(idx)?
        } else {
            let entry_idx = *self.event_positions.get(idx)? as usize;
            self.entries.get_mut(entry_idx)?
        };
        self.emit_format_if_missing = true;
        match entry {
            EventEntry::Event(ev) => Some(ev),
            _ => None,
        }
    }

    /// Inserts an event at logical index `idx` (clamped to `event_count()`), preserving raw/comment
    /// line order and keeping the O(1) index valid.
    pub fn insert_event(&mut self, idx: usize, event: AssEvent) {
        self.emit_format_if_missing = true;
        let clamped_idx = idx.min(self.event_positions.len());
        let entry_pos = if let Some(&pos) = self.event_positions.get(clamped_idx) {
            pos as usize
        } else {
            self.entries
                .iter()
                .rposition(|e| !matches!(e, EventEntry::Blank))
                .map_or(0, |i| i + 1)
        };
        self.entries.insert(entry_pos, EventEntry::Event(event));
        self.event_positions
            .insert(clamped_idx, to_u32_pos(entry_pos));
        for pos in &mut self.event_positions[clamped_idx + 1..] {
            *pos += 1;
        }
    }

    /// Removes and returns the event at logical index `idx`, preserving raw/comment lines and
    /// keeping the O(1) index valid.
    pub fn remove_event(&mut self, idx: usize) -> Option<AssEvent> {
        let entry_pos = *self.event_positions.get(idx)? as usize;
        self.emit_format_if_missing = true;
        let removed = match self.entries.remove(entry_pos) {
            EventEntry::Event(ev) => Some(ev),
            _ => None,
        };
        self.event_positions.remove(idx);
        for pos in &mut self.event_positions[idx..] {
            *pos -= 1;
        }
        removed
    }

    /// Reorders parsed `AssEvent` entries in-place according to `order`, where `after[dst] = before[order[dst]]`.
    /// Raw, comment, and blank lines remain in their exact positions.
    ///
    /// # Errors
    /// Returns [`crate::AssError::InvalidPermutation`] if `order` does not match the event count or is not a valid permutation.
    pub fn permute_events(&mut self, order: &[usize]) -> Result<(), crate::AssError> {
        let n = order.len();
        if self.event_positions.len() != n {
            return Err(crate::AssError::InvalidPermutation(n));
        }

        let mut unvisited = vec![false; n];
        for &src in order {
            if src >= n || unvisited[src] {
                return Err(crate::AssError::InvalidPermutation(n));
            }
            unvisited[src] = true;
        }

        self.emit_format_if_missing = true;
        // In-place cycle decomposition reuses `unvisited` (all entries currently true).
        for start in 0..n {
            if !unvisited[start] {
                continue;
            }
            unvisited[start] = false;
            if order[start] == start {
                continue;
            }
            let start_entry_idx = self.event_positions[start] as usize;
            let saved = std::mem::replace(&mut self.entries[start_entry_idx], EventEntry::Blank);
            let mut cur = start;
            loop {
                let src = order[cur];
                let cur_entry_idx = self.event_positions[cur] as usize;
                if src == start {
                    self.entries[cur_entry_idx] = saved;
                    break;
                }
                let src_entry_idx = self.event_positions[src] as usize;
                let moved = std::mem::replace(&mut self.entries[src_entry_idx], EventEntry::Blank);
                self.entries[cur_entry_idx] = moved;
                unvisited[src] = false;
                cur = src;
            }
        }
        Ok(())
    }

    /// Removes all events at sorted strictly-ascending logical indices in O(N) time.
    ///
    /// # Errors
    /// Returns [`crate::AssError::EventIndexOutOfRange`] if `sorted_indices` is not strictly ascending or contains an index out of bounds.
    pub fn remove_events_by_sorted_indices(
        &mut self,
        sorted_indices: &[usize],
    ) -> Result<(), crate::AssError> {
        if sorted_indices.is_empty() {
            return Ok(());
        }
        let mut prev = None;
        for &idx in sorted_indices {
            if let Some(p) = prev
                && idx <= p
            {
                return Err(crate::AssError::EventIndexOutOfRange(idx));
            }
            prev = Some(idx);
        }

        let ev_count = self.event_positions.len();
        if let Some(&last) = sorted_indices.last()
            && last >= ev_count
        {
            return Err(crate::AssError::EventIndexOutOfRange(last));
        }

        self.emit_format_if_missing = true;
        let mut k = 0usize;
        let mut w = 0usize;
        let mut ev_idx = 0usize;
        self.event_positions.clear();
        for r in 0..self.entries.len() {
            let is_event = matches!(self.entries[r], EventEntry::Event(_));
            if is_event {
                let drop_this = k < sorted_indices.len() && sorted_indices[k] == ev_idx;
                ev_idx += 1;
                if drop_this {
                    k += 1;
                    continue;
                }
                self.event_positions.push(to_u32_pos(w));
            }
            if w != r {
                self.entries.swap(w, r);
            }
            w += 1;
        }
        self.entries.truncate(w);
        Ok(())
    }

    /// Inserts `(logical_index, event)` pairs (sorted strictly ascending by `logical_index`) in O(N).
    ///
    /// # Errors
    /// Returns [`crate::AssError::EventIndexOutOfRange`] if `items` is not strictly ascending by index or any target index exceeds the resulting event count.
    pub fn insert_events_sorted(
        &mut self,
        items: &[(usize, AssEvent)],
    ) -> Result<(), crate::AssError> {
        if items.is_empty() {
            return Ok(());
        }
        let total_after = self.event_positions.len() + items.len();
        let mut prev = None;
        for (idx, _) in items {
            if *idx >= total_after {
                return Err(crate::AssError::EventIndexOutOfRange(*idx));
            }
            if let Some(p) = prev
                && *idx <= p
            {
                return Err(crate::AssError::EventIndexOutOfRange(*idx));
            }
            prev = Some(*idx);
        }

        self.emit_format_if_missing = true;
        let old = std::mem::take(&mut self.entries);
        let trailing_blanks_start = old
            .iter()
            .rposition(|e| !matches!(e, EventEntry::Blank))
            .map_or(0, |i| i + 1);
        let mut merged = Vec::with_capacity(old.len() + items.len());
        self.event_positions.clear();
        self.event_positions.reserve(total_after);
        let mut k = 0usize;
        let mut out_ev_idx = 0usize;

        for (pos, entry) in old.into_iter().enumerate() {
            if pos >= trailing_blanks_start {
                while k < items.len() {
                    self.event_positions.push(to_u32_pos(merged.len()));
                    merged.push(EventEntry::Event(items[k].1.clone()));
                    k += 1;
                }
                merged.push(entry);
                continue;
            }
            let is_event = matches!(entry, EventEntry::Event(_));
            if is_event {
                while k < items.len() && items[k].0 == out_ev_idx {
                    self.event_positions.push(to_u32_pos(merged.len()));
                    merged.push(EventEntry::Event(items[k].1.clone()));
                    out_ev_idx += 1;
                    k += 1;
                }
                self.event_positions.push(to_u32_pos(merged.len()));
                out_ev_idx += 1;
            }
            merged.push(entry);
        }
        while k < items.len() {
            self.event_positions.push(to_u32_pos(merged.len()));
            merged.push(EventEntry::Event(items[k].1.clone()));
            k += 1;
        }
        self.entries = merged;
        Ok(())
    }
}

/// Single line inside `[Events]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventEntry {
    Event(AssEvent),
    Comment(String),
    Blank,
    Raw(String),
}

/// Event line kind (`Dialogue` or `Comment`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EventKind {
    #[default]
    Dialogue,
    Comment,
}

impl EventKind {
    /// Returns the ASS line prefix (`"Dialogue"` or `"Comment"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dialogue => "Dialogue",
            Self::Comment => "Comment",
        }
    }
}

/// Unknown pre-Text CSV cell. Both ordinal and header matter: repeated
/// column names are allowed and another format can use the same ordinal.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct EventExtraField {
    pub(crate) column: usize,
    pub(crate) header: Arc<str>,
    pub(crate) value: SmallStr,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct EventExtension {
    effect: SmallStr,
    fields: Arc<Vec<EventExtraField>>,
}

/// Single ASS event line (`Dialogue:` or `Comment:`).
///
/// All fields are mutated exclusively through setters (or `EditCommand`), which automatically
/// invalidate the private `raw_line` cache.
#[derive(Debug, Eq)]
pub struct AssEvent {
    pub(crate) stable_id: u64,
    pub(crate) kind: EventKind,
    pub(crate) clean_flags: u8,
    pub(crate) layer: i32,
    pub(crate) start: AssTime,
    pub(crate) end: AssTime,
    pub(crate) style: SmallStr,
    pub(crate) name: SmallStr,
    pub(crate) margin_l: i32,
    pub(crate) margin_r: i32,
    pub(crate) margin_v: i32,
    pub(crate) effect: SmallStr,
    pub(crate) text: String,
    pub(crate) raw_line: Option<Box<str>>,
}

impl AssEvent {
    pub(crate) fn set_extra_fields(&mut self, fields: Vec<EventExtraField>) {
        let effect = std::mem::take(&mut self.effect);
        self.effect = SmallStr::Extended(Arc::new(EventExtension {
            effect,
            fields: Arc::new(fields),
        }));
    }

    pub(crate) fn extra_fields(&self) -> &[EventExtraField] {
        if let SmallStr::Extended(data) = &self.effect {
            &data.fields
        } else {
            &[]
        }
    }

    #[inline]
    pub(crate) fn replace_effect(&mut self, effect: SmallStr) {
        if let SmallStr::Extended(data) = &mut self.effect {
            Arc::make_mut(data).effect = effect;
        } else {
            self.effect = effect;
        }
    }
}

impl Clone for AssEvent {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            stable_id: self.stable_id,
            kind: self.kind,
            clean_flags: self.clean_flags,
            layer: self.layer,
            start: self.start,
            end: self.end,
            style: self.style.clone(),
            name: self.name.clone(),
            margin_l: self.margin_l,
            margin_r: self.margin_r,
            margin_v: self.margin_v,
            effect: self.effect.clone(),
            text: self.text.clone(),
            raw_line: self.raw_line.clone(),
        }
    }
}

impl PartialEq for AssEvent {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.layer == other.layer
            && self.start == other.start
            && self.end == other.end
            && self.style == other.style
            && self.name == other.name
            && self.margin_l == other.margin_l
            && self.margin_r == other.margin_r
            && self.margin_v == other.margin_v
            && self.effect == other.effect
            && self.text == other.text
            && self.raw_line == other.raw_line
    }
}

impl Default for AssEvent {
    fn default() -> Self {
        Self {
            stable_id: next_event_id(),
            kind: EventKind::Dialogue,
            clean_flags: CLEAN_TEXT_NO_CRLF | CLEAN_CSV_FIELDS,
            layer: 0,
            start: AssTime::ZERO,
            end: AssTime::from_cs(500),
            style: SmallStr::DEFAULT_STYLE,
            name: SmallStr::EMPTY,
            margin_l: 0,
            margin_r: 0,
            margin_v: 0,
            effect: SmallStr::EMPTY,
            text: String::new(),
            raw_line: None,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum CsvField {
    Style,
    Name,
    Effect,
}

#[allow(missing_docs)]
impl AssEvent {
    #[inline]
    pub(crate) fn update_csv_clean_after(&mut self, field_dirty: bool, edited: CsvField) {
        if field_dirty {
            self.clean_flags &= !CLEAN_CSV_FIELDS;
        } else if (self.clean_flags & CLEAN_CSV_FIELDS) == 0 {
            let others_clean = match edited {
                CsvField::Style => {
                    !crate::serializer::has_csv_forbidden(self.name.as_bytes())
                        && !crate::serializer::has_csv_forbidden(self.effect.as_bytes())
                }
                CsvField::Name => {
                    !crate::serializer::has_csv_forbidden(self.style.as_bytes())
                        && !crate::serializer::has_csv_forbidden(self.effect.as_bytes())
                }
                CsvField::Effect => {
                    !crate::serializer::has_csv_forbidden(self.style.as_bytes())
                        && !crate::serializer::has_csv_forbidden(self.name.as_bytes())
                }
            };
            if others_clean {
                self.clean_flags |= CLEAN_CSV_FIELDS;
            }
        }
    }

    /// Creates a new `Dialogue` event with the given start, end, and text.
    #[must_use]
    pub fn dialogue(start: AssTime, end: AssTime, text: impl Into<String>) -> Self {
        let text = text.into();
        let clean_flags = CLEAN_CSV_FIELDS | extradata_prefix_flag(&text);
        Self {
            clean_flags,
            start,
            end,
            text,
            ..Self::default()
        }
    }

    /// Creates a generated `Dialogue` event with `Effect = "fx"` directly in one pass, avoiding
    /// redundant setter calls and intermediate allocations on karaoke template emission hot paths.
    #[inline]
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn dialogue_fx(
        layer: i32,
        start: AssTime,
        end: AssTime,
        style: &str,
        name: &str,
        margin_l: i32,
        margin_r: i32,
        margin_v: i32,
        text: String,
    ) -> Self {
        let is_default_style = style == "Default";
        let is_empty_name = name.is_empty();
        let dirty_csv = (!is_default_style
            && crate::serializer::has_csv_forbidden(style.as_bytes()))
            || (!is_empty_name && crate::serializer::has_csv_forbidden(name.as_bytes()));
        let clean_flags =
            (if dirty_csv { 0 } else { CLEAN_CSV_FIELDS }) | extradata_prefix_flag(&text);
        Self {
            stable_id: next_event_id(),
            kind: EventKind::Dialogue,
            clean_flags,
            layer,
            start,
            end,
            style: if is_default_style {
                SmallStr::DEFAULT_STYLE
            } else {
                SmallStr::from_str_slice(style)
            },
            name: if is_empty_name {
                SmallStr::EMPTY
            } else {
                SmallStr::from_str_slice(name)
            },
            margin_l,
            margin_r,
            margin_v,
            effect: SmallStr::FX,
            text,
            raw_line: None,
        }
    }

    /// Stable per-line identifier preserved across clones, edits, folding, filtering, and reorders.
    #[inline]
    #[must_use]
    pub const fn stable_id(&self) -> u64 {
        self.stable_id
    }

    /// Clones this event as a distinct line with a fresh [`Self::stable_id`].
    #[must_use]
    pub fn clone_with_new_id(&self) -> Self {
        let mut cloned = self.clone();
        cloned.stable_id = next_event_id();
        cloned
    }

    #[inline]
    #[must_use]
    pub const fn kind(&self) -> EventKind {
        self.kind
    }
    #[inline]
    pub fn set_kind(&mut self, value: EventKind) {
        self.kind = value;
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub const fn layer(&self) -> i32 {
        self.layer
    }
    #[inline]
    pub fn set_layer(&mut self, value: i32) {
        self.layer = value;
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub const fn start(&self) -> AssTime {
        self.start
    }
    #[inline]
    pub fn set_start(&mut self, value: AssTime) {
        self.start = value;
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub const fn end(&self) -> AssTime {
        self.end
    }
    #[inline]
    pub fn set_end(&mut self, value: AssTime) {
        self.end = value;
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub fn style(&self) -> &str {
        self.style.as_str()
    }
    #[inline]
    pub fn set_style(&mut self, value: impl Into<String>) {
        let value = value.into();
        let dirty = crate::serializer::has_csv_forbidden(value.as_bytes());
        self.style = SmallStr::from_string(value);
        self.update_csv_clean_after(dirty, CsvField::Style);
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub fn name(&self) -> &str {
        self.name.as_str()
    }
    #[inline]
    pub fn set_name(&mut self, value: impl Into<String>) {
        let value = value.into();
        let dirty = crate::serializer::has_csv_forbidden(value.as_bytes());
        self.name = SmallStr::from_string(value);
        self.update_csv_clean_after(dirty, CsvField::Name);
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub const fn margin_l(&self) -> i32 {
        self.margin_l
    }
    #[inline]
    pub fn set_margin_l(&mut self, value: i32) {
        self.margin_l = value;
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub const fn margin_r(&self) -> i32 {
        self.margin_r
    }
    #[inline]
    pub fn set_margin_r(&mut self, value: i32) {
        self.margin_r = value;
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub const fn margin_v(&self) -> i32 {
        self.margin_v
    }
    #[inline]
    pub fn set_margin_v(&mut self, value: i32) {
        self.margin_v = value;
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub fn effect(&self) -> &str {
        self.effect.as_str()
    }
    #[inline]
    pub fn set_effect(&mut self, value: impl Into<String>) {
        let value = value.into();
        let dirty = crate::serializer::has_csv_forbidden(value.as_bytes());
        self.replace_effect(SmallStr::from_string(value));
        self.update_csv_clean_after(dirty, CsvField::Effect);
        self.raw_line = None;
    }

    #[inline]
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }
    #[inline]
    pub fn set_text(&mut self, value: impl Into<String>) {
        self.text = value.into();
        self.clean_flags = (self.clean_flags & !(CLEAN_TEXT_NO_CRLF | HAS_EXTRADATA_PREFIX))
            | extradata_prefix_flag(&self.text);
        self.raw_line = None;
    }

    /// Returns `true` if this event still holds an uninvalidated verbatim source line.
    #[inline]
    #[must_use]
    pub const fn has_cached_raw_line(&self) -> bool {
        self.raw_line.is_some()
    }
}

#[cfg(test)]
mod event_index_tests {
    use super::*;
    use crate::{parse_ass, serialize_ass};

    fn assert_index_invariant(sec: &EventsSection) {
        let expected: Vec<usize> = sec
            .entries()
            .iter()
            .enumerate()
            .filter_map(|(i, e)| matches!(e, EventEntry::Event(_)).then_some(i))
            .collect();
        assert_eq!(sec.event_count(), expected.len());
        for (logical, &entry_idx) in expected.iter().enumerate() {
            assert_eq!(sec.entry_index_of_event(logical), Some(entry_idx));
            let EventEntry::Event(expected_ev) = &sec.entries()[entry_idx] else {
                unreachable!()
            };
            assert_eq!(sec.get_event(logical), Some(expected_ev));
        }
        assert_eq!(sec.get_event(expected.len()), None);
    }

    #[test]
    fn interleaved_comments_and_raw_lines_keep_order_and_o1_index_under_every_mutation() {
        let raw = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n; header comment\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line 0\nRawUnknown: keep-me-1\n\nDialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,Line 1\n; mid comment\nDialogue: 0,0:00:05.00,0:00:06.00,Default,,0,0,0,,Line 2\nRawUnknown: keep-me-2\n";
        let mut script = parse_ass(raw).value;
        // Identical round-trip serialization before mutations.
        assert_eq!(serialize_ass(&script), raw);

        let sec = script.events_section_mut().expect("events");
        assert_index_invariant(sec);
        assert_eq!(sec.event_count(), 3);
        assert_eq!(sec.get_event(0).expect("e0").text(), "Line 0");
        assert_eq!(sec.get_event(1).expect("e1").text(), "Line 1");
        assert_eq!(sec.get_event(2).expect("e2").text(), "Line 2");

        // get_event_mut
        sec.get_event_mut(1).expect("m1").set_text("Line 1 edited");
        assert_index_invariant(sec);
        assert_eq!(sec.get_event(1).expect("e1").text(), "Line 1 edited");

        // insert_event in middle and at end
        sec.insert_event(
            1,
            AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(250), "Inserted 1"),
        );
        assert_index_invariant(sec);
        assert_eq!(sec.get_event(1).expect("ins1").text(), "Inserted 1");
        assert_eq!(sec.get_event(2).expect("old1").text(), "Line 1 edited");

        // remove_event
        let removed = sec.remove_event(1).expect("rm1");
        assert_eq!(removed.text(), "Inserted 1");
        assert_index_invariant(sec);

        // permute_events (reverse 3 events while raw/comment lines stay in place)
        sec.permute_events(&[2, 1, 0]).expect("permute");
        assert_index_invariant(sec);
        assert_eq!(sec.get_event(0).expect("p0").text(), "Line 2");
        assert_eq!(sec.get_event(2).expect("p2").text(), "Line 0");
        // Verify raw/comment lines stayed at their exact slots.
        assert_eq!(
            sec.entries()[0],
            EventEntry::Comment("; header comment".to_owned())
        );
        assert_eq!(
            sec.entries()[2],
            EventEntry::Raw("RawUnknown: keep-me-1".to_owned())
        );
        assert_eq!(
            sec.entries()[5],
            EventEntry::Comment("; mid comment".to_owned())
        );
        assert_eq!(
            sec.entries()[7],
            EventEntry::Raw("RawUnknown: keep-me-2".to_owned())
        );

        // insert_events_sorted & remove_events_by_sorted_indices
        sec.insert_events_sorted(&[
            (
                0,
                AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(50), "Head"),
            ),
            (
                4,
                AssEvent::dialogue(AssTime::from_cs(700), AssTime::from_cs(800), "Tail"),
            ),
        ])
        .expect("insert_sorted");
        assert_index_invariant(sec);
        assert_eq!(sec.event_count(), 5);
        assert_eq!(sec.get_event(0).expect("h").text(), "Head");
        assert_eq!(sec.get_event(4).expect("t").text(), "Tail");

        sec.remove_events_by_sorted_indices(&[0, 4])
            .expect("remove_sorted");
        assert_index_invariant(sec);
        assert_eq!(sec.event_count(), 3);

        // retain_entries keeping comments/raw and dropping Line 2
        sec.retain_entries(|e| !matches!(e, EventEntry::Event(ev) if ev.text() == "Line 2"));
        assert_index_invariant(sec);
        assert_eq!(sec.event_count(), 2);

        // clear + push_entry + push_event
        sec.clear();
        assert_index_invariant(sec);
        sec.push_entry(EventEntry::Comment("; fresh".to_owned()));
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(100),
            "Only",
        ));
        assert_index_invariant(sec);
        assert_eq!(sec.event_count(), 1);
        assert_eq!(sec.entry_index_of_event(0), Some(1));
    }

    #[test]
    fn retain_events_in_place_compacts_dense_and_sparse_preserving_event_positions() {
        let mut dense = EventsSection::new("[Events]");
        for i in 0..6u32 {
            let mut ev = AssEvent::dialogue(
                AssTime::from_cs(i * 100),
                AssTime::from_cs(i * 100 + 80),
                format!("ev{i}"),
            );
            if i % 2 == 1 {
                ev.set_effect("fx".to_owned());
            } else {
                ev.set_kind(EventKind::Comment);
                ev.set_effect("karaoke".to_owned());
            }
            dense.push_event(ev);
        }
        let removed = dense.retain_events_in_place(|ev| {
            if ev.effect() == "fx" {
                false
            } else {
                ev.set_kind(EventKind::Dialogue);
                true
            }
        });
        assert_eq!(removed, 3);
        assert_index_invariant(&dense);
        assert_eq!(dense.event_count(), 3);
        assert!(dense.entries_mut_dense().is_some());
        assert_eq!(dense.get_event(0).expect("0").text(), "ev0");
        assert_eq!(dense.get_event(1).expect("1").text(), "ev2");
        assert_eq!(dense.get_event(2).expect("2").text(), "ev4");
        assert_eq!(dense.get_event(1).expect("1").kind(), EventKind::Dialogue);

        let mut sparse = EventsSection::new("[Events]");
        sparse.push_entry(EventEntry::Comment("; header comment".to_owned()));
        let mut fx = AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(50), "drop");
        fx.set_effect("fx".to_owned());
        sparse.push_event(fx);
        sparse.push_entry(EventEntry::Raw("Unknown: keep".to_owned()));
        sparse.push_event(AssEvent::dialogue(
            AssTime::from_cs(50),
            AssTime::from_cs(100),
            "keep",
        ));
        let removed_sparse = sparse.retain_events_in_place(|ev| ev.effect() != "fx");
        assert_eq!(removed_sparse, 1);
        assert_index_invariant(&sparse);
        assert_eq!(sparse.event_count(), 1);
        assert_eq!(sparse.entry_index_of_event(0), Some(2));
    }

    #[test]
    fn ensure_events_section_mut_targets_same_section_as_events_section_when_duplicated() {
        let raw = "[Script Info]\nScriptType: v4.00+\n\n\
                   [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
                   Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,FirstSection\n\n\
                   [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
                   Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,SecondSection\n";
        let mut script = parse_ass(raw).value;
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(300),
                AssTime::from_cs(400),
                "Appended",
            ));
        let texts: Vec<&str> = script
            .events_section()
            .expect("events")
            .events()
            .map(AssEvent::text)
            .collect();
        assert_eq!(texts, vec!["SecondSection", "Appended"]);
    }

    #[test]
    fn event_clean_flags_preserved_on_clean_edits_and_cleared_on_dirty_values() {
        let s = AssTime::ZERO;
        let e = AssTime::from_cs(100);

        let mut ev = AssEvent::dialogue(s, e, "Line 0: Xin chào こんにちは");
        // CLEAN_TEXT_NO_CRLF is intentionally not eagerly scanned in dialogue()/set_text().
        assert_eq!(
            ev.clean_flags & (CLEAN_CSV_FIELDS | CLEAN_TEXT_NO_CRLF),
            CLEAN_CSV_FIELDS
        );

        ev.set_name("Speaker");
        assert_eq!(
            ev.clean_flags & (CLEAN_CSV_FIELDS | CLEAN_TEXT_NO_CRLF),
            CLEAN_CSV_FIELDS
        );
        ev.set_style("MainStyle");
        assert_ne!(ev.clean_flags & CLEAN_CSV_FIELDS, 0);
        ev.set_effect("fx");
        assert_ne!(ev.clean_flags & CLEAN_CSV_FIELDS, 0);

        // Dirty CSV field clears CLEAN_CSV_FIELDS.
        ev.set_name("bad,name");
        assert_eq!(ev.clean_flags & CLEAN_CSV_FIELDS, 0);

        // Fixing name when another CSV field is still dirty keeps CLEAN_CSV_FIELDS clear.
        ev.set_style("bad\nstyle");
        ev.set_name("Speaker");
        assert_eq!(ev.clean_flags & CLEAN_CSV_FIELDS, 0);

        // Fixing the last dirty CSV field restores CLEAN_CSV_FIELDS.
        ev.set_style("Default");
        assert_ne!(ev.clean_flags & CLEAN_CSV_FIELDS, 0);

        // Dirty newline in text keeps CLEAN_TEXT_NO_CRLF clear; set_text keeps CLEAN_CSV_FIELDS
        // intact while clearing CLEAN_TEXT_NO_CRLF without eager text scan.
        let dirty_ctor = AssEvent::dialogue(s, e, "line1\nline2");
        assert_ne!(dirty_ctor.clean_flags & CLEAN_CSV_FIELDS, 0);
        assert_eq!(dirty_ctor.clean_flags & CLEAN_TEXT_NO_CRLF, 0);

        ev.set_text("line1\r\nline2");
        assert_ne!(ev.clean_flags & CLEAN_CSV_FIELDS, 0);
        assert_eq!(ev.clean_flags & CLEAN_TEXT_NO_CRLF, 0);
        ev.set_text("clean line");
        assert_ne!(ev.clean_flags & CLEAN_CSV_FIELDS, 0);
        assert_eq!(ev.clean_flags & CLEAN_TEXT_NO_CRLF, 0);

        // Dirty values serialize identically sanitized, including when style/name cache applies.
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        let mut cached_style_ev = AssEvent::dialogue(s, e, "ok");
        cached_style_ev.set_name("Speaker");
        cached_style_ev.clean_flags &= !CLEAN_CSV_FIELDS; // force serializer cached-clean path
        sec.push_event(cached_style_ev);

        let mut cached_same_ev = AssEvent::dialogue(s, e, "ok2");
        cached_same_ev.set_name("Speaker");
        cached_same_ev.clean_flags &= !CLEAN_CSV_FIELDS;
        sec.push_event(cached_same_ev);

        let mut dirty_ev = AssEvent::dialogue(s, e, "line1\nline2");
        dirty_ev.set_name("bad,name");
        sec.push_event(dirty_ev);

        let mut dirty_nl_name = AssEvent::dialogue(s, e, "ok3");
        dirty_nl_name.set_name("bad\nname");
        sec.push_event(dirty_nl_name);

        let out = serialize_ass(&script);
        assert!(out.contains("Dialogue: 0,0:00:00.00,0:00:01.00,Default,Speaker,0,0,0,,ok"));
        assert!(out.contains("Dialogue: 0,0:00:00.00,0:00:01.00,Default,Speaker,0,0,0,,ok2"));
        assert!(
            out.contains("Dialogue: 0,0:00:00.00,0:00:01.00,Default,badname,0,0,0,,line1\\Nline2")
        );
        assert!(out.contains("Dialogue: 0,0:00:00.00,0:00:01.00,Default,badname,0,0,0,,ok3"));
    }
}
