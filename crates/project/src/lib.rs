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

/// Writes `links` into `[Aegisub Project Garbage]` on `script`, preserving all unknown keys
/// and leaving untouched entries byte-identical (never touching `[Events]`).
#[allow(clippy::too_many_lines)]
pub fn write_project_links(script: &mut ScriptFile, links: &ProjectLinks) {
    // If nothing to write and section doesn't exist, keep script completely untouched.
    if links.is_empty() && script.aegisub_garbage().is_none() {
        return;
    }

    let sec = ensure_garbage_section_mut(script);
    let mut seen: u16 = 0;

    // Single-pass in-place update, deduplication, and removal of cleared parseable keys.
    sec.entries.retain_mut(|entry| {
        let KeyValueEntry::KeyValue { key, value, .. } = entry else {
            return true;
        };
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

    let has_content = sec
        .entries
        .iter()
        .any(|e| !matches!(e, KeyValueEntry::Blank));
    if !has_content {
        script
            .sections
            .retain(|s| !matches!(s, Section::AegisubGarbage(_)));
    }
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
        .position(|s| matches!(s, Section::AegisubGarbage(_)))
    {
        match &mut script.sections[pos] {
            Section::AegisubGarbage(sec) => return sec,
            _ => unreachable!(),
        }
    }

    let insert_pos = script
        .sections
        .iter()
        .position(|s| matches!(s, Section::ScriptInfo(_)))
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
    let Some((base_root, base_parts)) = split_win_path(script_dir) else {
        return target_path.to_owned();
    };
    let Some((tgt_root, tgt_parts)) = split_win_path(target_path) else {
        return target_path.to_owned();
    };

    if !base_root.eq_ignore_ascii_case(&tgt_root) {
        return target_path.to_owned();
    }

    let case_insensitive = !base_root.is_empty();
    let common = base_parts
        .iter()
        .zip(tgt_parts.iter())
        .take_while(|(a, b)| {
            if case_insensitive {
                a.eq_ignore_ascii_case(b)
            } else {
                a == b
            }
        })
        .count();

    let mut rel = vec![".."; base_parts.len() - common];
    for part in &tgt_parts[common..] {
        rel.push(part);
    }

    if rel.is_empty() {
        ".".to_owned()
    } else {
        rel.join("/")
    }
}

/// Resolves a stored project path (relative, `?script/...`, or absolute) against `script_dir`.
/// Preserves Aegisub virtual markers (`?video`, `?audio`, `?dummy:...`) and absolute paths unchanged.
#[must_use]
pub fn resolve_project_path(script_dir: &str, stored: &str) -> String {
    if stored.is_empty() {
        return String::new();
    }
    let effective = if stored.len() >= 8
        && stored.as_bytes()[..7].eq_ignore_ascii_case(b"?script")
        && matches!(stored.as_bytes()[7], b'/' | b'\\')
    {
        &stored[8..]
    } else if stored.eq_ignore_ascii_case("?script") {
        return script_dir.to_owned();
    } else if is_aegisub_marker(stored) || split_win_path(stored).is_some() {
        return stored.to_owned();
    } else {
        stored
    };

    let Some((root, mut parts)) = split_win_path(script_dir) else {
        return effective.to_owned();
    };
    let is_win = !root.is_empty();
    let segs: Vec<&str> = if is_win {
        effective.split(['/', '\\']).collect()
    } else {
        effective.split('/').collect()
    };
    for seg in segs {
        match seg {
            "" | "." => {}
            ".." => {
                let _ = parts.pop();
            }
            other => parts.push(other),
        }
    }
    let sep = if is_win { "\\" } else { "/" };
    if parts.is_empty() {
        format!("{root}{sep}")
    } else {
        format!("{root}{sep}{}", parts.join(sep))
    }
}

/// Splits an absolute Windows drive (`C:\...`), UNC (`\\server\share\...`), or POSIX (`/...`)
/// path into `(root, normalized_components)`. Returns `None` for relative paths.
fn split_win_path(path: &str) -> Option<(String, Vec<&str>)> {
    if path.is_empty() {
        return None;
    }
    if path.len() >= 8 && path.as_bytes()[..8].eq_ignore_ascii_case(br"\\?\UNC\") {
        let unc = &path[8..];
        let mut iter = unc.split(['\\', '/']).filter(|s| !s.is_empty());
        let server = iter.next()?;
        let share = iter.next()?;
        let root = format!(r"\\{server}\{share}");
        let parts = normalize_parts(iter);
        return Some((root, parts));
    }
    let rest_path = path.strip_prefix(r"\\?\").unwrap_or(path);
    if rest_path.starts_with(r"\\.\") {
        return None;
    }
    if let Some(rest) = rest_path.strip_prefix(r"\\") {
        let mut iter = rest.split(['\\', '/']).filter(|s| !s.is_empty());
        let server = iter.next()?;
        let share = iter.next()?;
        let root = format!(r"\\{server}\{share}");
        let parts = normalize_parts(iter);
        return Some((root, parts));
    }
    let bytes = rest_path.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        let root = rest_path[..2].to_ascii_uppercase();
        let rest = &rest_path[2..];
        let parts = normalize_parts(rest.split(['\\', '/']).filter(|s| !s.is_empty()));
        return Some((root, parts));
    }
    if let Some(rest) = rest_path.strip_prefix('/') {
        let parts = normalize_parts(rest.split('/').filter(|s| !s.is_empty()));
        return Some((String::new(), parts));
    }
    None
}

fn normalize_parts<'a>(iter: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut out = Vec::new();
    for seg in iter {
        match seg {
            "" | "." => {}
            ".." => {
                let _ = out.pop();
            }
            other => out.push(other),
        }
    }
    out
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
}
