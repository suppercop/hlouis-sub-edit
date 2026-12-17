//! Aegisub 3.5.1 Export Subtitles dialog with filter pipeline (Karaoke template,
//! Transform Framerate, Clean Tags, Fix Styles), Clean Script Info, text encoding selector,
//! and multi-format export (ASS, SSA, SRT, `MicroDVD`, Plain Text, TTXT, `WebVTT`).

use ass_core::{
    AssEvent, AssTime, EventEntry, EventKind, EventsSection, KeyValueEntry, KeyValueSection,
    ScriptFile, Section, StyleEntry,
};
use autosave::AutosaveError;
#[cfg(not(windows))]
use autosave::SaveLockGuard;
#[cfg(windows)]
use autosave::{ExportDestination, ExportPublishError};
#[cfg(not(windows))]
use document::DiskStamp;
use egui::{
    Align, Color32, CornerRadius, Galley, Key, Modifiers, Role, ScrollArea, Sense, Shape,
    TextStyle, Ui, Vec2, WidgetInfo, epaint::RectShape,
};
use frame_tools::{
    FastCfrScale, map_event_times_transform, transform_framerate_in_place, transform_text_time_tags,
};
use i18n_catalog::{Catalog, Locale};
use keyframes::timecodes::CfrFast;
use keyframes::{TimeType, Timecodes};
use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use styles_catalog::find_unused_styles;
use subtitle_formats::{
    SubtitleFormat, SubtitleFormatError, WriteOptions, write_subtitle_bytes,
    write_subtitle_bytes_with_bom, write_subtitle_text,
};
use ui_theme::GalleyEpoch;

#[cfg(windows)]
type ExportWitness = ExportDestination;
#[cfg(not(windows))]
type ExportWitness = Option<DiskStamp>;

/// Output subtitle format for Export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExportFormat {
    #[default]
    Ass,
    Ssa,
    Srt,
    MicroDvd,
    PlainText,
    Ttxt,
    WebVtt,
    EbuStl,
    Encore,
    TranStation,
}

impl ExportFormat {
    /// Converts to [`subtitle_formats::SubtitleFormat`].
    #[must_use]
    pub const fn to_subtitle_format(self) -> SubtitleFormat {
        match self {
            Self::Ass => SubtitleFormat::Ass,
            Self::Ssa => SubtitleFormat::Ssa,
            Self::Srt => SubtitleFormat::Srt,
            Self::MicroDvd => SubtitleFormat::MicroDvd,
            Self::PlainText => SubtitleFormat::PlainText,
            Self::Ttxt => SubtitleFormat::Ttxt,
            Self::WebVtt => SubtitleFormat::WebVtt,
            Self::EbuStl => SubtitleFormat::EbuStl,
            Self::Encore => SubtitleFormat::Encore,
            Self::TranStation => SubtitleFormat::TranStation,
        }
    }

    /// All export subtitle formats in picker order.
    pub const ALL: [Self; 10] = [
        Self::Ass,
        Self::EbuStl,
        Self::Encore,
        Self::MicroDvd,
        Self::Srt,
        Self::Ssa,
        Self::Ttxt,
        Self::PlainText,
        Self::WebVtt,
        Self::TranStation,
    ];

    /// File extension (without leading dot) for this export format.
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Ass => "ass",
            Self::Ssa => "ssa",
            Self::Srt => "srt",
            Self::MicroDvd => "sub",
            Self::PlainText => "txt",
            Self::Ttxt => "ttxt",
            Self::WebVtt => "vtt",
            Self::EbuStl => "stl",
            Self::Encore => "encore.txt",
            Self::TranStation => "transtation.txt",
        }
    }

    /// Filter display name for native file dialogs.
    #[must_use]
    pub const fn filter_name(self) -> &'static str {
        match self {
            Self::Ass => "Advanced Substation Alpha (*.ass)",
            Self::Ssa => "SubStation Alpha (*.ssa)",
            Self::Srt => "SubRip (*.srt)",
            Self::MicroDvd => "MicroDVD (*.sub)",
            Self::PlainText => "Plain Text (*.txt)",
            Self::Ttxt => "MPEG-4 Timed Text (*.ttxt)",
            Self::WebVtt => "WebVTT (*.vtt)",
            Self::EbuStl => "EBU STL (*.stl)",
            Self::Encore => "Adobe Encore (*.encore.txt)",
            Self::TranStation => "TranStation (*.transtation.txt)",
        }
    }

    /// Localized filter display name for native file dialogs.
    #[must_use]
    pub fn localized_filter_name(self, catalog: &Catalog) -> &'static str {
        let key = match self {
            Self::Ass => "dlg-fmt-ass",
            Self::Ssa => "dlg-fmt-ssa",
            Self::Srt => "dlg-fmt-srt",
            Self::MicroDvd => "dlg-fmt-microdvd",
            Self::PlainText => "dlg-fmt-txt",
            Self::Ttxt => "dlg-fmt-ttxt",
            Self::WebVtt => "dlg-fmt-vtt",
            Self::EbuStl => "dlg-fmt-stl",
            Self::Encore => "dlg-fmt-encore",
            Self::TranStation => "dlg-fmt-transtation",
        };
        catalog.get(key).unwrap_or_else(|| self.filter_name())
    }
}

/// Export filter kinds matching Aegisub 3.5.1's Export dialog order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExportFilterKind {
    KaraokeTemplate,
    TransformFramerate,
    CleanTags,
    FixStyles,
}

impl ExportFilterKind {
    #[inline]
    const fn cache_index(self) -> usize {
        match self {
            Self::KaraokeTemplate => 0,
            Self::TransformFramerate => 1,
            Self::CleanTags => 2,
            Self::FixStyles => 3,
        }
    }

    /// Localized display label for this filter.
    #[must_use]
    pub fn label(self, catalog: &Catalog) -> &'static str {
        match self {
            Self::KaraokeTemplate => catalog
                .get("dlg-export-filter-karaoke")
                .unwrap_or("Karaoke template"),
            Self::TransformFramerate => catalog
                .get("dlg-export-filter-framerate")
                .unwrap_or("Transform Framerate"),
            Self::CleanTags => catalog
                .get("dlg-export-filter-clean-tags")
                .unwrap_or("Clean Tags"),
            Self::FixStyles => catalog
                .get("dlg-export-filter-fix-styles")
                .unwrap_or("Fix Styles"),
        }
    }

    /// Localized description shown in the Export dialog's description box.
    #[must_use]
    pub fn description(self, catalog: &Catalog) -> &'static str {
        match self {
            Self::KaraokeTemplate => catalog
                .get("dlg-export-filter-karaoke-desc")
                .unwrap_or("Applies karaoke template lines and code blocks to timed karaoke syllables."),
            Self::TransformFramerate => catalog
                .get("dlg-export-filter-framerate-desc")
                .unwrap_or(
                    "Transforms subtitle timestamps and time-based override tags between input and output framerates (CFR or VFR).",
                ),
            Self::CleanTags => catalog
                .get("dlg-export-filter-clean-tags-desc")
                .unwrap_or("Removes empty {} override blocks, merges adjacent }{ blocks, and cleans redundant override tag syntax."),
            Self::FixStyles => catalog
                .get("dlg-export-filter-fix-styles-desc")
                .unwrap_or("Replaces undefined style names referenced by dialogue or comment lines with the Default style."),
        }
    }
}

/// One toggleable, reorderable filter entry in the Export dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportFilterItem {
    pub kind: ExportFilterKind,
    pub enabled: bool,
}

/// Text encodings available in the Export dialog (`Unicode (UTF-8)` default).
pub const EXPORT_ENCODINGS: &[(&str, &str)] = &[
    ("Unicode (UTF-8)", "UTF-8"),
    ("Local", "Local"),
    ("Unicode (UTF-16LE)", "UTF-16LE"),
    ("Unicode (UTF-16BE)", "UTF-16BE"),
    ("Unicode (UTF-32LE)", "UTF-32LE"),
    ("Unicode (UTF-32BE)", "UTF-32BE"),
    ("Windows-1258 (Vietnamese)", "windows-1258"),
    ("Vietnamese (VISCII)", "VISCII"),
    ("Windows-1252 (Western European)", "windows-1252"),
    ("Shift_JIS (Japanese)", "Shift_JIS"),
    ("GB18030 (Simplified Chinese)", "GB18030"),
    ("Big5 (Traditional Chinese)", "Big5"),
    ("EUC-KR (Korean)", "EUC-KR"),
    ("Windows-1251 (Cyrillic)", "windows-1251"),
    ("ISO-8859-1 (Latin-1)", "ISO-8859-1"),
];

/// Framerate transform mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FramerateTransformMode {
    /// Constant framerate to constant framerate (`input_fps -> output_fps`).
    #[default]
    CfrToCfr,
    /// Variable framerate (using loaded video timecodes) to constant `output_fps`.
    VfrToCfr,
    /// Constant `input_fps` to variable framerate (using loaded video timecodes).
    CfrToVfr,
}

/// Framerate transform filter options (`src/export_framerate.cpp`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FramerateTransformConfig {
    pub enabled: bool,
    pub mode: FramerateTransformMode,
    pub input_fps: f64,
    pub output_fps: f64,
    pub reverse: bool,
}

impl Default for FramerateTransformConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: FramerateTransformMode::CfrToCfr,
            input_fps: 24_000.0 / 1_001.0,
            output_fps: 25.0,
            reverse: false,
        }
    }
}

/// Clean Script Info filter options (`src/export_cleaninfo.cpp`).
///
/// By default matches Aegisub's Clean Script Info filter: removes `[Aegisub Project Garbage]`
/// and non-essential `[Script Info]` keys while keeping unused styles and comment lines unless
/// the user explicitly checks those extra options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct CleanScriptInfoConfig {
    pub enabled: bool,
    pub strip_project_garbage: bool,
    pub strip_extra_info_keys: bool,
    pub strip_unused_styles: bool,
    pub strip_comments: bool,
}

impl Default for CleanScriptInfoConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            strip_project_garbage: true,
            strip_extra_info_keys: true,
            strip_unused_styles: false,
            strip_comments: false,
        }
    }
}

/// Combined export options.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ExportOptions {
    pub format: ExportFormat,
    pub framerate: FramerateTransformConfig,
    pub clean_info: CleanScriptInfoConfig,
}

/// Summary statistics for an export preview or completed export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExportSummary {
    pub output_events: usize,
    pub output_styles: usize,
    pub removed_comments: usize,
    pub removed_unused_styles: usize,
    pub stripped_garbage: bool,
}

const ESSENTIAL_INFO_KEYS: &[&str] = &[
    "Title",
    "ScriptType",
    "PlayResX",
    "PlayResY",
    "LayoutResX",
    "LayoutResY",
    "WrapStyle",
    "ScaledBorderAndShadow",
    "YCbCr Matrix",
    "Kerning",
    "Collisions",
    "Language",
    "Timer",
];

const NTSC_RATES: [(u64, u64); 4] = [
    (24_000, 1_001),
    (30_000, 1_001),
    (60_000, 1_001),
    (120_000, 1_001),
];

/// Converts a positive finite FPS value into a CFR [`Timecodes`] table, recognizing exact
/// NTSC rational rates (`23.976`, `29.97`, `59.94`, `119.88`) and exact integer rates.
fn fps_to_timecodes(fps: f64) -> Option<Timecodes> {
    if !fps.is_finite() || fps <= 0.0 {
        return None;
    }
    for (num, den) in NTSC_RATES {
        if (fps - (num as f64 / den as f64)).abs() < 1e-3 {
            return Timecodes::from_cfr(num, den).ok();
        }
    }
    let rounded = fps.round();
    if (fps - rounded).abs() < 1e-9 && (1.0..=10_000_000.0).contains(&rounded) {
        #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
        return Timecodes::from_cfr(rounded as u64, 1).ok();
    }
    let scaled = (fps * 1_000.0).round();
    if (1.0..=10_000_000.0).contains(&scaled) {
        #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
        return Timecodes::from_cfr(scaled as u64, 1_000).ok();
    }
    None
}

/// Cleans empty `{}` override blocks, merges adjacent `}{` override blocks, and removes
/// redundant empty `\` markers inside override blocks (matching Aegisub's Clean Tags filter).
///
/// Preserves any leading `{=N}` extradata prefix verbatim and never merges non-override comment
/// blocks (`{note}`) into adjacent override blocks or with each other.
#[must_use]
pub fn clean_tags_text(text: &str) -> String {
    let prefix_len = ass_core::extradata::event_extradata_prefix_len(text);
    let prefix = &text[..prefix_len];
    let mut rest = &text[prefix_len..];
    if !rest.as_bytes().contains(&b'{') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    out.push_str(prefix);
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('}') else {
            out.push('{');
            out.push_str(after_open);
            return out;
        };
        let first_body = &after_open[..close];
        rest = &after_open[close + 1..];

        if !first_body.trim_start().starts_with('\\') {
            // Comment or empty `{}` block: never merge with adjacent blocks.
            if !first_body.is_empty() {
                out.push('{');
                out.push_str(first_body);
                out.push('}');
            }
            continue;
        }

        let mut block = String::from(first_body);
        // Merge immediately adjacent `{...}` blocks ONLY when both bodies are override blocks
        // (trimmed start begins with `\`).
        while let Some(next_after_open) = rest.strip_prefix('{') {
            let Some(next_close) = next_after_open.find('}') else {
                break;
            };
            let next_body = &next_after_open[..next_close];
            if !next_body.trim_start().starts_with('\\') {
                break;
            }
            block.push_str(next_body);
            rest = &next_after_open[next_close + 1..];
        }

        // Clean redundant trailing or doubled backslashes inside override tags.
        let cleaned = clean_override_block_body(&block);
        if !cleaned.is_empty() {
            out.push('{');
            out.push_str(&cleaned);
            out.push('}');
        }
    }
    out.push_str(rest);
    out
}

fn clean_override_block_body(body: &str) -> String {
    if body.is_empty() {
        return String::new();
    }
    if !body.contains('\\') {
        return body.to_owned();
    }
    let mut out = String::with_capacity(body.len());
    let mut parts = body.split('\\');
    if let Some(prefix) = parts.next() {
        out.push_str(prefix);
    }
    for tag in parts {
        let trimmed = tag.trim();
        if trimmed.is_empty() {
            continue;
        }
        out.push('\\');
        out.push_str(trimmed);
    }
    out
}

/// Applies the Clean Tags filter to every event in `script`, returning the number of modified lines.
pub fn clean_tags_in_place(script: &mut ScriptFile) -> usize {
    let mut modified = 0usize;
    let Some(ev_sec) = script.events_section_mut() else {
        return 0;
    };
    for ev in ev_sec.events_mut() {
        let cleaned = clean_tags_text(ev.text());
        if cleaned != ev.text() {
            ev.set_text(cleaned);
            modified += 1;
        }
    }
    modified
}

fn is_vsfiltermod_rnd_tag(tag: &[u8]) -> bool {
    tag.len() >= 3
        && tag[0] == b'r'
        && tag[1] == b'n'
        && tag[2] == b'd'
        && (tag.len() == 3
            || matches!(
                tag[3],
                b'x' | b'y' | b'z' | b'X' | b'Y' | b'Z' | b's' | b'S' | b'0'
                    ..=b'9' | b'-' | b'+' | b'.' | b' ' | b'\t'
            ))
}

fn rewrite_missing_reset_tags(
    text: &str,
    defined: &HashSet<String>,
    fallback: &str,
) -> Option<String> {
    let bytes = text.as_bytes();
    if !bytes.contains(&b'{') || !text.contains("\\r") {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut copied_until = 0usize;
    let mut modified = false;
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] != b'{' {
            i += 1;
            continue;
        }
        let Some(rel_close) = text[i + 1..].find('}') else {
            break;
        };
        let block_end = i + 1 + rel_close;
        let mut j = i + 1;
        let mut paren_depth = 0usize;
        while j < block_end {
            match bytes[j] {
                b'(' => {
                    paren_depth = paren_depth.saturating_add(1);
                    j += 1;
                }
                b')' => {
                    paren_depth = paren_depth.saturating_sub(1);
                    j += 1;
                }
                b'\\' => {
                    let tag_start = j + 1;
                    let mut k = tag_start;
                    while k < block_end {
                        let b = bytes[k];
                        if b == b'\\' || b == b'(' || (paren_depth > 0 && b == b')') {
                            break;
                        }
                        k += 1;
                    }
                    let tag_bytes = &bytes[tag_start..k];
                    if tag_bytes.len() > 1
                        && tag_bytes[0] == b'r'
                        && !is_vsfiltermod_rnd_tag(tag_bytes)
                    {
                        let style_raw = &text[tag_start + 1..k];
                        let key = style_raw
                            .trim()
                            .trim_start_matches('*')
                            .to_ascii_lowercase();
                        if !key.is_empty() && !defined.contains(&key) {
                            out.push_str(&text[copied_until..=tag_start]);
                            out.push_str(fallback);
                            copied_until = k;
                            modified = true;
                        }
                    }
                    j = k;
                }
                _ => {
                    j += 1;
                }
            }
        }
        i = block_end + 1;
    }

    if !modified {
        return None;
    }
    out.push_str(&text[copied_until..]);
    Some(out)
}

/// Replaces undefined style references on events and inline `\rMissingStyle` override tags
/// with `"Default"` (matching Aegisub's `src/export_fixstyle.cpp`), returning the number of
/// fixed lines (`H10B-10`).
pub fn fix_styles_in_place(script: &mut ScriptFile) -> usize {
    let defined: HashSet<String> = script
        .styles()
        .map(|s| s.name().trim_start_matches('*').to_ascii_lowercase())
        .collect();
    let mut fixed = 0usize;
    let Some(ev_sec) = script.events_section_mut() else {
        return 0;
    };
    for ev in ev_sec.events_mut() {
        let mut line_fixed = false;
        let key = ev.style().trim_start_matches('*').to_ascii_lowercase();
        if !defined.contains(&key) {
            ev.set_style("Default");
            line_fixed = true;
        }
        if let Some(updated_text) = rewrite_missing_reset_tags(ev.text(), &defined, "Default") {
            ev.set_text(updated_text);
            line_fixed = true;
        }
        if line_fixed {
            fixed += 1;
        }
    }
    fixed
}

#[inline]
fn parse_u64_ascii(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() || bytes.len() > 15 {
        return None;
    }
    let mut val = 0i64;
    for &b in bytes {
        let d = b.wrapping_sub(b'0');
        if d > 9 {
            return None;
        }
        val = val * 10 + i64::from(d);
    }
    Some(val)
}

#[inline]
fn push_nonneg_i64(out: &mut String, v: i64) {
    if v <= 0 {
        out.push('0');
        return;
    }
    let mut n = v.unsigned_abs();
    let mut buf = [0u8; 20];
    let mut idx = buf.len();
    while n > 0 {
        idx -= 1;
        buf[idx] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    if let Ok(s) = std::str::from_utf8(&buf[idx..]) {
        out.push_str(s);
    }
}

/// Fast path for the common single leading `{\fad(t1,t2)}` override block under CFR->CFR:
/// avoids `core::fmt`, `StackBuf`, and repeated `fast_cfr()` dispatch while remaining bit-identical
/// to [`transform_text_time_tags`]. Returns `None` to fall back to the general tag rewriter.
enum FastFad {
    Unchanged,
    Rewritten(String),
}

#[inline]
fn try_transform_leading_fad_cfr(
    text: &str,
    old_start_ms: i64,
    old_end_ms: i64,
    in_fc: CfrFast,
    out_fc: CfrFast,
) -> Option<FastFad> {
    let bytes = text.as_bytes();
    if bytes.len() < 10 || !bytes.starts_with(b"{\\fad(") {
        return None;
    }
    let mut i = 6usize;
    let comma_rel = bytes[i..].iter().position(|&b| b == b',')?;
    let t1 = parse_u64_ascii(&bytes[i..i + comma_rel])?;
    i += comma_rel + 1;
    let close_paren_rel = bytes[i..].iter().position(|&b| b == b')')?;
    let t2 = parse_u64_ascii(&bytes[i..i + close_paren_rel])?;
    let after_paren = i + close_paren_rel + 1;
    if bytes.get(after_paren) != Some(&b'}') {
        return None;
    }
    let rest = &bytes[after_paren + 1..];
    if rest.contains(&b'{') {
        return None;
    }

    let new_s = in_fc.convert_time_ms_fast(out_fc, old_start_ms)?;
    let new_e = in_fc.convert_time_ms_fast(out_fc, old_end_ms)?;
    let nt1 = in_fc
        .convert_time_ms_fast(out_fc, old_start_ms.saturating_add(t1))?
        .saturating_sub(new_s)
        .max(0);
    let nt2 = new_e
        .saturating_sub(in_fc.convert_time_ms_fast(out_fc, old_end_ms.saturating_sub(t2))?)
        .max(0);

    if nt1 == t1 && nt2 == t2 {
        return Some(FastFad::Unchanged);
    }

    let mut buf = String::with_capacity(text.len() + 4);
    buf.push_str("{\\fad(");
    push_nonneg_i64(&mut buf, nt1);
    buf.push(',');
    push_nonneg_i64(&mut buf, nt2);
    buf.push_str(")}");
    buf.push_str(&text[after_paren + 1..]);
    Some(FastFad::Rewritten(buf))
}

/// Fused event clone + framerate transform: avoids both `raw_line` cloning and double `text`
/// allocation when time tags change.
#[inline]
fn build_transformed_event(
    ev: &AssEvent,
    new_start: AssTime,
    new_end: AssTime,
    src: &Timecodes,
    dst: &Timecodes,
    fast_pair: Option<(CfrFast, CfrFast)>,
) -> AssEvent {
    let old_start = ev.start();
    let old_end = ev.end();
    let text = ev.text();
    let new_text = if text.as_bytes().contains(&b'{') {
        let old_start_ms = old_start.as_ms().cast_signed();
        let old_end_ms = old_end.as_ms().cast_signed();
        if let Some((in_fc, out_fc)) = fast_pair
            && let Some(fast_res) =
                try_transform_leading_fad_cfr(text, old_start_ms, old_end_ms, in_fc, out_fc)
        {
            match fast_res {
                FastFad::Unchanged => None,
                FastFad::Rewritten(s) => Some(s),
            }
        } else {
            transform_text_time_tags(
                text,
                old_start_ms,
                old_end_ms,
                new_start.as_ms().cast_signed(),
                new_end.as_ms().cast_signed(),
                src,
                dst,
            )
        }
    } else {
        None
    };

    if new_start == old_start && new_end == old_end && new_text.is_none() {
        return ev.clone();
    }

    let owned_text = new_text.unwrap_or_else(|| text.to_owned());
    let mut out = AssEvent::dialogue(new_start, new_end, owned_text);
    if ev.kind() != EventKind::Dialogue {
        out.set_kind(ev.kind());
    }
    if ev.layer() != 0 {
        out.set_layer(ev.layer());
    }
    if ev.style() != "Default" {
        out.set_style(ev.style());
    }
    if !ev.name().is_empty() {
        out.set_name(ev.name());
    }
    if ev.margin_l() != 0 {
        out.set_margin_l(ev.margin_l());
    }
    if ev.margin_r() != 0 {
        out.set_margin_r(ev.margin_r());
    }
    if ev.margin_v() != 0 {
        out.set_margin_v(ev.margin_v());
    }
    if !ev.effect().is_empty() {
        out.set_effect(ev.effect());
    }
    out
}

#[allow(clippy::too_many_lines)]
fn format_invalid_fps_err(catalog: Option<&Catalog>, is_input: bool, fps: f64) -> String {
    if let Some(cat) = catalog {
        let key = if is_input {
            "err-export-invalid-input-fps"
        } else {
            "err-export-invalid-output-fps"
        };
        let fps_str = fps.to_string();
        let mut msg = String::new();
        cat.format_into(key, &[("fps", &fps_str)], &mut msg);
        if !msg.is_empty() {
            return msg;
        }
    }
    let kind = if is_input { "input" } else { "output" };
    format!("invalid {kind} FPS for framerate transform: {fps}")
}

fn format_vfr_missing_err(catalog: Option<&Catalog>) -> String {
    catalog
        .and_then(|cat| cat.get("err-export-vfr-needs-timecodes"))
        .unwrap_or("VFR framerate transform requires loaded video timecodes")
        .to_owned()
}

fn build_exported_script_inner(
    script: &ScriptFile,
    opts: &ExportOptions,
    timecodes: Option<&Timecodes>,
) -> (ScriptFile, ExportSummary, Option<String>) {
    build_exported_script_inner_localized(script, opts, timecodes, None)
}

#[allow(clippy::too_many_lines)]
fn build_exported_script_inner_localized(
    script: &ScriptFile,
    opts: &ExportOptions,
    timecodes: Option<&Timecodes>,
    catalog: Option<&Catalog>,
) -> (ScriptFile, ExportSummary, Option<String>) {
    let clean = opts.clean_info.enabled;
    let strip_garbage = clean && opts.clean_info.strip_project_garbage;
    let strip_extra_keys = clean && opts.clean_info.strip_extra_info_keys;
    let strip_comments = clean && opts.clean_info.strip_comments;
    let strip_unused_styles = clean && opts.clean_info.strip_unused_styles;

    let mut transform_err: Option<String> = None;
    let mut owned_tc_pair: Option<(Timecodes, Option<Timecodes>)> = None;
    if opts.framerate.enabled {
        match opts.framerate.mode {
            FramerateTransformMode::CfrToVfr => {
                if timecodes.is_none() {
                    transform_err = Some(format_vfr_missing_err(catalog));
                } else if let Some(input_tc) = fps_to_timecodes(opts.framerate.input_fps) {
                    owned_tc_pair = Some((input_tc, None));
                } else {
                    transform_err = Some(format_invalid_fps_err(
                        catalog,
                        true,
                        opts.framerate.input_fps,
                    ));
                }
            }
            FramerateTransformMode::VfrToCfr => {
                if timecodes.is_none() {
                    transform_err = Some(format_vfr_missing_err(catalog));
                } else if let Some(output_tc) = fps_to_timecodes(opts.framerate.output_fps) {
                    owned_tc_pair = Some((output_tc, None));
                } else {
                    transform_err = Some(format_invalid_fps_err(
                        catalog,
                        false,
                        opts.framerate.output_fps,
                    ));
                }
            }
            FramerateTransformMode::CfrToCfr => {
                if let Some(output_tc) = fps_to_timecodes(opts.framerate.output_fps) {
                    if let Some(input_tc) = fps_to_timecodes(opts.framerate.input_fps) {
                        owned_tc_pair = Some((output_tc, Some(input_tc)));
                    } else {
                        transform_err = Some(format_invalid_fps_err(
                            catalog,
                            true,
                            opts.framerate.input_fps,
                        ));
                    }
                } else {
                    transform_err = Some(format_invalid_fps_err(
                        catalog,
                        false,
                        opts.framerate.output_fps,
                    ));
                }
            }
        }
    }

    // Aegisub Export Transform Framerate:
    // Forward (`reverse == false`): `dst.frame_to_time(src.time_to_frame(t))` where
    // `src = output_tc`, `dst = input_tc` (e.g. 23.976 -> 25 scales times by ~25/23.976).
    // Reverse (`reverse == true`): swaps `src` and `dst`.
    let tc_refs: Option<(&Timecodes, &Timecodes)> =
        owned_tc_pair
            .as_ref()
            .and_then(|(primary_tc, secondary_tc_opt)| {
                match (opts.framerate.mode, secondary_tc_opt, timecodes) {
                    (FramerateTransformMode::CfrToVfr, _, Some(vfr_tc)) => {
                        Some(if opts.framerate.reverse {
                            (primary_tc, vfr_tc)
                        } else {
                            (vfr_tc, primary_tc)
                        })
                    }
                    (FramerateTransformMode::VfrToCfr, _, Some(vfr_tc)) => {
                        Some(if opts.framerate.reverse {
                            (vfr_tc, primary_tc)
                        } else {
                            (primary_tc, vfr_tc)
                        })
                    }
                    (FramerateTransformMode::CfrToCfr, Some(input_tc), _) => {
                        Some(if opts.framerate.reverse {
                            (input_tc, primary_tc)
                        } else {
                            (primary_tc, input_tc)
                        })
                    }
                    _ => None,
                }
            });
    let fast_pair = tc_refs.and_then(|(s, d)| s.fast_cfr().zip(d.fast_cfr()));
    let fast_scale = tc_refs.and_then(|(s, d)| FastCfrScale::try_new(s, d));

    let mut summary = ExportSummary::default();
    let mut sections = Vec::with_capacity(script.sections.len());
    let mut fused_transformed = false;
    let mut saw_events = false;

    for sec in &script.sections {
        match sec {
            Section::AegisubGarbage(_) if strip_garbage => {
                summary.stripped_garbage = true;
            }
            Section::ScriptInfo(info) if strip_extra_keys => {
                let mut filtered = Vec::with_capacity(info.entries.len());
                for entry in &info.entries {
                    let keep = match entry {
                        KeyValueEntry::KeyValue { key, .. } => ESSENTIAL_INFO_KEYS
                            .iter()
                            .any(|k| k.eq_ignore_ascii_case(key)),
                        KeyValueEntry::Blank => true,
                        KeyValueEntry::Comment(_) | KeyValueEntry::Raw(_) => false,
                    };
                    if keep {
                        filtered.push(entry.clone());
                    }
                }
                sections.push(Section::ScriptInfo(KeyValueSection {
                    header: info.header.clone(),
                    entries: filtered,
                }));
            }
            Section::Events(ev_sec)
                if (strip_comments || tc_refs.is_some())
                    && ev_sec.pre_format_entries().is_empty() =>
            {
                saw_events = true;
                let before = ev_sec.event_count();
                let mut new_sec = EventsSection::new(ev_sec.header.clone());
                if new_sec.format != ev_sec.format {
                    new_sec.format.clone_from(&ev_sec.format);
                }
                new_sec.raw_format_line.clone_from(&ev_sec.raw_format_line);
                let mut entries = Vec::with_capacity(ev_sec.entries().len());
                for entry in ev_sec.entries() {
                    match entry {
                        EventEntry::Event(ev) => {
                            if strip_comments && ev.kind() == EventKind::Comment {
                                continue;
                            }
                            if let Some((src, dst)) = tc_refs {
                                let (new_start, new_end) = fast_scale
                                    .and_then(|fs| fs.map_pair(ev.start(), ev.end()))
                                    .unwrap_or_else(|| {
                                        map_event_times_transform(ev.start(), ev.end(), src, dst)
                                    });
                                entries.push(EventEntry::Event(build_transformed_event(
                                    ev, new_start, new_end, src, dst, fast_pair,
                                )));
                            } else {
                                entries.push(EventEntry::Event(ev.clone()));
                            }
                        }
                        other => entries.push(other.clone()),
                    }
                }
                new_sec.set_entries(entries);
                if strip_comments {
                    summary.removed_comments = before.saturating_sub(new_sec.event_count());
                }
                summary.output_events = new_sec.event_count();
                if tc_refs.is_some() {
                    fused_transformed = true;
                }
                sections.push(Section::Events(new_sec));
            }
            Section::Events(ev_sec) if strip_comments => {
                saw_events = true;
                let mut cloned = ev_sec.clone();
                let before = cloned.event_count();
                cloned.retain_entries(|entry| match entry {
                    EventEntry::Event(ev) => ev.kind() != EventKind::Comment,
                    _ => true,
                });
                summary.removed_comments = before.saturating_sub(cloned.event_count());
                summary.output_events = cloned.event_count();
                sections.push(Section::Events(cloned));
            }
            Section::Events(ev_sec) => {
                saw_events = true;
                summary.output_events = ev_sec.event_count();
                sections.push(Section::Events(ev_sec.clone()));
            }
            Section::Styles(st_sec) => {
                summary.output_styles = st_sec.style_count();
                sections.push(Section::Styles(st_sec.clone()));
            }
            other => {
                sections.push(other.clone());
            }
        }
    }

    let mut out = ScriptFile {
        has_bom: script.has_bom,
        line_ending: script.line_ending,
        line_endings: script.line_endings.clone(),
        trailing_newline: script.trailing_newline,
        sections,
    };

    if strip_unused_styles {
        let unused: HashSet<String> = find_unused_styles(&out).into_iter().collect();
        if !unused.is_empty()
            && let Some(st_sec) = out.styles_section_mut()
        {
            let before = st_sec.style_count();
            st_sec.entries.retain(|entry| match entry {
                StyleEntry::Style(st) => !unused.contains(st.name()),
                _ => true,
            });
            summary.removed_unused_styles = before.saturating_sub(st_sec.style_count());
            summary.output_styles = st_sec.style_count();
        }
    }

    if let Some((src, dst)) = tc_refs
        && (!fused_transformed || !saw_events)
        && let Err(err) = transform_framerate_in_place(&mut out, src, dst)
    {
        transform_err = Some(format!("framerate transform failed: {err}"));
    }

    (out, summary, transform_err)
}

/// One Automation 4 export filter registered with the Export dialog (`Opus #27`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportAutomationFilterEntry {
    pub id: String,
    pub name: String,
    pub description: String,
    pub priority: i32,
    pub enabled: bool,
}

/// Host callbacks allowing the Export pipeline to invoke real Automation 4 / Lua runners
/// instead of fallback heuristics (`Opus #23` / `Opus #27`).
#[derive(Default)]
#[allow(clippy::type_complexity)]
pub struct ExportFilterRunners<'a> {
    /// Overrides the built-in heuristic Karaoke Template runner when provided.
    pub run_karaoke_template: Option<&'a mut dyn FnMut(&mut ScriptFile) -> Result<(), String>>,
    /// Invokes a registered Automation 4 export filter by its [`ExportAutomationFilterEntry::id`].
    pub run_automation_filter:
        Option<&'a mut dyn FnMut(&str, &mut ScriptFile) -> Result<(), String>>,
}

/// Applies the ordered Aegisub export filter pipeline (`filters`) plus `opts` to `script`.
///
/// # Errors
/// Returns an error string if framerate transformation is enabled with invalid FPS or missing
/// VFR timecodes.
pub fn apply_export_filters(
    script: &ScriptFile,
    filters: &[ExportFilterItem],
    opts: &ExportOptions,
    timecodes: Option<&Timecodes>,
) -> Result<(ScriptFile, ExportSummary), String> {
    let mut runners = ExportFilterRunners::default();
    apply_export_filters_inner(script, filters, &[], opts, timecodes, None, &mut runners)
}

/// Applies built-in and registered Automation 4 Export filters using host-supplied `runners`.
///
/// # Errors
/// Propagates any error from framerate transformation, `run_karaoke_template`, or `run_automation_filter`.
pub fn apply_export_filters_with_runners(
    script: &ScriptFile,
    filters: &[ExportFilterItem],
    automation_filters: &[ExportAutomationFilterEntry],
    opts: &ExportOptions,
    timecodes: Option<&Timecodes>,
    mut runners: ExportFilterRunners<'_>,
) -> Result<(ScriptFile, ExportSummary), String> {
    apply_export_filters_inner(
        script,
        filters,
        automation_filters,
        opts,
        timecodes,
        None,
        &mut runners,
    )
}

/// Ordered slot inside the Export dialog's unified filter pipeline (`H10B-02`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportPipelineSlot {
    Builtin(ExportFilterKind),
    Automation(String),
}

fn apply_export_filters_inner(
    script: &ScriptFile,
    filters: &[ExportFilterItem],
    automation_filters: &[ExportAutomationFilterEntry],
    opts: &ExportOptions,
    timecodes: Option<&Timecodes>,
    catalog: Option<&Catalog>,
    runners: &mut ExportFilterRunners<'_>,
) -> Result<(ScriptFile, ExportSummary), String> {
    apply_export_filters_ordered_inner(
        script,
        filters,
        automation_filters,
        None,
        opts,
        timecodes,
        catalog,
        runners,
    )
}

fn resolve_export_pipeline_order(
    filters: &[ExportFilterItem],
    automation_filters: &[ExportAutomationFilterEntry],
    pipeline_order: Option<&[ExportPipelineSlot]>,
) -> Vec<ExportPipelineSlot> {
    let mut resolved_order: Vec<ExportPipelineSlot> = Vec::new();
    if let Some(order) = pipeline_order
        && !order.is_empty()
    {
        resolved_order.extend(order.iter().cloned());
        return resolved_order;
    }
    for item in filters {
        resolved_order.push(ExportPipelineSlot::Builtin(item.kind));
    }
    if automation_filters.is_sorted_by(|a, b| a.priority >= b.priority) {
        for entry in automation_filters {
            resolved_order.push(ExportPipelineSlot::Automation(entry.id.clone()));
        }
    } else {
        let mut ordered: Vec<(usize, i32)> = automation_filters
            .iter()
            .enumerate()
            .map(|(i, e)| (i, e.priority))
            .collect();
        ordered.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        for (idx, _) in ordered {
            resolved_order.push(ExportPipelineSlot::Automation(
                automation_filters[idx].id.clone(),
            ));
        }
    }
    resolved_order
}

#[allow(clippy::too_many_arguments)]
fn apply_export_filters_ordered_inner(
    script: &ScriptFile,
    filters: &[ExportFilterItem],
    automation_filters: &[ExportAutomationFilterEntry],
    pipeline_order: Option<&[ExportPipelineSlot]>,
    opts: &ExportOptions,
    timecodes: Option<&Timecodes>,
    catalog: Option<&Catalog>,
    runners: &mut ExportFilterRunners<'_>,
) -> Result<(ScriptFile, ExportSummary), String> {
    let resolved_order = resolve_export_pipeline_order(filters, automation_filters, pipeline_order);

    let is_slot_enabled = |slot: &ExportPipelineSlot| -> bool {
        match slot {
            ExportPipelineSlot::Builtin(kind) => filters
                .iter()
                .find(|f| f.kind == *kind)
                .is_some_and(|f| f.enabled),
            ExportPipelineSlot::Automation(id) => automation_filters
                .iter()
                .find(|a| a.id == *id)
                .is_some_and(|a| a.enabled),
        }
    };

    let mut effective_opts = opts.clone();
    let fps_pos = resolved_order.iter().position(|s| {
        matches!(
            s,
            ExportPipelineSlot::Builtin(ExportFilterKind::TransformFramerate)
        ) && is_slot_enabled(s)
    });
    let any_earlier_filter = fps_pos.is_some_and(|pos| {
        resolved_order[..pos].iter().any(|s| {
            !matches!(
                s,
                ExportPipelineSlot::Builtin(ExportFilterKind::TransformFramerate)
            ) && is_slot_enabled(s)
        })
    });
    // Use fused fast transform path when TransformFramerate is not ordered after other enabled filters.
    effective_opts.framerate.enabled = fps_pos.is_some() && !any_earlier_filter;

    let (mut out, mut summary, err) =
        build_exported_script_inner_localized(script, &effective_opts, timecodes, catalog);
    if let Some(msg) = err {
        return Err(msg);
    }

    for slot in &resolved_order {
        if !is_slot_enabled(slot) {
            continue;
        }
        match slot {
            ExportPipelineSlot::Builtin(ExportFilterKind::CleanTags) => {
                let _ = clean_tags_in_place(&mut out);
            }
            ExportPipelineSlot::Builtin(ExportFilterKind::FixStyles) => {
                let _ = fix_styles_in_place(&mut out);
            }
            ExportPipelineSlot::Builtin(ExportFilterKind::KaraokeTemplate) => {
                if let Some(runner) = runners.run_karaoke_template.as_deref_mut() {
                    runner(&mut out)?;
                } else {
                    let templater =
                        kara_templater::KaraTemplater::new(kara_templater::EngineConfig::default());
                    let extents = karaskel::FontTextExtents::new();
                    templater
                        .apply(&mut out, &extents)
                        .map_err(|e| e.to_string())?;
                }
            }
            ExportPipelineSlot::Builtin(ExportFilterKind::TransformFramerate) => {
                if any_earlier_filter {
                    let mut fps_only = effective_opts.clone();
                    fps_only.framerate.enabled = true;
                    fps_only.clean_info.enabled = false;
                    let (transformed, _, fps_err) =
                        build_exported_script_inner_localized(&out, &fps_only, timecodes, catalog);
                    if let Some(msg) = fps_err {
                        return Err(msg);
                    }
                    out = transformed;
                }
            }
            ExportPipelineSlot::Automation(id) => {
                if let Some(runner) = runners.run_automation_filter.as_deref_mut() {
                    runner(id, &mut out)?;
                }
            }
        }
    }

    summary.output_events = out
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);
    summary.output_styles = out
        .styles_section()
        .map_or(0, ass_core::StylesSection::style_count);

    Ok((out, summary))
}

fn resolve_export_encoding_label(encoding_label: &str) -> &str {
    if let Some(&(_, code)) = EXPORT_ENCODINGS
        .iter()
        .find(|&&(disp, _)| disp.eq_ignore_ascii_case(encoding_label))
    {
        return code;
    }
    crate::encoding::ENCODING_CHOICES
        .iter()
        .find(|&&(_, disp)| disp.eq_ignore_ascii_case(encoding_label))
        .map_or(encoding_label, |&(code, _)| code)
}

fn serialize_in_format(
    script: &ScriptFile,
    format: ExportFormat,
    fps: f64,
) -> Result<String, String> {
    let sub_fmt = format.to_subtitle_format();
    let opts = WriteOptions {
        encoding: "UTF-8".to_owned(),
        microdvd_fps: fps,
    };
    if sub_fmt == SubtitleFormat::EbuStl {
        let bytes = write_subtitle_bytes(script, sub_fmt, &opts).map_err(|e| e.to_string())?;
        return Ok(String::from_utf8_lossy(&bytes).into_owned());
    }
    write_subtitle_text(script, sub_fmt, &opts).map_err(|e| e.to_string())
}

fn serialize_bytes_in_format_typed(
    script: &ScriptFile,
    format: ExportFormat,
    fps: f64,
    encoding_label: &str,
) -> Result<Vec<u8>, SubtitleFormatError> {
    let encoding = resolve_export_encoding_label(encoding_label);
    if format == ExportFormat::Srt && !script.has_bom && encoding.eq_ignore_ascii_case("UTF-8") {
        // The UTF-8 SRT serializer already owns the final bytes. No transcoder or BOM step.
        return Ok(subtitle_formats::srt::write_srt(script).into_bytes());
    }
    let opts = WriteOptions {
        encoding: encoding.to_owned(),
        microdvd_fps: fps,
    };
    let format = format.to_subtitle_format();
    // Export is a new file. Add the target BOM for all wide Unicode formats;
    // keep the source preference for UTF-8. Save has a separate explicit override.
    if script.has_bom {
        write_subtitle_bytes_with_bom(script, format, &opts, true)
    } else {
        write_subtitle_bytes(script, format, &opts)
    }
}

fn serialize_bytes_in_format(
    script: &ScriptFile,
    format: ExportFormat,
    fps: f64,
    encoding_label: &str,
) -> Result<Vec<u8>, String> {
    serialize_bytes_in_format_typed(script, format, fps, encoding_label).map_err(|e| e.to_string())
}

/// Maps each dialogue timestamp through variable-framerate `timecodes` onto a constant `ref_fps`
/// timeline so `write_microdvd(..., ref_fps)` produces exact VFR frame indices `{start}{end}` (`H10B-03`).
fn apply_microdvd_vfr_timestamps(script: &ScriptFile, tc: &Timecodes, ref_fps: f64) -> ScriptFile {
    let safe_fps = if ref_fps.is_finite() && ref_fps > 0.0 {
        ref_fps
    } else {
        24_000.0 / 1_001.0
    };
    let mut out = script.clone();
    let Some(ev_sec) = out.events_section_mut() else {
        return out;
    };
    let start_frame_to_ass_cs = |frame: u32| -> AssTime {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let cs = ((f64::from(frame) * 100.0) / safe_fps + 1e-9)
            .floor()
            .max(0.0) as u32;
        AssTime::from_cs(cs)
    };
    let end_frame_to_ass_cs = |frame: u32| -> AssTime {
        // Place the ASS end timestamp at the frame's temporal midpoint (`frame + 0.5`) so
        // exact CFR boundary rounding (`ass_end_time_to_frame` in `subtitle-formats`, ASS-09)
        // maps unambiguously back to `frame` instead of landing on the prior frame boundary.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let ms = ((f64::from(frame) + 0.5) * 1000.0 / safe_fps)
            .round()
            .max(0.0) as u64;
        AssTime::from_ms_rounded(ms)
    };
    for ev in ev_sec.events_mut() {
        let s_ms = i64::from(ev.start().as_cs()) * 10;
        let e_ms = i64::from(ev.end().as_cs()) * 10;
        let s_frame = tc.time_ms_to_frame(s_ms, TimeType::Start);
        let e_frame = tc.time_ms_to_frame(e_ms, TimeType::End).max(s_frame);
        let start_t = start_frame_to_ass_cs(s_frame);
        let end_t = end_frame_to_ass_cs(e_frame).max(start_t);
        ev.set_start(start_t);
        ev.set_end(end_t);
    }
    out
}

/// Strictly encodes `text` using the Export dialog `encoding_label` and optional `has_bom`,
/// returning an explicit error if characters cannot be represented in the target charset (`H10B-03`).
pub fn try_encode_export_text(
    text: &str,
    encoding_label: &str,
    has_bom: bool,
) -> Result<Vec<u8>, String> {
    let resolved = resolve_export_encoding_label(encoding_label);
    subtitle_formats::encode_text_strict(text, resolved, has_bom).map_err(|e| e.to_string())
}

/// Encodes ASS text for saving using `encoding_label` while honoring `has_bom`.
///
/// Returns `(bytes, had_unmappable)`.
#[must_use]
pub fn encode_ass_for_save(text: &str, encoding_label: &str, has_bom: bool) -> (Vec<u8>, bool) {
    let resolved = resolve_export_encoding_label(encoding_label);
    subtitle_formats::encode_text_for_save(text, resolved, has_bom)
}

/// Encodes `text` using the selected Export dialog encoding display label, checking `had_errors`
/// and decomposing Vietnamese for Windows-1258. Callers needing explicit failure on unmappable
/// characters should call [`try_encode_export_text`].
#[must_use]
pub fn encode_export_text(text: &str, encoding_label: &str) -> Vec<u8> {
    let has_bom = text.starts_with('\u{FEFF}');
    let resolved = resolve_export_encoding_label(encoding_label);
    let (bytes, _) = subtitle_formats::encode_text_for_save(text, resolved, has_bom);
    bytes
}

/// Builds a transformed & cleaned clone of `script` (CFR->CFR only) without mutating the active document.
#[must_use]
pub fn build_exported_script(
    script: &ScriptFile,
    opts: &ExportOptions,
) -> (ScriptFile, ExportSummary) {
    build_exported_script_with_timecodes(script, opts, None)
}

/// Builds a transformed & cleaned clone of `script`, supporting both `CfrToCfr` and `VfrToCfr`
/// when `timecodes` are supplied.
#[must_use]
pub fn build_exported_script_with_timecodes(
    script: &ScriptFile,
    opts: &ExportOptions,
    timecodes: Option<&Timecodes>,
) -> (ScriptFile, ExportSummary) {
    let (out, summary, _) = build_exported_script_inner(script, opts, timecodes);
    (out, summary)
}

/// Fallible variant of [`build_exported_script_with_timecodes`] that surfaces framerate transform
/// configuration or execution errors instead of silently ignoring them.
///
/// # Errors
/// Returns an error message if framerate transform is enabled with invalid FPS, missing VFR
/// timecodes, or if `frame_tools::transform_framerate_in_place` fails.
pub fn try_build_exported_script_with_timecodes(
    script: &ScriptFile,
    opts: &ExportOptions,
    timecodes: Option<&Timecodes>,
) -> Result<(ScriptFile, ExportSummary), String> {
    let (out, summary, err) = build_exported_script_inner(script, opts, timecodes);
    if let Some(msg) = err {
        return Err(msg);
    }
    Ok((out, summary))
}

/// Applies export filters and serializes to the configured [`ExportFormat`].
#[must_use]
pub fn export_script_to_string(
    script: &ScriptFile,
    opts: &ExportOptions,
) -> (String, ExportSummary) {
    export_script_to_string_with_timecodes(script, opts, None)
}

/// Applies export filters (including optional VFR timecodes) and serializes to the configured [`ExportFormat`].
#[must_use]
pub fn export_script_to_string_with_timecodes(
    script: &ScriptFile,
    opts: &ExportOptions,
    timecodes: Option<&Timecodes>,
) -> (String, ExportSummary) {
    let (transformed, summary) = build_exported_script_with_timecodes(script, opts, timecodes);
    // Infallible legacy wrapper; callers needing serialization errors use
    // `try_export_script_to_string_with_timecodes`.
    let text = serialize_in_format(&transformed, opts.format, opts.framerate.output_fps)
        .unwrap_or_default();
    (text, summary)
}

/// Fallible variant of [`export_script_to_string_with_timecodes`] that surfaces framerate
/// transform and format serialization errors.
///
/// # Errors
/// Returns an error message if framerate transformation or format serialization fails.
pub fn try_export_script_to_string_with_timecodes(
    script: &ScriptFile,
    opts: &ExportOptions,
    timecodes: Option<&Timecodes>,
) -> Result<(String, ExportSummary), String> {
    let (transformed, summary) = try_build_exported_script_with_timecodes(script, opts, timecodes)?;
    let text = serialize_in_format(&transformed, opts.format, opts.framerate.output_fps)?;
    Ok((text, summary))
}

/// Exports `script` to `dest` on disk using `opts`.
///
/// # Errors
/// Returns an error message if framerate transformation or writing `dest` fails.
pub fn export_script_to_path(
    script: &ScriptFile,
    opts: &ExportOptions,
    dest: &Path,
) -> Result<ExportSummary, String> {
    export_script_to_path_with_timecodes(script, opts, None, dest)
}

/// Exports `script` to `dest` on disk using `opts`, optional `timecodes`, and `"UTF-8"`.
///
/// # Errors
/// Returns an error message if framerate transformation, serialization, or writing `dest` fails.
pub fn export_script_to_path_with_timecodes(
    script: &ScriptFile,
    opts: &ExportOptions,
    timecodes: Option<&Timecodes>,
    dest: &Path,
) -> Result<ExportSummary, String> {
    export_script_to_path_with_timecodes_and_encoding(script, opts, timecodes, dest, "UTF-8")
}

/// Exports `script` to `dest` on disk using `opts`, optional `timecodes`, and explicit `encoding`.
///
/// # Errors
/// Returns an error message if framerate transformation, encoding, or writing `dest` fails.
pub fn export_script_to_path_with_timecodes_and_encoding(
    script: &ScriptFile,
    opts: &ExportOptions,
    timecodes: Option<&Timecodes>,
    dest: &Path,
    encoding: &str,
) -> Result<ExportSummary, String> {
    let expected_dest = capture_export_destination(dest, None)?;
    let (transformed, summary) = try_build_exported_script_with_timecodes(script, opts, timecodes)?;
    let bytes = serialize_bytes_in_format(
        &transformed,
        opts.format,
        opts.framerate.output_fps,
        encoding,
    )?;
    write_export_under_lock(dest, &bytes, &expected_dest)
        .map_err(|detail| format_export_status_detail(detail, None))?;
    Ok(summary)
}

/// Outcome emitted by [`show_export_dialog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportDialogAction {
    None,
    Exported {
        path_display: String,
        lines: usize,
    },
    /// Emitted when no [`crate::NativeFileDialogHook`] is installed so the host opens an
    /// owner-parented save dialog and then calls [`complete_export_to_path`].
    RequestSavePath,
    Help,
    Close,
}

/// 12 standard Aegisub `MicroDVD` FPS choices (matching `FileModal::MicroDvdFps`).
pub const EXPORT_MICRODVD_FPS_CHOICES: [(&str, Option<f64>); 12] = [
    ("From video (VFR)", None),
    ("15", Some(15.0)),
    ("23.976", Some(24_000.0 / 1_001.0)),
    ("24", Some(24.0)),
    ("25", Some(25.0)),
    ("29.97", Some(30_000.0 / 1_001.0)),
    ("30", Some(30.0)),
    ("50", Some(50.0)),
    ("59.94", Some(60_000.0 / 1_001.0)),
    ("60", Some(60.0)),
    ("119.88", Some(120_000.0 / 1_001.0)),
    ("120", Some(120.0)),
];

/// Deferred `.sub` export waiting for the 12-entry Aegisub FPS confirmation modal.
#[derive(Debug, Clone)]
pub struct PendingMicroDvdExport {
    pub dest: PathBuf,
    expected_dest: ExportWitness,
    pub transformed: ScriptFile,
    pub summary: ExportSummary,
    pub encoding_label: String,
    pub fps_index: usize,
}

#[derive(Debug, Clone)]
enum WriteFailureReason {
    ReadOnlyTarget,
    TargetInUse(String),
    DiskFull,
    SaveLockBusy(String),
    Io(String),
    Other(String),
}

impl WriteFailureReason {
    fn from_autosave(err: &AutosaveError) -> Self {
        match err {
            AutosaveError::ReadOnlyTarget { .. } => Self::ReadOnlyTarget,
            AutosaveError::TargetInUse { source, .. } => Self::TargetInUse(source.to_string()),
            AutosaveError::DiskFull { .. } => Self::DiskFull,
            AutosaveError::SaveLockBusy { source, .. } => Self::SaveLockBusy(source.to_string()),
            AutosaveError::Io { source, .. } | AutosaveError::PruneFailed { source, .. } => {
                Self::Io(source.to_string())
            }
            other => Self::Other(other.to_string()),
        }
    }

    #[cfg(not(windows))]
    fn from_io(err: &std::io::Error) -> Self {
        if autosave::is_sharing_violation_io_error(err) {
            Self::TargetInUse(err.to_string())
        } else if matches!(
            err.kind(),
            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
        ) {
            Self::ReadOnlyTarget
        } else {
            Self::Io(err.to_string())
        }
    }

    fn render(&self, catalog: Option<&Catalog>) -> String {
        let fmt_key = |key: &str, args: &[(&str, &str)], fallback: String| -> String {
            let mut out = String::new();
            if catalog.is_some_and(|c| c.format_into(key, args, &mut out)) {
                out
            } else {
                fallback
            }
        };
        match self {
            Self::ReadOnlyTarget => catalog
                .and_then(|c| c.get("err-autosave-reason-readonly"))
                .unwrap_or("target path is read-only or permission denied")
                .to_owned(),
            Self::TargetInUse(detail) => fmt_key(
                "err-autosave-reason-in-use",
                &[("error", detail.as_str())],
                format!("target file is locked or in use by another process ({detail})"),
            ),
            Self::DiskFull => catalog
                .and_then(|c| c.get("err-autosave-reason-disk-full"))
                .unwrap_or("insufficient disk space")
                .to_owned(),
            Self::SaveLockBusy(detail) => fmt_key(
                "err-autosave-reason-lock-busy",
                &[("error", detail.as_str())],
                format!("timed out waiting for save lock ({detail})"),
            ),
            Self::Io(detail) | Self::Other(detail) => detail.clone(),
        }
    }
}

#[derive(Debug, Clone)]
enum ExportStatusDetail {
    Exported {
        path: String,
        lines: usize,
        webvtt_forced_utf8: bool,
    },
    DestinationChanged,
    DestinationBusy,
    WriteFailed {
        path: String,
        reason: WriteFailureReason,
    },
    #[cfg(windows)]
    PickerFailed {
        detail: String,
    },
    FormatError(Arc<SubtitleFormatError>),
    RawError(String),
}

impl ExportStatusDetail {
    const fn is_error(&self) -> bool {
        !matches!(self, Self::Exported { .. })
    }

    fn render(&self, catalog: &Catalog) -> String {
        match self {
            Self::Exported {
                path,
                lines,
                webvtt_forced_utf8,
            } => {
                let lines_str = lines.to_string();
                let mut msg = String::new();
                if !catalog.format_into(
                    "status-exported-lines",
                    &[("lines", &lines_str), ("path", path.as_str())],
                    &mut msg,
                ) {
                    msg = format!("Exported {lines} line(s) to {path}");
                }
                if *webvtt_forced_utf8 {
                    let note = catalog
                        .get("status-exported-webvtt-utf8-note")
                        .unwrap_or_else(|| {
                            if catalog.locale() == Locale::Vi {
                                "(WebVTT: dùng UTF-8)"
                            } else {
                                "(WebVTT: UTF-8)"
                            }
                        });
                    if !msg.ends_with(' ') && !note.starts_with(' ') {
                        msg.push(' ');
                    }
                    msg.push_str(note);
                }
                msg
            }
            Self::DestinationChanged => export_destination_changed(Some(catalog)),
            Self::DestinationBusy => export_destination_busy(Some(catalog)),
            Self::WriteFailed { path, reason } => {
                let detail = reason.render(Some(catalog));
                export_file_error(Path::new(path), &detail, Some(catalog))
            }
            #[cfg(windows)]
            Self::PickerFailed { detail } => {
                let mut msg = String::new();
                if !catalog.format_into(
                    "dlg-export-picker-failed",
                    &[("error", detail.as_str())],
                    &mut msg,
                ) {
                    msg = if catalog.locale() == Locale::Vi {
                        format!("Không thể chọn tệp xuất: {detail}")
                    } else {
                        format!("Could not select an export file: {detail}")
                    };
                }
                msg
            }
            Self::FormatError(err) => err.localized_message(catalog),
            Self::RawError(err) => err.clone(),
        }
    }
}

/// Opaque locale-aware status cache stored on [`ExportDialogState`].
#[doc(hidden)]
#[derive(Debug, Clone, Default)]
pub struct ExportStatusCache {
    detail: Option<(ExportStatusDetail, String)>,
    last_ui_locale: Option<Locale>,
}

/// Persistent UI state for the Aegisub 3.5.1 Export Subtitles dialog.
#[derive(Debug, Clone)]
pub struct ExportDialogState {
    pub filters: Vec<ExportFilterItem>,
    /// Registered Automation 4 export filters, sorted by descending `priority` (matching Aegisub).
    pub automation_filters: Vec<ExportAutomationFilterEntry>,
    pub selected_filter: usize,
    pub text_encoding: String,
    pub options: ExportOptions,
    pub status_message: Option<String>,
    /// Pending `MicroDVD` (`.sub`) export awaiting FPS selection modal.
    pub pending_microdvd: Option<PendingMicroDvdExport>,
    /// Windows path-only picker result awaiting the single app-owned overwrite confirmation.
    #[cfg(windows)]
    pub pending_overwrite: Option<ExportDestination>,
    /// When `true` (headless/tests), disables spawning native `rfd` save dialogs.
    pub headless_no_rfd: bool,
    /// Unified interleaved order across built-in and Automation 4 export filters (`H10B-02`).
    pub pipeline_order: Vec<ExportPipelineSlot>,
    #[doc(hidden)]
    pub status_cache: ExportStatusCache,
}

impl Default for ExportDialogState {
    fn default() -> Self {
        Self {
            filters: vec![
                ExportFilterItem {
                    kind: ExportFilterKind::KaraokeTemplate,
                    enabled: false,
                },
                ExportFilterItem {
                    kind: ExportFilterKind::TransformFramerate,
                    enabled: false,
                },
                ExportFilterItem {
                    kind: ExportFilterKind::CleanTags,
                    enabled: false,
                },
                ExportFilterItem {
                    kind: ExportFilterKind::FixStyles,
                    enabled: false,
                },
            ],
            automation_filters: Vec::new(),
            selected_filter: 0,
            text_encoding: "Unicode (UTF-8)".to_owned(),
            options: ExportOptions::default(),
            status_message: None,
            pending_microdvd: None,
            #[cfg(windows)]
            pending_overwrite: None,
            headless_no_rfd: false,
            pipeline_order: Vec::new(),
            status_cache: ExportStatusCache::default(),
        }
    }
}

impl ExportDialogState {
    /// Clears the export status message and any tracked localization state.
    pub fn clear_status(&mut self) {
        self.status_message = None;
        self.status_cache.detail = None;
    }

    fn set_tracked_status(&mut self, detail: ExportStatusDetail, catalog: &Catalog) -> String {
        let rendered = detail.render(catalog);
        self.status_message = Some(rendered.clone());
        self.status_cache.detail = Some((detail, rendered.clone()));
        self.status_cache.last_ui_locale = Some(catalog.locale());
        rendered
    }

    fn status_is_error(&self) -> bool {
        self.status_cache
            .detail
            .as_ref()
            .is_some_and(|(detail, _)| detail.is_error())
    }

    fn sync_locale_status(&mut self, catalog: &Catalog) {
        if let Some((_, ref expected)) = self.status_cache.detail
            && self.status_message.as_deref() != Some(expected.as_str())
        {
            self.status_cache.detail = None;
        }
        let locale = catalog.locale();
        if self
            .status_cache
            .last_ui_locale
            .is_some_and(|prev| prev != locale)
        {
            if let Some((ref detail, _)) = self.status_cache.detail {
                let rendered = detail.render(catalog);
                self.status_message = Some(rendered.clone());
                self.status_cache.detail = Some((detail.clone(), rendered));
            } else {
                // Untracked external status belongs to the previous UI locale.
                self.status_message = None;
            }
        }
        self.status_cache.last_ui_locale = Some(locale);
    }

    fn sync_pipeline_order(&mut self) {
        if self.pipeline_order.is_empty() {
            self.pipeline_order = self
                .filters
                .iter()
                .map(|f| ExportPipelineSlot::Builtin(f.kind))
                .chain(
                    self.automation_filters
                        .iter()
                        .map(|a| ExportPipelineSlot::Automation(a.id.clone())),
                )
                .collect();
            return;
        }
        let filters = &self.filters;
        let autos = &self.automation_filters;
        self.pipeline_order.retain(|slot| match slot {
            ExportPipelineSlot::Builtin(k) => filters.iter().any(|f| f.kind == *k),
            ExportPipelineSlot::Automation(id) => autos.iter().any(|a| a.id == *id),
        });
        for f in filters {
            let slot = ExportPipelineSlot::Builtin(f.kind);
            if !self.pipeline_order.contains(&slot) {
                self.pipeline_order.push(slot);
            }
        }
        for a in autos {
            let slot = ExportPipelineSlot::Automation(a.id.clone());
            if !self.pipeline_order.contains(&slot) {
                self.pipeline_order.push(slot);
            }
        }
    }

    /// Returns the active unified execution/display order across built-in and Automation filters.
    #[must_use]
    pub fn pipeline_order(&self) -> &[ExportPipelineSlot] {
        &self.pipeline_order
    }

    /// Moves the currently selected filter one step earlier or later across the unified pipeline.
    pub fn move_selected_filter(&mut self, up: bool) -> bool {
        self.sync_pipeline_order();
        let len = self.pipeline_order.len();
        if len == 0 || self.selected_filter >= len {
            return false;
        }
        let target = if up {
            if self.selected_filter == 0 {
                return false;
            }
            self.selected_filter - 1
        } else {
            if self.selected_filter + 1 >= len {
                return false;
            }
            self.selected_filter + 1
        };
        if let (ExportPipelineSlot::Builtin(a_kind), ExportPipelineSlot::Builtin(b_kind)) = (
            &self.pipeline_order[self.selected_filter],
            &self.pipeline_order[target],
        ) && let (Some(ai), Some(bi)) = (
            self.filters.iter().position(|f| f.kind == *a_kind),
            self.filters.iter().position(|f| f.kind == *b_kind),
        ) {
            self.filters.swap(ai, bi);
        }
        self.pipeline_order.swap(self.selected_filter, target);
        self.selected_filter = target;
        true
    }

    /// Stably sorts [`Self::automation_filters`] by descending `priority`, preserving
    /// registration order on equal priorities.
    pub fn sort_automation_filters(&mut self) {
        self.automation_filters
            .sort_by_key(|entry| std::cmp::Reverse(entry.priority));
        self.pipeline_order.clear();
        self.sync_pipeline_order();
    }

    /// Replaces [`Self::automation_filters`] and sorts them by descending `priority`.
    pub fn set_automation_filters(&mut self, mut entries: Vec<ExportAutomationFilterEntry>) {
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.priority));
        self.automation_filters = entries;
        self.pipeline_order.clear();
        self.sync_pipeline_order();
    }

    /// Registers or updates one [`ExportAutomationFilterEntry`] and maintains descending
    /// `priority` order.
    pub fn register_automation_filter(&mut self, entry: ExportAutomationFilterEntry) {
        if let Some(existing) = self
            .automation_filters
            .iter_mut()
            .find(|existing| existing.id == entry.id)
        {
            *existing = entry;
        } else {
            self.automation_filters.push(entry);
        }
        self.sort_automation_filters();
    }

    /// Executes export to `dest` using the current built-in and Automation 4 filter selections
    /// with default built-in fallback runners.
    ///
    /// # Errors
    /// Propagates filter evaluation, serialization, or atomic file write failures.
    pub fn execute_export(
        &mut self,
        script: &ScriptFile,
        dest: &Path,
        timecodes: Option<&Timecodes>,
        catalog: &Catalog,
    ) -> Result<ExportSummary, String> {
        self.execute_export_with_runners(
            script,
            dest,
            timecodes,
            catalog,
            ExportFilterRunners::default(),
        )
    }

    /// Executes export to `dest` using `runners` for Automation 4 / Karaoke Template hooks.
    ///
    /// # Errors
    /// Propagates filter evaluation, serialization, or atomic file write failures.
    pub fn execute_export_with_runners(
        &mut self,
        script: &ScriptFile,
        dest: &Path,
        timecodes: Option<&Timecodes>,
        catalog: &Catalog,
        mut runners: ExportFilterRunners<'_>,
    ) -> Result<ExportSummary, String> {
        let expected_dest = observe_export_destination_state(self, dest, catalog)?;
        let fmt = format_from_path(dest, self.options.format);
        self.options.format = fmt;
        self.sync_pipeline_order();
        let (transformed, summary) = match apply_export_filters_ordered_inner(
            script,
            &self.filters,
            &self.automation_filters,
            Some(&self.pipeline_order),
            &self.options,
            timecodes,
            Some(catalog),
            &mut runners,
        ) {
            Ok(res) => res,
            Err(err) => {
                self.set_tracked_status(ExportStatusDetail::RawError(err.clone()), catalog);
                return Err(err);
            }
        };
        let (final_script, fps) = if fmt == ExportFormat::MicroDvd {
            if let Some(tc) = timecodes {
                let ref_fps = estimate_video_fps(tc);
                (
                    apply_microdvd_vfr_timestamps(&transformed, tc, ref_fps),
                    ref_fps,
                )
            } else {
                (transformed, self.options.framerate.output_fps)
            }
        } else {
            (transformed, self.options.framerate.output_fps)
        };
        write_exported_bytes_state_result(
            self,
            &final_script,
            summary.output_events,
            ExportWriteTarget {
                fmt,
                fps,
                encoding_label: &self.text_encoding.clone(),
                dest,
                expected_dest: &expected_dest,
            },
            catalog,
        )?;
        Ok(summary)
    }
}

fn estimate_video_fps(tc: &Timecodes) -> f64 {
    let t0 = tc.frame_to_time_ms(0, TimeType::Exact);
    let t1000 = tc.frame_to_time_ms(1000, TimeType::Exact);
    if t1000 > t0 {
        let fps = 1_000_000.0 / (t1000 - t0) as f64;
        for (num, den) in NTSC_RATES {
            let ntsc = num as f64 / den as f64;
            if (fps - ntsc).abs() < 0.01 {
                return ntsc;
            }
        }
        return (fps * 1000.0).round() / 1000.0;
    }
    let t1 = tc.frame_to_time_ms(1, TimeType::Exact);
    if t1 > t0 {
        return ((1000.0 / (t1 - t0) as f64) * 1000.0).round() / 1000.0;
    }
    24_000.0 / 1_001.0
}

fn format_from_path(path: &Path, fallback: ExportFormat) -> ExportFormat {
    match SubtitleFormat::from_path(path) {
        Some(SubtitleFormat::Ass) => ExportFormat::Ass,
        Some(SubtitleFormat::Ssa) => ExportFormat::Ssa,
        Some(SubtitleFormat::Srt) => ExportFormat::Srt,
        Some(SubtitleFormat::MicroDvd) => ExportFormat::MicroDvd,
        Some(SubtitleFormat::PlainText) => ExportFormat::PlainText,
        Some(SubtitleFormat::Ttxt) => ExportFormat::Ttxt,
        Some(SubtitleFormat::WebVtt) => ExportFormat::WebVtt,
        Some(SubtitleFormat::EbuStl) => ExportFormat::EbuStl,
        Some(SubtitleFormat::Encore) => ExportFormat::Encore,
        Some(SubtitleFormat::TranStation) => ExportFormat::TranStation,
        None => fallback,
    }
}

fn localized_export_error(catalog: Option<&Catalog>, key: &str, fallback: &str) -> String {
    catalog
        .and_then(|c| c.get(key))
        .unwrap_or(fallback)
        .to_owned()
}

fn export_destination_changed(catalog: Option<&Catalog>) -> String {
    localized_export_error(
        catalog,
        "export-destination-changed",
        "Export wasn't written because the destination changed. Choose a different file or export again.",
    )
}

fn export_destination_busy(catalog: Option<&Catalog>) -> String {
    localized_export_error(
        catalog,
        "export-destination-busy",
        "Export wasn't written because another window is writing to this destination. Try again or choose a different file.",
    )
}

fn export_file_error(dest: &Path, detail: &str, catalog: Option<&Catalog>) -> String {
    let path = dest.display().to_string();
    let mut msg = String::new();
    if !catalog.is_some_and(|c| {
        c.format_into(
            "err-write-file",
            &[("path", &path), ("error", detail)],
            &mut msg,
        )
    }) {
        msg = format!("failed to write {path}: {detail}");
    }
    msg
}

fn capture_export_destination_detail(dest: &Path) -> Result<ExportWitness, ExportStatusDetail> {
    #[cfg(windows)]
    let observed =
        ExportDestination::capture(dest).map_err(|err| WriteFailureReason::from_autosave(&err));
    #[cfg(not(windows))]
    let observed =
        DiskStamp::capture_for_overwrite(dest).map_err(|err| WriteFailureReason::from_io(&err));
    observed.map_err(|reason| ExportStatusDetail::WriteFailed {
        path: dest.display().to_string(),
        reason,
    })
}

fn format_export_status_detail(detail: ExportStatusDetail, catalog: Option<&Catalog>) -> String {
    match detail {
        ExportStatusDetail::WriteFailed { path, reason } => {
            let reason_text = reason.render(catalog);
            export_file_error(Path::new(&path), &reason_text, catalog)
        }
        ExportStatusDetail::FormatError(err) => {
            catalog.map_or_else(|| err.to_string(), |c| err.localized_message(c))
        }
        other => catalog.map_or_else(|| format!("{other:?}"), |c| other.render(c)),
    }
}

fn capture_export_destination(
    dest: &Path,
    catalog: Option<&Catalog>,
) -> Result<ExportWitness, String> {
    capture_export_destination_detail(dest)
        .map_err(|detail| format_export_status_detail(detail, catalog))
}

fn observe_export_destination_state(
    state: &mut ExportDialogState,
    dest: &Path,
    catalog: &Catalog,
) -> Result<ExportWitness, String> {
    capture_export_destination_detail(dest)
        .map_err(|detail| state.set_tracked_status(detail, catalog))
}

#[cfg(windows)]
fn write_export_under_lock(
    dest: &Path,
    bytes: &[u8],
    expected: &ExportWitness,
) -> Result<(), ExportStatusDetail> {
    if expected.path() != dest {
        return Err(ExportStatusDetail::DestinationChanged);
    }
    expected.publish(bytes).map_err(|err| match err {
        ExportPublishError::Busy => ExportStatusDetail::DestinationBusy,
        ExportPublishError::Changed => ExportStatusDetail::DestinationChanged,
        ExportPublishError::Io(err) => ExportStatusDetail::WriteFailed {
            path: dest.display().to_string(),
            reason: WriteFailureReason::from_autosave(&err),
        },
    })
}

#[cfg(not(windows))]
fn write_export_under_lock(
    dest: &Path,
    bytes: &[u8],
    expected: &ExportWitness,
) -> Result<(), ExportStatusDetail> {
    let Some(_guard) = SaveLockGuard::try_acquire_destination(dest).map_err(|err| {
        ExportStatusDetail::WriteFailed {
            path: dest.display().to_string(),
            reason: WriteFailureReason::from_autosave(&err),
        }
    })?
    else {
        return Err(ExportStatusDetail::DestinationBusy);
    };
    if !DiskStamp::matches_overwrite_path(expected.as_ref(), dest).map_err(|err| {
        ExportStatusDetail::WriteFailed {
            path: dest.display().to_string(),
            reason: WriteFailureReason::from_io(&err),
        }
    })? {
        return Err(ExportStatusDetail::DestinationChanged);
    }
    autosave::write_atomic(dest, bytes).map_err(|err| ExportStatusDetail::WriteFailed {
        path: dest.display().to_string(),
        reason: WriteFailureReason::from_autosave(&err),
    })
}

#[derive(Clone, Copy)]
struct ExportWriteTarget<'a> {
    fmt: ExportFormat,
    fps: f64,
    encoding_label: &'a str,
    dest: &'a Path,
    expected_dest: &'a ExportWitness,
}

fn write_exported_bytes_inner(
    transformed: &ScriptFile,
    output_events: usize,
    target: ExportWriteTarget<'_>,
) -> Result<(ExportDialogAction, ExportStatusDetail), ExportStatusDetail> {
    let bytes =
        serialize_bytes_in_format_typed(transformed, target.fmt, target.fps, target.encoding_label)
            .map_err(|err| ExportStatusDetail::FormatError(Arc::new(err)))?;
    write_export_under_lock(target.dest, &bytes, target.expected_dest)?;
    let disp = target.dest.display().to_string();
    let webvtt_forced_utf8 = target.fmt == ExportFormat::WebVtt
        && !resolve_export_encoding_label(target.encoding_label).eq_ignore_ascii_case("UTF-8");
    let detail = ExportStatusDetail::Exported {
        path: disp.clone(),
        lines: output_events,
        webvtt_forced_utf8,
    };
    Ok((
        ExportDialogAction::Exported {
            path_display: disp,
            lines: output_events,
        },
        detail,
    ))
}

fn write_exported_bytes_state_result(
    state: &mut ExportDialogState,
    transformed: &ScriptFile,
    output_events: usize,
    target: ExportWriteTarget<'_>,
    catalog: &Catalog,
) -> Result<ExportDialogAction, String> {
    match write_exported_bytes_inner(transformed, output_events, target) {
        Ok((action, detail)) => {
            state.set_tracked_status(detail, catalog);
            Ok(action)
        }
        Err(detail) => Err(state.set_tracked_status(detail, catalog)),
    }
}

fn write_exported_bytes_state(
    state: &mut ExportDialogState,
    transformed: &ScriptFile,
    output_events: usize,
    target: ExportWriteTarget<'_>,
    catalog: &Catalog,
) -> ExportDialogAction {
    write_exported_bytes_state_result(state, transformed, output_events, target, catalog)
        .unwrap_or(ExportDialogAction::None)
}

#[cfg(test)]
fn write_exported_bytes_result(
    status_message: &mut Option<String>,
    transformed: &ScriptFile,
    output_events: usize,
    target: ExportWriteTarget<'_>,
    catalog: &Catalog,
) -> Result<ExportDialogAction, String> {
    match write_exported_bytes_inner(transformed, output_events, target) {
        Ok((action, detail)) => {
            *status_message = Some(detail.render(catalog));
            Ok(action)
        }
        Err(detail) => {
            let err = detail.render(catalog);
            *status_message = Some(err.clone());
            Err(err)
        }
    }
}

/// Finishes a pending `MicroDVD` (`.sub`) export once the user confirms FPS in the 12-choice modal.
pub fn confirm_pending_microdvd_export(
    state: &mut ExportDialogState,
    timecodes: Option<&Timecodes>,
    catalog: &Catalog,
) -> ExportDialogAction {
    let Some(pending) = state.pending_microdvd.take() else {
        return ExportDialogAction::None;
    };
    let explicit_fps = EXPORT_MICRODVD_FPS_CHOICES
        .get(pending.fps_index)
        .and_then(|c| c.1);
    let (chosen_fps, mapped_script) = if let Some(fps) = explicit_fps {
        (fps, None)
    } else if let Some(tc) = timecodes {
        let ref_fps = estimate_video_fps(tc);
        (
            ref_fps,
            Some(apply_microdvd_vfr_timestamps(
                &pending.transformed,
                tc,
                ref_fps,
            )),
        )
    } else {
        (24_000.0 / 1_001.0, None)
    };
    let target_script = mapped_script.as_ref().unwrap_or(&pending.transformed);
    write_exported_bytes_state(
        state,
        target_script,
        pending.summary.output_events,
        ExportWriteTarget {
            fmt: ExportFormat::MicroDvd,
            fps: chosen_fps,
            encoding_label: &pending.encoding_label,
            dest: &pending.dest,
            expected_dest: &pending.expected_dest,
        },
        catalog,
    )
}

/// Completes exporting `script` to `dest` (or opens the `MicroDVD` FPS submodal when `dest`
/// targets `.sub`), updating `state` and returning the resulting [`ExportDialogAction`].
pub fn complete_export_to_path(
    state: &mut ExportDialogState,
    script: &ScriptFile,
    timecodes: Option<&Timecodes>,
    catalog: &Catalog,
    runners: &mut ExportFilterRunners<'_>,
    dest: PathBuf,
) -> ExportDialogAction {
    let Ok(expected_dest) = observe_export_destination_state(state, &dest, catalog) else {
        return ExportDialogAction::None;
    };
    complete_export_to_observed_path(
        state,
        script,
        timecodes,
        catalog,
        runners,
        dest,
        expected_dest,
    )
}

fn complete_export_to_observed_path(
    state: &mut ExportDialogState,
    script: &ScriptFile,
    timecodes: Option<&Timecodes>,
    catalog: &Catalog,
    runners: &mut ExportFilterRunners<'_>,
    dest: PathBuf,
    expected_dest: ExportWitness,
) -> ExportDialogAction {
    let fmt = format_from_path(&dest, state.options.format);
    state.options.format = fmt;
    state.sync_pipeline_order();
    match apply_export_filters_ordered_inner(
        script,
        &state.filters,
        &state.automation_filters,
        Some(&state.pipeline_order),
        &state.options,
        timecodes,
        Some(catalog),
        runners,
    ) {
        Ok((transformed, summary)) => {
            if fmt == ExportFormat::MicroDvd {
                let default_fps_idx = if timecodes.is_some() { 0 } else { 2 };
                state.pending_microdvd = Some(PendingMicroDvdExport {
                    dest,
                    expected_dest,
                    transformed,
                    summary,
                    encoding_label: state.text_encoding.clone(),
                    fps_index: default_fps_idx,
                });
                return ExportDialogAction::None;
            }
            write_exported_bytes_state(
                state,
                &transformed,
                summary.output_events,
                ExportWriteTarget {
                    fmt,
                    fps: state.options.framerate.output_fps,
                    encoding_label: &state.text_encoding.clone(),
                    dest: &dest,
                    expected_dest: &expected_dest,
                },
                catalog,
            )
        }
        Err(err) => {
            state.set_tracked_status(ExportStatusDetail::RawError(err), catalog);
            ExportDialogAction::None
        }
    }
}

#[cfg(windows)]
fn queue_windows_export_destination(
    state: &mut ExportDialogState,
    script: &ScriptFile,
    timecodes: Option<&Timecodes>,
    catalog: &Catalog,
    runners: &mut ExportFilterRunners<'_>,
    dest: PathBuf,
) -> ExportDialogAction {
    let Ok(witness) = observe_export_destination_state(state, &dest, catalog) else {
        return ExportDialogAction::None;
    };
    if witness.existed() {
        state.pending_overwrite = Some(witness);
        return ExportDialogAction::None;
    }
    complete_export_to_observed_path(state, script, timecodes, catalog, runners, dest, witness)
}

#[cfg(windows)]
fn respond_to_export_overwrite(
    state: &mut ExportDialogState,
    script: &ScriptFile,
    timecodes: Option<&Timecodes>,
    catalog: &Catalog,
    runners: &mut ExportFilterRunners<'_>,
    accepted: bool,
) -> ExportDialogAction {
    let Some(witness) = state.pending_overwrite.take().filter(|_| accepted) else {
        return ExportDialogAction::None;
    };
    let dest = witness.path().to_path_buf();
    complete_export_to_observed_path(state, script, timecodes, catalog, runners, dest, witness)
}

/// Returns the localized multi-format Export file-picker filter list (`All Supported Formats` plus
/// every individual subtitle export format).
#[must_use]
pub fn localized_export_file_filters(catalog: &Catalog) -> Vec<(&str, &'static [&'static str])> {
    let all_label = catalog
        .get("dlg-pick-all-supported-formats")
        .unwrap_or("All Supported Formats");
    vec![
        (
            all_label,
            &[
                "ass",
                "stl",
                "encore.txt",
                "sub",
                "srt",
                "ssa",
                "ttxt",
                "txt",
                "vtt",
                "transtation.txt",
            ],
        ),
        (ExportFormat::Ass.localized_filter_name(catalog), &["ass"]),
        (ExportFormat::Ssa.localized_filter_name(catalog), &["ssa"]),
        (ExportFormat::Srt.localized_filter_name(catalog), &["srt"]),
        (
            ExportFormat::MicroDvd.localized_filter_name(catalog),
            &["sub"],
        ),
        (
            ExportFormat::PlainText.localized_filter_name(catalog),
            &["txt"],
        ),
        (ExportFormat::Ttxt.localized_filter_name(catalog), &["ttxt"]),
        (
            ExportFormat::WebVtt.localized_filter_name(catalog),
            &["vtt"],
        ),
        (
            ExportFormat::EbuStl.localized_filter_name(catalog),
            &["stl"],
        ),
        (
            ExportFormat::Encore.localized_filter_name(catalog),
            &["encore.txt"],
        ),
        (
            ExportFormat::TranStation.localized_filter_name(catalog),
            &["transtation.txt"],
        ),
    ]
}

/// Selects an Export path using the host hook; Windows asks only after observing the target.
pub fn pick_export_path(
    hook: &dyn crate::NativeFileDialogHook,
    state: &mut ExportDialogState,
    script: &ScriptFile,
    timecodes: Option<&Timecodes>,
    catalog: &Catalog,
    runners: &mut ExportFilterRunners<'_>,
    filters: &[(&str, &[&str])],
) -> ExportDialogAction {
    let title = catalog
        .get("dlg-pick-export-subtitles")
        .unwrap_or("Export Subtitles");
    // Expand empty or legacy single-entry catch-all filters into full localized per-format choices.
    let expanded_filters;
    let effective_filters: &[(&str, &[&str])] =
        if filters.is_empty() || (filters.len() == 1 && filters[0].1.len() >= 10) {
            expanded_filters = localized_export_file_filters(catalog);
            &expanded_filters
        } else {
            filters
        };
    #[cfg(windows)]
    {
        match hook.pick_export_destination(title, None, effective_filters) {
            Ok(Some(dest)) => {
                queue_windows_export_destination(state, script, timecodes, catalog, runners, dest)
            }
            Ok(None) => ExportDialogAction::None,
            Err(detail) => {
                state.set_tracked_status(ExportStatusDetail::PickerFailed { detail }, catalog);
                ExportDialogAction::None
            }
        }
    }
    #[cfg(not(windows))]
    {
        hook.save_file(title, None, effective_filters)
            .map_or(ExportDialogAction::None, |dest| {
                complete_export_to_path(state, script, timecodes, catalog, runners, dest)
            })
    }
}

fn trigger_native_export(
    state: &mut ExportDialogState,
    script: &ScriptFile,
    timecodes: Option<&Timecodes>,
    catalog: &Catalog,
    runners: &mut ExportFilterRunners<'_>,
) -> ExportDialogAction {
    if state.headless_no_rfd {
        return ExportDialogAction::None;
    }
    let Some(hook) = crate::native_file_dialog_hook() else {
        return ExportDialogAction::RequestSavePath;
    };
    let filters = localized_export_file_filters(catalog);
    pick_export_path(
        hook.as_ref(),
        state,
        script,
        timecodes,
        catalog,
        runners,
        &filters,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct StaticExportKey {
    epoch: u64,
    locale: Locale,
    body_size_bits: u32,
    btn_size_bits: u32,
    strong_color: Color32,
    text_color: Color32,
}

struct StaticExportGalleys {
    filters_heading: Arc<Galley>,
    filter_labels: [Arc<Galley>; 4],
    filter_descs: [Arc<Galley>; 4],
    btn_move_up: Arc<Galley>,
    btn_move_down: Arc<Galley>,
    btn_select_all: Arc<Galley>,
    btn_select_none: Arc<Galley>,
    encoding_label: Arc<Galley>,
    btn_export: Arc<Galley>,
    btn_cancel: Arc<Galley>,
    btn_help: Arc<Galley>,
    transform_heading: Arc<Galley>,
    input_fps_lbl: Arc<Galley>,
    from_video_btn: Arc<Galley>,
    output_lbl: Arc<Galley>,
    var_radio: Arc<Galley>,
    const_radio: Arc<Galley>,
    input_vfr_chk: Arc<Galley>,
    reverse_chk: Arc<Galley>,
    clean_info_chk: Arc<Galley>,
}

#[derive(Default)]
struct ExportUiCache {
    epoch: GalleyEpoch,
    last_pass: u64,
    static_key: Option<StaticExportKey>,
    statics: Option<StaticExportGalleys>,
    auto_key: Option<(u64, u32, Vec<String>)>,
    auto_filter_galleys: Vec<(String, Arc<Galley>)>,
    auto_desc_key: Option<(u64, Color32, String)>,
    auto_desc_galley: Option<Arc<Galley>>,
}

thread_local! {
    static EXPORT_UI_CACHE: RefCell<ExportUiCache> = RefCell::new(ExportUiCache::default());
}

const EXPORT_DESC_WRAP_WIDTH: f32 = 336.0;

fn build_static_export_galleys(
    mut layout: impl FnMut(&str, &egui::FontId, Color32, f32) -> Arc<Galley>,
    catalog: &Catalog,
    body_font: &egui::FontId,
    btn_font: &egui::FontId,
    strong_color: Color32,
    text_color: Color32,
) -> StaticExportGalleys {
    let kinds = [
        ExportFilterKind::KaraokeTemplate,
        ExportFilterKind::TransformFramerate,
        ExportFilterKind::CleanTags,
        ExportFilterKind::FixStyles,
    ];
    let filter_labels = kinds.map(|k| {
        layout(
            k.label(catalog),
            body_font,
            Color32::PLACEHOLDER,
            f32::INFINITY,
        )
    });
    let filter_descs = kinds.map(|k| {
        layout(
            k.description(catalog),
            body_font,
            text_color,
            EXPORT_DESC_WRAP_WIDTH,
        )
    });
    let mut build = |key: &str, fb: &str, font: &egui::FontId, col: Color32| {
        layout(catalog.get(key).unwrap_or(fb), font, col, f32::INFINITY)
    };
    let ph = Color32::PLACEHOLDER;
    StaticExportGalleys {
        filters_heading: build("dlg-export-filters", "Filters", body_font, strong_color),
        filter_labels,
        filter_descs,
        btn_move_up: build("dlg-export-move-up", "Move Up", btn_font, ph),
        btn_move_down: build("dlg-export-move-down", "Move Down", btn_font, ph),
        btn_select_all: build("dlg-export-select-all", "Select All", btn_font, ph),
        btn_select_none: build("dlg-export-select-none", "Select None", btn_font, ph),
        encoding_label: build(
            "dlg-export-encoding",
            "Text encoding:",
            body_font,
            text_color,
        ),
        btn_export: build("dlg-export-btn", "Export...", btn_font, ph),
        btn_cancel: build("btn-cancel", "Cancel", btn_font, ph),
        btn_help: build("btn-help", "Help", btn_font, ph),
        transform_heading: build(
            "dlg-export-filter-framerate",
            "Transform Framerate",
            body_font,
            strong_color,
        ),
        input_fps_lbl: build(
            "dlg-export-fps-input",
            "Input framerate:",
            body_font,
            text_color,
        ),
        from_video_btn: build("dlg-export-fps-from-video", "From video", btn_font, ph),
        output_lbl: build("dlg-export-fps-output", "Output:", body_font, text_color),
        var_radio: build("dlg-export-fps-variable", "Variable", body_font, ph),
        const_radio: build("dlg-export-fps-constant", "Constant:", body_font, ph),
        input_vfr_chk: build("dlg-export-fps-input-vfr", "Variable (VFR)", body_font, ph),
        reverse_chk: build(
            "dlg-export-fps-reverse",
            "Reverse transformation",
            body_font,
            ph,
        ),
        clean_info_chk: build(
            "dlg-export-clean-script-info",
            "Clean Script Info",
            body_font,
            ph,
        ),
    }
}

impl ExportUiCache {
    fn sync_auto_filters(&mut self, ui: &Ui, autos: &[ExportAutomationFilterEntry]) {
        let epoch_gen = self.epoch.sync(ui.ctx());
        let body_font = TextStyle::Body.resolve(ui.style());
        let body_bits = body_font.size.to_bits();
        let need_rebuild = !matches!(
            &self.auto_key,
            Some((ep, b, names))
                if *ep == epoch_gen
                    && *b == body_bits
                    && names.len() == autos.len()
                    && names.iter().zip(autos.iter()).all(|(n, a)| n == &a.name)
        );
        if !need_rebuild {
            return;
        }
        ui.ctx().fonts_mut(|f| {
            self.auto_filter_galleys.clear();
            for entry in autos {
                let g =
                    f.layout_no_wrap(entry.name.clone(), body_font.clone(), Color32::PLACEHOLDER);
                self.auto_filter_galleys.push((entry.id.clone(), g));
            }
            self.auto_key = Some((
                epoch_gen,
                body_bits,
                autos.iter().map(|a| a.name.clone()).collect(),
            ));
        });
    }

    fn sync_auto_desc(&mut self, ui: &Ui, desc: &str, text_color: Color32) -> Option<Arc<Galley>> {
        let epoch_gen = self.epoch.sync(ui.ctx());
        if let Some((ep, col, ref cached_desc)) = self.auto_desc_key
            && ep == epoch_gen
            && col == text_color
            && cached_desc == desc
        {
            return self.auto_desc_galley.clone();
        }
        let body_font = TextStyle::Body.resolve(ui.style());
        let galley = ui.ctx().fonts_mut(|f| {
            f.layout(
                desc.to_owned(),
                body_font,
                text_color,
                EXPORT_DESC_WRAP_WIDTH,
            )
        });
        self.auto_desc_key = Some((epoch_gen, text_color, desc.to_owned()));
        self.auto_desc_galley = Some(Arc::clone(&galley));
        Some(galley)
    }
    fn sync(&mut self, ui: &Ui, catalog: &Catalog) {
        let epoch_gen = self.epoch.sync(ui.ctx());
        let style = ui.style();
        let body_font = TextStyle::Body.resolve(style);
        let btn_font = TextStyle::Button.resolve(style);
        let visuals = ui.visuals();
        let strong_color = visuals.strong_text_color();
        let text_color = visuals.text_color();

        let sk = StaticExportKey {
            epoch: epoch_gen,
            locale: catalog.locale(),
            body_size_bits: body_font.size.to_bits(),
            btn_size_bits: btn_font.size.to_bits(),
            strong_color,
            text_color,
        };
        if self.static_key == Some(sk) && self.statics.is_some() {
            return;
        }
        ui.ctx().fonts_mut(|f| {
            self.statics = Some(build_static_export_galleys(
                |text, font, color, wrap_w| {
                    if wrap_w.is_finite() {
                        f.layout(text.to_owned(), font.clone(), color, wrap_w)
                    } else {
                        f.layout_no_wrap(text.to_owned(), font.clone(), color)
                    }
                },
                catalog,
                &body_font,
                &btn_font,
                strong_color,
                text_color,
            ));
            self.static_key = Some(sk);
        });
    }
}

#[inline]
fn paint_galley_label_id(ui: &mut Ui, galley: &Arc<Galley>, color: Color32) -> egui::Id {
    let (rect, resp) = ui.allocate_exact_size(galley.size(), Sense::hover());
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, galley.text()));
    if ui.is_rect_visible(rect) {
        ui.painter().galley(rect.min, Arc::clone(galley), color);
    }
    resp.id
}

fn fast_fixed_button(ui: &mut Ui, size: Vec2, enabled: bool, galley: &Arc<Galley>) -> bool {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, galley.text()));
    if ui.is_rect_visible(rect) {
        let visuals = if enabled {
            ui.style().interact(&resp)
        } else {
            &ui.visuals().widgets.noninteractive
        };
        let painter = ui.painter();
        painter.rect(
            rect,
            visuals.corner_radius,
            visuals.weak_bg_fill,
            visuals.bg_stroke,
            egui::StrokeKind::Inside,
        );
        let pos = egui::pos2(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(pos, Arc::clone(galley), visuals.text_color());
    }
    enabled && resp.clicked()
}

fn fast_btn(ui: &mut Ui, enabled: bool, galley: &Arc<Galley>) -> bool {
    let pad = ui.spacing().button_padding;
    let size = Vec2::new(
        galley.size().x + pad.x * 2.0,
        (galley.size().y + pad.y * 2.0).max(ui.spacing().interact_size.y),
    );
    fast_fixed_button(ui, size, enabled, galley)
}

fn fast_radio(ui: &mut Ui, selected: bool, enabled: bool, galley: &Arc<Galley>) -> bool {
    let icon_w = ui.spacing().icon_width;
    let icon_gap = ui.spacing().icon_spacing;
    let size = Vec2::new(
        icon_w + icon_gap + galley.size().x,
        galley
            .size()
            .y
            .max(icon_w)
            .max(ui.spacing().interact_size.y),
    );
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    resp.widget_info(|| WidgetInfo::selected(Role::RadioButton, enabled, selected, galley.text()));
    if ui.is_rect_visible(rect) {
        let visuals = if enabled {
            ui.style().interact_selectable(&resp, selected)
        } else {
            ui.visuals().widgets.noninteractive
        };
        let painter = ui.painter();
        let center = egui::pos2(rect.min.x + icon_w * 0.5, rect.center().y);
        let radius = icon_w * 0.45;
        painter.circle(center, radius, visuals.bg_fill, visuals.bg_stroke);
        if selected {
            painter.circle_filled(center, radius * 0.45, visuals.fg_stroke.color);
        }
        let pos = egui::pos2(
            rect.min.x + icon_w + icon_gap,
            rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(pos, Arc::clone(galley), visuals.text_color());
    }
    enabled && resp.clicked()
}

#[inline]
fn paint_checkbox_box(
    painter: &egui::Painter,
    box_rect: egui::Rect,
    visuals: &egui::style::WidgetVisuals,
    checked: bool,
) {
    painter.rect(
        box_rect,
        visuals.corner_radius,
        visuals.bg_fill,
        visuals.bg_stroke,
        egui::StrokeKind::Inside,
    );
    if checked {
        let s = box_rect.shrink(3.0);
        painter.line_segment(
            [
                egui::pos2(s.min.x, s.center().y),
                egui::pos2(s.center().x - 1.0, s.max.y),
            ],
            visuals.fg_stroke,
        );
        painter.line_segment(
            [
                egui::pos2(s.center().x - 1.0, s.max.y),
                egui::pos2(s.max.x, s.min.y),
            ],
            visuals.fg_stroke,
        );
    }
}

fn fast_checkbox(ui: &mut Ui, checked: &mut bool, galley: &Arc<Galley>) {
    let icon_w = ui.spacing().icon_width;
    let icon_gap = ui.spacing().icon_spacing;
    let size = Vec2::new(
        icon_w + icon_gap + galley.size().x,
        galley
            .size()
            .y
            .max(icon_w)
            .max(ui.spacing().interact_size.y),
    );
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if resp.clicked() {
        *checked = !*checked;
    }
    resp.widget_info(|| {
        WidgetInfo::selected(Role::CheckBox, ui.is_enabled(), *checked, galley.text())
    });
    if ui.is_rect_visible(rect) {
        let visuals = ui.style().interact(&resp);
        let painter = ui.painter();
        let box_rect = egui::Rect::from_center_size(
            egui::pos2(rect.min.x + icon_w * 0.5, rect.center().y),
            Vec2::splat(icon_w),
        );
        paint_checkbox_box(painter, box_rect, visuals, *checked);
        let pos = egui::pos2(
            rect.min.x + icon_w + icon_gap,
            rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(pos, Arc::clone(galley), visuals.text_color());
    }
}

fn fast_export_filter_row(
    ui: &mut Ui,
    idx: usize,
    checked: &mut bool,
    selected: bool,
    galley: &Arc<Galley>,
    box_w: f32,
    focus_first: bool,
) -> (bool, bool) {
    let icon_w = ui.spacing().icon_width;
    let icon_gap = ui.spacing().icon_spacing;
    let row_h = galley
        .size()
        .y
        .max(icon_w)
        .max(ui.spacing().interact_size.y);
    let (row_rect, _) = ui.allocate_exact_size(Vec2::new(box_w, row_h), Sense::hover());
    let inner_x = row_rect.min.x + 4.0;
    let chk_rect = egui::Rect::from_min_size(
        egui::pos2(inner_x, row_rect.min.y),
        Vec2::new(icon_w, row_h),
    );
    let lbl_x = (inner_x + icon_w + icon_gap).min(row_rect.max.x - 4.0);
    let lbl_rect = egui::Rect::from_min_max(
        egui::pos2(lbl_x, row_rect.min.y),
        egui::pos2((row_rect.max.x - 4.0).max(lbl_x + 4.0), row_rect.max.y),
    );

    let enabled = ui.is_enabled();
    let chk_resp = ui.interact(
        chk_rect,
        ui.make_persistent_id(("hlouis_exp_flt_chk", idx)),
        Sense::click(),
    );
    let toggled = chk_resp.clicked();
    if toggled {
        *checked = !*checked;
    }
    if focus_first {
        chk_resp.request_focus();
    }
    chk_resp.widget_info(|| WidgetInfo::selected(Role::CheckBox, enabled, *checked, ""));

    let lbl_resp = ui.interact(
        lbl_rect,
        ui.make_persistent_id(("hlouis_exp_flt_lbl", idx)),
        Sense::click(),
    );
    lbl_resp.widget_info(|| WidgetInfo::selected(Role::Button, enabled, selected, galley.text()));

    if ui.is_rect_visible(row_rect) {
        let chk_vis = ui.style().interact(&chk_resp);
        let box_rect = egui::Rect::from_center_size(chk_rect.center(), Vec2::splat(icon_w));
        let painter = ui.painter();
        paint_checkbox_box(painter, box_rect, chk_vis, *checked);

        let lbl_vis = ui.style().interact_selectable(&lbl_resp, selected);
        if selected || lbl_resp.hovered() || lbl_resp.has_focus() {
            painter.rect(
                lbl_rect,
                lbl_vis.corner_radius,
                lbl_vis.bg_fill,
                lbl_vis.bg_stroke,
                egui::StrokeKind::Inside,
            );
        }
        let text_pos = egui::pos2(
            lbl_rect.min.x + 4.0,
            lbl_rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(text_pos, Arc::clone(galley), lbl_vis.text_color());
    }

    (toggled, lbl_resp.clicked())
}

fn show_export_filter_rows(
    ui: &mut Ui,
    state: &mut ExportDialogState,
    st: &StaticExportGalleys,
    auto_galleys: &[(String, Arc<Galley>)],
    box_w: f32,
    just_opened: bool,
) {
    state.sync_pipeline_order();
    let pipeline_order = &state.pipeline_order;
    let filters = &mut state.filters;
    let automation_filters = &mut state.automation_filters;
    let selected_filter = &mut state.selected_filter;
    let fps_enabled = &mut state.options.framerate.enabled;
    for (idx, slot) in pipeline_order.iter().enumerate() {
        let is_sel = *selected_filter == idx;
        match slot {
            ExportPipelineSlot::Builtin(kind) => {
                let Some(item) = filters.iter_mut().find(|f| f.kind == *kind) else {
                    continue;
                };
                let galley = &st.filter_labels[kind.cache_index()];
                let (toggled, lbl_clicked) = fast_export_filter_row(
                    ui,
                    idx,
                    &mut item.enabled,
                    is_sel,
                    galley,
                    box_w,
                    just_opened && idx == 0,
                );
                if toggled {
                    *selected_filter = idx;
                    if *kind == ExportFilterKind::TransformFramerate {
                        *fps_enabled = item.enabled;
                    }
                }
                if lbl_clicked {
                    *selected_filter = idx;
                }
            }
            ExportPipelineSlot::Automation(id) => {
                let Some(entry) = automation_filters.iter_mut().find(|a| a.id == *id) else {
                    continue;
                };
                let galley_opt = auto_galleys
                    .iter()
                    .find(|(gid, _)| gid == id)
                    .map(|(_, g)| g);
                let Some(galley) = galley_opt else {
                    continue;
                };
                let (toggled, lbl_clicked) = fast_export_filter_row(
                    ui,
                    idx,
                    &mut entry.enabled,
                    is_sel,
                    galley,
                    box_w,
                    just_opened && idx == 0,
                );
                if toggled || lbl_clicked {
                    *selected_filter = idx;
                }
            }
        }
    }
}

fn show_export_filters_box(
    ui: &mut Ui,
    state: &mut ExportDialogState,
    st: &StaticExportGalleys,
    auto_galleys: &[(String, Arc<Galley>)],
    just_opened: bool,
    hud_colors: &crate::hud::VisualsHudColors,
) {
    let avail_w = ui.available_width();
    let sunken_stroke = ui.visuals().widgets.noninteractive.bg_stroke;
    let total_len = state.filters.len() + state.automation_filters.len();
    if total_len <= 5 {
        let bg_slot = ui.painter().add(Shape::Noop);
        let top = ui.cursor().min;
        ui.add_space(4.0);
        show_export_filter_rows(ui, state, st, auto_galleys, avail_w, just_opened);
        let min_bottom = top.y + 112.0;
        if ui.cursor().min.y < min_bottom {
            let _ = ui.allocate_exact_size(
                Vec2::new(1.0, min_bottom - ui.cursor().min.y),
                Sense::hover(),
            );
        } else {
            ui.add_space(4.0);
        }
        let ppp = ui.ctx().pixels_per_point().clamp(0.5, 16.0);
        let rect = ui_theme::snap_rect_px(
            egui::Rect::from_min_max(top, egui::pos2(top.x + avail_w, ui.cursor().min.y)),
            ppp,
        );
        ui.painter().set(
            bg_slot,
            Shape::Rect(RectShape::new(
                rect,
                CornerRadius::same(3),
                hud_colors.well_bg,
                sunken_stroke,
                egui::StrokeKind::Inside,
            )),
        );
        crate::hud::paint_visuals_elevation_edges(ui.painter(), rect, hud_colors, 0, 3.0);
    } else {
        crate::hud::cyber_well_visuals(ui, |ui| {
            ScrollArea::vertical()
                .id_salt("hlouis_export_filters_list")
                .min_scrolled_height(104.0)
                .max_height(104.0)
                .show(ui, |ui| {
                    let inner_w = ui.available_width();
                    show_export_filter_rows(ui, state, st, auto_galleys, inner_w, just_opened);
                });
        });
    }
}

fn export_filter_button_widths(st: &StaticExportGalleys, avail_w: f32, gap: f32) -> [f32; 4] {
    let galleys = [
        &st.btn_move_up,
        &st.btn_move_down,
        &st.btn_select_all,
        &st.btn_select_none,
    ];
    let mut mins = [0.0_f32; 4];
    let mut min_sum = 0.0_f32;
    for (i, g) in galleys.iter().enumerate() {
        let w = (g.size().x + 16.0).max(40.0);
        mins[i] = w;
        min_sum += w;
    }
    let total_btn_w = (avail_w - gap * 3.0).max(min_sum);
    let extra = (total_btn_w - min_sum) * 0.25;
    [
        mins[0] + extra,
        mins[1] + extra,
        mins[2] + extra,
        mins[3] + extra,
    ]
}

fn export_left_col_width(st: &StaticExportGalleys, gap: f32) -> f32 {
    let min_sum: f32 = [
        &st.btn_move_up,
        &st.btn_move_down,
        &st.btn_select_all,
        &st.btn_select_none,
    ]
    .iter()
    .map(|g| (g.size().x + 16.0).max(40.0))
    .sum();
    // Keep EN's exact 365px column while expanding slightly for wider VI button labels so none crowd.
    365.0_f32.max(min_sum + gap * 3.0 + 4.0)
}

fn show_export_filter_buttons(
    ui: &mut Ui,
    state: &mut ExportDialogState,
    st: &StaticExportGalleys,
) {
    state.sync_pipeline_order();
    let total_len = state.pipeline_order.len();
    let can_up = state.selected_filter > 0 && state.selected_filter < total_len;
    let can_down = total_len > 0 && state.selected_filter + 1 < total_len;
    let gap = ui.spacing().item_spacing.x;
    let widths = export_filter_button_widths(st, ui.available_width(), gap);
    ui.horizontal(|ui| {
        if fast_fixed_button(ui, Vec2::new(widths[0], 24.0), can_up, &st.btn_move_up) {
            let _ = state.move_selected_filter(true);
        }
        if fast_fixed_button(ui, Vec2::new(widths[1], 24.0), can_down, &st.btn_move_down) {
            let _ = state.move_selected_filter(false);
        }
        if fast_fixed_button(ui, Vec2::new(widths[2], 24.0), true, &st.btn_select_all) {
            for item in &mut state.filters {
                item.enabled = true;
            }
            for entry in &mut state.automation_filters {
                entry.enabled = true;
            }
            state.options.framerate.enabled = true;
        }
        if fast_fixed_button(ui, Vec2::new(widths[3], 24.0), true, &st.btn_select_none) {
            for item in &mut state.filters {
                item.enabled = false;
            }
            for entry in &mut state.automation_filters {
                entry.enabled = false;
            }
            state.options.framerate.enabled = false;
        }
    });
}

fn show_export_desc_box(
    ui: &mut Ui,
    state: &ExportDialogState,
    st: &StaticExportGalleys,
    cached_auto_desc: Option<&Arc<Galley>>,
    text_color: Color32,
    hud_colors: &crate::hud::VisualsHudColors,
) {
    let selected_slot = state.pipeline_order.get(state.selected_filter);
    let desc_galley = match selected_slot {
        Some(ExportPipelineSlot::Automation(_)) => cached_auto_desc,
        Some(ExportPipelineSlot::Builtin(kind)) => Some(&st.filter_descs[kind.cache_index()]),
        None => state
            .filters
            .get(state.selected_filter)
            .map(|sel| &st.filter_descs[sel.kind.cache_index()]),
    };
    let avail_w = ui.available_width();
    if let Some(g) = desc_galley
        && g.size().y <= 68.0
    {
        let (raw_rect, resp) = ui.allocate_exact_size(Vec2::new(avail_w, 76.0), Sense::hover());
        resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, g.text()));
        if ui.is_rect_visible(raw_rect) {
            let ppp = ui.ctx().pixels_per_point().clamp(0.5, 16.0);
            let rect = ui_theme::snap_rect_px(raw_rect, ppp);
            let visuals = ui.visuals();
            let painter = ui.painter();
            painter.rect(
                rect,
                CornerRadius::same(3),
                hud_colors.well_bg,
                visuals.widgets.noninteractive.bg_stroke,
                egui::StrokeKind::Inside,
            );
            crate::hud::paint_visuals_elevation_edges(painter, rect, hud_colors, 0, 3.0);
            painter.galley(
                egui::pos2(rect.min.x + 5.0, rect.min.y + 4.0),
                Arc::clone(g),
                text_color,
            );
        }
    } else {
        crate::hud::cyber_well_visuals(ui, |ui| {
            ScrollArea::vertical()
                .id_salt("hlouis_export_filter_desc")
                .min_scrolled_height(68.0)
                .max_height(72.0)
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    if let Some(g) = desc_galley {
                        let _ = paint_galley_label_id(ui, g, text_color);
                    }
                });
        });
    }
}

fn show_export_framerate_panel(
    ui: &mut Ui,
    state: &mut ExportDialogState,
    timecodes: Option<&Timecodes>,
    st: &StaticExportGalleys,
    text_color: Color32,
    hud_colors: &crate::hud::VisualsHudColors,
) {
    ui.add_space(8.0);
    ui.vertical(|ui| {
        ui.set_width(280.0);
        let a11y = cfg!(debug_assertions) || ui.ctx().has_accesskit_node(egui::accesskit_root_id());
        let bg_slot = ui.painter().add(Shape::Noop);
        let card_top = ui.cursor().min;
        ui.add_space(4.0);
        let _ = crate::hud::fast_paint_visuals_section_header(
            ui,
            &st.transform_heading,
            hud_colors,
            a11y,
        );
        ui.add_space(4.0);

        ui.horizontal(|ui| {
            let in_id = paint_galley_label_id(ui, &st.input_fps_lbl, text_color);
            let in_vfr = state.options.framerate.mode == FramerateTransformMode::VfrToCfr;
            ui.add_enabled(
                !in_vfr,
                egui::DragValue::new(&mut state.options.framerate.input_fps)
                    .speed(0.01)
                    .range(1.0..=240.0)
                    .max_decimals(3),
            )
            .labelled_by(in_id);
            if fast_btn(ui, timecodes.is_some() && !in_vfr, &st.from_video_btn)
                && let Some(tc) = timecodes
            {
                state.options.framerate.input_fps = estimate_video_fps(tc);
            }
        });
        let mut in_vfr = state.options.framerate.mode == FramerateTransformMode::VfrToCfr;
        if timecodes.is_some() {
            let prev_in_vfr = in_vfr;
            fast_checkbox(ui, &mut in_vfr, &st.input_vfr_chk);
            if in_vfr != prev_in_vfr {
                state.options.framerate.mode = if in_vfr {
                    FramerateTransformMode::VfrToCfr
                } else {
                    FramerateTransformMode::CfrToCfr
                };
            }
        }

        ui.add_space(4.0);
        ui.horizontal_top(|ui| {
            let _ = paint_galley_label_id(ui, &st.output_lbl, text_color);
            ui.vertical(|ui| {
                let is_var = state.options.framerate.mode == FramerateTransformMode::CfrToVfr;
                if fast_radio(ui, is_var, timecodes.is_some(), &st.var_radio) {
                    state.options.framerate.mode = FramerateTransformMode::CfrToVfr;
                }
                ui.horizontal(|ui| {
                    let is_const = state.options.framerate.mode != FramerateTransformMode::CfrToVfr;
                    if fast_radio(ui, is_const, true, &st.const_radio)
                        && state.options.framerate.mode == FramerateTransformMode::CfrToVfr
                    {
                        state.options.framerate.mode = FramerateTransformMode::CfrToCfr;
                    }
                    ui.add_enabled(
                        is_const,
                        egui::DragValue::new(&mut state.options.framerate.output_fps)
                            .speed(0.01)
                            .range(1.0..=240.0)
                            .max_decimals(3),
                    );
                });
            });
        });

        ui.add_space(4.0);
        fast_checkbox(ui, &mut state.options.framerate.reverse, &st.reverse_chk);
        ui.add_space(4.0);
        let card_rect = egui::Rect::from_min_max(
            card_top - egui::Vec2::new(4.0, 0.0),
            egui::pos2(card_top.x + 280.0, ui.cursor().min.y),
        );
        crate::hud::finish_no_alloc_card_slot(ui, bg_slot, card_rect, hud_colors, 4.0);
    });
}

#[allow(clippy::too_many_arguments)]
fn show_microdvd_fps_list(
    ui: &mut Ui,
    pending: &mut PendingMicroDvdExport,
    timecodes: Option<&Timecodes>,
    from_video_lbl: &str,
    just_opened: bool,
    moved_by_key: bool,
    confirm: &mut bool,
) -> bool {
    let mut list_row_focused = false;
    crate::hud::cyber_well_visuals(ui, |ui| {
        ScrollArea::vertical()
            .id_salt("hlouis_export_microdvd_fps_list")
            .min_scrolled_height(175.0)
            .max_height(190.0)
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                for (idx, choice) in EXPORT_MICRODVD_FPS_CHOICES.iter().enumerate() {
                    let lbl = if idx == 0 { from_video_lbl } else { choice.0 };
                    let row_enabled = idx > 0 || timecodes.is_some();
                    let selected = pending.fps_index == idx;
                    let resp = ui
                        .add_enabled_ui(row_enabled, |ui| ui.selectable_label(selected, lbl))
                        .inner;
                    if (just_opened || moved_by_key) && selected {
                        resp.request_focus();
                    }
                    if resp.has_focus() {
                        list_row_focused = true;
                    }
                    if moved_by_key && selected {
                        resp.scroll_to_me(Some(Align::Center));
                    }
                    if row_enabled && resp.clicked() {
                        pending.fps_index = idx;
                    }
                    if row_enabled && resp.double_clicked() {
                        pending.fps_index = idx;
                        *confirm = true;
                    }
                }
            });
    });
    list_row_focused
}

fn show_microdvd_export_modal(
    ui: &Ui,
    state: &mut ExportDialogState,
    timecodes: Option<&Timecodes>,
    catalog: &Catalog,
) -> ExportDialogAction {
    let Some(mut pending) = state.pending_microdvd.take() else {
        return ExportDialogAction::None;
    };
    let title = catalog
        .get("dlg-microdvd-fps-title")
        .unwrap_or("Choose MicroDVD Framerate");
    let close_label = catalog.get("dlg-close-window").unwrap_or("Close window");
    let prompt = catalog
        .get("dlg-microdvd-fps-prompt")
        .unwrap_or("Please choose the appropriate FPS for the subtitles:");
    let from_video_lbl = catalog
        .get("dlg-microdvd-fps-from-video")
        .unwrap_or("From video (VFR)");
    let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
    let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");

    let cur_pass = ui.ctx().cumulative_pass_nr();
    let pass_id = ui.make_persistent_id("hlouis_export_microdvd_last_pass");
    let prev_pass = ui.ctx().data(|d| d.get_temp::<u64>(pass_id)).unwrap_or(0);
    let just_opened = cur_pass.saturating_sub(prev_pass) > 1;
    ui.ctx().data_mut(|d| d.insert_temp(pass_id, cur_pass));

    let count = EXPORT_MICRODVD_FPS_CHOICES.len();
    let min_idx = usize::from(timecodes.is_none());
    pending.fps_index = pending.fps_index.clamp(min_idx, count.saturating_sub(1));
    let mut confirm = false;
    let mut cancel = false;

    let (_, closed_x) = ui_theme::show_submodal_dialog_window(
        ui,
        ui.make_persistent_id("hlouis_export_microdvd_modal"),
        title,
        close_label,
        egui::Vec2::new(340.0, 320.0),
        false,
        |ui| {
            ui.label(prompt);
            ui.add_space(4.0);
            let mut moved_by_key = false;
            if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown)) {
                pending.fps_index = (pending.fps_index + 1).min(count - 1);
                moved_by_key = true;
            } else if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp)) {
                pending.fps_index = pending.fps_index.saturating_sub(1).max(min_idx);
                moved_by_key = true;
            } else if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Home)) {
                pending.fps_index = min_idx;
                moved_by_key = true;
            } else if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::End)) {
                pending.fps_index = count - 1;
                moved_by_key = true;
            }
            let list_row_focused = show_microdvd_fps_list(
                ui,
                &mut pending,
                timecodes,
                from_video_lbl,
                just_opened,
                moved_by_key,
                &mut confirm,
            );
            handle_microdvd_footer_and_keys(
                ui,
                ok_lbl,
                cancel_lbl,
                list_row_focused,
                &mut confirm,
                &mut cancel,
            );
        },
    );

    if confirm {
        state.pending_microdvd = Some(pending);
        confirm_pending_microdvd_export(state, timecodes, catalog)
    } else if cancel || closed_x {
        ExportDialogAction::None
    } else {
        state.pending_microdvd = Some(pending);
        ExportDialogAction::None
    }
}

fn handle_microdvd_footer_and_keys(
    ui: &mut Ui,
    ok_lbl: &str,
    cancel_lbl: &str,
    list_row_focused: bool,
    confirm: &mut bool,
    cancel: &mut bool,
) {
    let [ok_c, cancel_c] =
        ui_theme::dialog_footer_buttons(ui, [(ok_lbl, true, true), (cancel_lbl, true, false)]);
    if ok_c {
        *confirm = true;
    } else if cancel_c {
        *cancel = true;
    } else if ui.is_enabled() {
        let allow_enter_fallback = list_row_focused
            || ui.ctx().memory(|m| m.focused().is_none())
            || ui.ctx().egui_wants_keyboard_input();
        if allow_enter_fallback && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
            *confirm = true;
        } else if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            *cancel = true;
        }
    }
}

#[cfg(windows)]
fn show_export_overwrite_modal(
    ui: &Ui,
    state: &mut ExportDialogState,
    script: &ScriptFile,
    timecodes: Option<&Timecodes>,
    catalog: &Catalog,
    runners: &mut ExportFilterRunners<'_>,
) -> ExportDialogAction {
    let Some(witness) = state.pending_overwrite.as_ref() else {
        return ExportDialogAction::None;
    };
    let path = witness.path().display().to_string();
    let title = catalog
        .get("dlg-export-overwrite-title")
        .unwrap_or("Replace export file?");
    let close_label = catalog.get("btn-close").unwrap_or("Close");
    let replace_lbl = catalog
        .get("dlg-export-overwrite-replace")
        .unwrap_or("Replace");
    let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
    let mut message = String::new();
    if !catalog.format_into(
        "dlg-export-overwrite-body",
        &[("path", &path)],
        &mut message,
    ) {
        message = format!("A file already exists at {path}. Replace it?");
    }

    let mut replace = false;
    let mut cancel = false;
    let (_, closed_x) = ui_theme::show_submodal_dialog_window(
        ui,
        ui.make_persistent_id("hlouis_export_overwrite_confirm"),
        title,
        close_label,
        egui::Vec2::new(420.0, 150.0),
        false,
        |ui| {
            ui.add(egui::Label::new(message).wrap());
            ui.add_space(8.0);
            let [replace_c, cancel_c] = ui_theme::dialog_footer_buttons(
                ui,
                [(replace_lbl, true, true), (cancel_lbl, true, false)],
            );
            if replace_c {
                replace = true;
            } else if cancel_c {
                cancel = true;
            } else if ui.is_enabled() {
                cancel = ui_theme::modal::consume_dialog_key(ui, false, Key::Escape);
            }
        },
    );

    let accepted = replace && !cancel && !closed_x;
    if accepted || cancel || closed_x {
        respond_to_export_overwrite(state, script, timecodes, catalog, runners, accepted)
    } else {
        ExportDialogAction::None
    }
}

/// Renders the Aegisub 3.5.1 Export Subtitles dialog into `ui`.
///
/// Layout keeps its top-left fixed and grows to the right when Transform Framerate is ticked,
/// with fixed-height description and status slots so buttons never shift under the cursor.
pub fn show_export_dialog(
    ui: &mut Ui,
    state: &mut ExportDialogState,
    script: &ScriptFile,
    timecodes: Option<&Timecodes>,
    catalog: &Catalog,
) -> ExportDialogAction {
    show_export_dialog_with_runners(
        ui,
        state,
        script,
        timecodes,
        catalog,
        ExportFilterRunners::default(),
    )
}

/// Renders the Export Subtitles dialog with custom Automation 4 / Karaoke Template runner hooks.
#[allow(clippy::too_many_lines)]
pub fn show_export_dialog_with_runners(
    ui: &mut Ui,
    state: &mut ExportDialogState,
    script: &ScriptFile,
    timecodes: Option<&Timecodes>,
    catalog: &Catalog,
    mut runners: ExportFilterRunners<'_>,
) -> ExportDialogAction {
    state.sync_locale_status(catalog);
    let mut action = ExportDialogAction::None;
    let has_submodal = state.pending_microdvd.is_some();
    #[cfg(windows)]
    let has_submodal = has_submodal || state.pending_overwrite.is_some();
    let (esc_or_enter, esc_pressed, enter_pressed) = if has_submodal || !ui.is_enabled() {
        (false, false, false)
    } else {
        ui.input(|i| {
            let esc = i.key_pressed(egui::Key::Escape);
            let ent = i.key_pressed(egui::Key::Enter);
            (esc || ent, esc, ent)
        })
    };
    let popup_was_open = esc_or_enter && egui::Popup::is_any_open(ui.ctx());

    if !state.automation_filters.is_empty()
        && !state
            .automation_filters
            .is_sorted_by(|a, b| a.priority >= b.priority)
    {
        state.sort_automation_filters();
    }
    let total_filters = state.filters.len() + state.automation_filters.len();
    if total_filters > 0 && state.selected_filter >= total_filters {
        state.selected_filter = total_filters - 1;
    }

    let show_fps = state
        .filters
        .iter()
        .any(|f| f.kind == ExportFilterKind::TransformFramerate && f.enabled);
    if timecodes.is_none() && state.options.framerate.mode != FramerateTransformMode::CfrToCfr {
        state.options.framerate.mode = FramerateTransformMode::CfrToCfr;
    }

    state.sync_pipeline_order();
    EXPORT_UI_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        cache.sync(ui, catalog);
        cache.sync_auto_filters(ui, &state.automation_filters);
        let cur_pass = ui.ctx().cumulative_pass_nr();
        let just_opened = cur_pass.saturating_sub(cache.last_pass) > 1;
        cache.last_pass = cur_pass;
        let hud_colors = crate::hud::hud_colors_from_visuals(ui.visuals());
        let text_color = ui.visuals().text_color();
        let auto_desc_str = match state.pipeline_order.get(state.selected_filter) {
            Some(ExportPipelineSlot::Automation(id)) => state
                .automation_filters
                .iter()
                .find(|a| a.id == *id)
                .map(|a| a.description.clone()),
            _ => None,
        };
        let cached_auto_desc = auto_desc_str
            .as_deref()
            .and_then(|d| cache.sync_auto_desc(ui, d, text_color));
        let Some(ref st) = cache.statics else {
            return;
        };
        let auto_galleys = &cache.auto_filter_galleys;

        ui.add_enabled_ui(!has_submodal, |ui| {
            let a11y =
                cfg!(debug_assertions) || ui.ctx().has_accesskit_node(egui::accesskit_root_id());
            ui.horizontal_top(|ui| {
                let left_col_w = export_left_col_width(st, ui.spacing().item_spacing.x);
                ui.vertical(|ui| {
                    ui.set_width(left_col_w);

                    let bg_slot = ui.painter().add(Shape::Noop);
                    let card_top = ui.cursor().min;
                    ui.add_space(4.0);
                    let _ = crate::hud::fast_paint_visuals_section_header(
                        ui,
                        &st.filters_heading,
                        &hud_colors,
                        a11y,
                    );
                    show_export_filters_box(
                        ui,
                        state,
                        st,
                        auto_galleys,
                        just_opened && !has_submodal,
                        &hud_colors,
                    );
                    ui.add_space(4.0);
                    show_export_filter_buttons(ui, state, st);
                    ui.add_space(4.0);
                    show_export_desc_box(
                        ui,
                        state,
                        st,
                        cached_auto_desc.as_ref(),
                        text_color,
                        &hud_colors,
                    );
                    ui.add_space(4.0);
                    let card_rect = egui::Rect::from_min_max(
                        card_top - egui::Vec2::new(4.0, 0.0),
                        egui::pos2(card_top.x + left_col_w, ui.cursor().min.y),
                    );
                    crate::hud::finish_no_alloc_card_slot(ui, bg_slot, card_rect, &hud_colors, 4.0);

                    ui.add_space(4.0);
                    fast_checkbox(
                        ui,
                        &mut state.options.clean_info.enabled,
                        &st.clean_info_chk,
                    );

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        let enc_id = paint_galley_label_id(ui, &st.encoding_label, text_color);
                        // W22 D17: "Local" is a stored value; show it in the UI language.
                        let shown = |v: &'static str| -> &str {
                            if v.eq_ignore_ascii_case("Local") {
                                catalog.get("dlg-encoding-local").unwrap_or(v)
                            } else {
                                v
                            }
                        };
                        let selected = EXPORT_ENCODINGS
                            .iter()
                            .find(|&&(d, _)| d == state.text_encoding)
                            .map_or(state.text_encoding.as_str(), |&(d, _)| shown(d));
                        egui::ComboBox::from_id_salt("hlouis_export_text_encoding")
                            .selected_text(selected)
                            .width(210.0)
                            .show_ui(ui, |ui| {
                                for &(display, _) in EXPORT_ENCODINGS {
                                    ui.selectable_value(
                                        &mut state.text_encoding,
                                        display.to_owned(),
                                        shown(display),
                                    );
                                }
                            })
                            .response
                            .labelled_by(enc_id);
                    });

                    ui_theme::fast_dialog_footer_right(
                        ui,
                        &[&st.btn_export, &st.btn_cancel, &st.btn_help],
                        |ui| {
                            if ui_theme::fast_dialog_button(ui, true, &st.btn_export, true)
                                .clicked()
                            {
                                action = trigger_native_export(
                                    state,
                                    script,
                                    timecodes,
                                    catalog,
                                    &mut runners,
                                );
                            }
                            if ui_theme::fast_dialog_button(ui, true, &st.btn_cancel, false)
                                .clicked()
                            {
                                action = ExportDialogAction::Close;
                            }
                            if ui_theme::fast_dialog_button(ui, true, &st.btn_help, false).clicked()
                            {
                                action = ExportDialogAction::Help;
                            }
                        },
                    );

                    if let Some(ref msg) = state.status_message {
                        let mut text = egui::RichText::new(msg).small();
                        if state.status_is_error() {
                            text = text.color(ui.visuals().error_fg_color);
                        }
                        ui.add(egui::Label::new(text).wrap());
                    } else {
                        ui.allocate_exact_size(egui::Vec2::new(1.0, 18.0), egui::Sense::hover());
                    }
                });

                if show_fps {
                    show_export_framerate_panel(ui, state, timecodes, st, text_color, &hud_colors);
                }
            });
        });
    });

    #[cfg(windows)]
    if state.pending_overwrite.is_some() {
        return show_export_overwrite_modal(ui, state, script, timecodes, catalog, &mut runners);
    }

    if state.pending_microdvd.is_some() {
        let sub_act = show_microdvd_export_modal(ui, state, timecodes, catalog);
        if sub_act != ExportDialogAction::None {
            action = sub_act;
        }
    }

    if esc_or_enter {
        let popup_open_now = egui::Popup::is_any_open(ui.ctx());
        if popup_was_open {
            if esc_pressed {
                let _ = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
            }
        } else if action == ExportDialogAction::None && !popup_open_now {
            let non_text_focused =
                ui.ctx().memory(|m| m.focused().is_some()) && !ui.ctx().text_edit_focused();
            if enter_pressed
                && !non_text_focused
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
            {
                action = trigger_native_export(state, script, timecodes, catalog, &mut runners);
            } else if esc_pressed
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                action = ExportDialogAction::Close;
            }
        }
    }

    if action == ExportDialogAction::Close {
        state.clear_status();
    }

    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::{AssEvent, AssTime};
    use egui_kittest::kittest::NodeT as _;
    use std::fs;

    #[test]
    fn export_surfaces_framerate_transform_errors_instead_of_ignoring() {
        let mut script = ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(300),
                "Hello",
            ));

        // 1. VFR mode without loaded timecodes must return an explicit error.
        let opts_vfr = ExportOptions {
            framerate: FramerateTransformConfig {
                enabled: true,
                mode: FramerateTransformMode::VfrToCfr,
                input_fps: 24.0,
                output_fps: 25.0,
                reverse: false,
            },
            ..ExportOptions::default()
        };
        let err_vfr = try_build_exported_script_with_timecodes(&script, &opts_vfr, None)
            .expect_err("missing VFR timecodes must fail");
        assert!(err_vfr.contains("timecodes"));

        // 2. Non-finite / invalid FPS must return an explicit error and not write a file.
        let opts_bad_fps = ExportOptions {
            framerate: FramerateTransformConfig {
                enabled: true,
                mode: FramerateTransformMode::CfrToCfr,
                input_fps: 0.0,
                output_fps: 25.0,
                reverse: false,
            },
            ..ExportOptions::default()
        };
        let fixture = tempfile::tempdir().expect("tempdir");
        let dest = fixture
            .path()
            .join("hlouis_export_err_should_not_exist.ass");
        let err_path = export_script_to_path(&script, &opts_bad_fps, &dest)
            .expect_err("invalid input FPS must fail export");
        assert!(err_path.contains("invalid input FPS"));
        assert!(!dest.exists());
    }

    #[test]
    fn clean_tags_and_fix_styles_work_as_expected() {
        assert_eq!(clean_tags_text("{}{\\b1}{\\i1}Hello{}"), "{\\b1\\i1}Hello");
        assert_eq!(clean_tags_text("{\\b1\\\\\\i1}Hi"), "{\\b1\\i1}Hi");
        assert_eq!(clean_tags_text("Plain text"), "Plain text");

        let mut script = ass_core::parse_ass(
            "[Script Info]
ScriptType: v4.00+

\
             [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
\
             Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1

\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
\
             Dialogue: 0,0:00:01.00,0:00:02.00,MissingStyle,,0,0,0,,{}{\\b1}{\\i1}Hello{}\n\
             Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,World\n",
        )
        .value;

        let fixed = fix_styles_in_place(&mut script);
        assert_eq!(fixed, 1);
        let cleaned = clean_tags_in_place(&mut script);
        assert_eq!(cleaned, 1);
        let ev0 = script.events().next().expect("ev0");
        assert_eq!(ev0.style(), "Default");
        assert_eq!(ev0.text(), "{\\b1\\i1}Hello");
    }

    #[test]
    fn fused_export_matches_reference_transform_for_tags_comments_and_reverse() {
        let script = ass_core::parse_ass(
            "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\nExtra: drop\n\n\
             [Aegisub Project Garbage]\nLast Style Storage: Default\n\n\
             [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
\
             Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
             Style: Sign,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1

\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
\
             Dialogue: 1,0:00:02.00,0:00:05.00,Sign,Alice,5,6,7,fx,{\\fad(100,200)\\t(0,500,\\fscx120)}Tiếng Việt\n\
             Dialogue: 0,0:00:06.00,0:00:08.50,Default,,0,0,0,,{\\fad(100,100)}Fast path fade\n\
             Dialogue: 0,0:00:09.00,0:00:10.00,Default,,0,0,0,,{\\fad(0,0)}Zero fade\n\
             Comment: 0,0:00:05.00,0:00:06.00,Default,,0,0,0,,Note\n\
             Dialogue: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,,Zero dur\n",
        )
        .value;

        for reverse in [false, true] {
            let opts = ExportOptions {
                format: ExportFormat::Ass,
                framerate: FramerateTransformConfig {
                    enabled: true,
                    mode: FramerateTransformMode::CfrToCfr,
                    input_fps: 24_000.0 / 1_001.0,
                    output_fps: 25.0,
                    reverse,
                },
                clean_info: CleanScriptInfoConfig {
                    enabled: true,
                    strip_project_garbage: true,
                    strip_extra_info_keys: true,
                    strip_unused_styles: true,
                    strip_comments: true,
                },
            };
            let (fused, summary) = build_exported_script(&script, &opts);

            // Reference: clone + filter + transform_framerate_in_place
            let mut reference = script.clone();
            reference
                .sections
                .retain(|s| !matches!(s, Section::AegisubGarbage(_)));
            if let Some(info) = reference.script_info_mut() {
                info.entries.retain(|e| match e {
                    KeyValueEntry::KeyValue { key, .. } => ESSENTIAL_INFO_KEYS
                        .iter()
                        .any(|k| k.eq_ignore_ascii_case(key)),
                    KeyValueEntry::Blank => true,
                    _ => false,
                });
            }
            if let Some(ev_sec) = reference.events_section_mut() {
                ev_sec.retain_entries(|e| match e {
                    EventEntry::Event(ev) => ev.kind() != EventKind::Comment,
                    _ => true,
                });
            }
            let in_tc = fps_to_timecodes(opts.framerate.input_fps).expect("in");
            let out_tc = fps_to_timecodes(opts.framerate.output_fps).expect("out");
            let (src, dst) = if reverse {
                (&in_tc, &out_tc)
            } else {
                (&out_tc, &in_tc)
            };
            transform_framerate_in_place(&mut reference, src, dst).expect("ref transform");

            assert_eq!(
                ass_core::serialize_ass(&fused),
                ass_core::serialize_ass(&reference)
            );
            assert_eq!(summary.removed_comments, 1);
            assert_eq!(summary.output_events, 4);
            assert!(summary.stripped_garbage);
        }
    }

    #[test]
    fn transform_framerate_23976_to_25_scales_up_matching_aegisub_fixture() {
        // Matches Aegisub 3.5.1 S-aeg-exp-framerate.ass 23.976 -> 25 fps transform exactly (0 cs drift):
        let script = ass_core::parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n\
             [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Comment: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Line 1\n\
             Dialogue: 0,0:00:04.00,0:00:06.00,Default,,0,0,0,,Line 2\n\
             Dialogue: 0,0:00:07.00,0:00:09.00,Default,,0,0,0,,Line 3\n\
             Dialogue: 0,0:00:10.00,0:00:12.00,Default,,0,0,0,,Line 4\n\
             Dialogue: 0,0:01:00.00,0:01:05.50,Default,,0,0,0,,Line 5\n\
             Comment: 0,0:02:00.00,0:02:02.00,Default,,0,0,0,,Line 6\n",
        )
        .value;

        let opts = ExportOptions {
            format: ExportFormat::Ass,
            framerate: FramerateTransformConfig {
                enabled: true,
                mode: FramerateTransformMode::CfrToCfr,
                input_fps: 24_000.0 / 1_001.0,
                output_fps: 25.0,
                reverse: false,
            },
            clean_info: CleanScriptInfoConfig::default(),
        };
        let (out, _) = build_exported_script(&script, &opts);
        let events: Vec<_> = out.events().collect();
        let pairs: Vec<(u32, u32)> = events
            .iter()
            .map(|e| (e.start().as_cs(), e.end().as_cs()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                (104, 313),
                (417, 626),
                (729, 939),
                (1042, 1252),
                (6256, 6830),
                (12512, 12722),
            ]
        );

        // Reverse transformation scales back down (23.976/25)
        let mut rev_opts = opts.clone();
        rev_opts.framerate.reverse = true;
        let (rev_out, _) = build_exported_script(&out, &rev_opts);
        let rev_events: Vec<_> = rev_out.events().collect();
        assert!((99..=100).contains(&rev_events[0].start().as_cs()));
        assert!((399..=400).contains(&rev_events[1].start().as_cs()));

        // VFR output (CfrToVfr) using video timecodes
        let vfr_tc = Timecodes::from_cfr(25, 1).expect("25fps");
        let vfr_opts = ExportOptions {
            format: ExportFormat::Ass,
            framerate: FramerateTransformConfig {
                enabled: true,
                mode: FramerateTransformMode::CfrToVfr,
                input_fps: 24_000.0 / 1_001.0,
                output_fps: 25.0,
                reverse: false,
            },
            clean_info: CleanScriptInfoConfig::default(),
        };
        let (vfr_out, _) = build_exported_script_with_timecodes(&script, &vfr_opts, Some(&vfr_tc));
        let vfr_s = vfr_out.events().next().expect("ev0").start().as_cs();
        assert_eq!(vfr_s, 104);
    }

    #[test]
    fn export_matches_subtitle_formats_save_as_bytes_across_all_10_formats() {
        let script = ass_core::parse_ass(
            "[Script Info]\nScriptType: v4.00+\nTitle: Parity\n\n\
             [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
             Style: Alt,Arial,40,&H0000FFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1\n\n\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\b1\\i1}Hello {\\b0}world{\\i0}\n\
             Dialogue: 0,0:00:10.00,0:00:12.00,Alt,,0,0,0,,{\\an8}Tiếng Việt 字幕\\Nsecond line\n",
        )
        .value;

        let iso_script = ass_core::parse_ass(
            "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
             [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\b1\\i1}Hello {\\b0}world{\\i0}\n\
             Dialogue: 0,0:00:10.00,0:00:12.00,Alt,,0,0,0,,{\\an8}Héllo wörld\\Nsecond line\n",
        )
        .value;

        let fps = 24_000.0 / 1_001.0;
        for fmt in ExportFormat::ALL {
            let active_script = if fmt == ExportFormat::EbuStl {
                assert!(
                    serialize_bytes_in_format(&script, fmt, fps, "Unicode (UTF-8)").is_err(),
                    "EBU STL must reject unmappable CJK/stacked Vietnamese characters"
                );
                assert!(
                    write_subtitle_bytes(
                        &script,
                        fmt.to_subtitle_format(),
                        &WriteOptions {
                            encoding: "UTF-8".to_owned(),
                            microdvd_fps: fps,
                        },
                    )
                    .is_err()
                );
                &iso_script
            } else {
                &script
            };
            let exported = serialize_bytes_in_format(active_script, fmt, fps, "Unicode (UTF-8)")
                .expect("export serialize bytes");
            let save_as = write_subtitle_bytes(
                active_script,
                fmt.to_subtitle_format(),
                &WriteOptions {
                    encoding: "UTF-8".to_owned(),
                    microdvd_fps: fps,
                },
            )
            .expect("save_as serialize bytes");
            assert_eq!(exported, save_as, "byte mismatch for {fmt:?}");
            if fmt == ExportFormat::Srt {
                let s = String::from_utf8(exported).expect("utf8");
                assert!(s.contains("<b><i>Hello </i></b><i>world</i>"));
                assert!(!s.contains("<b><i>Hello </b>world</i>"));
            }
        }
    }

    #[test]
    fn export_ass_utf16_and_utf32_reopen_without_selecting_an_encoding() {
        let text = "{\\an8}Caf\u{e9} \u{1ebf} \u{1f642}\\NSecond line";
        let source = format!(
            "[Script Info]\nScriptType: v4.00+\n\n\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:01.20,0:00:03.40,Default,,0,0,0,,{text}\n",
        );
        let script = ass_core::parse_ass(&source).value;
        assert!(!script.has_bom);
        let original = ass_core::serialize_ass(&script);
        let fixture = tempfile::tempdir().expect("tempdir");
        let catalog = Catalog::for_locale(Locale::En);
        for (label, canonical, bom) in [
            ("Unicode (UTF-16LE)", "UTF-16LE", &b"\xFF\xFE"[..]),
            ("Unicode (UTF-16BE)", "UTF-16BE", &b"\xFE\xFF"[..]),
            ("Unicode (UTF-32LE)", "UTF-32LE", &b"\xFF\xFE\x00\x00"[..]),
            ("Unicode (UTF-32BE)", "UTF-32BE", &b"\x00\x00\xFE\xFF"[..]),
        ] {
            let path = fixture.path().join(format!("{canonical}.ass"));
            let mut state = ExportDialogState {
                text_encoding: label.to_owned(),
                ..ExportDialogState::default()
            };
            let action = complete_export_to_path(
                &mut state,
                &script,
                None,
                &catalog,
                &mut ExportFilterRunners::default(),
                path.clone(),
            );
            assert!(
                matches!(action, ExportDialogAction::Exported { lines: 1, .. }),
                "{label}: {action:?} / {:?}",
                state.status_message
            );
            let bytes = fs::read(path).expect("read actual export");
            assert!(
                bytes.starts_with(bom),
                "{label}: missing target BOM, first bytes: {:02X?}",
                &bytes[..4]
            );
            let inspection = crate::inspect_charset(&bytes);
            assert!(inspection.is_certain, "{label}: would prompt for encoding");
            let opened = subtitle_formats::open_subtitle_bytes(
                &bytes,
                "ass",
                &subtitle_formats::OpenOptions::default(),
            )
            .expect("reopen with auto charset");
            assert_eq!(opened.detected_encoding, canonical);
            assert!(opened.script.has_bom);
            assert!(opened.warnings.is_empty(), "{:?}", opened.warnings);
            let event = opened.script.events().next().expect("exported event");
            assert_eq!(event.text(), text);
            assert_eq!(event.start(), AssTime::from_cs(120));
            assert_eq!(event.end(), AssTime::from_cs(340));
        }
        assert_eq!(ass_core::serialize_ass(&script), original);
        assert!(!script.has_bom);
    }

    fn encoding_fixture(text: &str, has_bom: bool) -> ScriptFile {
        let mut script = ScriptFile::new_default();
        script.has_bom = has_bom;
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(300),
                text,
            ));
        script
    }

    #[test]
    fn w23_encoding_export_encoding_matrix_reopens_all_picker_formats() {
        for fmt in ExportFormat::ALL {
            let binary = fmt == ExportFormat::EbuStl;
            let cue = if binary { "Cafe" } else { "Caf\u{e9}" };
            for (label, source_bom, signature) in [
                ("UTF-8", false, &b""[..]),
                ("UTF-8", true, &b"\xEF\xBB\xBF"[..]),
                ("UTF-16LE", false, &b"\xFF\xFE"[..]),
                ("UTF-16BE", false, &b"\xFE\xFF"[..]),
                ("UTF-32LE", false, &b"\xFF\xFE\0\0"[..]),
                ("UTF-32BE", false, &b"\0\0\xFE\xFF"[..]),
                ("windows-1252", false, &b""[..]),
            ] {
                let script = encoding_fixture(cue, source_bom);
                let bytes = serialize_bytes_in_format(&script, fmt, 25.0, label)
                    .unwrap_or_else(|e| panic!("{fmt:?}/{label} export: {e}"));
                let vtt = fmt == ExportFormat::WebVtt;
                if !binary {
                    if vtt {
                        assert!(
                            std::str::from_utf8(&bytes)
                                .expect("WebVTT UTF-8")
                                .contains(cue)
                        );
                    } else {
                        assert!(bytes.starts_with(signature), "{fmt:?}/{label}: missing BOM");
                    }
                    let format_utf8_bom = label == "UTF-8"
                        && matches!(fmt, ExportFormat::Encore | ExportFormat::TranStation);
                    assert_eq!(
                        bytes.starts_with(b"\xEF\xBB\xBF"),
                        source_bom || format_utf8_bom,
                        "{fmt:?}/{label}"
                    );
                }
                // Encore and TranStation are export-only dialects. Their .txt file is
                // reopened as text, not as a timed subtitle track.
                let ext = fmt.to_subtitle_format().extension();
                let opts = subtitle_formats::OpenOptions {
                    microdvd_fps: Some(25.0),
                    ..subtitle_formats::OpenOptions::default()
                };
                let opened = subtitle_formats::open_subtitle_bytes(&bytes, ext, &opts)
                    .unwrap_or_else(|e| panic!("{fmt:?}/{label} open: {e}"));
                assert!(
                    opened.script.events().any(|ev| ev.text().contains(cue)),
                    "{fmt:?}/{label} decoded as {}: {:?}",
                    opened.detected_encoding,
                    opened.warnings
                );
                if !binary && (vtt || label.starts_with("UTF-")) {
                    assert_eq!(opened.detected_encoding, if vtt { "UTF-8" } else { label });
                }
                assert_eq!(script.has_bom, source_bom);
            }
        }
    }

    #[test]
    fn w23_encoding_srt_default_utf8_matches_explicit_no_bom_bytes() {
        let cue = "{\\fnQA Fake Serif\\i1}Ti\u{1ebf}ng Vi\u{1ec7}t \u{1f642}{\\i0}\\NSecond line";
        let mut script = encoding_fixture(cue, false);
        let mut style = ass_core::AssStyle::default();
        style.set_name("QA Caption");
        style.set_fontname("QA Fake Serif");
        script.ensure_styles_section_mut().insert_style(1, style);
        script
            .events_section_mut()
            .expect("events")
            .get_event_mut(0)
            .expect("cue")
            .set_style("QA Caption");
        let opts = WriteOptions::default();
        let expected = write_subtitle_bytes_with_bom(&script, SubtitleFormat::Srt, &opts, false)
            .expect("explicit BOMless UTF-8");
        for label in ["Unicode (UTF-8)", "UTF-8", "utf-8", "utf8"] {
            let actual = serialize_bytes_in_format(&script, ExportFormat::Srt, 25.0, label)
                .expect("SRT UTF-8");
            assert_eq!(actual, expected, "{label}");
            assert!(!actual.starts_with(b"\xEF\xBB\xBF"), "{label}");
        }
        script.has_bom = true;
        let with_bom =
            serialize_bytes_in_format(&script, ExportFormat::Srt, 25.0, "Unicode (UTF-8)")
                .expect("SRT UTF-8 with source BOM");
        assert_eq!(
            with_bom.strip_prefix(b"\xEF\xBB\xBF"),
            Some(expected.as_slice())
        );
        script.has_bom = false;
        let wide =
            serialize_bytes_in_format(&script, ExportFormat::Srt, 25.0, "Unicode (UTF-16LE)")
                .expect("SRT UTF-16LE");
        assert!(wide.starts_with(b"\xFF\xFE"));
    }

    #[test]
    fn w23_encoding_export_vtt_is_utf8_and_reports_effective_encoding() {
        for locale in [Locale::En, Locale::Vi] {
            let fixture = tempfile::tempdir().expect("tempdir");
            let path = fixture.path().join("cue.vtt");
            let mut status = None;
            let script = encoding_fixture("Vi\u{1ec7}t \u{1f642}", false);
            let expected_dest = capture_export_destination(&path, None).expect("new WebVTT path");
            let target = ExportWriteTarget {
                dest: &path,
                fmt: ExportFormat::WebVtt,
                fps: 25.0,
                encoding_label: "Windows-1252",
                expected_dest: &expected_dest,
            };
            write_exported_bytes_result(
                &mut status,
                &script,
                1,
                target,
                &Catalog::for_locale(locale),
            )
            .expect("WebVTT must select UTF-8 instead of losing text");
            let output = fs::read_to_string(&path).expect("UTF-8 WebVTT");
            assert!(output.starts_with("WEBVTT") && output.contains("Vi\u{1ec7}t \u{1f642}"));
            assert!(status.expect("localized success").contains("UTF-8"));
        }
    }

    #[test]
    fn w23_encoding_forced_utf32_preview_and_confirm_decode_the_same_ass() {
        let script = encoding_fixture("Ti\u{1ebf}ng Vi\u{1ec7}t \u{1f642}", false);
        let source = ass_core::serialize_ass(&script);
        for label in ["UTF-32LE", "UTF-32BE"] {
            for bom in [false, true] {
                let bytes =
                    subtitle_formats::encode_text_strict(&source, label, bom).expect("encode ASS");
                let mut dialog =
                    crate::ChooseEncodingState::from_bytes("fixture.ass".into(), bytes, "Local");
                label.clone_into(&mut dialog.selected_encoding);
                dialog.refresh_preview();
                assert!(!dialog.preview_had_errors);
                assert_eq!(dialog.preview_lines[0], "[Script Info]");
                let (
                    crate::ChooseEncodingAction::Confirm {
                        decoded_text,
                        encoding,
                        ..
                    },
                    false,
                ) = dialog.confirm_checked()
                else {
                    panic!("{label}/{bom}: confirm failed");
                };
                assert_eq!(encoding, label);
                assert_eq!(decoded_text, source);
                assert_eq!(ass_core::parse_ass(&decoded_text).value.events().count(), 1);
            }
        }
    }

    #[test]
    fn w23_encoding_export_bom_policy_preserves_utf8_and_reopens_wide_unicode_subtitles() {
        let mut script = ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(300),
                "Caf\u{e9}",
            ));
        let ssa = serialize_bytes_in_format(&script, ExportFormat::Ssa, 24.0, "UTF-16LE")
            .expect("export UTF-16LE SSA");
        assert!(ssa.starts_with(b"\xFF\xFE"));
        let opened = subtitle_formats::open_subtitle_bytes(
            &ssa,
            "ssa",
            &subtitle_formats::OpenOptions::default(),
        )
        .expect("reopen SSA without choosing an encoding");
        assert_eq!(
            opened.script.events().next().expect("event").text(),
            "Caf\u{e9}"
        );

        for source_bom in [false, true] {
            script.has_bom = source_bom;
            let ass = serialize_bytes_in_format(&script, ExportFormat::Ass, 24.0, "UTF-8")
                .expect("export UTF-8 ASS");
            assert_eq!(ass.starts_with(b"\xEF\xBB\xBF"), source_bom);
            let legacy =
                serialize_bytes_in_format(&script, ExportFormat::Ass, 24.0, "Windows-1252")
                    .expect("export Windows-1252 ASS");
            assert!(legacy.starts_with(b"[Script Info]"));
            assert!(legacy.windows(4).any(|w| w == b"Caf\xE9"));
            let srt = serialize_bytes_in_format(&script, ExportFormat::Srt, 24.0, "UTF-16BE")
                .expect("export UTF-16BE SRT");
            assert!(srt.starts_with(b"\xFE\xFF"));
        }
    }

    #[test]
    fn export_microdvd_modal_shows_12_fps_choices_and_exports_on_confirm() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable;
        use i18n_catalog::Locale;
        use std::cell::RefCell;
        use std::rc::Rc;

        let cat = Catalog::for_locale(Locale::En);
        let script = ass_core::parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Line 1\n",
        )
        .value;

        let fixture = tempfile::tempdir().expect("tempdir");
        let tmp = fixture.path().join("hlouis_w7n_test_microdvd_export.sub");

        let mut init_state = ExportDialogState {
            headless_no_rfd: true,
            ..ExportDialogState::default()
        };
        init_state.pending_microdvd = Some(PendingMicroDvdExport {
            dest: tmp.clone(),
            expected_dest: capture_export_destination(&tmp, None).expect("new MicroDVD path"),
            transformed: script.clone(),
            summary: ExportSummary {
                output_events: 1,
                ..ExportSummary::default()
            },
            encoding_label: "Unicode (UTF-8)".to_owned(),
            fps_index: 2,
        });

        let st = Rc::new(RefCell::new((init_state, ExportDialogAction::None)));
        let st_ui = Rc::clone(&st);
        let script_c = script.clone();
        let cat_c = cat.clone();
        let mut harness = Harness::builder()
            .with_size(egui::Vec2::new(500.0, 440.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = st_ui.borrow_mut();
                let (ref mut state, ref mut act_out) = *g;
                let act = show_export_dialog(ui, state, &script_c, None, &cat_c);
                if act != ExportDialogAction::None {
                    *act_out = act;
                }
            });
        harness.run_steps(2);

        assert!(harness.query_by_label("From video (VFR)").is_some());
        assert!(harness.query_by_label("23.976").is_some());
        assert!(harness.query_by_label("29.97").is_some());
        assert!(harness.query_by_label("120").is_some());

        harness.get_by_label("29.97").click();
        harness.run();
        harness.get_by_label("OK").click();
        harness.run();

        assert!(st.borrow().0.pending_microdvd.is_none());
        assert!(matches!(
            st.borrow().1,
            ExportDialogAction::Exported { lines: 1, .. }
        ));

        let exported_bytes = fs::read(&tmp).expect("read exported sub");
        let expected_bytes = write_subtitle_bytes(
            &script,
            SubtitleFormat::MicroDvd,
            &WriteOptions {
                encoding: "UTF-8".to_owned(),
                microdvd_fps: 30_000.0 / 1_001.0,
            },
        )
        .expect("write_subtitle_bytes microdvd");
        assert_eq!(exported_bytes, expected_bytes);
    }

    #[test]
    fn export_dialog_cache_invalidates_across_locales_and_filter_switches() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable;
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        let script = ScriptFile::new_default();
        let cat_en = Catalog::for_locale(Locale::En);
        let cat_vi = Catalog::for_locale(Locale::Vi);
        let locale = Rc::new(Cell::new(Locale::En));
        let st = Rc::new(RefCell::new(ExportDialogState {
            headless_no_rfd: true,
            ..ExportDialogState::default()
        }));

        let loc_ui = Rc::clone(&locale);
        let st_ui = Rc::clone(&st);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(egui::Vec2::new(420.0, 420.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let cat = match loc_ui.get() {
                    Locale::Vi => &cat_vi,
                    Locale::En => &cat_en,
                };
                let mut state = st_ui.borrow_mut();
                let _ = show_export_dialog(ui, &mut state, &script, None, cat);
            });
        harness.run();

        harness.get_by_label("Fix Styles").click();
        harness.run();
        assert_eq!(st.borrow().selected_filter, 3);
        assert!(
            harness
                .query_by_label_contains("Repairs missing or undefined style references")
                .is_some()
        );

        locale.set(Locale::Vi);
        harness.run();
        assert!(harness.query_by_label("Fix Styles").is_none());
        assert!(harness.query_by_label_contains("Bộ lọc").is_some());
    }

    #[test]
    fn export_karaoke_template_filter_runs_and_respects_filter_order() {
        let raw = "\
[Script Info]
Title: KaraExport
ScriptType: v4.00+
PlayResX: 1280
PlayResY: 720

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,{\\pos(!line.center!,!line.middle!)}!syl.text!
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{\\k50}ha{\\k50}lo
";
        let script = ass_core::parse_ass(raw).value;
        let opts = ExportOptions::default();
        let filters = vec![
            ExportFilterItem {
                kind: ExportFilterKind::KaraokeTemplate,
                enabled: true,
            },
            ExportFilterItem {
                kind: ExportFilterKind::TransformFramerate,
                enabled: true,
            },
        ];
        let mut opts_fps = opts.clone();
        opts_fps.framerate = FramerateTransformConfig {
            enabled: true,
            mode: FramerateTransformMode::CfrToCfr,
            input_fps: 24.0,
            output_fps: 24.0,
            reverse: false,
        };
        let (out, _sum) = apply_export_filters(&script, &filters, &opts_fps, None)
            .expect("karaoke + framerate filters");
        assert!(
            out.events()
                .any(|e| e.kind() == EventKind::Dialogue && e.effect() == "fx"),
            "KaraokeTemplate filter must generate fx events during export"
        );
    }

    #[test]
    fn try_export_script_to_string_propagates_serialization_errors() {
        let script = ScriptFile::new_default();
        let mut opts = ExportOptions {
            format: ExportFormat::MicroDvd,
            ..ExportOptions::default()
        };
        opts.framerate.enabled = false;
        opts.framerate.output_fps = 0.0;
        let err = try_export_script_to_string_with_timecodes(&script, &opts, None)
            .expect_err("invalid MicroDVD framerate must propagate serialization error");
        assert_ne!(err, "");

        let bytes_err =
            serialize_bytes_in_format(&script, ExportFormat::Ass, 24.0, "BogusEncoding")
                .expect_err("invalid encoding must propagate byte serialization error");
        assert_ne!(bytes_err, "");
    }

    #[test]
    fn apply_export_filters_recomputes_output_events_after_karaoke_template() {
        let raw = "\
[Script Info]
Title: SummaryCount
ScriptType: v4.00+
PlayResX: 1280
PlayResY: 720

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,{\\pos(!line.center!,!line.middle!)}!syl.text!
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{\\k50}ha{\\k50}lo{\\k50}yo
";
        let script = ass_core::parse_ass(raw).value;
        let filters = vec![ExportFilterItem {
            kind: ExportFilterKind::KaraokeTemplate,
            enabled: true,
        }];
        let (out, summary) =
            apply_export_filters(&script, &filters, &ExportOptions::default(), None)
                .expect("karaoke export filter");
        let actual_events = out.events().count();
        assert_ne!(
            actual_events,
            script.events().count(),
            "karaoke template expansion changes event count"
        );
        assert_eq!(summary.output_events, actual_events);
    }

    #[cfg(windows)]
    struct PathOnlyPicker(PathBuf);
    #[cfg(windows)]
    impl crate::NativeFileDialogHook for PathOnlyPicker {
        fn pick_files(&self, _: &str, _: &[(&str, &[&str])]) -> Vec<PathBuf> {
            panic!("Export must use its separate picker");
        }
        fn save_file(&self, _: &str, _: Option<&str>, _: &[(&str, &[&str])]) -> Option<PathBuf> {
            panic!("Windows Export must not request the native overwrite prompt");
        }
        fn pick_export_destination(
            &self,
            _: &str,
            _: Option<&str>,
            _: &[(&str, &[&str])],
        ) -> Result<Option<PathBuf>, String> {
            Ok(Some(self.0.clone()))
        }
    }

    #[cfg(windows)]
    fn assert_localized_export_consent(catalog: &Catalog) {
        assert!(catalog.get("dlg-export-overwrite-title").is_some());
        assert!(catalog.get("dlg-export-overwrite-replace").is_some());
        let mut prompt = String::new();
        assert!(catalog.format_into(
            "dlg-export-overwrite-body",
            &[("path", "existing.ass")],
            &mut prompt,
        ));
        assert!(prompt.contains("existing.ass"));
    }

    #[cfg(windows)]
    #[test]
    fn w23_core01_windows_export_uses_one_consent_after_observing_target() {
        let dir = tempfile::tempdir().expect("Export consent fixture");
        let path = dir.path().join("existing.ass");
        let picker = PathOnlyPicker(path.clone());
        let catalog = Catalog::for_locale(Locale::Vi);
        assert_localized_export_consent(&catalog);
        let mut state = ExportDialogState::default();
        let mut script = ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(100),
                "exported fixture",
            ));
        state.automation_filters.push(ExportAutomationFilterEntry {
            id: "probe".to_owned(),
            name: "Consent callback timing".to_owned(),
            description: String::new(),
            priority: 1,
            enabled: true,
        });
        let calls = std::cell::Cell::new(0);
        let mut callback = |id: &str, _: &mut ScriptFile| {
            assert_eq!(id, "probe");
            calls.set(calls.get() + 1);
            Ok(())
        };
        let mut runners = ExportFilterRunners {
            run_automation_filter: Some(&mut callback),
            ..Default::default()
        };
        fs::write(&path, b"original!").expect("existing file");

        let ask_for_consent =
            |state: &mut ExportDialogState, runners: &mut ExportFilterRunners<'_>| {
                assert_eq!(
                    pick_export_path(&picker, state, &script, None, &catalog, runners, &[]),
                    ExportDialogAction::None
                );
                assert!(state.pending_overwrite.is_some());
            };

        ask_for_consent(&mut state, &mut runners);
        assert_eq!(
            fs::read(&path).expect("no write before consent"),
            b"original!"
        );
        assert_eq!(
            calls.get(),
            0,
            "choosing a path is not permission to run filters"
        );
        assert_eq!(
            respond_to_export_overwrite(&mut state, &script, None, &catalog, &mut runners, false),
            ExportDialogAction::None,
        );
        assert!(state.pending_overwrite.is_none());
        assert_eq!(
            fs::read(&path).expect("cancel leaves file unchanged"),
            b"original!"
        );
        assert_eq!(calls.get(), 0, "cancel never runs filters");

        ask_for_consent(&mut state, &mut runners);
        autosave::write_atomic(&path, b"published").expect("other app publishes during consent");
        assert_eq!(
            respond_to_export_overwrite(&mut state, &script, None, &catalog, &mut runners, true),
            ExportDialogAction::None,
        );
        assert!(state.pending_overwrite.is_none());
        assert_eq!(
            fs::read(&path).expect("other app publication survives"),
            b"published"
        );
        assert_eq!(calls.get(), 1, "filters run only once after consent");
        let changed = catalog
            .get("export-destination-changed")
            .expect("localized conflict");
        assert!(
            state
                .status_message
                .as_deref()
                .is_some_and(|message| message.contains(changed))
        );

        // This time the same observed version remains until the sole Replace button.
        ask_for_consent(&mut state, &mut runners);
        assert!(matches!(
            respond_to_export_overwrite(&mut state, &script, None, &catalog, &mut runners, true),
            ExportDialogAction::Exported { lines: 1, .. }
        ));
        assert!(state.pending_overwrite.is_none());
        assert_eq!(calls.get(), 2);
        assert!(
            fs::read_to_string(&path)
                .expect("new subtitles")
                .contains("exported fixture")
        );
    }

    #[test]
    fn w23_core01_export_busy_tells_the_user_how_to_retry_export_in_both_locales() {
        for (locale, wording) in [
            (
                Locale::En,
                "Export wasn't written because another window is writing to this destination. Try again or choose a different file.",
            ),
            (
                Locale::Vi,
                "Chưa xuất tệp vì cửa sổ khác đang ghi vào đích này. Hãy thử lại hoặc chọn tệp khác.",
            ),
        ] {
            let fixture = tempfile::tempdir().expect("Export busy fixture");
            let path = fixture.path().join("out.srt");
            fs::write(&path, b"original").expect("existing file");
            let catalog = Catalog::for_locale(locale);
            let witness =
                capture_export_destination(&path, Some(&catalog)).expect("observe destination");
            let guard = autosave::SaveLockGuard::try_acquire_destination(&path)
                .expect("reserve destination")
                .expect("first writer holds lock");

            let err = write_export_under_lock(&path, b"new bytes", &witness)
                .expect_err("busy Export must not write")
                .render(&catalog);
            assert_eq!(err, wording);
            assert_eq!(catalog.get("export-destination-busy"), Some(wording));
            assert_eq!(fs::read(&path).expect("original survives"), b"original");
            drop(guard);
        }
    }

    #[test]
    fn w23_core01_export_changed_never_tells_the_user_to_save_as_in_either_locale() {
        for (locale, wording) in [
            (
                Locale::En,
                "Export wasn't written because the destination changed. Choose a different file or export again.",
            ),
            (
                Locale::Vi,
                "Chưa xuất tệp vì đích đã thay đổi. Hãy chọn tệp khác hoặc xuất lại.",
            ),
        ] {
            let fixture = tempfile::tempdir().expect("Export conflict fixture");
            let path = fixture.path().join("out.srt");
            fs::write(&path, b"original").expect("existing file");
            let catalog = Catalog::for_locale(locale);
            let witness =
                capture_export_destination(&path, Some(&catalog)).expect("observe destination");
            autosave::write_atomic(&path, b"newer version").expect("another writer published");

            let err = write_export_under_lock(&path, b"new bytes", &witness)
                .expect_err("stale Export must not write")
                .render(&catalog);
            assert_eq!(err, wording);
            assert_eq!(catalog.get("export-destination-changed"), Some(wording));
            assert_eq!(
                fs::read(&path).expect("newer version survives"),
                b"newer version"
            );
        }
    }

    #[test]
    fn w23_core01_pending_microdvd_export_preserves_changed_destination() {
        let fixture = tempfile::tempdir().expect("export fixture");
        let dest = fixture.path().join("episode.sub");
        fs::write(&dest, b"version A").expect("initial destination");
        let modified = fs::metadata(&dest)
            .expect("metadata")
            .modified()
            .expect("mtime");
        let catalog = Catalog::for_locale(Locale::En);
        let mut state = ExportDialogState::default();
        let mut script = ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(100),
                "Export line",
            ));
        assert_eq!(
            complete_export_to_path(
                &mut state,
                &script,
                None,
                &catalog,
                &mut ExportFilterRunners::default(),
                dest.clone()
            ),
            ExportDialogAction::None
        );
        assert!(state.pending_microdvd.is_some());

        #[cfg(windows)]
        autosave::write_atomic(&dest, b"version B")
            .expect("another app publishes while FPS dialog is open");
        #[cfg(not(windows))]
        fs::write(&dest, b"version B").expect("another writer while FPS dialog is open");
        fs::OpenOptions::new()
            .write(true)
            .open(&dest)
            .expect("open target")
            .set_modified(modified)
            .expect("same mtime");
        assert_eq!(
            confirm_pending_microdvd_export(&mut state, None, &catalog),
            ExportDialogAction::None
        );
        assert_eq!(fs::read(&dest).expect("new version survives"), b"version B");
        assert!(
            state
                .status_message
                .as_deref()
                .expect("localized conflict")
                .contains(
                    catalog
                        .get("export-destination-changed")
                        .expect("changed line")
                )
        );
    }

    #[test]
    fn microdvd_modal_tab_to_cancel_and_enter_cancels_instead_of_confirming() {
        use egui::{Key, Vec2};
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use i18n_catalog::Locale;
        use std::cell::RefCell;
        use std::rc::Rc;

        let script = ScriptFile::new_default();
        let cat = Catalog::for_locale(Locale::En);
        let mut st = ExportDialogState::default();
        let mut opts = ExportOptions {
            format: ExportFormat::MicroDvd,
            ..ExportOptions::default()
        };
        opts.framerate.enabled = false;
        let (transformed, summary) =
            try_build_exported_script_with_timecodes(&script, &opts, None).expect("build export");
        let fixture = tempfile::tempdir().expect("tempdir");
        let dest = fixture.path().join("out.sub");
        st.pending_microdvd = Some(PendingMicroDvdExport {
            expected_dest: capture_export_destination(&dest, None).expect("new MicroDVD path"),
            dest,
            transformed,
            summary,
            encoding_label: "UTF-8".to_owned(),
            fps_index: 1,
        });

        let shared = Rc::new(RefCell::new((st, Vec::<ExportDialogAction>::new())));
        let shared_ui = Rc::clone(&shared);
        let cat_c = cat.clone();
        let mut harness = Harness::builder()
            .with_size(Vec2::new(620.0, 440.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = shared_ui.borrow_mut();
                let (ref mut state, ref mut actions) = *g;
                let act = show_export_dialog(ui, state, &script, None, &cat_c);
                if act != ExportDialogAction::None {
                    actions.push(act);
                }
            });
        harness.run();

        let cancel_btn = harness
            .query_all_by_label(cat.get("btn-cancel").unwrap_or("Cancel"))
            .nth(1)
            .expect("enabled MicroDVD modal Cancel button");
        cancel_btn.focus();
        harness.run();
        harness.key_press(Key::Enter);
        harness.run();

        let g = shared.borrow();
        assert!(
            g.0.pending_microdvd.is_none(),
            "Enter on focused Cancel button must close MicroDVD FPS modal"
        );
        assert!(
            g.1.is_empty(),
            "Enter on focused Cancel must NOT confirm export; got {:?}",
            g.1
        );
    }

    #[test]
    fn w14_6b_ui_57_encode_ass_for_save_honors_bom_and_unmappable() {
        let (no_bom, u0) = encode_ass_for_save("Hello", "Unicode (UTF-8)", false);
        assert!(!u0);
        assert!(!no_bom.starts_with(&[0xEF, 0xBB, 0xBF]));

        let (with_bom, u1) = encode_ass_for_save("Hello", "UTF-8", true);
        assert!(!u1);
        assert!(with_bom.starts_with(&[0xEF, 0xBB, 0xBF]));

        let (u16_no_bom, u2) = encode_ass_for_save("Hi", "Unicode (UTF-16LE)", false);
        assert!(!u2);
        assert_eq!(u16_no_bom, b"H\0i\0");

        let (_lossy, u3) = encode_ass_for_save("Tiếng 日本語", "Windows-1252", false);
        assert!(u3);
    }

    #[test]
    fn clean_tags_preserves_extradata_prefix() {
        assert_eq!(clean_tags_text("{=1}Hello"), "{=1}Hello");
        assert_eq!(
            clean_tags_text("{=42}{\\b1}{\\i1}Hello{}"),
            "{=42}{\\b1\\i1}Hello"
        );
        assert_eq!(
            clean_tags_text("{=1=2=3}{note}{\\b1}{\\i1}Hi"),
            "{=1=2=3}{note}{\\b1\\i1}Hi"
        );
    }

    #[test]
    fn clean_tags_does_not_merge_comment_into_override() {
        assert_eq!(
            clean_tags_text("{ghi chú}{\\b1}Text"),
            "{ghi chú}{\\b1}Text"
        );
        assert_eq!(clean_tags_text("{\\b1}{note}Text"), "{\\b1}{note}Text");
        assert_eq!(
            clean_tags_text("{ghi chú}{note}Text"),
            "{ghi chú}{note}Text"
        );
        assert_eq!(
            clean_tags_text("{\\b1}{\\i1}{note}{\\fs40}{\\fnArial}Text"),
            "{\\b1\\i1}{note}{\\fs40\\fnArial}Text"
        );
    }

    #[test]
    fn clean_script_info_keeps_render_affecting_keys() {
        let script = ass_core::parse_ass(
            "[Script Info]\n\
             Title: Show\n\
             ScriptType: v4.00+\n\
             Collisions: Reverse\n\
             Language: vi\n\
             Timer: 100.0000\n\
             Kerning: yes\n\
             ScaledBorderAndShadow: yes\n\
             PlayResX: 1920\n\
             PlayResY: 1080\n\
             CustomJunkKey: remove-me\n\n\
             [Events]\n\
             Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line\n",
        )
        .value;

        let (exported, _summary) = build_exported_script(&script, &ExportOptions::default());
        let out_text = ass_core::serialize_ass(&exported);
        assert!(
            out_text.contains("Collisions: Reverse"),
            "must keep Collisions"
        );
        assert!(out_text.contains("Language: vi"), "must keep Language");
        assert!(out_text.contains("Timer: 100.0000"), "must keep Timer");
        assert!(out_text.contains("Kerning: yes"), "must keep Kerning");
        assert!(
            !out_text.contains("CustomJunkKey"),
            "must strip non-essential keys"
        );
    }

    fn auto_filter(
        id: &str,
        name: &str,
        description: &str,
        priority: i32,
        enabled: bool,
    ) -> ExportAutomationFilterEntry {
        ExportAutomationFilterEntry {
            id: id.to_owned(),
            name: name.to_owned(),
            description: description.to_owned(),
            priority,
            enabled,
        }
    }

    #[test]
    fn export_runners_invoke_custom_karaoke_template_and_priority_sorted_automation_filters() {
        let script = ass_core::parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n\
             [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Comment: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,template line,fx\n\
             Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\k50}Hel{\\k50}lo\n",
        )
        .value;

        let mut state = ExportDialogState {
            headless_no_rfd: true,
            ..ExportDialogState::default()
        };
        // Enable Karaoke template built-in filter.
        state.filters[0].enabled = true;
        // Register Automation 4 filters out of priority order (including one disabled filter).
        state.set_automation_filters(vec![
            auto_filter("filter.low", "Low Priority", "Runs last", 10, true),
            auto_filter("filter.high", "High Priority", "Runs first", 100, true),
            auto_filter(
                "filter.disabled",
                "Disabled Filter",
                "Should not run",
                500,
                false,
            ),
            auto_filter("filter.mid", "Mid Priority", "Runs second", 50, true),
        ]);
        let sorted_ids: Vec<&str> = state
            .automation_filters
            .iter()
            .map(|e| e.id.as_str())
            .collect();
        assert_eq!(
            sorted_ids,
            vec!["filter.disabled", "filter.high", "filter.mid", "filter.low"]
        );

        let fixture = tempfile::tempdir().expect("tempdir");
        let dest = fixture.path().join("hlouis_export_runners_test.ass");
        let cat = Catalog::for_locale(i18n_catalog::Locale::En);
        let mut karaoke_called = false;
        let mut auto_calls: Vec<String> = Vec::new();
        let mut run_karaoke = |s: &mut ScriptFile| -> Result<(), String> {
            karaoke_called = true;
            // Prove custom runner handles script directly instead of fallback heuristic.
            s.ensure_events_section_mut().push_event(AssEvent::dialogue(
                AssTime::from_cs(400),
                AssTime::from_cs(500),
                "CustomKaraokeLine",
            ));
            Ok(())
        };
        let mut run_auto = |id: &str, s: &mut ScriptFile| -> Result<(), String> {
            auto_calls.push(id.to_owned());
            s.ensure_events_section_mut().push_event(AssEvent::dialogue(
                AssTime::from_cs(600),
                AssTime::from_cs(700),
                format!("Auto:{id}"),
            ));
            Ok(())
        };

        let summary = state
            .execute_export_with_runners(
                &script,
                &dest,
                None,
                &cat,
                ExportFilterRunners {
                    run_karaoke_template: Some(&mut run_karaoke),
                    run_automation_filter: Some(&mut run_auto),
                },
            )
            .expect("execute export with runners");

        assert!(
            karaoke_called,
            "custom run_karaoke_template must be invoked"
        );
        assert_eq!(auto_calls, vec!["filter.high", "filter.mid", "filter.low"]);
        assert_eq!(summary.output_events, 6);
        let written = fs::read_to_string(&dest).expect("read exported file");
        assert!(written.contains("CustomKaraokeLine"));
        assert!(written.contains("Auto:filter.high"));
        assert!(!written.contains("Auto:filter.disabled"));

        // Verify fallback execute_export works without custom runners too.
        let dest_fb = fixture.path().join("hlouis_export_fallback_test.ass");
        state.filters[0].enabled = false;
        let fb_sum = state
            .execute_export(&script, &dest_fb, None, &cat)
            .expect("fallback execute_export");
        assert_eq!(fb_sum.output_events, 2);
    }

    #[test]
    fn export_dialog_lists_and_describes_automation_filters() {
        use egui::Vec2;
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use i18n_catalog::Locale;
        use std::cell::RefCell;
        use std::rc::Rc;

        let script = ScriptFile::new_default();
        let cat = Catalog::for_locale(Locale::En);
        let mut state = ExportDialogState {
            headless_no_rfd: true,
            ..ExportDialogState::default()
        };
        state.set_automation_filters(vec![
            ExportAutomationFilterEntry {
                id: "filter.low".to_owned(),
                name: "Low Priority".to_owned(),
                description: "Runs last".to_owned(),
                priority: 10,
                enabled: true,
            },
            ExportAutomationFilterEntry {
                id: "filter.high".to_owned(),
                name: "High Priority".to_owned(),
                description: "Runs first".to_owned(),
                priority: 100,
                enabled: false,
            },
        ]);
        state.selected_filter = 4; // First automation filter ("High Priority").
        let shared = Rc::new(RefCell::new(state));
        let shared_ui = Rc::clone(&shared);
        let cat_c = cat.clone();
        let script_c = script;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(620.0, 440.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = shared_ui.borrow_mut();
                let _ = show_export_dialog(ui, &mut g, &script_c, None, &cat_c);
            });
        harness.run();
        assert!(
            harness.query_by_label("High Priority").is_some(),
            "registered automation filter name must appear in Export filter list"
        );
        assert!(
            harness.query_by_label("Runs first").is_some(),
            "selected automation filter description must render in Export description box"
        );
    }

    #[test]
    fn export_fixes_inline_reset_tags_reorders_automation_before_clean_tags_preserves_bom_and_strictly_encodes()
     {
        // 1. H10B-10: fix_styles_in_place updates both ev.style and \rMissingStyle, ignoring \rnds.
        let mut style_script = ass_core::parse_ass(
            "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,GhostStyle,,0,0,0,,{\\rMissingInline\\rnds5\\t(0,100,\\rAlsoMissing)}Text\n",
        )
        .value;
        let fixed = fix_styles_in_place(&mut style_script);
        assert_eq!(fixed, 1);
        let ev = style_script.events().next().expect("ev");
        assert_eq!(ev.style(), "Default");
        assert_eq!(ev.text(), r"{\rDefault\rnds5\t(0,100,\rDefault)}Text");

        // 2. H10B-03: Strict encoding errors on unmappable chars and preserves UTF-8 BOM.
        assert!(
            try_encode_export_text(
                "Tiếng Việt 日本語",
                "Windows-1252 (Western European)",
                false
            )
            .is_err(),
            "unmappable characters in Windows-1252 must return Err instead of silent &#NNNN;"
        );
        let bom_bytes = try_encode_export_text("Hello", "Unicode (UTF-8)", true).expect("utf8 bom");
        assert!(bom_bytes.starts_with(&[0xEF, 0xBB, 0xBF]));

        let mut bom_script = style_script.clone();
        bom_script.has_bom = true;
        let serialized_bom =
            serialize_bytes_in_format(&bom_script, ExportFormat::Ass, 24.0, "Unicode (UTF-8)")
                .expect("bom ass");
        assert!(serialized_bom.starts_with(&[0xEF, 0xBB, 0xBF]));

        // 3. H10B-03: MicroDVD VFR export maps variable timecodes directly to VFR frame numbers.
        let vfr_tc = Timecodes::from_vfr_ms(vec![0, 40, 80, 180, 280]).expect("vfr");
        let vfr_script = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:00.08,0:00:00.28,Default,,0,0,0,,VFR Line\n",
        )
        .value;
        let mapped = apply_microdvd_vfr_timestamps(&vfr_script, &vfr_tc, 25.0);
        let mapped_ev = mapped.events().next().expect("ev");
        assert_eq!(mapped_ev.start().as_cs(), 8);
        // Frame 3 @ 25fps midpoint (`140ms` = 14 cs) rather than ambiguous boundary `12` (`120ms`).
        assert_eq!(mapped_ev.end().as_cs(), 14);
        let microdvd_out =
            serialize_in_format(&mapped, ExportFormat::MicroDvd, 25.0).expect("microdvd serialize");
        assert!(
            microdvd_out.contains("{2}{3}VFR Line"),
            "VFR [80ms, 280ms) must export inclusive frames {{2}}{{3}}, got: {microdvd_out}"
        );

        // 4. H10B-02: Reordering Automation filter before CleanTags runs Automation first!
        let mut exp = ExportDialogState {
            headless_no_rfd: true,
            ..ExportDialogState::default()
        };
        exp.filters[2].enabled = true; // CleanTags
        exp.set_automation_filters(vec![ExportAutomationFilterEntry {
            id: "auto.preclean".to_owned(),
            name: "Pre-Clean".to_owned(),
            description: "Inserts {} tag".to_owned(),
            priority: 10,
            enabled: true,
        }]);
        exp.selected_filter = 4; // auto filter
        assert!(exp.move_selected_filter(true)); // moves above FixStyles (pos 3)
        assert!(exp.move_selected_filter(true)); // moves above CleanTags (pos 2)
        let mut ran_before_clean = false;
        let fixture = tempfile::tempdir().expect("tempdir");
        let dir = fixture.path().join("hlouis_w17_export_order.ass");
        let mut auto_cb = |_id: &str, s: &mut ScriptFile| -> Result<(), String> {
            let ev_mut = s
                .events_section_mut()
                .expect("events")
                .events_mut()
                .next()
                .expect("ev");
            ev_mut.set_text(format!("{{}}{}", ev_mut.text()));
            ran_before_clean = true;
            Ok(())
        };
        exp.execute_export_with_runners(
            &style_script,
            &dir,
            None,
            &Catalog::for_locale(i18n_catalog::Locale::En),
            ExportFilterRunners {
                run_automation_filter: Some(&mut auto_cb),
                ..ExportFilterRunners::default()
            },
        )
        .expect("ordered export");
        assert!(ran_before_clean);
        let written = fs::read_to_string(&dir).expect("read exported");
        assert!(
            !written.contains("{}"),
            "CleanTags running AFTER reordered Automation filter must strip the injected {{}}"
        );
    }

    #[test]
    fn microdvd_vfr_export_preserves_ntsc_frames_without_centisecond_drift() {
        let ntsc_vfr_ms: Vec<i64> = vec![0, 42, 83, 125, 167, 209, 300, 400];
        let ntsc_tc = Timecodes::from_vfr_ms(ntsc_vfr_ms).expect("ntsc vfr");
        let ntsc_script = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:00.20,0:00:00.40,Default,,0,0,0,,NTSC VFR\n",
        )
        .value;
        let ntsc_fps = 24_000.0 / 1_001.0;
        let ntsc_mapped = apply_microdvd_vfr_timestamps(&ntsc_script, &ntsc_tc, ntsc_fps);
        let ntsc_sub = serialize_in_format(&ntsc_mapped, ExportFormat::MicroDvd, ntsc_fps)
            .expect("ntsc microdvd");
        assert!(
            ntsc_sub.contains("{5}{6}NTSC VFR"),
            "NTSC VFR [200ms, 400ms) must export exact frames {{5}}{{6}}, got: {ntsc_sub}"
        );
    }

    #[test]
    fn ass09_microdvd_vfr_end_timestamp_avoids_ambiguous_frame_boundary() {
        // Under ASS-09's exact-boundary fix (`ass_end_time_to_frame(120ms, 25fps) == 2`),
        // exporting frame 3 at `25.0` fps must place `end` strictly inside frame 3's midpoint
        // (`140ms` = 14 cs) instead of emitting the ambiguous `120ms` (`12` cs) boundary.
        let vfr_tc = Timecodes::from_vfr_ms(vec![0, 40, 80, 180, 280]).expect("vfr");
        let vfr_script = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:00.08,0:00:00.28,Default,,0,0,0,,VFR Line\n",
        )
        .value;
        let mapped = apply_microdvd_vfr_timestamps(&vfr_script, &vfr_tc, 25.0);
        let mapped_ev = mapped.events().next().expect("ev");
        assert_eq!(mapped_ev.start().as_cs(), 8);
        assert_eq!(
            mapped_ev.end().as_ms(),
            140,
            "VFR MicroDVD end frame 3 @ 25fps must sit at midpoint 140ms (14 cs), not ambiguous boundary 120ms"
        );
        let microdvd_out =
            serialize_in_format(&mapped, ExportFormat::MicroDvd, 25.0).expect("microdvd serialize");
        assert!(
            microdvd_out.contains("{2}{3}VFR Line"),
            "expected {{2}}{{3}}VFR Line, got: {microdvd_out}"
        );
    }

    #[test]
    fn file_new08_09_export_status_retranslates_and_webvtt_note_is_localized() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable;
        use std::cell::RefCell;
        use std::rc::Rc;

        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("localized_cue.vtt");
        let script = encoding_fixture("Vi\u{1ec7}t Nam", false);
        let cat_en = Catalog::for_locale(Locale::En);
        let cat_vi = Catalog::for_locale(Locale::Vi);

        let mut init_state = ExportDialogState {
            text_encoding: "Windows-1252".to_owned(),
            headless_no_rfd: true,
            ..ExportDialogState::default()
        };
        let act = complete_export_to_path(
            &mut init_state,
            &script,
            None,
            &cat_en,
            &mut ExportFilterRunners::default(),
            dest.clone(),
        );
        assert!(matches!(act, ExportDialogAction::Exported { lines: 1, .. }));
        let en_status = init_state.status_message.clone().expect("EN export status");
        assert!(
            en_status.contains("Exported") && en_status.contains("UTF-8"),
            "{en_status}"
        );

        let shared = Rc::new(RefCell::new((init_state, cat_en, ExportDialogAction::None)));
        let ui_shared = Rc::clone(&shared);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut fonts_set = false;
        let mut h = Harness::builder()
            .with_size(Vec2::new(620.0, 480.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !fonts_set {
                    ui.ctx().set_fonts(fonts.clone());
                    fonts_set = true;
                }
                let mut g = ui_shared.borrow_mut();
                let cat = g.1.clone();
                let a = show_export_dialog_with_runners(
                    ui,
                    &mut g.0,
                    &script,
                    None,
                    &cat,
                    ExportFilterRunners::default(),
                );
                if a != ExportDialogAction::None {
                    g.2 = a;
                }
            });
        h.run();

        // Switch EN -> VI: exported status and WebVTT UTF-8 note must retranslate cleanly.
        shared.borrow_mut().1 = cat_vi.clone();
        h.run();
        let vi_status = shared
            .borrow()
            .0
            .status_message
            .clone()
            .expect("VI export status");
        assert!(
            !vi_status.contains("Exported") && !vi_status.contains(" (WebVTT: UTF-8)"),
            "ExportDialogState.status_message leaked stale English or hardcoded WebVTT note in VI: {vi_status}"
        );
        assert!(vi_status.contains("UTF-8"), "{vi_status}");
        assert!(
            vi_status.contains(&dest.display().to_string()),
            "{vi_status}"
        );

        let cancel_lbl = cat_vi.get("btn-cancel").unwrap_or("Cancel").to_owned();
        h.get_by_label(&cancel_lbl).click();
        h.run();
        assert_eq!(shared.borrow().2, ExportDialogAction::Close);
        assert!(
            shared.borrow().0.status_message.is_none(),
            "closing Export left stale status: {:?}",
            shared.borrow().0.status_message
        );
    }

    #[test]
    fn file_new08_pick_export_path_expands_catchall_to_localized_multiformat_filters() {
        use std::sync::Mutex;

        #[derive(Default)]
        struct CaptureFiltersHook {
            seen_labels: Mutex<Vec<String>>,
        }

        impl crate::NativeFileDialogHook for CaptureFiltersHook {
            fn pick_files(&self, _: &str, _: &[(&str, &[&str])]) -> Vec<PathBuf> {
                Vec::new()
            }

            fn save_file(
                &self,
                _: &str,
                _: Option<&str>,
                filters: &[(&str, &[&str])],
            ) -> Option<PathBuf> {
                *self.seen_labels.lock().expect("seen_labels") = filters
                    .iter()
                    .map(|(label, _)| (*label).to_owned())
                    .collect();
                None
            }

            #[cfg(windows)]
            fn pick_export_destination(
                &self,
                _: &str,
                _: Option<&str>,
                filters: &[(&str, &[&str])],
            ) -> Result<Option<PathBuf>, String> {
                *self.seen_labels.lock().expect("seen_labels") = filters
                    .iter()
                    .map(|(label, _)| (*label).to_owned())
                    .collect();
                Ok(None)
            }
        }

        let hook = CaptureFiltersHook::default();
        let mut state = ExportDialogState::default();
        let script = ScriptFile::new_default();
        let cat_vi = Catalog::for_locale(Locale::Vi);
        let mut runners = ExportFilterRunners::default();
        let catchall = &[(
            "Tất cả định dạng được hỗ trợ",
            &[
                "ass",
                "stl",
                "encore.txt",
                "sub",
                "srt",
                "ssa",
                "ttxt",
                "txt",
                "vtt",
                "transtation.txt",
            ][..],
        )];
        let act = pick_export_path(
            &hook,
            &mut state,
            &script,
            None,
            &cat_vi,
            &mut runners,
            catchall,
        );
        assert_eq!(act, ExportDialogAction::None);
        let labels = hook.seen_labels.lock().expect("seen_labels");
        assert_eq!(labels.len(), ExportFormat::ALL.len() + 1);
        assert_eq!(labels[0], "Tất cả định dạng được hỗ trợ");
        assert!(labels.iter().any(|l| l.contains("Văn bản thuần (*.txt)")));
        assert!(labels.iter().any(|l| l.contains("SubRip (*.srt)")));
    }

    #[cfg(windows)]
    fn reseed_overwrite_prompt(
        picker: &PathOnlyPicker,
        state: &mut ExportDialogState,
        script: &ScriptFile,
        cat: &Catalog,
        runners: &mut ExportFilterRunners<'_>,
    ) {
        assert_eq!(
            pick_export_path(picker, state, script, None, cat, runners, &[]),
            ExportDialogAction::None
        );
        assert!(state.pending_overwrite.is_some());
    }

    #[cfg(windows)]
    struct OverwriteCase<'a> {
        picker: &'a PathOnlyPicker,
        script: &'a ScriptFile,
        cat: &'a Catalog,
        path: &'a Path,
        close_lbl: &'a str,
        cancel_lbl: &'a str,
    }

    #[cfg(windows)]
    fn assert_overwrite_cancel_paths(
        case: &OverwriteCase<'_>,
        shared: &std::rc::Rc<std::cell::RefCell<(ExportDialogState, Vec<ExportDialogAction>)>>,
        h: &mut egui_kittest::Harness<'_>,
        runners: &mut ExportFilterRunners<'_>,
    ) {
        use egui::Key;
        use egui_kittest::kittest::Queryable as _;

        // Stray Enter must NOT accidentally confirm destructive overwrite.
        h.key_press(Key::Enter);
        h.run();
        assert!(shared.borrow().0.pending_overwrite.is_some());
        assert_eq!(
            fs::read(case.path).expect("read after Enter"),
            b"keep original"
        );

        // Escape cancels overwrite cleanly.
        h.key_press(Key::Escape);
        h.run();
        assert!(shared.borrow().0.pending_overwrite.is_none());
        assert_eq!(
            fs::read(case.path).expect("read after Escape"),
            b"keep original"
        );

        // Re-seed overwrite prompt and test title-bar Close (`X`).
        reseed_overwrite_prompt(
            case.picker,
            &mut shared.borrow_mut().0,
            case.script,
            case.cat,
            runners,
        );
        h.run();
        h.get_by_label(case.close_lbl).click();
        h.run();
        assert!(shared.borrow().0.pending_overwrite.is_none());
        assert_eq!(
            fs::read(case.path).expect("read after Close X"),
            b"keep original"
        );

        // Re-seed and test footer Cancel button.
        reseed_overwrite_prompt(
            case.picker,
            &mut shared.borrow_mut().0,
            case.script,
            case.cat,
            runners,
        );
        h.run();
        let cancel_btn = h
            .query_all_by_label(case.cancel_lbl)
            .find(|node| !node.accesskit_node().is_disabled())
            .expect("enabled overwrite Cancel button");
        cancel_btn.click();
        h.run();
        assert!(shared.borrow().0.pending_overwrite.is_none());
        assert_eq!(
            fs::read(case.path).expect("read after Cancel"),
            b"keep original"
        );
    }

    #[cfg(windows)]
    fn assert_export_overwrite_locale_cycle(locale: Locale) {
        use egui::Vec2;
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use std::cell::RefCell;
        use std::rc::Rc;

        let dir = tempfile::tempdir().expect("overwrite modal fixture");
        let path = dir.path().join("existing.ass");
        fs::write(&path, b"keep original").expect("seed existing file");

        let picker = PathOnlyPicker(path.clone());
        let cat = Catalog::for_locale(locale);
        let mut script = ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(150),
                "overwrite test",
            ));

        let mut init_state = ExportDialogState {
            headless_no_rfd: true,
            ..ExportDialogState::default()
        };
        let mut runners = ExportFilterRunners::default();
        reseed_overwrite_prompt(&picker, &mut init_state, &script, &cat, &mut runners);

        let close_lbl = cat.get("btn-close").unwrap_or("Close").to_owned();
        let cancel_lbl = cat.get("btn-cancel").unwrap_or("Cancel").to_owned();
        let replace_lbl = cat
            .get("dlg-export-overwrite-replace")
            .unwrap_or("Replace")
            .to_owned();

        let shared = Rc::new(RefCell::new((init_state, Vec::<ExportDialogAction>::new())));
        let ui_shared = Rc::clone(&shared);
        let script_ui = script.clone();
        let cat_ui = cat.clone();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut fonts_set = false;
        let mut h = Harness::builder()
            .with_size(Vec2::new(620.0, 440.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !fonts_set {
                    ui.ctx().set_fonts(fonts.clone());
                    fonts_set = true;
                }
                let (st, acts) = &mut *ui_shared.borrow_mut();
                let act = show_export_dialog_with_runners(
                    ui,
                    st,
                    &script_ui,
                    None,
                    &cat_ui,
                    ExportFilterRunners::default(),
                );
                if act != ExportDialogAction::None {
                    acts.push(act);
                }
            });
        h.run();

        assert!(
            h.query_by_label_contains("existing.ass").is_some(),
            "{locale:?}: expected target path in prompt body"
        );
        assert!(
            h.query_by_label(&replace_lbl).is_some(),
            "{locale:?}: expected Replace footer button `{replace_lbl}`"
        );
        assert!(
            h.query_by_label(&close_lbl).is_some(),
            "{locale:?}: Obsidian submodal header close button `{close_lbl}` must be present"
        );

        let case = OverwriteCase {
            picker: &picker,
            script: &script,
            cat: &cat,
            path: &path,
            close_lbl: &close_lbl,
            cancel_lbl: &cancel_lbl,
        };
        assert_overwrite_cancel_paths(&case, &shared, &mut h, &mut runners);

        // Re-seed and test footer Replace button commits overwrite.
        reseed_overwrite_prompt(
            &picker,
            &mut shared.borrow_mut().0,
            &script,
            &cat,
            &mut runners,
        );
        h.run();
        h.get_by_label(&replace_lbl).click();
        h.run();
        assert!(shared.borrow().0.pending_overwrite.is_none());
        assert!(matches!(
            shared.borrow().1.last(),
            Some(ExportDialogAction::Exported { lines: 1, .. })
        ));
        assert!(
            fs::read_to_string(&path)
                .expect("read replaced file")
                .contains("overwrite test")
        );
    }

    #[cfg(windows)]
    #[test]
    fn export_overwrite_modal_uses_obsidian_submodal_and_blocks_stray_enter() {
        for locale in [Locale::En, Locale::Vi] {
            assert_export_overwrite_locale_cycle(locale);
        }
    }

    #[test]
    fn export_dialog_enter_on_open_does_not_double_activate_checkbox_and_export() {
        use egui::{Key, Vec2};
        use egui_kittest::Harness;
        use std::cell::RefCell;
        use std::rc::Rc;

        let script = ScriptFile::new_default();
        let cat = Catalog::for_locale(Locale::En);
        let init_state = ExportDialogState::default();
        assert!(!init_state.filters[0].enabled);

        let shared = Rc::new(RefCell::new((
            false,
            init_state,
            Vec::<ExportDialogAction>::new(),
        )));
        let ui_shared = Rc::clone(&shared);
        let script_ui = script;
        let cat_ui = cat;
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut fonts_set = false;
        let mut h = Harness::builder()
            .with_size(Vec2::new(620.0, 440.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !fonts_set {
                    ui.ctx().set_fonts(fonts.clone());
                    fonts_set = true;
                }
                let (open, st, acts) = &mut *ui_shared.borrow_mut();
                if !*open {
                    return;
                }
                let act = show_export_dialog_with_runners(
                    ui,
                    st,
                    &script_ui,
                    None,
                    &cat_ui,
                    ExportFilterRunners::default(),
                );
                if act != ExportDialogAction::None {
                    acts.push(act);
                }
            });
        // Advance cumulative_pass_nr > 1 before opening dialog (matches real app host).
        h.run();
        shared.borrow_mut().0 = true;
        h.run();

        // Pressing Enter immediately after opening (when Karaoke template checkbox holds focus)
        // must NEVER both enable Karaoke template AND trigger export in the same keypress.
        h.key_press(Key::Enter);
        h.run();
        let both_fired = shared.borrow().1.filters[0].enabled
            && shared
                .borrow()
                .2
                .contains(&ExportDialogAction::RequestSavePath);
        assert!(
            !both_fired,
            "Enter on dialog open double-activated both Karaoke template checkbox and Export: filters={:?}, actions={:?}",
            shared.borrow().1.filters,
            shared.borrow().2
        );
        assert!(
            !shared
                .borrow()
                .2
                .contains(&ExportDialogAction::RequestSavePath),
            "Enter while checkbox has focus must not launch Export simultaneously: {:?}",
            shared.borrow().2
        );

        // When no non-text control is focused, pressing Enter submits export cleanly.
        h.ctx.memory_mut(|m| {
            if let Some(id) = m.focused() {
                m.surrender_focus(id);
            }
        });
        shared.borrow_mut().2.clear();
        shared.borrow_mut().1.filters[0].enabled = false;
        h.run();
        h.key_press(Key::Enter);
        h.run();
        assert_eq!(
            shared.borrow().2.last(),
            Some(&ExportDialogAction::RequestSavePath)
        );
        assert!(!shared.borrow().1.filters[0].enabled);
    }

    fn status_shapes_have_color(
        shapes: &[egui::epaint::ClippedShape],
        needle: &str,
        expected: Color32,
    ) -> bool {
        fn visit(shape: &Shape, needle: &str, expected: Color32) -> bool {
            match shape {
                Shape::Text(ts) => {
                    ts.galley.text().contains(needle)
                        && (ts.override_text_color == Some(expected)
                            || ts
                                .galley
                                .job
                                .sections
                                .iter()
                                .any(|sec| sec.format.color == expected))
                }
                Shape::Vec(v) => v.iter().any(|s| visit(s, needle, expected)),
                _ => false,
            }
        }
        shapes.iter().any(|cs| visit(&cs.shape, needle, expected))
    }

    #[test]
    fn export_status_message_renders_errors_in_error_color_and_success_in_non_error_color() {
        let mut script = ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(150),
                "Line",
            ));
        let cat = Catalog::for_locale(Locale::En);
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("status_color.srt");

        let mut err_state = ExportDialogState {
            headless_no_rfd: true,
            ..ExportDialogState::default()
        };
        err_state.filters[1].enabled = true; // TransformFramerate
        err_state.options.framerate.enabled = true;
        err_state.options.framerate.mode = FramerateTransformMode::VfrToCfr; // fails when timecodes = None
        assert_eq!(
            complete_export_to_path(
                &mut err_state,
                &script,
                None,
                &cat,
                &mut ExportFilterRunners::default(),
                dest.clone(),
            ),
            ExportDialogAction::None
        );
        let err_msg = err_state.status_message.clone().expect("error status");

        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(640.0, 480.0),
            )),
            ..Default::default()
        };
        let mut out_err = ctx.run_ui(raw.clone(), |ui| {
            let _ = show_export_dialog_with_runners(
                ui,
                &mut err_state,
                &script,
                None,
                &cat,
                ExportFilterRunners::default(),
            );
        });
        out_err.textures_delta.clear();
        let err_fg = ctx.global_style().visuals.error_fg_color;
        let snippet = err_msg.chars().take(10).collect::<String>();
        assert!(
            status_shapes_have_color(&out_err.shapes, &snippet, err_fg),
            "expected inline export error `{err_msg}` to render in error_fg_color {err_fg:?}"
        );

        // Successful export status must NOT use error foreground color.
        let mut ok_state = ExportDialogState {
            headless_no_rfd: true,
            ..ExportDialogState::default()
        };
        assert!(matches!(
            complete_export_to_path(
                &mut ok_state,
                &script,
                None,
                &cat,
                &mut ExportFilterRunners::default(),
                dest,
            ),
            ExportDialogAction::Exported { lines: 1, .. }
        ));
        let mut out_ok = ctx.run_ui(raw, |ui| {
            let _ = show_export_dialog_with_runners(
                ui,
                &mut ok_state,
                &script,
                None,
                &cat,
                ExportFilterRunners::default(),
            );
        });
        out_ok.textures_delta.clear();
        assert!(
            !status_shapes_have_color(&out_ok.shapes, "Exported 1", err_fg),
            "success export status must not use error_fg_color"
        );
    }

    fn find_galley_width(shape: &Shape, needle: &str) -> Option<f32> {
        match shape {
            Shape::Text(ts) if ts.galley.text() == needle => Some(ts.galley.size().x),
            Shape::Vec(v) => v.iter().find_map(|s| find_galley_width(s, needle)),
            _ => None,
        }
    }

    #[test]
    fn w23_live_qa_d05_d23_export_write_error_never_duplicates_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cat_vi = Catalog::for_locale(Locale::Vi);
        let ro_dest = dir.path().join("readonly_export.ass");
        std::fs::write(&ro_dest, b"existing").expect("seed");
        let mut perms = std::fs::metadata(&ro_dest).expect("meta").permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&ro_dest, perms).expect("set readonly");
        let script = encoding_fixture("Line", false);
        let mut ro_state = ExportDialogState {
            headless_no_rfd: true,
            ..ExportDialogState::default()
        };
        let act = complete_export_to_path(
            &mut ro_state,
            &script,
            None,
            &cat_vi,
            &mut ExportFilterRunners::default(),
            ro_dest.clone(),
        );
        #[allow(clippy::permissions_set_readonly_false)]
        if let Ok(meta) = std::fs::metadata(&ro_dest) {
            let mut restore_perms = meta.permissions();
            restore_perms.set_readonly(false);
            let _ = std::fs::set_permissions(&ro_dest, restore_perms);
        }
        assert_eq!(act, ExportDialogAction::None);
        assert!(
            ro_state.status_is_error(),
            "write failure must set status_is_error"
        );
        let ro_msg = ro_state.status_message.as_deref().expect("error msg");
        let dest_str = ro_dest.display().to_string();
        assert_eq!(
            ro_msg.matches(&dest_str).count(),
            1,
            "export write failure must mention path exactly ONCE, got: {ro_msg}"
        );
    }

    #[test]
    fn w23_live_qa_d03_export_stl_limit_exceeded_localizes_in_vi() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cat_vi = Catalog::for_locale(Locale::Vi);
        let mut huge_script = ScriptFile::new_default();
        {
            let events = huge_script.ensure_events_section_mut();
            for i in 0..65_536_u32 {
                events.push_event(AssEvent::dialogue(
                    AssTime::from_cs(i * 10),
                    AssTime::from_cs(i * 10 + 5),
                    "Cue",
                ));
            }
        }
        let stl_dest = dir.path().join("too_many.stl");
        let mut stl_state = ExportDialogState {
            headless_no_rfd: true,
            ..ExportDialogState::default()
        };
        let stl_act = complete_export_to_path(
            &mut stl_state,
            &huge_script,
            None,
            &cat_vi,
            &mut ExportFilterRunners::default(),
            stl_dest,
        );
        assert_eq!(stl_act, ExportDialogAction::None);
        assert!(stl_state.status_is_error());
        let stl_msg = stl_state.status_message.as_deref().expect("stl err msg");
        assert!(
            !stl_msg.contains("subtitle format limit exceeded")
                && !stl_msg.contains("supports at most"),
            "VI STL limit error leaked raw English: {stl_msg}"
        );
    }

    #[test]
    fn w23_live_qa_vi_filter_button_padding_keeps_bo_chon_tat_ca_unclipped() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable;
        use std::cell::RefCell;
        use std::rc::Rc;

        let cat_vi = Catalog::for_locale(Locale::Vi);
        let script = encoding_fixture("Line", false);
        let ui_state = Rc::new(RefCell::new(ExportDialogState {
            headless_no_rfd: true,
            ..ExportDialogState::default()
        }));
        let ui_ref = Rc::clone(&ui_state);
        let cat_c = cat_vi.clone();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut fonts_set = false;
        let select_none_lbl = cat_vi
            .get("dlg-export-select-none")
            .unwrap_or("Bỏ chọn tất cả")
            .to_owned();
        let script_ui = script.clone();
        let mut h = Harness::builder()
            .with_size(Vec2::new(640.0, 480.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !fonts_set {
                    ui.ctx().set_fonts(fonts.clone());
                    fonts_set = true;
                }
                let mut g = ui_ref.borrow_mut();
                let _ = show_export_dialog_with_runners(
                    ui,
                    &mut g,
                    &script_ui,
                    None,
                    &cat_c,
                    ExportFilterRunners::default(),
                );
            });
        h.run();
        let btn_rect = h.get_by_label(&select_none_lbl).rect();

        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let mut probe_state = ExportDialogState {
            headless_no_rfd: true,
            ..ExportDialogState::default()
        };
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(640.0, 480.0),
                )),
                ..Default::default()
            },
            |ui| {
                let _ = show_export_dialog_with_runners(
                    ui,
                    &mut probe_state,
                    &script,
                    None,
                    &cat_vi,
                    ExportFilterRunners::default(),
                );
            },
        );
        let text_w = out
            .shapes
            .iter()
            .find_map(|cs| find_galley_width(&cs.shape, &select_none_lbl))
            .expect("galley for Bỏ chọn tất cả");
        out.textures_delta.clear();
        assert!(
            btn_rect.width() >= text_w + 12.0,
            "VI `{select_none_lbl}` button ({:.1}px) too cramped for text ({text_w:.1}px)",
            btn_rect.width()
        );
    }
}
