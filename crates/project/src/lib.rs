//! Aegisub 3.5.1 `[Aegisub Project Garbage]` reader/writer and Windows/UNC path normalization.
//!
//! Reference behaviour (Aegisub 3.5.1 `src/project.cpp` & `src/ass_file.cpp`):
//! - Reads and updates `Audio File`, `Video File`, `Timecodes File`, `Keyframes File`,
//!   `Video AR Mode`, `Video AR Value`, `Video Zoom Percent`, `Scroll Position`, `Active Line`,
//!   `Video Position`, `Automation Scripts`, `Export Filters`, `Last Style Storage`, and
//!   `Export Encoding` (with `Audio URI` fallback when `Audio File` is absent).
//! - Preserves all unknown keys verbatim and never touches `[Events]`.
//! - Stores media paths relative to the script directory when on the same drive / UNC share,
//!   preserving Aegisub dummy markers (`?video`, `?audio`, `?dummy:...`) and resolving `?script`.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use ass_core::{KeyValueEntry, KeyValueSection, ScriptFile, Section};
use std::borrow::Cow;
use std::fmt::Write as _;

/// Canonical `[Aegisub Project Garbage]` keys as written by Aegisub 3.5.1.
pub mod keys {
    pub const AUDIO_FILE: &str = "Audio File";
    pub const AUDIO_URI: &str = "Audio URI";
    pub const VIDEO_FILE: &str = "Video File";
    pub const TIMECODES_FILE: &str = "Timecodes File";
    pub const KEYFRAMES_FILE: &str = "Keyframes File";
    pub const VIDEO_AR_MODE: &str = "Video AR Mode";
    pub const VIDEO_AR_VALUE: &str = "Video AR Value";
    pub const VIDEO_ZOOM_PERCENT: &str = "Video Zoom Percent";
    pub const SCROLL_POSITION: &str = "Scroll Position";
    pub const ACTIVE_LINE: &str = "Active Line";
    pub const VIDEO_POSITION: &str = "Video Position";
    pub const AUTOMATION_SCRIPTS: &str = "Automation Scripts";
    pub const EXPORT_FILTERS: &str = "Export Filters";
    pub const LAST_STYLE_STORAGE: &str = "Last Style Storage";
    pub const EXPORT_ENCODING: &str = "Export Encoding";
}

/// Typed UI-facing model of `[Aegisub Project Garbage]`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProjectLinks {
    pub audio_file: Option<String>,
    pub video_file: Option<String>,
    pub timecodes_file: Option<String>,
    pub keyframes_file: Option<String>,
    pub video_ar_mode: Option<i32>,
    pub video_ar_value: Option<f64>,
    pub video_zoom_percent: Option<f64>,
    pub scroll_position: Option<usize>,
    pub active_line: Option<usize>,
    pub video_position: Option<u32>,
    pub automation_scripts: Option<String>,
    pub export_filters: Option<String>,
    pub last_style_storage: Option<String>,
    pub export_encoding: Option<String>,
}

impl ProjectLinks {
    /// Returns `true` if every known field is `None`.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.audio_file.is_none()
            && self.video_file.is_none()
            && self.timecodes_file.is_none()
            && self.keyframes_file.is_none()
            && self.video_ar_mode.is_none()
            && self.video_ar_value.is_none()
            && self.video_zoom_percent.is_none()
            && self.scroll_position.is_none()
            && self.active_line.is_none()
            && self.video_position.is_none()
            && self.automation_scripts.is_none()
            && self.export_filters.is_none()
            && self.last_style_storage.is_none()
            && self.export_encoding.is_none()
    }
}

#[derive(Clone, Copy)]
#[repr(u8)]
enum KnownKey {
    AudioFile = 0,
    VideoFile = 1,
    TimecodesFile = 2,
    KeyframesFile = 3,
    VideoArMode = 4,
    VideoArValue = 5,
    VideoZoomPercent = 6,
    ScrollPosition = 7,
    ActiveLine = 8,
    VideoPosition = 9,
    AutomationScripts = 10,
    ExportFilters = 11,
    LastStyleStorage = 12,
    ExportEncoding = 13,
}

impl KnownKey {
    #[inline]
    fn from_key_str(k: &str) -> Option<Self> {
        match k.len() {
            10 if k.eq_ignore_ascii_case(keys::AUDIO_FILE) => Some(Self::AudioFile),
            10 if k.eq_ignore_ascii_case(keys::VIDEO_FILE) => Some(Self::VideoFile),
            11 if k.eq_ignore_ascii_case(keys::ACTIVE_LINE) => Some(Self::ActiveLine),
            13 if k.eq_ignore_ascii_case(keys::VIDEO_AR_MODE) => Some(Self::VideoArMode),
            14 if k.eq_ignore_ascii_case(keys::TIMECODES_FILE) => Some(Self::TimecodesFile),
            14 if k.eq_ignore_ascii_case(keys::KEYFRAMES_FILE) => Some(Self::KeyframesFile),
            14 if k.eq_ignore_ascii_case(keys::VIDEO_AR_VALUE) => Some(Self::VideoArValue),
            14 if k.eq_ignore_ascii_case(keys::VIDEO_POSITION) => Some(Self::VideoPosition),
            14 if k.eq_ignore_ascii_case(keys::EXPORT_FILTERS) => Some(Self::ExportFilters),
            15 if k.eq_ignore_ascii_case(keys::SCROLL_POSITION) => Some(Self::ScrollPosition),
            15 if k.eq_ignore_ascii_case(keys::EXPORT_ENCODING) => Some(Self::ExportEncoding),
            18 if k.eq_ignore_ascii_case(keys::VIDEO_ZOOM_PERCENT) => Some(Self::VideoZoomPercent),
            18 if k.eq_ignore_ascii_case(keys::AUTOMATION_SCRIPTS) => Some(Self::AutomationScripts),
            18 if k.eq_ignore_ascii_case(keys::LAST_STYLE_STORAGE) => Some(Self::LastStyleStorage),
            _ => None,
        }
    }

    #[inline]
    const fn bit(self) -> u16 {
        1u16 << (self as u8)
    }
}

/// Reads `[Aegisub Project Garbage]` from `script` without touching `[Events]`.
///
/// Values that are present but unparseable are dropped; use
/// [`read_project_links_with_warnings`] to learn which ones (the UI must show them).
#[must_use]
pub fn read_project_links(script: &ScriptFile) -> ProjectLinks {
    read_project_links_inner(script, None)
}

/// Like [`read_project_links`] but also returns one human-readable warning per key whose value
/// was present but could not be parsed (so a saved video position / zoom is not lost silently).
#[must_use]
pub fn read_project_links_with_warnings(script: &ScriptFile) -> (ProjectLinks, Vec<String>) {
    let mut warnings = Vec::new();
    let links = read_project_links_inner(script, Some(&mut warnings));
    (links, warnings)
}

fn read_project_links_inner(
    script: &ScriptFile,
    mut warnings: Option<&mut Vec<String>>,
) -> ProjectLinks {
    let Some(sec) = script.aegisub_garbage() else {
        return ProjectLinks::default();
    };
    let mut links = ProjectLinks::default();
    let mut seen: u16 = 0;
    let mut audio_uri_fallback: Option<&str> = None;

    for entry in &sec.entries {
        let KeyValueEntry::KeyValue { key, value, .. } = entry else {
            continue;
        };
        if let Some(known) = KnownKey::from_key_str(key) {
            let bit = known.bit();
            if (seen & bit) != 0 {
                continue;
            }
            seen |= bit;
            match known {
                KnownKey::AudioFile => links.audio_file = Some(value.clone()),
                KnownKey::VideoFile => links.video_file = Some(value.clone()),
                KnownKey::TimecodesFile => links.timecodes_file = Some(value.clone()),
                KnownKey::KeyframesFile => links.keyframes_file = Some(value.clone()),
                KnownKey::VideoArMode => {
                    links.video_ar_mode =
                        parse_int_or_warn(keys::VIDEO_AR_MODE, value, warnings.as_deref_mut());
                }
                KnownKey::VideoArValue => {
                    links.video_ar_value = parse_finite_f64_or_warn(
                        keys::VIDEO_AR_VALUE,
                        value,
                        warnings.as_deref_mut(),
                    );
                }
                KnownKey::VideoZoomPercent => {
                    links.video_zoom_percent = parse_finite_f64_or_warn(
                        keys::VIDEO_ZOOM_PERCENT,
                        value,
                        warnings.as_deref_mut(),
                    );
                }
                KnownKey::ScrollPosition => {
                    links.scroll_position =
                        parse_int_or_warn(keys::SCROLL_POSITION, value, warnings.as_deref_mut());
                }
                KnownKey::ActiveLine => {
                    links.active_line =
                        parse_int_or_warn(keys::ACTIVE_LINE, value, warnings.as_deref_mut());
                }
                KnownKey::VideoPosition => {
                    links.video_position =
                        parse_int_or_warn(keys::VIDEO_POSITION, value, warnings.as_deref_mut());
                }
                KnownKey::AutomationScripts => links.automation_scripts = Some(value.clone()),
                KnownKey::ExportFilters => links.export_filters = Some(value.clone()),
                KnownKey::LastStyleStorage => links.last_style_storage = Some(value.clone()),
                KnownKey::ExportEncoding => links.export_encoding = Some(value.clone()),
            }
        } else if audio_uri_fallback.is_none() && key.eq_ignore_ascii_case(keys::AUDIO_URI) {
            audio_uri_fallback = Some(value.as_str());
        }
    }

    if links.audio_file.is_none()
        && let Some(uri) = audio_uri_fallback
    {
        links.audio_file = Some(uri.to_owned());
    }

    links
}

#[inline]
fn parse_int_or_warn<T: std::str::FromStr>(
    key: &str,
    raw: &str,
    warnings: Option<&mut Vec<String>>,
) -> Option<T> {
    let trimmed = raw.trim();
    if let Ok(v) = trimmed.parse::<T>() {
        Some(v)
    } else {
        if let Some(w) = warnings {
            w.push(format!(
                "project key `{key}` has invalid value `{trimmed}`; it was ignored"
            ));
        }
        None
    }
}

#[inline]
fn parse_finite_f64_or_warn(
    key: &str,
    raw: &str,
    warnings: Option<&mut Vec<String>>,
) -> Option<f64> {
    let trimmed = raw.trim();
    if let Ok(v) = trimmed.parse::<f64>()
        && v.is_finite()
    {
        Some(v)
    } else {
        if let Some(w) = warnings {
            w.push(format!(
                "project key `{key}` has invalid value `{trimmed}`; it was ignored"
            ));
        }
        None
    }
}

#[inline]
fn insert_missing_str(
    sec: &mut KeyValueSection,
    seen: u16,
    known: KnownKey,
    key: &str,
    val: Option<&str>,
) {
    if (seen & known.bit()) == 0
        && let Some(v) = val
    {
        let clean = sanitize_single_line(v);
        insert_kv_before_trailing_blanks(sec, key, clean.as_ref());
    }
}

/// Result of computing `[Aegisub Project Garbage]` updates without cloning `[Events]` or `[Styles]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GarbageSectionPatch {
    Unchanged,
    Removed(usize),
    Replaced {
        index: usize,
        section: KeyValueSection,
        invalidate_line_endings: bool,
    },
    Inserted {
        index: usize,
        section: KeyValueSection,
    },
}

/// Computes an out-of-place [`GarbageSectionPatch`] for `script` and `links` without cloning `[Events]`.
#[must_use]
pub fn patch_project_garbage(script: &ScriptFile, links: &ProjectLinks) -> GarbageSectionPatch {
    let existing = script
        .sections
        .iter()
        .rposition(|s| matches!(s, Section::AegisubGarbage(_)));
    let Some(index) = existing else {
        if links.is_empty() {
            return GarbageSectionPatch::Unchanged;
        }
        let insert_pos = script
            .sections
            .iter()
            .rposition(|s| matches!(s, Section::ScriptInfo(_)))
            .map_or(0, |i| i + 1);
        let mut sec = KeyValueSection {
            header: "[Aegisub Project Garbage]".to_owned(),
            entries: vec![KeyValueEntry::Blank],
        };
        let (_, has_content) = write_project_links_in_section(&mut sec, links);
        return if has_content {
            GarbageSectionPatch::Inserted {
                index: insert_pos,
                section: sec,
            }
        } else {
            GarbageSectionPatch::Unchanged
        };
    };

    let Some(Section::AegisubGarbage(orig)) = script.sections.get(index) else {
        return GarbageSectionPatch::Unchanged;
    };
    let mut sec = orig.clone();
    let (line_count_changed, has_content) = write_project_links_in_section(&mut sec, links);
    if !has_content {
        GarbageSectionPatch::Removed(index)
    } else if sec == *orig {
        GarbageSectionPatch::Unchanged
    } else {
        GarbageSectionPatch::Replaced {
            index,
            section: sec,
            invalidate_line_endings: line_count_changed,
        }
    }
}

/// Writes `links` into `[Aegisub Project Garbage]` on `script`, preserving all unknown keys
/// and leaving untouched entries byte-identical (never touching `[Events]`).
///
/// Legacy `Audio URI` entries are removed on write (canonicalized to `Audio File` when
/// `links.audio_file` is `Some`, or cleared completely when `None`) so cleared audio is never
/// resurrected on subsequent reads.
pub fn write_project_links(script: &mut ScriptFile, links: &ProjectLinks) {
    // If nothing to write and section doesn't exist, keep script completely untouched.
    if links.is_empty() && script.aegisub_garbage().is_none() {
        return;
    }

    let initial_sections = script.sections.len();
    let sec = ensure_garbage_section_mut(script);
    let (line_count_changed, has_content) = write_project_links_in_section(sec, links);
    if !has_content {
        script
            .sections
            .retain(|s| !matches!(s, Section::AegisubGarbage(_)));
        script.line_endings = None;
    } else if script.sections.len() != initial_sections || line_count_changed {
        script.line_endings = None;
    }
}

#[allow(clippy::too_many_lines)]
fn write_project_links_in_section(sec: &mut KeyValueSection, links: &ProjectLinks) -> (bool, bool) {
    let mut seen: u16 = 0;
    let before_retain = sec.entries.len();

    // Single-pass in-place update, deduplication, legacy `Audio URI` removal, and removal of
    // cleared parseable keys.
    sec.entries.retain_mut(|entry| {
        let KeyValueEntry::KeyValue { key, value, .. } = entry else {
            return true;
        };
        if key.eq_ignore_ascii_case(keys::AUDIO_URI) {
            return false;
        }
        let Some(known) = KnownKey::from_key_str(key) else {
            return true;
        };
        let bit = known.bit();
        if (seen & bit) != 0 {
            return false;
        }
        match known {
            KnownKey::AudioFile => {
                update_opt_str_in_place(value, links.audio_file.as_deref(), &mut seen, bit)
            }
            KnownKey::VideoFile => {
                update_opt_str_in_place(value, links.video_file.as_deref(), &mut seen, bit)
            }
            KnownKey::TimecodesFile => {
                update_opt_str_in_place(value, links.timecodes_file.as_deref(), &mut seen, bit)
            }
            KnownKey::KeyframesFile => {
                update_opt_str_in_place(value, links.keyframes_file.as_deref(), &mut seen, bit)
            }
            KnownKey::AutomationScripts => {
                update_opt_str_in_place(value, links.automation_scripts.as_deref(), &mut seen, bit)
            }
            KnownKey::ExportFilters => {
                update_opt_str_in_place(value, links.export_filters.as_deref(), &mut seen, bit)
            }
            KnownKey::LastStyleStorage => {
                update_opt_str_in_place(value, links.last_style_storage.as_deref(), &mut seen, bit)
            }
            KnownKey::ExportEncoding => {
                update_opt_str_in_place(value, links.export_encoding.as_deref(), &mut seen, bit)
            }
            KnownKey::VideoArMode => {
                update_opt_int_in_place(value, links.video_ar_mode, &mut seen, bit)
            }
            KnownKey::ScrollPosition => {
                update_opt_int_in_place(value, links.scroll_position, &mut seen, bit)
            }
            KnownKey::ActiveLine => {
                update_opt_int_in_place(value, links.active_line, &mut seen, bit)
            }
            KnownKey::VideoPosition => {
                update_opt_int_in_place(value, links.video_position, &mut seen, bit)
            }
            KnownKey::VideoArValue => {
                update_opt_f64_in_place(value, links.video_ar_value, &mut seen, bit)
            }
            KnownKey::VideoZoomPercent => {
                update_opt_f64_in_place(value, links.video_zoom_percent, &mut seen, bit)
            }
        }
    });
    let before_inserts = sec.entries.len();

    insert_missing_str(
        sec,
        seen,
        KnownKey::AudioFile,
        keys::AUDIO_FILE,
        links.audio_file.as_deref(),
    );
    insert_missing_str(
        sec,
        seen,
        KnownKey::VideoFile,
        keys::VIDEO_FILE,
        links.video_file.as_deref(),
    );
    insert_missing_str(
        sec,
        seen,
        KnownKey::TimecodesFile,
        keys::TIMECODES_FILE,
        links.timecodes_file.as_deref(),
    );
    insert_missing_str(
        sec,
        seen,
        KnownKey::KeyframesFile,
        keys::KEYFRAMES_FILE,
        links.keyframes_file.as_deref(),
    );
    if (seen & KnownKey::VideoArMode.bit()) == 0
        && let Some(v) = links.video_ar_mode
    {
        insert_kv_before_trailing_blanks(sec, keys::VIDEO_AR_MODE, &v.to_string());
    }
    if (seen & KnownKey::VideoArValue.bit()) == 0
        && let Some(v) = links.video_ar_value
        && v.is_finite()
    {
        insert_kv_before_trailing_blanks(sec, keys::VIDEO_AR_VALUE, &format!("{v:.6}"));
    }
    if (seen & KnownKey::VideoZoomPercent.bit()) == 0
        && let Some(v) = links.video_zoom_percent
        && v.is_finite()
    {
        insert_kv_before_trailing_blanks(sec, keys::VIDEO_ZOOM_PERCENT, &format!("{v:.6}"));
    }
    if (seen & KnownKey::ScrollPosition.bit()) == 0
        && let Some(v) = links.scroll_position
    {
        insert_kv_before_trailing_blanks(sec, keys::SCROLL_POSITION, &v.to_string());
    }
    if (seen & KnownKey::ActiveLine.bit()) == 0
        && let Some(v) = links.active_line
    {
        insert_kv_before_trailing_blanks(sec, keys::ACTIVE_LINE, &v.to_string());
    }
    if (seen & KnownKey::VideoPosition.bit()) == 0
        && let Some(v) = links.video_position
    {
        insert_kv_before_trailing_blanks(sec, keys::VIDEO_POSITION, &v.to_string());
    }
    insert_missing_str(
        sec,
        seen,
        KnownKey::AutomationScripts,
        keys::AUTOMATION_SCRIPTS,
        links.automation_scripts.as_deref(),
    );
    insert_missing_str(
        sec,
        seen,
        KnownKey::ExportFilters,
        keys::EXPORT_FILTERS,
        links.export_filters.as_deref(),
    );
    insert_missing_str(
        sec,
        seen,
        KnownKey::LastStyleStorage,
        keys::LAST_STYLE_STORAGE,
        links.last_style_storage.as_deref(),
    );
    insert_missing_str(
        sec,
        seen,
        KnownKey::ExportEncoding,
        keys::EXPORT_ENCODING,
        links.export_encoding.as_deref(),
    );

    let line_count_changed = before_retain != before_inserts || sec.entries.len() != before_inserts;
    let has_content = sec
        .entries
        .iter()
        .any(|e| !matches!(e, KeyValueEntry::Blank));
    (line_count_changed, has_content)
}

#[inline]
fn update_opt_str_in_place(
    existing: &mut String,
    desired: Option<&str>,
    seen: &mut u16,
    bit: u16,
) -> bool {
    *seen |= bit;
    match desired {
        Some(v) => {
            let clean = sanitize_single_line(v);
            if existing.as_str() != clean.as_ref() {
                clean.as_ref().clone_into(existing);
            }
            true
        }
        None => false,
    }
}

#[inline]
fn update_opt_int_in_place<T: std::str::FromStr + std::fmt::Display + PartialEq + Copy>(
    existing: &mut String,
    desired: Option<T>,
    seen: &mut u16,
    bit: u16,
) -> bool {
    let parsed = existing.trim().parse::<T>().ok();
    match desired {
        Some(v) => {
            *seen |= bit;
            if parsed != Some(v) {
                existing.clear();
                let _ = write!(existing, "{v}");
            }
            true
        }
        None => {
            if parsed.is_some() {
                false
            } else {
                *seen |= bit;
                true
            }
        }
    }
}

#[inline]
fn update_opt_f64_in_place(
    existing: &mut String,
    desired: Option<f64>,
    seen: &mut u16,
    bit: u16,
) -> bool {
    let parsed = existing
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite());
    match desired {
        Some(v) => {
            *seen |= bit;
            if !v.is_finite() {
                return true;
            }
            if parsed.is_none_or(|e| (e - v).abs() > 5e-7) {
                existing.clear();
                let _ = write!(existing, "{v:.6}");
            }
            true
        }
        None => {
            if parsed.is_some() {
                false
            } else {
                *seen |= bit;
                true
            }
        }
    }
}

fn insert_kv_before_trailing_blanks(sec: &mut KeyValueSection, key: &str, value: &str) {
    let insert_pos = sec
        .entries
        .iter()
        .rposition(|e| !matches!(e, KeyValueEntry::Blank))
        .map_or(0, |i| i + 1);
    sec.entries.insert(
        insert_pos,
        KeyValueEntry::KeyValue {
            key: key.to_owned(),
            separator: ": ".to_owned(),
            value: value.to_owned(),
        },
    );
}

fn ensure_garbage_section_mut(script: &mut ScriptFile) -> &mut KeyValueSection {
    if let Some(pos) = script
        .sections
        .iter()
        .rposition(|s| matches!(s, Section::AegisubGarbage(_)))
    {
        match &mut script.sections[pos] {
            Section::AegisubGarbage(sec) => return sec,
            _ => unreachable!(),
        }
    }

    let insert_pos = script
        .sections
        .iter()
        .rposition(|s| matches!(s, Section::ScriptInfo(_)))
        .map_or(0, |i| i + 1);
    script.sections.insert(
        insert_pos,
        Section::AegisubGarbage(KeyValueSection {
            header: "[Aegisub Project Garbage]".to_owned(),
            entries: vec![KeyValueEntry::Blank],
        }),
    );
    match &mut script.sections[insert_pos] {
        Section::AegisubGarbage(sec) => sec,
        _ => unreachable!(),
    }
}

#[inline]
fn sanitize_single_line(s: &str) -> Cow<'_, str> {
    if !s.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return Cow::Borrowed(s);
    }
    Cow::Owned(
        s.chars()
            .filter(|&c| !matches!(c, '\r' | '\n' | '\0'))
            .collect(),
    )
}

/// Borrowed root of an absolute path (zero heap allocation).
#[derive(Clone, Copy)]
enum PathRoot<'a> {
    /// Windows drive letter, stored as uppercase ASCII `b'A'..=b'Z'`.
    Drive(u8),
    /// UNC `\\server\share` root.
    Unc { server: &'a str, share: &'a str },
    /// POSIX `/` root.
    Posix,
}

#[inline]
fn win_seg_eq(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
        || (!a.is_ascii()
            && !b.is_ascii()
            && a.chars()
                .flat_map(char::to_uppercase)
                .eq(b.chars().flat_map(char::to_uppercase)))
}

impl PathRoot<'_> {
    #[inline]
    const fn is_windows(self) -> bool {
        !matches!(self, Self::Posix)
    }

    #[inline]
    fn eq_root(self, other: Self) -> bool {
        match (self, other) {
            (Self::Drive(a), Self::Drive(b)) => a == b,
            (
                Self::Unc {
                    server: s1,
                    share: h1,
                },
                Self::Unc {
                    server: s2,
                    share: h2,
                },
            ) => win_seg_eq(s1, s2) && win_seg_eq(h1, h2),
            (Self::Posix, Self::Posix) => true,
            _ => false,
        }
    }

    #[inline]
    const fn formatted_len(self) -> usize {
        match self {
            Self::Drive(_) => 2,
            Self::Unc { server, share } => 2 + server.len() + 1 + share.len(),
            Self::Posix => 0,
        }
    }

    #[inline]
    fn write_to(self, out: &mut String) {
        match self {
            Self::Drive(d) => {
                out.push(d as char);
                out.push(':');
            }
            Self::Unc { server, share } => {
                out.push_str(r"\\");
                out.push_str(server);
                out.push('\\');
                out.push_str(share);
            }
            Self::Posix => {}
        }
    }
}

/// Stack-backed path-component buffer avoiding heap allocation for paths up to 32 segments deep.
#[allow(clippy::large_enum_variant)]
enum SmallParts<'a> {
    Inline { buf: [&'a str; 32], len: usize },
    Heap(Vec<&'a str>),
}

impl<'a> SmallParts<'a> {
    #[inline]
    const fn new() -> Self {
        Self::Inline {
            buf: [""; 32],
            len: 0,
        }
    }

    #[inline]
    fn push(&mut self, seg: &'a str) {
        match self {
            Self::Inline { buf, len } => {
                if *len < buf.len() {
                    buf[*len] = seg;
                    *len += 1;
                } else {
                    let mut v = Vec::with_capacity(64);
                    v.extend_from_slice(&buf[..*len]);
                    v.push(seg);
                    *self = Self::Heap(v);
                }
            }
            Self::Heap(v) => v.push(seg),
        }
    }

    #[inline]
    fn pop(&mut self) {
        match self {
            Self::Inline { len, .. } => {
                *len = len.saturating_sub(1);
            }
            Self::Heap(v) => {
                let _ = v.pop();
            }
        }
    }

    #[inline]
    fn as_slice(&self) -> &[&'a str] {
        match self {
            Self::Inline { buf, len } => &buf[..*len],
            Self::Heap(v) => v.as_slice(),
        }
    }
}

/// Returns `true` if `path` is an Aegisub virtual/dummy media marker (`?video`, `?audio`, or
/// `?dummy:...`). Note: `?script/...` is a path prefix resolved by [`resolve_project_path`].
#[must_use]
pub fn is_aegisub_marker(path: &str) -> bool {
    let trimmed = path.trim();
    trimmed.eq_ignore_ascii_case("?video")
        || trimmed.eq_ignore_ascii_case("?audio")
        || trimmed.eq_ignore_ascii_case("?script")
        || (trimmed.len() >= 7 && trimmed.as_bytes()[..7].eq_ignore_ascii_case(b"?dummy:"))
}

/// Computes a relative path from `script_dir` to `target_path` when both share the same root
/// (Windows drive letter, UNC `\\server\share`, or POSIX `/`), using case-insensitive component
/// comparison on Windows/UNC and accepting both `/` and `\`. Preserves Aegisub `?` markers unchanged.
#[must_use]
pub fn make_relative_to_script(script_dir: &str, target_path: &str) -> String {
    if is_aegisub_marker(target_path) {
        return target_path.to_owned();
    }
    let Some((mut base_root, mut base_parts)) = split_win_path(script_dir) else {
        return target_path.to_owned();
    };
    let Some((mut tgt_root, mut tgt_parts)) = split_win_path(target_path) else {
        return target_path.to_owned();
    };

    if matches!(base_root, PathRoot::Unc { .. })
        && matches!(tgt_root, PathRoot::Posix)
        && let Some((u_root, u_parts)) = split_forward_unc_path(target_path)
    {
        tgt_root = u_root;
        tgt_parts = u_parts;
    } else if matches!(tgt_root, PathRoot::Unc { .. })
        && matches!(base_root, PathRoot::Posix)
        && let Some((u_root, u_parts)) = split_forward_unc_path(script_dir)
    {
        base_root = u_root;
        base_parts = u_parts;
    } else if matches!(base_root, PathRoot::Posix)
        && matches!(tgt_root, PathRoot::Posix)
        && let (Some((b_root, b_parts)), Some((t_root, t_parts))) = (
            split_forward_unc_path(script_dir),
            split_forward_unc_path(target_path),
        )
    {
        base_root = b_root;
        base_parts = b_parts;
        tgt_root = t_root;
        tgt_parts = t_parts;
    }

    if !base_root.eq_root(tgt_root) {
        return target_path.to_owned();
    }

    let case_insensitive = base_root.is_windows();
    let base_slice = base_parts.as_slice();
    let tgt_slice = tgt_parts.as_slice();
    let common = base_slice
        .iter()
        .zip(tgt_slice.iter())
        .take_while(|(a, b)| {
            if case_insensitive {
                win_seg_eq(a, b)
            } else {
                a == b
            }
        })
        .count();

    let up_count = base_slice.len() - common;
    let tail = &tgt_slice[common..];
    if up_count == 0 && tail.is_empty() {
        return ".".to_owned();
    }

    let seg_count = up_count + tail.len();
    let tail_bytes: usize = tail.iter().map(|s| s.len()).sum();
    let mut out = String::with_capacity(up_count * 2 + tail_bytes + seg_count.saturating_sub(1));
    let mut first = true;
    for _ in 0..up_count {
        if !first {
            out.push('/');
        }
        first = false;
        out.push_str("..");
    }
    for part in tail {
        if !first {
            out.push('/');
        }
        first = false;
        out.push_str(part);
    }
    out
}

#[inline]
fn is_windows_device_path(path: &str) -> bool {
    path.starts_with(r"\\.\") || path.starts_with(r"\\?\")
}

#[inline]
fn is_drive_relative(path: &str) -> bool {
    let b = path.as_bytes();
    b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && !matches!(b.get(2), Some(b'\\' | b'/'))
}

/// Resolves a stored project path (relative, `?script/...`, or absolute) against `script_dir`.
/// Preserves Aegisub virtual markers (`?video`, `?audio`, `?dummy:...`), Windows device paths
/// (`\\.\...`, `\\?\...`), drive-relative Windows paths (`C:ep01.mkv`), and fully-qualified paths
/// unchanged, and resolves root-relative Windows paths (`\raws\ep01.mkv`, `/raws/ep01.mkv`) against
/// `script_dir`'s drive/UNC root.
#[must_use]
pub fn resolve_project_path(script_dir: &str, stored: &str) -> String {
    let trimmed = stored.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if is_windows_device_path(trimmed) {
        return trimmed.to_owned();
    }
    if is_drive_relative(trimmed)
        && split_script_dir(script_dir).is_some_and(|(base_root, _)| base_root.is_windows())
    {
        return trimmed.to_owned();
    }
    let is_root_relative_slash = trimmed.starts_with(['\\', '/'])
        && !trimmed.starts_with(r"\\")
        && !trimmed.starts_with("//");
    let mut from_root_only = false;
    let effective = if trimmed.len() >= 8
        && trimmed.as_bytes()[..7].eq_ignore_ascii_case(b"?script")
        && matches!(trimmed.as_bytes()[7], b'/' | b'\\')
    {
        &trimmed[8..]
    } else if trimmed.eq_ignore_ascii_case("?script") {
        return script_dir.to_owned();
    } else if is_aegisub_marker(trimmed) || parse_path_root(trimmed).is_some() {
        if trimmed.starts_with('/')
            && !trimmed.starts_with("//")
            && let Some((base_root, _)) = split_script_dir(script_dir)
            && base_root.is_windows()
        {
            from_root_only = true;
            &trimmed[1..]
        } else {
            return trimmed.to_owned();
        }
    } else if is_root_relative_slash {
        let Some((base_root, _)) = split_script_dir(script_dir) else {
            return trimmed.to_owned();
        };
        if !base_root.is_windows() {
            return trimmed.to_owned();
        }
        from_root_only = true;
        &trimmed[1..]
    } else {
        trimmed
    };

    let Some((root, mut parts)) = split_script_dir(script_dir) else {
        return effective.to_owned();
    };
    if from_root_only {
        parts = SmallParts::new();
    }
    let is_win = root.is_windows();
    if is_win {
        for seg in effective.split(['/', '\\']) {
            apply_segment(&mut parts, seg);
        }
    } else {
        for seg in effective.split('/') {
            apply_segment(&mut parts, seg);
        }
    }

    let sep = if is_win { '\\' } else { '/' };
    let slice = parts.as_slice();
    let parts_bytes: usize = slice.iter().map(|s| s.len()).sum();
    let cap = root.formatted_len() + 1 + parts_bytes + slice.len().saturating_sub(1);
    let mut out = String::with_capacity(cap);
    root.write_to(&mut out);
    out.push(sep);
    for (i, part) in slice.iter().enumerate() {
        if i > 0 {
            out.push(sep);
        }
        out.push_str(part);
    }
    out
}

fn same_script_dir(a: &str, b: &str) -> bool {
    let a = a.trim();
    let b = b.trim();
    if a == b {
        return true;
    }
    let (Some((r1, p1)), Some((r2, p2))) = (split_script_dir(a), split_script_dir(b)) else {
        return false;
    };
    if !r1.eq_root(r2) {
        return false;
    }
    let s1 = p1.as_slice();
    let s2 = p2.as_slice();
    if s1.len() != s2.len() {
        return false;
    }
    if r1.is_windows() {
        s1.iter().zip(s2.iter()).all(|(x, y)| win_seg_eq(x, y))
    } else {
        s1 == s2
    }
}

#[inline]
fn rebase_single_link_value(
    stored: &str,
    old_script_dir: Option<&str>,
    new_script_dir: &str,
) -> Option<String> {
    let trimmed = stored.trim();
    if trimmed.is_empty() || is_windows_device_path(trimmed) || is_drive_relative(trimmed) {
        return None;
    }
    let is_script_marker = trimmed.eq_ignore_ascii_case("?script")
        || (trimmed.len() >= 8
            && trimmed.as_bytes()[..7].eq_ignore_ascii_case(b"?script")
            && matches!(trimmed.as_bytes()[7], b'/' | b'\\'));
    if is_aegisub_marker(trimmed) && !is_script_marker {
        return None;
    }
    let abs = match old_script_dir.map(str::trim).filter(|s| !s.is_empty()) {
        Some(old) => resolve_project_path(old, trimmed),
        None => trimmed.to_owned(),
    };
    let rebased = make_relative_to_script(new_script_dir.trim(), &abs);
    (rebased != stored).then_some(rebased)
}

#[inline]
fn is_rebasable_link_key(key: &str) -> bool {
    key.eq_ignore_ascii_case(keys::VIDEO_FILE)
        || key.eq_ignore_ascii_case(keys::AUDIO_FILE)
        || key.eq_ignore_ascii_case(keys::AUDIO_URI)
        || key.eq_ignore_ascii_case(keys::TIMECODES_FILE)
        || key.eq_ignore_ascii_case(keys::KEYFRAMES_FILE)
}

/// Rebases stored media paths (`video_file`, `audio_file`, `timecodes_file`, `keyframes_file`) in
/// `links` when saving a script from `old_script_dir` (or unsaved `None`) into `new_script_dir`.
///
/// Preserves Aegisub virtual markers (`?video`, `?audio`, `?dummy:...`), Windows device paths,
/// and drive-relative paths while recomputing script-relative paths so links stay valid across
/// `Save As` into a different directory.
pub fn rebase_project_links_for_save(
    links: &mut ProjectLinks,
    old_script_dir: Option<&str>,
    new_script_dir: &str,
) {
    let new_dir = new_script_dir.trim();
    if new_dir.is_empty() {
        return;
    }
    if old_script_dir
        .map(str::trim)
        .filter(|old| !old.is_empty())
        .is_some_and(|old| same_script_dir(old, new_dir))
    {
        return;
    }
    for slot in [
        &mut links.video_file,
        &mut links.audio_file,
        &mut links.timecodes_file,
        &mut links.keyframes_file,
    ] {
        let Some(stored) = slot.as_mut() else {
            continue;
        };
        if let Some(rebased) = rebase_single_link_value(stored, old_script_dir, new_dir) {
            *stored = rebased;
        }
    }
}

/// Rebases stored media paths in `links` when saving to `new_script_dir`, using
/// `current_script_dir` when present or falling back to `origin_script_dir` (e.g. for an unsaved
/// `Recovered.ass` recovery draft whose original folder is known).
pub fn rebase_project_links_with_origin(
    links: &mut ProjectLinks,
    current_script_dir: Option<&str>,
    origin_script_dir: Option<&str>,
    new_script_dir: &str,
) {
    let effective_old_dir = current_script_dir
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| origin_script_dir.map(str::trim).filter(|s| !s.is_empty()));
    rebase_project_links_for_save(links, effective_old_dir, new_script_dir);
}

/// Computes an out-of-place [`GarbageSectionPatch`] that rebases only sidecar media keys
/// (`Video File`, `Audio File`, `Audio URI`, `Timecodes File`, `Keyframes File`) in an existing
/// `[Aegisub Project Garbage]` section from `old_script_dir` (or origin dir) to
/// `new_script_dir`.
///
/// Designed for `Save As` when `!save_ui_state_in_script`: existing UI-state keys and unknown keys
/// remain untouched, no new `[Aegisub Project Garbage]` section is inserted if absent, and
/// [`GarbageSectionPatch::Unchanged`] is returned whenever no sidecar entry changes.
#[must_use]
pub fn patch_rebased_project_links_for_save(
    script: &ScriptFile,
    old_script_dir: Option<&str>,
    new_script_dir: &str,
) -> GarbageSectionPatch {
    let new_dir = new_script_dir.trim();
    if new_dir.is_empty() {
        return GarbageSectionPatch::Unchanged;
    }
    if old_script_dir
        .map(str::trim)
        .filter(|old| !old.is_empty())
        .is_some_and(|old| same_script_dir(old, new_dir))
    {
        return GarbageSectionPatch::Unchanged;
    }
    let Some(index) = script
        .sections
        .iter()
        .rposition(|s| matches!(s, Section::AegisubGarbage(_)))
    else {
        return GarbageSectionPatch::Unchanged;
    };
    let Some(Section::AegisubGarbage(orig)) = script.sections.get(index) else {
        return GarbageSectionPatch::Unchanged;
    };

    let mut updated: Option<KeyValueSection> = None;
    for (entry_idx, entry) in orig.entries.iter().enumerate() {
        if let KeyValueEntry::KeyValue { key, value, .. } = entry
            && is_rebasable_link_key(key)
            && let Some(rebased) = rebase_single_link_value(value, old_script_dir, new_dir)
        {
            let sec = updated.get_or_insert_with(|| orig.clone());
            if let Some(KeyValueEntry::KeyValue { value: dst, .. }) = sec.entries.get_mut(entry_idx)
            {
                *dst = rebased;
            }
        }
    }

    match updated {
        Some(section) => GarbageSectionPatch::Replaced {
            index,
            section,
            invalidate_line_endings: false,
        },
        None => GarbageSectionPatch::Unchanged,
    }
}

/// In-place equivalent of [`patch_rebased_project_links_for_save`], useful for secondary
/// subtitles saved into a new folder (`Save As`). Returns `true` if any sidecar link changed.
pub fn rebase_script_project_links_for_save(
    script: &mut ScriptFile,
    old_script_dir: Option<&str>,
    new_script_dir: &str,
) -> bool {
    let new_dir = new_script_dir.trim();
    if new_dir.is_empty() {
        return false;
    }
    if old_script_dir
        .map(str::trim)
        .filter(|old| !old.is_empty())
        .is_some_and(|old| same_script_dir(old, new_dir))
    {
        return false;
    }
    let Some(Section::AegisubGarbage(sec)) = script
        .sections
        .iter_mut()
        .rev()
        .find(|s| matches!(s, Section::AegisubGarbage(_)))
    else {
        return false;
    };
    let mut changed = false;
    for entry in &mut sec.entries {
        if let KeyValueEntry::KeyValue { key, value, .. } = entry
            && is_rebasable_link_key(key)
            && let Some(rebased) = rebase_single_link_value(value, old_script_dir, new_dir)
        {
            *value = rebased;
            changed = true;
        }
    }
    changed
}

#[inline]
fn apply_segment<'a>(parts: &mut SmallParts<'a>, seg: &'a str) {
    match seg {
        "" | "." => {}
        ".." => parts.pop(),
        other => parts.push(other),
    }
}

/// Parses the borrowed [`PathRoot`] and remaining un-split path tail without heap allocation.
/// Returns `None` for relative paths or Windows device paths (`\\.\...`).
#[inline]
fn parse_path_root(path: &str) -> Option<(PathRoot<'_>, &str)> {
    if path.is_empty() {
        return None;
    }
    if path.len() >= 8 && path.as_bytes()[..8].eq_ignore_ascii_case(br"\\?\UNC\") {
        let unc = &path[8..];
        let (server, share, rest) = split_unc_root(unc)?;
        return Some((PathRoot::Unc { server, share }, rest));
    }
    let rest_path = path.strip_prefix(r"\\?\").unwrap_or(path);
    if rest_path.starts_with(r"\\.\") {
        return None;
    }
    if let Some(rest) = rest_path.strip_prefix(r"\\") {
        let (server, share, tail) = split_unc_root(rest)?;
        return Some((PathRoot::Unc { server, share }, tail));
    }
    let bytes = rest_path.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return Some((
            PathRoot::Drive(bytes[0].to_ascii_uppercase()),
            &rest_path[2..],
        ));
    }
    if let Some(rest) = rest_path.strip_prefix('/') {
        return Some((PathRoot::Posix, rest));
    }
    None
}

/// Extracts `(server, share, remainder)` from a UNC tail after `\\` or `\\?\UNC\`.
#[inline]
fn split_unc_root(s: &str) -> Option<(&str, &str, &str)> {
    let s = s.trim_start_matches(['\\', '/']);
    let sep1 = s.find(['\\', '/'])?;
    let server = &s[..sep1];
    if server.is_empty() {
        return None;
    }
    let after_server = s[sep1 + 1..].trim_start_matches(['\\', '/']);
    if after_server.is_empty() {
        return None;
    }
    match after_server.find(['\\', '/']) {
        Some(sep2) => Some((server, &after_server[..sep2], &after_server[sep2 + 1..])),
        None => Some((server, after_server, "")),
    }
}

/// Extracts `(server, share)` from a regular (`\\server\share\...`, `//server/share/...`)
/// or extended (`\\?\UNC\server\share\...`) UNC path without allocating or hitting I/O.
#[inline]
fn extract_unc_root(path: &str) -> Option<(&str, &str)> {
    let bytes = path.as_bytes();
    if bytes.len() < 5 {
        return None;
    }
    // Match `\\?\UNC\...` or `//?/UNC/...` (case-insensitive for `UNC`).
    if bytes.len() >= 8
        && ((bytes[0] == b'\\' && bytes[1] == b'\\' && bytes[3] == b'\\')
            || (bytes[0] == b'/' && bytes[1] == b'/' && bytes[3] == b'/'))
        && bytes[2] == b'?'
        && bytes[4..7].eq_ignore_ascii_case(b"UNC")
        && (bytes[7] == b'\\' || bytes[7] == b'/')
    {
        let tail = &path[8..];
        if tail.starts_with(['\\', '/']) {
            return None;
        }
        let (server, share, _) = split_unc_root(tail)?;
        if server.is_empty() || share.is_empty() || server == "." || server == "?" {
            return None;
        }
        return Some((server, share));
    }

    // Reject extended local (`\\?\C:\...`) and device (`\\.\...`) namespaces.
    if path.starts_with(r"\\?\")
        || path.starts_with(r"\\.\")
        || path.starts_with("//?/")
        || path.starts_with("//./")
    {
        return None;
    }

    let tail = path
        .strip_prefix(r"\\")
        .or_else(|| path.strip_prefix("//"))?;
    // A 3rd leading slash (e.g. `///tmp/a`) is not a UNC host.
    if tail.starts_with(['\\', '/']) {
        return None;
    }
    let (server, share, _) = split_unc_root(tail)?;
    if server.is_empty() || share.is_empty() || server == "." || server == "?" {
        return None;
    }
    Some((server, share))
}

#[inline]
fn is_webdav_host_segment(seg: &str) -> bool {
    let bytes = seg.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b != b'@' {
            continue;
        }
        let after = &bytes[idx + 1..];
        if after.len() >= 3
            && after[..3].eq_ignore_ascii_case(b"ssl")
            && (after.len() == 3 || after[3] == b'@')
        {
            return true;
        }
        let digit_end = after.iter().take_while(|c| c.is_ascii_digit()).count();
        if digit_end > 0 && (digit_end == after.len() || after[digit_end] == b'@') {
            return true;
        }
    }
    false
}

#[inline]
fn contains_webdav_indicator(raw: &str) -> bool {
    let has_drive_prefix = {
        let b = raw.as_bytes();
        b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
    };
    let is_posix_root = raw.starts_with('/') && !raw.starts_with("//");
    let mut after_scheme = false;
    for (idx, seg) in raw.split(['\\', '/']).filter(|s| !s.is_empty()).enumerate() {
        if seg.eq_ignore_ascii_case("DavWWWRoot") {
            return true;
        }
        // Check `@SSL` in any segment (either trailing `@SSL` or `@SSL@...`).
        if let Some(pos) = seg.as_bytes().iter().position(|&b| b == b'@') {
            let after = &seg.as_bytes()[pos + 1..];
            if after.len() >= 3
                && after[..3].eq_ignore_ascii_case(b"ssl")
                && (after.len() == 3 || after[3] == b'@')
            {
                return true;
            }
        }
        // Check `@<digits>` in a host-like component (leading host, URI authority, or WebDAV host).
        let is_host_candidate = after_scheme || (!has_drive_prefix && !is_posix_root && idx == 0);
        if is_host_candidate && is_webdav_host_segment(seg) {
            return true;
        }
        after_scheme = seg.ends_with(':');
    }
    false
}

/// Returns `true` if `path` is a remote UNC path (`\\server\share`, `//server/share`), an
/// extended/device Windows namespace (`\\?\...`, `\\.\...`), or contains `WebDAV` redirector
/// indicators (`@SSL`, `@<port>` in a host component, or `DavWWWRoot`, case-insensitive).
///
/// Pure string/path classification: performs zero filesystem or network I/O.
#[must_use]
pub fn is_remote_or_device_path(path: &std::path::Path) -> bool {
    let raw = path.to_string_lossy();
    if raw.starts_with(r"\\") || raw.starts_with("//") {
        return true;
    }
    contains_webdav_indicator(raw.as_ref())
}

/// Returns `true` if both `script_path` and `target_path` are UNC paths (regular `\\server\share`
/// / `//server/share` or extended `\\?\UNC\server\share`) whose non-empty `server` and `share`
/// match case-insensitively.
///
/// Pure string/path classification: performs zero filesystem or network I/O.
#[must_use]
pub fn shares_same_unc_root(script_path: &std::path::Path, target_path: &std::path::Path) -> bool {
    let script_raw = script_path.to_string_lossy();
    let target_raw = target_path.to_string_lossy();
    match (
        extract_unc_root(script_raw.as_ref()),
        extract_unc_root(target_raw.as_ref()),
    ) {
        (Some((s1, h1)), Some((s2, h2))) => {
            s1.eq_ignore_ascii_case(s2) && h1.eq_ignore_ascii_case(h2)
        }
        _ => false,
    }
}

/// Splits an absolute Windows drive (`C:\...`), UNC (`\\server\share\...`), or POSIX (`/...`)
/// path into `(borrowed_root, normalized_components)`. Returns `None` for relative paths.
fn split_win_path(path: &str) -> Option<(PathRoot<'_>, SmallParts<'_>)> {
    let (root, rest) = parse_path_root(path)?;
    let mut parts = SmallParts::new();
    if root.is_windows() {
        for seg in rest.split(['\\', '/']) {
            apply_segment(&mut parts, seg);
        }
    } else {
        for seg in rest.split('/') {
            apply_segment(&mut parts, seg);
        }
    }
    Some((root, parts))
}

#[inline]
fn split_script_dir(script_dir: &str) -> Option<(PathRoot<'_>, SmallParts<'_>)> {
    let parsed = split_win_path(script_dir)?;
    if matches!(parsed.0, PathRoot::Posix)
        && let Some(unc) = split_forward_unc_path(script_dir)
    {
        return Some(unc);
    }
    Some(parsed)
}

fn split_forward_unc_path(path: &str) -> Option<(PathRoot<'_>, SmallParts<'_>)> {
    let rest = path.strip_prefix("//")?;
    if rest.starts_with(['/', '\\']) {
        return None;
    }
    let (server, share, tail) = split_unc_root(rest)?;
    if server.is_empty() || share.is_empty() || server == "." || server == "?" {
        return None;
    }
    let mut parts = SmallParts::new();
    for seg in tail.split(['\\', '/']) {
        apply_segment(&mut parts, seg);
    }
    Some((PathRoot::Unc { server, share }, parts))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::{parse_ass, serialize_ass};

    #[test]
    fn round_trips_aegisub_project_garbage_byte_identically_and_preserves_unknown_keys() {
        let raw = "\u{FEFF}[Script Info]\r\nTitle: Test\r\nScriptType: v4.00+\r\n\r\n[Aegisub Project Garbage]\r\nAudio File: ?video\r\nVideo File: ../raws/ep01.mkv\r\nVideo AR Mode: 4\r\nVideo AR Value: 1.777778\r\nVideo Zoom Percent: 0.500000\r\nScroll Position: 42\r\nActive Line: 50\r\nVideo Position: 1200\r\nCustom-Unknown-Key: keep-me\r\n\r\n[Events]\r\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\nDialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Hello\r\n";

        let mut script = parse_ass(raw).value;
        let links = read_project_links(&script);
        assert_eq!(links.audio_file.as_deref(), Some("?video"));
        assert_eq!(links.video_file.as_deref(), Some("../raws/ep01.mkv"));
        assert_eq!(links.video_ar_mode, Some(4));
        assert_eq!(links.active_line, Some(50));
        assert_eq!(links.video_position, Some(1200));

        write_project_links(&mut script, &links);
        assert_eq!(serialize_ass(&script), raw);

        let mut edited = links;
        edited.active_line = Some(99);
        write_project_links(&mut script, &edited);
        assert_eq!(
            script
                .aegisub_garbage()
                .and_then(|s| s.get("Custom-Unknown-Key")),
            Some("keep-me")
        );
        assert_eq!(
            script.aegisub_garbage().and_then(|s| s.get("Active Line")),
            Some("99")
        );
    }

    #[test]
    fn handles_windows_drives_unc_paths_and_aegisub_markers() {
        assert_eq!(
            make_relative_to_script(r"D:\Fansub\Ep01\subs", r"d:/fansub/ep01/video.mkv"),
            "../video.mkv"
        );
        assert_eq!(
            make_relative_to_script(r"C:\Subs", r"D:\Videos\ep01.mkv"),
            r"D:\Videos\ep01.mkv"
        );
        assert_eq!(
            make_relative_to_script(r"\\NAS\Anime\Ep01\Subs", r"\\nas\anime\Ep01\raw.mkv"),
            "../raw.mkv"
        );
        assert_eq!(make_relative_to_script(r"D:\Subs", "?video"), "?video");
        assert_eq!(
            resolve_project_path(r"D:\Fansub\Ep01\subs", "../video.mkv"),
            r"D:\Fansub\Ep01\video.mkv"
        );
        assert_eq!(resolve_project_path(r"D:\Subs", "?audio"), "?audio");
        assert_eq!(
            resolve_project_path(r"D:\Subs", "?script/ep01.mkv"),
            r"D:\Subs\ep01.mkv"
        );
        assert_eq!(
            make_relative_to_script(r"\\?\unc\NAS\Anime\Subs", r"\\nas\anime\ep01.mkv"),
            "../ep01.mkv"
        );
        assert_eq!(
            make_relative_to_script("/home/user/subs", "//home/user/ep01.mkv"),
            "../ep01.mkv"
        );
        assert_eq!(
            resolve_project_path(r"\\NAS\Anime\Ep01\Subs", "../raw.mkv"),
            r"\\NAS\Anime\Ep01\raw.mkv"
        );
        // Deep path (> 32 segments) exercises Heap spillover.
        let deep_base = format!(
            "C:\\{}",
            (0..40)
                .map(|i| format!("d{i}"))
                .collect::<Vec<_>>()
                .join("\\")
        );
        let deep_tgt = format!("{deep_base}\\file.mkv");
        assert_eq!(make_relative_to_script(&deep_base, &deep_tgt), "file.mkv");
        assert_eq!(resolve_project_path(&deep_base, "file.mkv"), deep_tgt);
    }

    #[test]
    fn unparseable_project_values_and_nan_are_reported() {
        let raw = "[Script Info]
ScriptType: v4.00+

[Aegisub Project Garbage]
Video Position: abc
Active Line: 7
Video Zoom Percent: NaN
Video AR Value: inf
Last Style Storage: Anime
Audio URI: ep01.mka
";
        let script = parse_ass(raw).value;
        let (links, warnings) = read_project_links_with_warnings(&script);
        assert_eq!(links.active_line, Some(7));
        assert_eq!(links.video_position, None);
        assert_eq!(links.video_zoom_percent, None);
        assert_eq!(links.video_ar_value, None);
        assert_eq!(links.last_style_storage.as_deref(), Some("Anime"));
        assert_eq!(links.audio_file.as_deref(), Some("ep01.mka"));
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert!(warnings.iter().any(|w| w.contains("Video Position")));
        assert!(warnings.iter().any(|w| w.contains("Video Zoom Percent")));
    }

    #[test]
    fn clearing_or_updating_audio_removes_legacy_audio_uri_without_resurrection() {
        let raw = "[Script Info]\nScriptType: v4.00+\n\n[Aegisub Project Garbage]\nAudio URI: legacy.mka\nVideo File: ep01.mkv\n";
        let mut script = parse_ass(raw).value;

        // Legacy Audio URI is read as audio_file.
        let mut links = read_project_links(&script);
        assert_eq!(links.audio_file.as_deref(), Some("legacy.mka"));

        // Clearing audio_file must remove Audio URI so it does not resurrect on reload.
        links.audio_file = None;
        write_project_links(&mut script, &links);
        let after_clear = serialize_ass(&script);
        assert!(!after_clear.contains("Audio URI"), "{after_clear}");
        assert!(!after_clear.contains("legacy.mka"), "{after_clear}");
        assert_eq!(read_project_links(&script).audio_file, None);

        // Updating from Audio URI to a new file canonicalizes to Audio File and drops Audio URI.
        let mut script2 = parse_ass(raw).value;
        let mut links2 = read_project_links(&script2);
        links2.audio_file = Some("new.mka".to_owned());
        write_project_links(&mut script2, &links2);
        let after_update = serialize_ass(&script2);
        assert!(!after_update.contains("Audio URI"), "{after_update}");
        assert!(
            after_update.contains("Audio File: new.mka"),
            "{after_update}"
        );
        assert_eq!(
            read_project_links(&script2).audio_file.as_deref(),
            Some("new.mka")
        );
    }

    #[test]
    fn g02_g13_g23_mixed_line_endings_invalidation_last_section_and_forward_unc() {
        // G-02: mixed CRLF/LF script stays aligned after inserting/removing entries in Project Garbage.
        let raw = "[Script Info]\r\nScriptType: v4.00+\r\n\r\n[Aegisub Project Garbage]\nAudio File: old.mka\r\n\n[Events]\r\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line\r\n";
        let mut script = parse_ass(raw).value;
        let mut links = read_project_links(&script);
        links.video_file = Some("vid.mkv".to_owned());
        links.active_line = Some(1);
        write_project_links(&mut script, &links);
        assert!(script.line_endings.is_none());
        let reparsed = parse_ass(&serialize_ass(&script)).value;
        let links_after = read_project_links(&reparsed);
        assert_eq!(links_after.video_file.as_deref(), Some("vid.mkv"));
        assert_eq!(links_after.active_line, Some(1));
        assert_eq!(reparsed.events().count(), 1);

        // G-13: duplicate [Aegisub Project Garbage] sections target LAST section on read & write.
        let dup = "[Script Info]\nScriptType: v4.00+\n\n[Aegisub Project Garbage]\nActive Line: 1\n\n[Aegisub Project Garbage]\nActive Line: 2\n";
        let mut dup_script = parse_ass(dup).value;
        assert_eq!(read_project_links(&dup_script).active_line, Some(2));
        let mut upd = read_project_links(&dup_script);
        upd.active_line = Some(99);
        write_project_links(&mut dup_script, &upd);
        assert_eq!(read_project_links(&dup_script).active_line, Some(99));

        // G-23: forward-slash UNC path vs UNC base, plus whitespace around relative path trimmed.
        assert_eq!(
            make_relative_to_script(r"\\NAS\anime\subs", "//nas/anime/ep01.mkv"),
            "../ep01.mkv"
        );
        assert_eq!(
            make_relative_to_script("//NAS/anime/subs", r"\\nas\anime\ep01.mkv"),
            "../ep01.mkv"
        );
        assert_eq!(
            resolve_project_path(r"D:\Fansub\Ep01", "//server/share/sub.mkv"),
            "//server/share/sub.mkv"
        );
        assert_eq!(
            resolve_project_path(r"D:\Fansub\Ep01", "  video.mkv  "),
            r"D:\Fansub\Ep01\video.mkv"
        );

        // Windows root-relative (`\...` / `/...`) resolves against drive/UNC root,
        // and drive-relative (`C:ep01.mkv`) is preserved verbatim instead of concatenated.
        assert_eq!(resolve_project_path(r"D:\subs", r"\ep.mkv"), r"D:\ep.mkv");
        assert_eq!(
            resolve_project_path(r"D:\subs\ep01", r"\raws\ep01.mkv"),
            r"D:\raws\ep01.mkv"
        );
        assert_eq!(
            resolve_project_path(r"D:\subs\ep01", "/raws/ep01.mkv"),
            r"D:\raws\ep01.mkv"
        );
        assert_eq!(
            resolve_project_path(r"\\NAS\Anime\Ep01\Subs", r"\raws\ep01.mkv"),
            r"\\NAS\Anime\raws\ep01.mkv"
        );
        assert_eq!(resolve_project_path(r"D:\subs", "C:ep01.mkv"), "C:ep01.mkv");
        assert_eq!(
            resolve_project_path("/home/user/subs", "/media/ep01.mkv"),
            "/media/ep01.mkv"
        );
    }

    #[test]
    fn remote_and_device_path_classifier_covers_unc_device_webdav_and_local() {
        use std::path::Path;

        // Remote UNC / forward UNC / extended / device paths -> true.
        assert!(is_remote_or_device_path(Path::new(r"\\nas\anime\ep01.mkv")));
        assert!(is_remote_or_device_path(Path::new("//nas/anime/ep01.mkv")));
        assert!(is_remote_or_device_path(Path::new(
            r"\\?\UNC\nas\anime\ep01.mkv"
        )));
        assert!(is_remote_or_device_path(Path::new(r"\\?\C:\subs\ep01.ass")));
        assert!(is_remote_or_device_path(Path::new(r"\\.\pipe\aegisub")));
        assert!(is_remote_or_device_path(Path::new(r"\\.\PhysicalDrive0")));

        // WebDAV indicators -> true (case-insensitive).
        assert!(is_remote_or_device_path(Path::new(
            r"\\webdav.example.com@SSL\DavWWWRoot\ep01.mkv"
        )));
        assert!(is_remote_or_device_path(Path::new(
            r"\\webdav.example.com@8080\share\ep01.mkv"
        )));
        assert!(is_remote_or_device_path(Path::new(
            r"webdav.example.com@ssl\share\ep01.mkv"
        )));
        assert!(is_remote_or_device_path(Path::new(
            r"webdav.example.com@8443\share\ep01.mkv"
        )));
        assert!(is_remote_or_device_path(Path::new(
            r"C:\cache\davwwwroot\ep01.mkv"
        )));
        assert!(is_remote_or_device_path(Path::new(
            "http://example.com@8080/subs/ep01.mkv"
        )));

        // Normal local drive, relative, and POSIX paths -> false.
        assert!(!is_remote_or_device_path(Path::new(r"C:\foo\bar.mkv")));
        assert!(!is_remote_or_device_path(Path::new(
            r"D:\Shows\studio\ep@60fps.mkv"
        )));
        assert!(!is_remote_or_device_path(Path::new(
            r"E:\Media\demo@2026\bar.mkv"
        )));
        assert!(!is_remote_or_device_path(Path::new(r"raws\ep01.mkv")));
        assert!(!is_remote_or_device_path(Path::new("../video/ep01.mkv")));
        assert!(!is_remote_or_device_path(Path::new("/tmp/a.mkv")));
    }

    #[test]
    fn shares_same_unc_root_matches_regular_and_extended_unc_case_insensitively() {
        use std::path::Path;

        // Regular & mixed-case & forward UNC & extended `\\?\UNC\` on same server+share.
        assert!(shares_same_unc_root(
            Path::new(r"\\NAS\Anime\Subs\ep01.ass"),
            Path::new(r"\\nas\anime\Raws\ep01.mkv")
        ));
        assert!(shares_same_unc_root(
            Path::new("//NAS/Anime/Subs/ep01.ass"),
            Path::new(r"\\nas\ANIME\ep01.mkv")
        ));
        assert!(shares_same_unc_root(
            Path::new(r"\\?\UNC\Nas\Anime\ep01.ass"),
            Path::new(r"\\nas\anime\ep01.mkv")
        ));
        assert!(shares_same_unc_root(
            Path::new(r"\\?\unc\NAS\Anime\a.ass"),
            Path::new(r"//nas/anime/b.mkv")
        ));

        // Different share or different server -> false.
        assert!(!shares_same_unc_root(
            Path::new(r"\\NAS\Anime\ep01.ass"),
            Path::new(r"\\NAS\Raws\ep01.mkv")
        ));
        assert!(!shares_same_unc_root(
            Path::new(r"\\NAS1\Anime\ep01.ass"),
            Path::new(r"\\NAS2\Anime\ep01.mkv")
        ));

        // Extended local, device, drive, missing-share UNC, POSIX paths -> false.
        assert!(!shares_same_unc_root(
            Path::new(r"\\?\C:\subs\ep01.ass"),
            Path::new(r"\\?\C:\subs\ep01.mkv")
        ));
        assert!(!shares_same_unc_root(
            Path::new(r"\\.\pipe\a"),
            Path::new(r"\\.\pipe\b")
        ));
        assert!(!shares_same_unc_root(
            Path::new(r"C:\subs\ep01.ass"),
            Path::new(r"C:\subs\ep01.mkv")
        ));
        assert!(!shares_same_unc_root(
            Path::new(r"\\NAS"),
            Path::new(r"\\NAS\")
        ));
        assert!(!shares_same_unc_root(
            Path::new("///local/a"),
            Path::new("///local/b")
        ));
    }

    #[test]
    fn patch_project_garbage_matches_write_project_links_byte_for_byte() {
        use ass_core::{parse_ass, serialize_ass, serialize_ass_with_sections};

        fn assert_patch_parity(raw: &str, links: &ProjectLinks) {
            let script = parse_ass(raw).value;
            let mut cloned = script.clone();
            write_project_links(&mut cloned, links);
            let expected = serialize_ass(&cloned);

            let actual = match patch_project_garbage(&script, links) {
                GarbageSectionPatch::Unchanged => serialize_ass(&script),
                GarbageSectionPatch::Removed(idx) => {
                    let secs: Vec<&Section> = script
                        .sections
                        .iter()
                        .enumerate()
                        .filter_map(|(i, s)| (i != idx).then_some(s))
                        .collect();
                    serialize_ass_with_sections(&script, &secs, false)
                }
                GarbageSectionPatch::Replaced {
                    index,
                    section,
                    invalidate_line_endings,
                } => {
                    let wrapped = Section::AegisubGarbage(section);
                    let secs: Vec<&Section> = script
                        .sections
                        .iter()
                        .enumerate()
                        .map(|(i, s)| if i == index { &wrapped } else { s })
                        .collect();
                    serialize_ass_with_sections(&script, &secs, !invalidate_line_endings)
                }
                GarbageSectionPatch::Inserted { index, section } => {
                    let wrapped = Section::AegisubGarbage(section);
                    let mut secs: Vec<&Section> = Vec::with_capacity(script.sections.len() + 1);
                    secs.extend(script.sections[..index].iter());
                    secs.push(&wrapped);
                    secs.extend(script.sections[index..].iter());
                    serialize_ass_with_sections(&script, &secs, false)
                }
            };
            assert_eq!(actual, expected);
        }

        let no_garbage = "[Script Info]\nTitle: Test\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Hi\n";
        assert_patch_parity(no_garbage, &ProjectLinks::default());
        let with_active = ProjectLinks {
            active_line: Some(0),
            scroll_position: Some(0),
            ..ProjectLinks::default()
        };
        assert_patch_parity(no_garbage, &with_active);

        let existing_garbage = "[Script Info]\nTitle: Test\n\n[Aegisub Project Garbage]\nActive Line: 3\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Hi\n";
        assert_patch_parity(existing_garbage, &with_active);
        assert_patch_parity(existing_garbage, &ProjectLinks::default());
        assert_patch_parity(
            existing_garbage,
            &ProjectLinks {
                active_line: Some(3),
                ..ProjectLinks::default()
            },
        );
    }

    #[test]
    fn h02_11_device_paths_not_joined_onto_script_dir_and_save_as_rebases_relative_media() {
        assert_eq!(
            resolve_project_path(r"C:\subs", r"\\.\pipe\test"),
            r"\\.\pipe\test"
        );
        assert_eq!(
            resolve_project_path(r"C:\subs", r"\\?\GLOBALROOT\Device\HarddiskVolume1\a.mkv"),
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\a.mkv"
        );
        assert_eq!(
            resolve_project_path(r"C:\subs", r"\\?\C:\media\clip.mkv"),
            r"\\?\C:\media\clip.mkv"
        );

        let mut links = ProjectLinks {
            video_file: Some("vid.mkv".to_owned()),
            audio_file: Some("?video".to_owned()),
            timecodes_file: Some("tc/vfr.txt".to_owned()),
            keyframes_file: Some(r"\\.\pipe\kf".to_owned()),
            ..ProjectLinks::default()
        };
        rebase_project_links_for_save(&mut links, Some(r"C:\dir1"), r"C:\dir1\sub");
        assert_eq!(links.video_file.as_deref(), Some("../vid.mkv"));
        assert_eq!(links.audio_file.as_deref(), Some("?video"));
        assert_eq!(links.timecodes_file.as_deref(), Some("../tc/vfr.txt"));
        assert_eq!(links.keyframes_file.as_deref(), Some(r"\\.\pipe\kf"));
        assert_eq!(
            resolve_project_path(r"C:\dir1\sub", links.video_file.as_deref().unwrap()),
            r"C:\dir1\vid.mkv"
        );
    }
}
