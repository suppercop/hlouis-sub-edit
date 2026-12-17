//! "Open subtitles from video" Matroska track picker model, multi-track importer, and
//! Aegisub-compatible SRT/`WebVTT` → ASS tag converter.
//!
//! Mirrors Aegisub 3.5.1:
//! - `src/dialog_selected_choices.cpp` / `src/mkv_wrap.cpp` (track selection & import)
//! - `src/subtitle_format_srt.cpp` (`SRTSubtitleFormat::ConvertTags`: `<i>`, `<b>`, `<u>`, `<s>`,
//!   `<font color/face/size>`, legacy `{i}`/`{b}`/`{u}`/`{s}`, HTML entities, line breaks → `\N`)
//!
//! Never fails silently on 0-event tracks or image-based subtitles (PGS/VobSub/DVBSub); always
//! surfaces an explicit [`ImportError`] or row-level [`TrackPickerRow::unselectable_reason`].

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use ass_core::{AssEvent, AssTime, ScriptFile, Section};
use mkv_subs::{CompressionAlgo, ExtractedTrack, MkvError, SubtitleCodec, TrackInfo, TrackType};
use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{Read, Seek};
use std::sync::atomic::AtomicBool;
use thiserror::Error;

/// Explicit, never-silent errors returned by `mkv-import`.
#[derive(Debug, Error)]
pub enum ImportError {
    #[error("no subtitle tracks were selected for import")]
    NoTracksSelected,
    #[error(
        "track {track} uses image-based subtitle codec `{codec}` which cannot be imported as text"
    )]
    UnsupportedImageTrack { track: u64, codec: String },
    #[error("track {track} uses unsupported subtitle codec `{codec}` which cannot be imported")]
    UnsupportedTrack { track: u64, codec: String },
    #[error("track {track} contains 0 subtitle events ({reason})")]
    ZeroEventsTrack { track: u64, reason: String },
    #[error(
        "Tracks {first} and {second} have different ASS resolutions ({key}). Import one at a time and resample to a common grid before combining them."
    )]
    IncompatibleAssGrid {
        first: u64,
        second: u64,
        key: &'static str,
    },
    #[error("Matroska reader error: {0}")]
    Mkv(#[from] MkvError),
}

/// How multiple selected tracks should be imported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MultiTrackMode {
    /// Merge all selected tracks into a single [`ScriptFile`] with distinct styles per track.
    MergeSeparateStyles,
    /// Produce one independent [`ScriptFile`] per selected track.
    SeparateScripts,
}

/// Output of importing one or more Matroska subtitle tracks.
#[derive(Debug, Clone)]
pub enum ImportOutput {
    Merged(ScriptFile),
    Separate(Vec<(TrackInfo, ScriptFile)>),
}

/// One row in the "Open subtitles from video" track picker dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct TrackPickerRow {
    pub display_index: usize,
    pub track_number: u64,
    pub codec_id: Cow<'static, str>,
    pub codec: SubtitleCodec,
    pub language: Cow<'static, str>,
    pub name: String,
    pub is_default: bool,
    pub is_forced: bool,
    pub event_count: Option<usize>,
    pub preview_lines: Vec<String>,
    pub selectable: bool,
    pub unselectable_reason: Option<String>,
    pub selected: bool,
}

/// State model for the "Open subtitles from video" Matroska subtitle track picker.
#[derive(Debug, Default, Clone)]
pub struct TrackPickerModel {
    rows: Vec<TrackPickerRow>,
    preview_warnings: Option<Box<[Vec<String>]>>,
}

#[cold]
#[inline(never)]
fn build_unselectable_codec(other: &SubtitleCodec) -> (SubtitleCodec, bool, Option<String>) {
    (other.clone(), false, unselectable_reason_for(other))
}

#[inline]
fn intern_codec_id(s: &str) -> Cow<'static, str> {
    match s {
        "S_TEXT/UTF8" => Cow::Borrowed("S_TEXT/UTF8"),
        "S_TEXT/ASS" => Cow::Borrowed("S_TEXT/ASS"),
        "S_TEXT/SSA" => Cow::Borrowed("S_TEXT/SSA"),
        "S_TEXT/WEBVTT" => Cow::Borrowed("S_TEXT/WEBVTT"),
        "S_HDMV/PGS" => Cow::Borrowed("S_HDMV/PGS"),
        "S_VOBSUB" => Cow::Borrowed("S_VOBSUB"),
        "S_DVBSUB" => Cow::Borrowed("S_DVBSUB"),
        "S_TEXT/USF" => Cow::Borrowed("S_TEXT/USF"),
        other => Cow::Owned(other.to_owned()),
    }
}

#[inline]
fn intern_language(s: &str) -> Cow<'static, str> {
    match s {
        "eng" => Cow::Borrowed("eng"),
        "vie" => Cow::Borrowed("vie"),
        "jpn" => Cow::Borrowed("jpn"),
        "und" => Cow::Borrowed("und"),
        "chi" => Cow::Borrowed("chi"),
        "zho" => Cow::Borrowed("zho"),
        "kor" => Cow::Borrowed("kor"),
        "fra" => Cow::Borrowed("fra"),
        "fre" => Cow::Borrowed("fre"),
        "deu" => Cow::Borrowed("deu"),
        "ger" => Cow::Borrowed("ger"),
        "spa" => Cow::Borrowed("spa"),
        "rus" => Cow::Borrowed("rus"),
        "ita" => Cow::Borrowed("ita"),
        "por" => Cow::Borrowed("por"),
        "ara" => Cow::Borrowed("ara"),
        "tha" => Cow::Borrowed("tha"),
        "ind" => Cow::Borrowed("ind"),
        "msa" => Cow::Borrowed("msa"),
        other => Cow::Owned(other.to_owned()),
    }
}

#[cold]
#[inline(never)]
fn unselectable_reason_for_encoding(track: &TrackInfo) -> Option<String> {
    for enc in &track.encodings {
        match enc.algo {
            CompressionAlgo::Encrypted => {
                return Some("Encrypted Matroska track cannot be imported".to_owned());
            }
            CompressionAlgo::Unsupported(algo) => {
                return Some(format!(
                    "Unsupported track content encoding ({algo}) cannot be imported"
                ));
            }
            CompressionAlgo::Zlib | CompressionAlgo::HeaderStripping(_) => {}
        }
    }
    None
}

#[inline]
fn build_picker_row(row_idx: usize, t: &TrackInfo, selected: bool) -> TrackPickerRow {
    let (codec, selectable, unselectable_reason) = match &t.subtitle_codec {
        SubtitleCodec::Ass | SubtitleCodec::Ssa | SubtitleCodec::Srt | SubtitleCodec::WebVtt => {
            if let Some(reason) = unselectable_reason_for_encoding(t) {
                (t.subtitle_codec.clone(), false, Some(reason))
            } else {
                (t.subtitle_codec.clone(), true, None)
            }
        }
        other => build_unselectable_codec(other),
    };
    let language = match t.language_bcp47.as_deref().or(t.language.as_deref()) {
        Some(s) => intern_language(s),
        None => Cow::Borrowed("eng"),
    };
    let name = t.name.as_deref().map_or_else(String::new, str::to_owned);
    TrackPickerRow {
        display_index: row_idx + 1,
        track_number: t.number,
        codec_id: intern_codec_id(&t.codec_id),
        codec,
        language,
        name,
        is_default: t.is_default,
        is_forced: t.is_forced,
        event_count: None,
        preview_lines: Vec::new(),
        selectable,
        unselectable_reason,
        selected,
    }
}

impl TrackPickerModel {
    /// Builds a picker model from Matroska [`TrackInfo`] metadata (no 32-track cap).
    ///
    /// Filters to `TrackType::Subtitle`, marks image-based tracks (`S_HDMV/PGS`, `S_VOBSUB`, etc.)
    /// as unselectable with a clear reason, and pre-selects the first default selectable track (or
    /// the first selectable track if none is marked default).
    #[must_use]
    pub fn from_tracks(tracks: &[TrackInfo]) -> Self {
        if tracks.is_empty() {
            return Self::default();
        }
        let mut rows = Vec::with_capacity(tracks.len());
        let mut first_default = usize::MAX;
        let mut first_selectable = usize::MAX;

        for t in tracks {
            if t.track_type != TrackType::Subtitle {
                continue;
            }
            let row_idx = rows.len();
            let row = build_picker_row(row_idx, t, false);
            if row.selectable {
                if first_selectable == usize::MAX {
                    first_selectable = row_idx;
                }
                if t.is_default && first_default == usize::MAX {
                    first_default = row_idx;
                }
            }
            rows.push(row);
        }

        let selected_idx = if first_default == usize::MAX {
            first_selectable
        } else {
            first_default
        };
        if let Some(row) = rows.get_mut(selected_idx) {
            row.selected = true;
        }

        Self {
            rows,
            preview_warnings: None,
        }
    }

    /// Builds a picker model by taking ownership of `tracks` (avoiding per-track string clones).
    #[must_use]
    pub fn from_tracks_owned(tracks: Vec<TrackInfo>) -> Self {
        let mut rows = Vec::with_capacity(tracks.len());
        let mut first_default_idx: Option<usize> = None;
        let mut first_selectable_idx: Option<usize> = None;

        for t in tracks {
            if t.track_type != TrackType::Subtitle {
                continue;
            }
            let encoding_reason = unselectable_reason_for_encoding(&t);
            let selectable = t.subtitle_codec.is_supported_text() && encoding_reason.is_none();
            let unselectable_reason = if selectable {
                None
            } else {
                unselectable_reason_for(&t.subtitle_codec).or(encoding_reason)
            };

            let row_idx = rows.len();
            if selectable {
                if first_selectable_idx.is_none() {
                    first_selectable_idx = Some(row_idx);
                }
                if t.is_default && first_default_idx.is_none() {
                    first_default_idx = Some(row_idx);
                }
            }

            let language = match t.language_bcp47.or(t.language) {
                Some(s) => Cow::Owned(s),
                None => Cow::Borrowed("eng"),
            };

            rows.push(TrackPickerRow {
                display_index: row_idx + 1,
                track_number: t.number,
                codec_id: Cow::Owned(t.codec_id),
                codec: t.subtitle_codec,
                language,
                name: t.name.unwrap_or_default(),
                is_default: t.is_default,
                is_forced: t.is_forced,
                event_count: None,
                preview_lines: Vec::new(),
                selectable,
                unselectable_reason,
                selected: false,
            });
        }

        if let Some(idx) = first_default_idx.or(first_selectable_idx) {
            rows[idx].selected = true;
        }
        Self {
            rows,
            preview_warnings: None,
        }
    }

    /// All subtitle rows in container order.
    #[inline]
    #[must_use]
    pub fn rows(&self) -> &[TrackPickerRow] {
        &self.rows
    }

    /// Mutable access to subtitle rows (for populating previews/counts).
    #[inline]
    pub fn rows_mut(&mut self) -> &mut [TrackPickerRow] {
        &mut self.rows
    }

    /// Warnings captured during the last [`Self::load_preview`] call for `track_number`.
    #[must_use]
    pub fn preview_warnings(&self, track_number: u64) -> &[String] {
        let Some(warnings) = self.preview_warnings.as_deref() else {
            return &[];
        };
        self.rows
            .iter()
            .position(|r| r.track_number == track_number)
            .and_then(|pos| warnings.get(pos))
            .map_or(&[], Vec::as_slice)
    }

    /// Returns `true` if `track_number` is currently selected (0 allocations).
    #[inline]
    #[must_use]
    pub fn is_selected(&self, track_number: u64) -> bool {
        self.rows
            .iter()
            .find(|r| r.track_number == track_number)
            .is_some_and(|r| r.selected)
    }

    /// Toggles selection of a selectable track (0 allocations). Returns `false` if unselectable.
    pub fn toggle_select(&mut self, track_number: u64) -> bool {
        if let Some(row) = self
            .rows
            .iter_mut()
            .find(|r| r.track_number == track_number)
        {
            if !row.selectable {
                return false;
            }
            row.selected = !row.selected;
            return true;
        }
        false
    }

    /// Writes currently selected track numbers into `out` (0 allocations).
    pub fn selected_track_numbers_into(&self, out: &mut Vec<u64>) {
        out.clear();
        for row in &self.rows {
            if row.selected && row.selectable {
                out.push(row.track_number);
            }
        }
    }

    /// Returns the currently selected track numbers.
    #[must_use]
    pub fn selected_track_numbers(&self) -> Vec<u64> {
        let mut out = Vec::new();
        self.selected_track_numbers_into(&mut out);
        out
    }

    /// Populates `preview_lines` (first `max_lines` events, with SRT/`WebVTT`->ASS tag conversion
    /// applied consistently with [`import_tracks`]), stores any extraction warnings in
    /// [`Self::preview_warnings`], and updates `event_count` if the track has fewer events than
    /// `max_lines`.
    ///
    /// # Errors
    /// Returns [`ImportError::UnsupportedImageTrack`], [`ImportError::UnsupportedTrack`],
    /// [`ImportError::ZeroEventsTrack`], or [`ImportError::Mkv`].
    pub fn load_preview<R: Read + Seek>(
        &mut self,
        reader: R,
        track_number: u64,
        max_lines: usize,
    ) -> Result<&[String], ImportError> {
        self.load_preview_cancellable(reader, track_number, max_lines, None)
    }

    /// Cancellable variant of [`Self::load_preview`] forwarding `cancel` into [`mkv_subs::preview_track`].
    ///
    /// # Errors
    /// Returns [`ImportError`] if cancelled (`MkvError::Cancelled`), unsupported, or MKV reading fails.
    pub fn load_preview_cancellable<R: Read + Seek>(
        &mut self,
        reader: R,
        track_number: u64,
        max_lines: usize,
        cancel: Option<&AtomicBool>,
    ) -> Result<&[String], ImportError> {
        let pos = self
            .rows
            .iter()
            .position(|r| r.track_number == track_number)
            .ok_or(ImportError::Mkv(MkvError::TrackNotFound(track_number)))?;
        if !self.rows[pos].selectable {
            return Err(match &self.rows[pos].codec {
                SubtitleCodec::UnsupportedImage(_) => ImportError::UnsupportedImageTrack {
                    track: track_number,
                    codec: self.rows[pos].codec_id.clone().into_owned(),
                },
                _ => ImportError::UnsupportedTrack {
                    track: track_number,
                    codec: self.rows[pos].codec_id.clone().into_owned(),
                },
            });
        }
        let extracted = mkv_subs::preview_track(reader, track_number, max_lines.max(1), cancel)
            .map_err(map_mkv_error)?;
        let is_text_sub = matches!(
            extracted.track.subtitle_codec,
            SubtitleCodec::Srt | SubtitleCodec::WebVtt
        );
        let strip_webvtt = extracted.track.subtitle_codec == SubtitleCodec::WebVtt;

        let mut lines = Vec::with_capacity(extracted.event_count.min(max_lines));
        let mut buf = String::with_capacity(128);
        for ev in extracted.script.events().take(max_lines) {
            if is_text_sub {
                if strip_webvtt {
                    srt_text_to_ass_into_opts::<true, true>(ev.text(), &mut buf);
                } else {
                    srt_text_to_ass_into_opts::<false, true>(ev.text(), &mut buf);
                }
                lines.push(buf.clone());
            } else {
                lines.push(ev.text().to_owned());
            }
        }
        self.rows[pos].preview_lines = lines;
        if !extracted.warnings.is_empty() {
            let row_count = self.rows.len();
            let warnings = self
                .preview_warnings
                .get_or_insert_with(|| vec![Vec::new(); row_count].into_boxed_slice());
            if pos < warnings.len() {
                warnings[pos] = extracted.warnings;
            }
        } else if let Some(warnings) = self.preview_warnings.as_deref_mut()
            && pos < warnings.len()
        {
            warnings[pos].clear();
        }
        if extracted.event_count < max_lines {
            self.rows[pos].event_count = Some(extracted.event_count);
        }
        Ok(&self.rows[pos].preview_lines)
    }
}

#[cold]
fn unselectable_reason_for(codec: &SubtitleCodec) -> Option<String> {
    match codec {
        SubtitleCodec::UnsupportedImage(c) => {
            const PREFIX: &str = "Image subtitles (";
            const SUFFIX: &str = ") require OCR and cannot be imported directly as text";
            let mut s = String::with_capacity(PREFIX.len() + c.len() + SUFFIX.len());
            s.push_str(PREFIX);
            s.push_str(c);
            s.push_str(SUFFIX);
            Some(s)
        }
        SubtitleCodec::Other(c) => {
            const PREFIX: &str = "Unsupported subtitle codec (";
            let mut s = String::with_capacity(PREFIX.len() + c.len() + 1);
            s.push_str(PREFIX);
            s.push_str(c);
            s.push(')');
            Some(s)
        }
        _ => None,
    }
}

fn map_mkv_error(err: MkvError) -> ImportError {
    match err {
        MkvError::UnsupportedCodec { track, codec } => match SubtitleCodec::from_codec_id(&codec) {
            SubtitleCodec::UnsupportedImage(_) => {
                ImportError::UnsupportedImageTrack { track, codec }
            }
            _ => ImportError::UnsupportedTrack { track, codec },
        },
        MkvError::EmptyTrack { track, reason } => ImportError::ZeroEventsTrack { track, reason },
        other => ImportError::Mkv(other),
    }
}

/// Lists all Matroska tracks while checking `cancel` cooperatively during EBML scanning.
///
/// # Errors
/// Returns [`ImportError::Mkv`] if cancelled or Matroska metadata is malformed.
pub fn list_tracks_cancellable<R: Read + Seek>(
    reader: R,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<TrackInfo>, ImportError> {
    mkv_subs::list_tracks_cancellable(reader, cancel).map_err(ImportError::Mkv)
}

/// Imports one or more selected tracks from `reader` in a single pass via `mkv-subs`, returning
/// both the [`ImportOutput`] and any non-fatal warnings collected from [`ExtractedTrack::warnings`].
///
/// # Errors
/// Returns [`ImportError`] if no tracks are selected, a track uses an unsupported codec, or a
/// track yields 0 events or a merge has incompatible ASS dimensions.
pub fn import_tracks_with_warnings<R: Read + Seek>(
    reader: R,
    track_numbers: &[u64],
    mode: MultiTrackMode,
) -> Result<(ImportOutput, Vec<String>), ImportError> {
    import_tracks_with_warnings_cancellable(reader, track_numbers, mode, None, |_, _| {})
}

/// Cancellable variant of [`import_tracks_with_warnings`] forwarding `cancel` and `on_progress`
/// directly into [`mkv_subs::extract_tracks_with_text_transform`].
///
/// # Errors
/// Returns [`ImportError`] on cancellation, no tracks selected, unsupported codec,
/// 0-event tracks or incompatible ASS dimensions in a merge.
pub fn import_tracks_with_warnings_cancellable<R: Read + Seek>(
    reader: R,
    track_numbers: &[u64],
    mode: MultiTrackMode,
    cancel: Option<&AtomicBool>,
    on_progress: impl FnMut(u64, u64),
) -> Result<(ImportOutput, Vec<String>), ImportError> {
    if track_numbers.is_empty() {
        return Err(ImportError::NoTracksSelected);
    }
    let mut map = mkv_subs::extract_tracks_with_text_transform(
        reader,
        track_numbers,
        cancel,
        on_progress,
        |raw, codec, out| {
            if *codec == SubtitleCodec::WebVtt {
                srt_text_to_ass_append_opts::<true, true>(raw, out);
            } else {
                srt_text_to_ass_append_opts::<false, true>(raw, out);
            }
        },
    )
    .map_err(map_mkv_error)?;

    let mut ordered: Vec<ExtractedTrack> = Vec::with_capacity(track_numbers.len());
    let mut warnings = Vec::new();
    let mut seen_tracks = Vec::with_capacity(track_numbers.len());
    for &num in track_numbers {
        if seen_tracks.contains(&num) {
            continue;
        }
        seen_tracks.push(num);
        let Some(mut ext) = map.remove(&num) else {
            return Err(ImportError::ZeroEventsTrack {
                track: num,
                reason: "track was not present in extracted output".to_owned(),
            });
        };
        if matches!(
            ext.track.subtitle_codec,
            SubtitleCodec::Srt | SubtitleCodec::WebVtt
        ) {
            normalize_mkv_text_script_info(&mut ext.script);
        }
        for w in ext.warnings.drain(..) {
            warnings.push(format!("Track {num}: {w}"));
        }
        ordered.push(ext);
    }

    let output = match mode {
        MultiTrackMode::SeparateScripts => {
            ImportOutput::Separate(ordered.into_iter().map(|e| (e.track, e.script)).collect())
        }
        MultiTrackMode::MergeSeparateStyles => ImportOutput::Merged(merge_extracted(ordered)?),
    };
    Ok((output, warnings))
}

/// Imports one or more selected tracks from `reader` in a single pass via `mkv-subs`.
///
/// Converts SRT/`WebVTT` HTML-style tags into ASS override tags and fails explicitly on empty or
/// image-based tracks.
///
/// # Errors
/// Returns [`ImportError`] if no tracks are selected, a track is an unsupported codec, or a track
/// yields 0 events or a merge has incompatible ASS dimensions.
pub fn import_tracks<R: Read + Seek>(
    reader: R,
    track_numbers: &[u64],
    mode: MultiTrackMode,
) -> Result<ImportOutput, ImportError> {
    let (output, _warnings) = import_tracks_with_warnings(reader, track_numbers, mode)?;
    Ok(output)
}

fn normalize_mkv_text_script_info(script: &mut ScriptFile) {
    let info = script.ensure_script_info_mut();
    info.entries.retain(|e| {
        !matches!(
            e,
            ass_core::KeyValueEntry::KeyValue { key, .. }
                if key.eq_ignore_ascii_case("PlayResX") || key.eq_ignore_ascii_case("PlayResY")
        )
    });
    info.set("WrapStyle", "0");
    info.set("ScaledBorderAndShadow", "yes");
}

const ASS_GRID_KEYS: [&str; 4] = ["PlayResX", "PlayResY", "LayoutResX", "LayoutResY"];

fn same_dimension(first: Option<&str>, second: Option<&str>) -> bool {
    let first = first.map(str::trim);
    let second = second.map(str::trim);
    if first == second {
        return true;
    }
    // Numeric spellings such as 0720 and 720 describe the same grid.
    let parse = |value: Option<&str>| value?.parse::<u32>().ok();
    matches!((parse(first), parse(second)), (Some(a), Some(b)) if a > 0 && a == b)
}

// A single ASS document has one coordinate grid. Matching aspect ratios (or a
// lack of position tags) are insufficient: styles, margins and font sizes also
// use it. Never invent a missing LayoutRes from the target video or PlayRes.
fn prepare_merge_grid(
    tracks: &[ExtractedTrack],
    merged: &mut ScriptFile,
) -> Result<(), ImportError> {
    let mut authored = tracks.iter().filter(|entry| {
        matches!(
            entry.track.subtitle_codec,
            SubtitleCodec::Ass | SubtitleCodec::Ssa
        )
    });
    let Some(reference) = authored.next() else {
        return Ok(());
    };
    let base = reference.script.script_info();
    for other in authored {
        let info = other.script.script_info();
        for key in ASS_GRID_KEYS {
            if !same_dimension(base.and_then(|s| s.get(key)), info.and_then(|s| s.get(key))) {
                return Err(ImportError::IncompatibleAssGrid {
                    first: reference.track.number,
                    second: other.track.number,
                    key,
                });
            }
        }
    }

    // SRT/WebVTT do not author these coordinates. If a plain-text track
    // comes first, keep its metadata and event order, not its empty grid.
    if tracks
        .first()
        .is_some_and(|first| first.track.number != reference.track.number)
        && let Some(base) = base
    {
        let info = merged.ensure_script_info_mut();
        for key in ASS_GRID_KEYS {
            if let Some(value) = base.get(key) {
                info.set(key, value);
            }
        }
    }
    Ok(())
}

fn merge_extracted(mut tracks: Vec<ExtractedTrack>) -> Result<ScriptFile, ImportError> {
    if tracks.len() == 1
        && let Some(first) = tracks.pop()
    {
        return Ok(first.script);
    }
    let mut merged = ScriptFile::new_default();
    // Preserve `[Script Info]` from the first track instead of wiping resolution/color-matrix
    // metadata on multi-track merge.
    if let Some(first) = tracks.first()
        && let Some(info) = first.script.script_info()
    {
        *merged.ensure_script_info_mut() = info.clone();
    }
    prepare_merge_grid(&tracks, &mut merged)?;

    let total_events: usize = tracks
        .iter()
        .map(|ext| {
            ext.script
                .events_section()
                .map_or(0, ass_core::EventsSection::event_count)
        })
        .sum();
    merged
        .ensure_events_section_mut()
        .reserve_entries(total_events);

    let mut style_idx = 0usize;
    if !tracks.is_empty() {
        merged.ensure_styles_section_mut().entries.clear();
    }
    let mut style_key_buf = String::new();
    let mut r_tag_buf = String::new();

    for ext in tracks {
        let track_num = ext.track.number;
        let lang = ext.track.display_language().unwrap_or("eng");
        let default_style_name = format!("Track{track_num}_{lang}");

        // Preserve `[Fonts]` and `[Graphics]` from every merged track.
        for sec in &ext.script.sections {
            if matches!(sec, Section::Fonts(_) | Section::Graphics(_)) {
                merged.sections.push(sec.clone());
            }
        }

        // Preserve all styles from each track, renaming with a unique per-track prefix.
        let mut style_rename_map: HashMap<String, String> = HashMap::new();
        let mut first_renamed: Option<String> = None;
        for st in ext.script.styles() {
            let orig_name = st.name().to_owned();
            let new_name = format!("Track{track_num}_{orig_name}");
            let mut cloned_st = st.clone();
            cloned_st.set_name(new_name.clone());
            merged
                .ensure_styles_section_mut()
                .insert_style(style_idx, cloned_st);
            style_idx += 1;
            if first_renamed.is_none() {
                first_renamed = Some(new_name.clone());
            }
            style_rename_map.insert(orig_name.to_ascii_lowercase(), new_name);
        }
        if first_renamed.is_none() {
            let mut st = ass_core::AssStyle::default();
            st.set_name(default_style_name.clone());
            merged
                .ensure_styles_section_mut()
                .insert_style(style_idx, st);
            style_idx += 1;
            first_renamed = Some(default_style_name);
        }
        let fallback_style = first_renamed.unwrap_or_default();

        let ev_sec = merged.ensure_events_section_mut();
        for ev in ext.script.events() {
            let mut cloned = ev.clone();
            let raw_style = ev.style();
            style_key_buf.clear();
            style_key_buf.push_str(raw_style);
            style_key_buf.make_ascii_lowercase();
            if let Some(mapped) = style_rename_map.get(&style_key_buf) {
                cloned.set_style(mapped.clone());
            } else if let Some(stripped) = raw_style.strip_prefix('*') {
                style_key_buf.clear();
                style_key_buf.push_str(stripped);
                style_key_buf.make_ascii_lowercase();
                if let Some(mapped) = style_rename_map.get(&style_key_buf) {
                    r_tag_buf.clear();
                    r_tag_buf.push('*');
                    r_tag_buf.push_str(mapped);
                    cloned.set_style(r_tag_buf.as_str());
                } else {
                    cloned.set_style(fallback_style.clone());
                }
            } else {
                cloned.set_style(fallback_style.clone());
            }
            if rewrite_r_tags_in_text(
                cloned.text(),
                &style_rename_map,
                &mut style_key_buf,
                &mut r_tag_buf,
            ) {
                cloned.set_text_str(&r_tag_buf);
            }
            ev_sec.push_event(cloned);
        }
    }
    Ok(merged)
}

fn rewrite_r_tags_in_text(
    text: &str,
    rename_map: &HashMap<String, String>,
    key_buf: &mut String,
    out: &mut String,
) -> bool {
    if !text.as_bytes().windows(2).any(|w| w == b"\\r") || !text.contains('{') {
        return false;
    }
    out.clear();
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut copied_up_to = 0usize;
    let mut changed = false;

    while i < len {
        if bytes[i] != b'{' {
            i += 1;
            continue;
        }
        let Some(rel_close) = bytes[i + 1..].iter().position(|&b| b == b'}') else {
            break;
        };
        let block_end = i + 1 + rel_close;
        let mut j = i + 1;
        while j < block_end {
            if bytes[j] == b'\\' && j + 1 < block_end && bytes[j + 1] == b'r' {
                if bytes[j + 1..block_end].starts_with(b"rnd") {
                    j += 4;
                    continue;
                }
                let arg_start = j + 2;
                let mut arg_end = arg_start;
                let mut paren_depth: u32 = 0;
                while arg_end < block_end && bytes[arg_end] != b'\\' {
                    match bytes[arg_end] {
                        b'(' => paren_depth = paren_depth.saturating_add(1),
                        b')' if paren_depth == 0 => break,
                        b')' => paren_depth -= 1,
                        _ => {}
                    }
                    arg_end += 1;
                }
                let raw_arg = &text[arg_start..arg_end];
                let trimmed = raw_arg.trim();
                if !trimmed.is_empty() {
                    key_buf.clear();
                    key_buf.push_str(trimmed);
                    key_buf.make_ascii_lowercase();
                    if let Some(new_style) = rename_map.get(key_buf) {
                        out.push_str(&text[copied_up_to..arg_start]);
                        out.push_str(new_style);
                        copied_up_to = arg_end;
                        changed = true;
                    } else if let Some(after_star) = trimmed.strip_prefix('*')
                        && !after_star.is_empty()
                    {
                        key_buf.clear();
                        key_buf.push_str(after_star);
                        key_buf.make_ascii_lowercase();
                        if let Some(new_style) = rename_map.get(key_buf) {
                            let star_offset = raw_arg.len() - raw_arg.trim_start().len();
                            out.push_str(&text[copied_up_to..=(arg_start + star_offset)]);
                            out.push_str(new_style);
                            copied_up_to = arg_end;
                            changed = true;
                        }
                    }
                }
                j = arg_end;
            } else {
                j += 1;
            }
        }
        i = block_end + 1;
    }

    if changed {
        out.push_str(&text[copied_up_to..]);
    }
    changed
}

/// Converts a slice of `(start, end, raw_srt_text)` entries into an ASS [`ScriptFile`] in one
/// pass.
#[must_use]
pub fn convert_srt_events_to_ass(
    events: &[(AssTime, AssTime, &str)],
    style_name: &str,
) -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let ev_sec = script.ensure_events_section_mut();
    ev_sec.reserve_entries(events.len());
    for &(start, end, raw_text) in events {
        let mut text = String::with_capacity(raw_text.len() + 16);
        srt_text_to_ass_append_opts::<true, false>(raw_text, &mut text);
        let mut ev = AssEvent::dialogue(start, end, text);
        if style_name != "Default" {
            ev.set_style(style_name);
        }
        ev_sec.push_event(ev);
    }
    script
}

/// Converts SRT / `WebVTT` formatted cue text into ASS dialogue text, writing into `out` (reusing
/// `out`'s capacity for **0 heap allocations** in steady state).
///
/// Mirrors Aegisub 3.5.1 `src/subtitle_format_srt.cpp` (`SRTSubtitleFormat::ConvertTags`):
/// - `<i>`/`</i>`, `{i}`/`{/i}` → `{\i1}`/`{\i0}` (and `<b>`, `<u>`, `<s>`, `<strike>`)
/// - `<font color="..." face="..." size="...">` with a tag stack so `</font>` restores only `<font>`
///   attributes (preserving outer `{\i1}`/`{\b1}`/etc.)
/// - HTML entities (`&amp;`, `&lt;`, `&gt;`, `&quot;`, `&apos;`, `&nbsp;` → `\h`, `&#NNN;`, `&#xHHH;`)
/// - `\r\n` / `\n` → `\N`
pub fn srt_text_to_ass_into(input: &str, out: &mut String) {
    srt_text_to_ass_into_opts::<true, false>(input, out);
}

/// Converts pure SRT formatted cue text (without stripping `WebVTT` `<c>`/`<v>`/`<ruby>` tags)
/// into ASS dialogue text, writing into `out`.
pub fn srt_plain_text_to_ass_into(input: &str, out: &mut String) {
    srt_text_to_ass_into_opts::<false, false>(input, out);
}

/// 256-byte LUT marking bytes that require special handling in SRT->ASS conversion.
const SPECIAL_BYTE_LUT: [bool; 256] = {
    let mut lut = [false; 256];
    lut[0] = true;
    lut[b'\r' as usize] = true;
    lut[b'\n' as usize] = true;
    lut[b'<' as usize] = true;
    lut[b'&' as usize] = true;
    lut[b'{' as usize] = true;
    lut
};

#[inline]
const fn has_zero_byte(x: u64) -> u64 {
    x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080
}

#[inline]
fn find_next_special(bytes: &[u8], mut i: usize) -> usize {
    let len = bytes.len();
    while i + 8 <= len {
        let Ok(chunk): Result<[u8; 8], _> = bytes[i..i + 8].try_into() else {
            break;
        };
        let w = u64::from_le_bytes(chunk);
        let m = has_zero_byte(w)
            | has_zero_byte(w ^ 0x0A0A_0A0A_0A0A_0A0A)
            | has_zero_byte(w ^ 0x0D0D_0D0D_0D0D_0D0D)
            | has_zero_byte(w ^ 0x3C3C_3C3C_3C3C_3C3C)
            | has_zero_byte(w ^ 0x2626_2626_2626_2626)
            | has_zero_byte(w ^ 0x7B7B_7B7B_7B7B_7B7B);
        if m != 0 {
            return i + (m.trailing_zeros() as usize >> 3);
        }
        i += 8;
    }
    while i < len && !SPECIAL_BYTE_LUT[usize::from(bytes[i])] {
        i += 1;
    }
    i
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct FontState<'a> {
    /// Packed `0x01_RR_GG_BB`, or `0` for none.
    color: u32,
    /// Font size (> 0), or `0` for none.
    size: u32,
    face: Option<&'a str>,
}

impl FontState<'_> {
    #[inline]
    const fn pack_color((r, g, b): (u8, u8, u8)) -> u32 {
        0x0100_0000 | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
    }

    #[inline]
    const fn unpack_color(c: u32) -> Option<(u8, u8, u8)> {
        if c == 0 {
            None
        } else {
            Some((
                ((c >> 16) & 0xFF) as u8,
                ((c >> 8) & 0xFF) as u8,
                (c & 0xFF) as u8,
            ))
        }
    }
}

const MAX_FONT_STACK: usize = 16;

#[derive(Default)]
struct StyleStack {
    italic: u16,
    bold: u16,
    underline: u16,
    strike: u16,
}

impl StyleStack {
    #[inline]
    fn open_style(&mut self, kind: u8, out: &mut String) {
        let (depth, tag) = match kind {
            b'i' => (&mut self.italic, r"{\i1}"),
            b'b' => (&mut self.bold, r"{\b1}"),
            b'u' => (&mut self.underline, r"{\u1}"),
            _ => (&mut self.strike, r"{\s1}"),
        };
        if *depth == 0 {
            out.push_str(tag);
        }
        *depth = depth.saturating_add(1);
    }

    #[inline]
    fn close_style<const BARE_CLOSE: bool>(&mut self, kind: u8, out: &mut String) {
        let (depth, tag) = match kind {
            b'i' => (
                &mut self.italic,
                if BARE_CLOSE { r"{\i}" } else { r"{\i0}" },
            ),
            b'b' => (&mut self.bold, if BARE_CLOSE { r"{\b}" } else { r"{\b0}" }),
            b'u' => (
                &mut self.underline,
                if BARE_CLOSE { r"{\u}" } else { r"{\u0}" },
            ),
            _ => (
                &mut self.strike,
                if BARE_CLOSE { r"{\s}" } else { r"{\s0}" },
            ),
        };
        if *depth > 0 {
            *depth -= 1;
            if *depth == 0 {
                out.push_str(tag);
            }
        }
    }
}

struct FontStack<'a> {
    cur: FontState<'a>,
    stack: [FontState<'a>; MAX_FONT_STACK],
    depth: usize,
    overflow_depth: usize,
}

impl<'a> FontStack<'a> {
    const fn new() -> Self {
        let empty = FontState {
            color: 0,
            size: 0,
            face: None,
        };
        Self {
            cur: empty,
            stack: [empty; MAX_FONT_STACK],
            depth: 0,
            overflow_depth: 0,
        }
    }

    fn open_font(&mut self, attrs: &'a str, out: &mut String) {
        if self.depth >= MAX_FONT_STACK {
            self.overflow_depth = self.overflow_depth.saturating_add(1);
            return;
        }
        self.stack[self.depth] = self.cur;
        self.depth += 1;
        let parsed = parse_font_attrs(attrs);
        let start_len = out.len();
        out.push('{');
        if let Some(c) = FontState::unpack_color(parsed.color) {
            self.cur.color = parsed.color;
            push_ass_color(c, out);
        }
        if let Some(f) = parsed.face {
            self.cur.face = Some(f);
            push_ass_face(f, out);
        }
        if parsed.size != 0 {
            self.cur.size = parsed.size;
            out.push_str(r"\fs");
            push_u32_decimal(parsed.size, out);
        }
        if out.len() == start_len + 1 {
            out.truncate(start_len);
        } else {
            out.push('}');
        }
    }

    fn close_font(&mut self, out: &mut String) {
        if self.overflow_depth > 0 {
            self.overflow_depth -= 1;
            return;
        }
        if self.depth == 0 {
            return;
        }
        self.depth -= 1;
        let prev = self.stack[self.depth];
        let cur = self.cur;
        self.cur = prev;

        if cur == prev {
            return;
        }
        let start_len = out.len();
        out.push('{');
        if cur.color != prev.color {
            if let Some(c) = FontState::unpack_color(prev.color) {
                push_ass_color(c, out);
            } else {
                out.push_str(r"\c&");
            }
        }
        if cur.face != prev.face {
            if let Some(f) = prev.face {
                push_ass_face(f, out);
            } else {
                out.push_str(r"\fn");
            }
        }
        if cur.size != prev.size {
            if prev.size != 0 {
                out.push_str(r"\fs");
                push_u32_decimal(prev.size, out);
            } else {
                out.push_str(r"\fs");
            }
        }
        if out.len() == start_len + 1 {
            out.truncate(start_len);
        } else {
            out.push('}');
        }
    }
}

#[inline]
fn srt_text_to_ass_into_opts<const STRIP_WEBVTT: bool, const BARE_CLOSE: bool>(
    input: &str,
    out: &mut String,
) {
    out.clear();
    out.reserve(input.len());
    srt_text_to_ass_append_opts::<STRIP_WEBVTT, BARE_CLOSE>(input, out);
}

#[cold]
#[inline(never)]
fn push_lt_run_or_single(input: &str, bytes: &[u8], start: usize, out: &mut String) -> usize {
    let len = bytes.len();
    if start + 1 < len && bytes[start + 1] == b'<' {
        let mut run_end = start + 2;
        while run_end < len && bytes[run_end] == b'<' {
            run_end += 1;
        }
        if run_end == len {
            out.push_str(&input[start..len]);
            return len;
        }
        out.push_str(&input[start..run_end - 1]);
        return run_end - 1;
    }
    out.push('<');
    start + 1
}

#[inline(always)]
#[allow(clippy::inline_always)]
fn find_next_gt(bytes: &[u8], start: usize) -> usize {
    let len = bytes.len();
    let fast_end = start.saturating_add(4).min(len);
    let mut j = start;
    while j < fast_end {
        if bytes[j] == b'>' {
            return j;
        }
        j += 1;
    }
    if j < len
        && let Some(rel) = bytes[j..].iter().position(|&b| b == b'>')
    {
        return j + rel;
    }
    usize::MAX
}

#[inline]
fn srt_text_to_ass_append_opts<const STRIP_WEBVTT: bool, const BARE_CLOSE: bool>(
    input: &str,
    out: &mut String,
) {
    let bytes = input.as_bytes();
    let len = bytes.len();

    let first = find_next_special(bytes, 0);
    if first == len {
        out.push_str(input);
        return;
    }
    if first > 0 {
        out.push_str(&input[..first]);
    }

    let out_start = out.len();
    let mut literal_braces: Vec<usize> = Vec::new();
    let mut styles = StyleStack::default();
    let mut font_stack: Option<FontStack<'_>> = None;
    // Monotonic next-`>` cache (`usize::MAX` = no more `>` in `input`) keeps `<` handling O(N).
    let mut cached_gt: usize = 0;
    let mut i = first;

    while i < len {
        match bytes[i] {
            0 => {
                i += 1;
            }
            b'\r' => {
                if i + 1 < len && bytes[i + 1] == b'\n' {
                    i += 2;
                } else {
                    i += 1;
                }
                out.push_str(r"\N");
            }
            b'\n' => {
                out.push_str(r"\N");
                i += 1;
            }
            b'<' => {
                if cached_gt <= i {
                    cached_gt = find_next_gt(bytes, i + 1);
                }
                if cached_gt != usize::MAX
                    && let Some(sub) = input.get(i + 1..cached_gt)
                {
                    let trimmed = sub.trim_ascii();
                    if emit_html_tag_as_ass::<BARE_CLOSE>(
                        trimmed,
                        &mut styles,
                        &mut font_stack,
                        out,
                    ) || (STRIP_WEBVTT && is_webvtt_tag(trimmed))
                    {
                        i = cached_gt + 1;
                        continue;
                    }
                }
                i = push_lt_run_or_single(input, bytes, i, out);
            }
            b'{' => {
                if let Some(rel_end) = bytes[i + 1..].iter().take(8).position(|&b| b == b'}') {
                    let inner = input[i + 1..i + 1 + rel_end].trim_ascii();
                    if emit_legacy_brace_tag::<BARE_CLOSE>(inner, &mut styles, out) {
                        i += rel_end + 2;
                        continue;
                    }
                }
                if bytes.get(i + 1) == Some(&b'\\')
                    && let Some(end) = find_closed_ass_override(bytes, i + 2)
                {
                    out.push_str(&input[i..=end]);
                    i = end + 1;
                    continue;
                }
                push_literal_brace(out, &mut literal_braces);
                i += 1;
            }
            b'&' => {
                if let Some((ent, consumed)) = decode_html_entity(&input[i..]) {
                    match ent {
                        EntityValue::Char('{') => push_literal_brace(out, &mut literal_braces),
                        EntityValue::Char(ch) => out.push(ch),
                        EntityValue::Str(s) => out.push_str(s),
                    }
                    i += consumed;
                    continue;
                }
                out.push('&');
                i += 1;
            }
            _ => {
                let start = i;
                let next = find_next_special(bytes, i + 1);
                out.push_str(&input[start..next]);
                i = next;
            }
        }
    }
    if !literal_braces.is_empty() {
        escape_closed_literal_braces(out, out_start, &literal_braces);
    }
}

// Raw and entity-decoded '{' can both swallow text up to a later generated ASS tag.
#[inline]
fn push_literal_brace(out: &mut String, literal_braces: &mut Vec<usize>) {
    literal_braces.push(out.len());
    out.push('{');
}

#[inline]
fn find_closed_ass_override(bytes: &[u8], mut k: usize) -> Option<usize> {
    let len = bytes.len();
    while k < len {
        match bytes[k] {
            b'}' => return Some(k),
            b'{' | b'\n' | b'\r' => return None,
            _ => k += 1,
        }
    }
    None
}

#[cold]
#[inline(never)]
fn escape_closed_literal_braces(out: &mut String, out_start: usize, literal_braces: &[usize]) {
    let Some(rel_close) = out.as_bytes()[out_start..].iter().rposition(|&b| b == b'}') else {
        return;
    };
    let last_close = out_start + rel_close;
    let to_replace = literal_braces
        .iter()
        .take_while(|&&pos| pos < last_close)
        .count();
    if to_replace == 0 {
        return;
    }
    let first = literal_braces[0];
    let mut rebuilt = String::with_capacity(out.len() - first + to_replace * 2);
    let mut cursor = first;
    for &pos in &literal_braces[..to_replace] {
        rebuilt.push_str(&out[cursor..pos]);
        rebuilt.push('\u{FF5B}');
        cursor = pos + 1;
    }
    rebuilt.push_str(&out[cursor..]);
    out.truncate(first);
    out.push_str(&rebuilt);
}

#[inline]
fn emit_legacy_brace_tag<const BARE_CLOSE: bool>(
    inner: &str,
    stack: &mut StyleStack,
    out: &mut String,
) -> bool {
    let b = inner.as_bytes();
    match b.len() {
        1 => match b[0] | 0x20 {
            k @ (b'i' | b'b' | b'u' | b's') => {
                stack.open_style(k, out);
                true
            }
            _ => false,
        },
        2 if b[0] == b'/' => match b[1] | 0x20 {
            k @ (b'i' | b'b' | b'u' | b's') => {
                stack.close_style::<BARE_CLOSE>(k, out);
                true
            }
            _ => false,
        },
        _ => false,
    }
}

#[inline]
fn emit_html_tag_as_ass<'a, const BARE_CLOSE: bool>(
    tag: &'a str,
    styles: &mut StyleStack,
    fonts: &mut Option<FontStack<'a>>,
    out: &mut String,
) -> bool {
    let b = tag.as_bytes();
    match b.len() {
        1 => match b[0] | 0x20 {
            k @ (b'i' | b'b' | b'u' | b's') => {
                styles.open_style(k, out);
                return true;
            }
            _ => return false,
        },
        2 => {
            if b[0] == b'/' {
                match b[1] | 0x20 {
                    k @ (b'i' | b'b' | b'u' | b's') => {
                        styles.close_style::<BARE_CLOSE>(k, out);
                        return true;
                    }
                    _ => return false,
                }
            }
            if tag.eq_ignore_ascii_case("br") {
                out.push_str(r"\N");
                return true;
            }
            return false;
        }
        3 => {
            if tag.eq_ignore_ascii_case("br/") {
                out.push_str(r"\N");
                return true;
            }
            return false;
        }
        5 if tag.eq_ignore_ascii_case("/font") => {
            if let Some(f) = fonts.as_mut() {
                f.close_font(out);
            }
            return true;
        }
        6 if tag.eq_ignore_ascii_case("strike") => {
            styles.open_style(b's', out);
            return true;
        }
        7 if tag.eq_ignore_ascii_case("/strike") => {
            styles.close_style::<BARE_CLOSE>(b's', out);
            return true;
        }
        _ => {}
    }
    // Handle `<br />` (whitespace between `br` and `/`).
    if b.len() > 3 && b[..2].eq_ignore_ascii_case(b"br") {
        let rest = tag[2..].trim_ascii();
        if rest == "/" {
            out.push_str(r"\N");
            return true;
        }
    }
    if b.len() >= 4
        && b[..4].eq_ignore_ascii_case(b"font")
        && b.get(4).is_none_or(u8::is_ascii_whitespace)
    {
        let rest = tag[4..].trim_ascii();
        fonts
            .get_or_insert_with(FontStack::new)
            .open_font(rest, out);
        return true;
    }
    false
}

#[inline]
fn push_ass_color((r, g, b): (u8, u8, u8), out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let buf = [
        b'\\',
        b'c',
        b'&',
        b'H',
        HEX[usize::from(b >> 4)],
        HEX[usize::from(b & 0x0F)],
        HEX[usize::from(g >> 4)],
        HEX[usize::from(g & 0x0F)],
        HEX[usize::from(r >> 4)],
        HEX[usize::from(r & 0x0F)],
        b'&',
    ];
    if let Ok(s) = std::str::from_utf8(&buf) {
        out.push_str(s);
    }
}

fn push_ass_face(face: &str, out: &mut String) {
    out.push_str(r"\fn");
    if face.bytes().any(|b| b == b'}' || b == b'\\') {
        for ch in face.chars() {
            if ch != '}' && ch != '\\' {
                out.push(ch);
            }
        }
    } else {
        out.push_str(face);
    }
}

fn push_u32_decimal(mut n: u32, out: &mut String) {
    if n == 0 {
        out.push('0');
        return;
    }
    let mut buf = [0u8; 10];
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

fn parse_font_attrs(mut s: &str) -> FontState<'_> {
    let mut state = FontState::default();
    while !s.is_empty() {
        s = s.trim_ascii_start();
        if s.is_empty() {
            break;
        }
        // Scan attribute name up to ASCII whitespace or '=' so valueless attributes don't swallow the next key=val.
        let tok_end = s
            .as_bytes()
            .iter()
            .position(|&b| b == b'=' || b.is_ascii_whitespace());
        let Some(delim_idx) = tok_end else {
            break;
        };
        let key = s[..delim_idx].trim_ascii();
        let after_key = s[delim_idx..].trim_ascii_start();
        let Some(after_eq) = after_key.strip_prefix('=') else {
            // Valueless attribute: skip token and continue.
            s = after_key;
            continue;
        };
        s = after_eq.trim_ascii_start();
        let (val, rest) = if let Some(after_q) = s.strip_prefix('"') {
            if let Some(end_q) = after_q.as_bytes().iter().position(|&b| b == b'"') {
                (&after_q[..end_q], &after_q[end_q + 1..])
            } else {
                (after_q, "")
            }
        } else if let Some(after_q) = s.strip_prefix('\'') {
            if let Some(end_q) = after_q.as_bytes().iter().position(|&b| b == b'\'') {
                (&after_q[..end_q], &after_q[end_q + 1..])
            } else {
                (after_q, "")
            }
        } else if let Some(sp) = s.as_bytes().iter().position(u8::is_ascii_whitespace) {
            (&s[..sp], &s[sp + 1..])
        } else {
            (s, "")
        };
        s = rest;

        if key.eq_ignore_ascii_case("color") {
            if let Some(c) = parse_html_color(val) {
                state.color = FontState::pack_color(c);
            }
        } else if key.eq_ignore_ascii_case("face") {
            let trimmed_face = val.trim_ascii();
            if !trimmed_face.is_empty() {
                state.face = Some(trimmed_face);
            }
        } else if key.eq_ignore_ascii_case("size")
            && let Some(sz) = parse_font_size(val)
        {
            state.size = sz;
        }
    }
    state
}

fn parse_font_size(val: &str) -> Option<u32> {
    let mut v = val.trim_ascii();
    let vb = v.as_bytes();
    if vb.len() >= 2 && vb[vb.len() - 2..].eq_ignore_ascii_case(b"px") {
        v = v[..v.len() - 2].trim_ascii_end();
    }
    if v.starts_with('+') || v.starts_with('-') {
        let delta = v.parse::<i32>().ok()?;
        let computed = (20i32.saturating_add(delta.saturating_mul(4))).clamp(1, 400);
        return u32::try_from(computed).ok();
    }
    v.parse::<u32>().ok().filter(|&n| n > 0)
}

const HEX_NIBBLE_LUT: [i8; 256] = {
    let mut lut = [-1i8; 256];
    let mut c = b'0';
    while c <= b'9' {
        lut[c as usize] = (c - b'0').cast_signed();
        c += 1;
    }
    let mut c = b'a';
    while c <= b'f' {
        lut[c as usize] = (c - b'a' + 10).cast_signed();
        c += 1;
    }
    let mut c = b'A';
    while c <= b'F' {
        lut[c as usize] = (c - b'A' + 10).cast_signed();
        c += 1;
    }
    lut
};

#[inline]
const fn hex_nibble(b: u8) -> Option<u8> {
    let v = HEX_NIBBLE_LUT[b as usize];
    if v >= 0 {
        Some(v.cast_unsigned())
    } else {
        None
    }
}

fn parse_html_color(val: &str) -> Option<(u8, u8, u8)> {
    let v = val.trim_ascii();
    if let Some(hex) = v.strip_prefix('#')
        && hex.is_ascii()
    {
        let hb = hex.as_bytes();
        if hb.len() == 6 {
            let r = (hex_nibble(hb[0])? << 4) | hex_nibble(hb[1])?;
            let g = (hex_nibble(hb[2])? << 4) | hex_nibble(hb[3])?;
            let b = (hex_nibble(hb[4])? << 4) | hex_nibble(hb[5])?;
            return Some((r, g, b));
        }
        if hb.len() == 3 {
            let r = hex_nibble(hb[0])? * 17;
            let g = hex_nibble(hb[1])? * 17;
            let b = hex_nibble(hb[2])? * 17;
            return Some((r, g, b));
        }
        return None;
    }
    // Bare 6-digit hex without `#`
    if v.len() == 6 && v.is_ascii() {
        let hb = v.as_bytes();
        if let (Some(r0), Some(r1), Some(g0), Some(g1), Some(b0), Some(b1)) = (
            hex_nibble(hb[0]),
            hex_nibble(hb[1]),
            hex_nibble(hb[2]),
            hex_nibble(hb[3]),
            hex_nibble(hb[4]),
            hex_nibble(hb[5]),
        ) {
            return Some(((r0 << 4) | r1, (g0 << 4) | g1, (b0 << 4) | b1));
        }
    }

    // Standard CSS1 / HTML4 named colors (case-insensitive)
    if v.eq_ignore_ascii_case("white") {
        Some((255, 255, 255))
    } else if v.eq_ignore_ascii_case("black") {
        Some((0, 0, 0))
    } else if v.eq_ignore_ascii_case("red") {
        Some((255, 0, 0))
    } else if v.eq_ignore_ascii_case("green") {
        Some((0, 128, 0))
    } else if v.eq_ignore_ascii_case("lime") {
        Some((0, 255, 0))
    } else if v.eq_ignore_ascii_case("blue") {
        Some((0, 0, 255))
    } else if v.eq_ignore_ascii_case("yellow") {
        Some((255, 255, 0))
    } else if v.eq_ignore_ascii_case("cyan") || v.eq_ignore_ascii_case("aqua") {
        Some((0, 255, 255))
    } else if v.eq_ignore_ascii_case("magenta") || v.eq_ignore_ascii_case("fuchsia") {
        Some((255, 0, 255))
    } else if v.eq_ignore_ascii_case("gray") || v.eq_ignore_ascii_case("grey") {
        Some((128, 128, 128))
    } else if v.eq_ignore_ascii_case("silver") {
        Some((192, 192, 192))
    } else if v.eq_ignore_ascii_case("maroon") {
        Some((128, 0, 0))
    } else if v.eq_ignore_ascii_case("navy") {
        Some((0, 0, 128))
    } else if v.eq_ignore_ascii_case("olive") {
        Some((128, 128, 0))
    } else if v.eq_ignore_ascii_case("purple") {
        Some((128, 0, 128))
    } else if v.eq_ignore_ascii_case("teal") {
        Some((0, 128, 128))
    } else if v.eq_ignore_ascii_case("orange") {
        Some((255, 165, 0))
    } else {
        None
    }
}

fn is_webvtt_tag(tag: &str) -> bool {
    let b = tag.as_bytes();
    if b.is_empty() {
        return false;
    }
    if b[0].is_ascii_digit() && tag.contains(':') {
        return true;
    }
    tag == "c"
        || tag.starts_with("c.")
        || tag == "/c"
        || tag.starts_with("v ")
        || tag.starts_with("v.")
        || tag == "/v"
        || tag.starts_with("lang ")
        || tag.starts_with("lang.")
        || tag == "/lang"
        || tag == "ruby"
        || tag.starts_with("ruby.")
        || tag == "/ruby"
        || tag == "rt"
        || tag.starts_with("rt.")
        || tag == "/rt"
}

enum EntityValue {
    Char(char),
    Str(&'static str),
}

fn decode_html_entity(s: &str) -> Option<(EntityValue, usize)> {
    let semi = s.as_bytes().iter().take(12).position(|&b| b == b';')?;
    let body = &s[1..semi];
    let bb = body.as_bytes();
    let val = match bb.len() {
        2 if bb.eq_ignore_ascii_case(b"lt") => EntityValue::Char('<'),
        2 if bb.eq_ignore_ascii_case(b"gt") => EntityValue::Char('>'),
        3 if bb.eq_ignore_ascii_case(b"amp") => EntityValue::Char('&'),
        4 if bb.eq_ignore_ascii_case(b"quot") => EntityValue::Char('"'),
        4 if bb.eq_ignore_ascii_case(b"apos") => EntityValue::Char('\''),
        4 if bb.eq_ignore_ascii_case(b"nbsp") => EntityValue::Str(r"\h"),
        _ => {
            let code =
                if let Some(hex) = body.strip_prefix("#x").or_else(|| body.strip_prefix("#X")) {
                    u32::from_str_radix(hex, 16).ok()?
                } else {
                    let dec = body.strip_prefix('#')?;
                    dec.parse::<u32>().ok()?
                };
            match code {
                0 => return None,
                10 => EntityValue::Str(r"\N"),
                13 => EntityValue::Str(""),
                _ => EntityValue::Char(char::from_u32(code)?),
            }
        }
    };
    Some((val, semi + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_track(num: u64, codec_id: &str, lang: &str, is_default: bool) -> TrackInfo {
        TrackInfo {
            number: num,
            track_type: TrackType::Subtitle,
            codec_id: codec_id.to_owned(),
            subtitle_codec: SubtitleCodec::from_codec_id(codec_id),
            language: Some(lang.to_owned()),
            language_bcp47: None,
            name: Some(format!("Track {num}")),
            is_default,
            is_forced: false,
            codec_private: None,
            encodings: Vec::new(),
        }
    }

    #[test]
    fn picker_handles_64_tracks_and_flags_pgs_vobsub() {
        let mut tracks = Vec::with_capacity(64);
        tracks.push(fake_track(1, "S_HDMV/PGS", "jpn", true));
        tracks.push(fake_track(2, "S_VOBSUB", "eng", false));
        for n in 3..=64u64 {
            tracks.push(fake_track(n, "S_TEXT/UTF8", "vie", n == 5));
        }
        let mut picker = TrackPickerModel::from_tracks(&tracks);
        assert_eq!(picker.rows().len(), 64);
        assert!(!picker.rows()[0].selectable);
        assert!(picker.rows()[0].unselectable_reason.is_some());
        assert!(!picker.rows()[1].selectable);
        // Track 5 was the first selectable default track
        assert!(picker.is_selected(5));
        assert!(!picker.toggle_select(1), "PGS cannot be selected");
        assert!(picker.toggle_select(6));
        assert_eq!(picker.selected_track_numbers(), vec![5, 6]);
    }

    #[test]
    fn from_tracks_edge_cases_match_from_tracks_owned() {
        // 1. Empty slice
        assert_eq!(TrackPickerModel::from_tracks(&[]).rows(), []);

        // 2. Non-subtitle tracks only (video + audio)
        let mut video = fake_track(1, "V_MPEG4/ISO/AVC", "und", true);
        video.track_type = TrackType::Video;
        let mut audio = fake_track(2, "A_OPUS", "jpn", true);
        audio.track_type = TrackType::Audio;
        assert_eq!(
            TrackPickerModel::from_tracks(&[video.clone(), audio.clone()]).rows(),
            []
        );

        // 3. Mixed video/audio + unselectable image + selectable tracks with BCP47, missing lang/name,
        //    and multiple defaults / no defaults.
        let mut t_bcp = fake_track(10, "S_TEXT/ASS", "vie", false);
        t_bcp.language_bcp47 = Some("vi-VN".to_owned());
        t_bcp.name = None;

        let mut t_fallback = fake_track(11, "S_TEXT/WEBVTT", "jpn", false);
        t_fallback.language = None;
        t_fallback.language_bcp47 = None;
        t_fallback.is_forced = true;

        let t_pgs_default = fake_track(12, "S_HDMV/PGS", "eng", true);
        let t_ssa_default = fake_track(13, "S_TEXT/SSA", "eng", true);
        let t_other = fake_track(14, "S_CUSTOM/FOO", "fra", false);

        let mixed = vec![
            video,
            t_pgs_default.clone(),
            t_bcp.clone(),
            audio,
            t_fallback.clone(),
            t_ssa_default.clone(),
            t_other.clone(),
        ];
        let from_ref = TrackPickerModel::from_tracks(&mixed);
        let from_owned = TrackPickerModel::from_tracks_owned(mixed);
        assert_eq!(from_ref.rows(), from_owned.rows());
        assert_eq!(from_ref.rows().len(), 5);
        assert_eq!(from_ref.rows()[1].language, "vi-VN");
        assert_eq!(from_ref.rows()[1].name, "");
        assert_eq!(from_ref.rows()[2].language, "eng");
        assert!(from_ref.is_selected(13));

        // 4. All-subtitle slice with no default -> first selectable (index 1) is selected
        let no_default = vec![t_pgs_default, t_bcp, t_fallback, t_other];
        let ref_nd = TrackPickerModel::from_tracks(&no_default);
        let own_nd = TrackPickerModel::from_tracks_owned(no_default);
        assert_eq!(ref_nd.rows(), own_nd.rows());
        assert!(ref_nd.is_selected(10));

        // 5. Only unselectable image tracks -> none selected
        let only_img = vec![fake_track(20, "S_HDMV/PGS", "jpn", true)];
        let ref_img = TrackPickerModel::from_tracks(&only_img);
        assert_eq!(ref_img.rows().len(), 1);
        assert!(!ref_img.rows()[0].selected);
        assert_eq!(ref_img.selected_track_numbers(), [] as [u64; 0]);
    }

    #[test]
    fn converts_srt_html_tags_entities_and_newlines() {
        let mut out = String::new();
        srt_text_to_ass_into(
            "<i>Hello</i> &amp; <b>world</b>\r\n<font color=\"#FF8000\" face=\"Arial\" size=\"48\">Line 2 &lt;ok&gt;</font>",
            &mut out,
        );
        assert_eq!(
            out,
            r"{\i1}Hello{\i0} & {\b1}world{\b0}\N{\c&H0080FF&\fnArial\fs48}Line 2 <ok>{\c&\fn\fs}"
        );
    }

    #[test]
    fn rejects_empty_selection_explicitly() {
        let cursor = std::io::Cursor::new(Vec::<u8>::new());
        let err = import_tracks(cursor, &[], MultiTrackMode::MergeSeparateStyles).unwrap_err();
        assert!(matches!(err, ImportError::NoTracksSelected));
    }

    #[test]
    fn parse_font_size_handles_non_ascii_utf8_without_panic() {
        assert_eq!(parse_font_size("日本語"), None);
        assert_eq!(parse_font_size("€"), None);
        assert_eq!(parse_font_size("24px"), Some(24));
        assert_eq!(parse_font_size("24PX"), Some(24));
        let mut out = String::new();
        srt_text_to_ass_into(r#"<font size="日本語">Safe</font>"#, &mut out);
        assert_eq!(out, "Safe");
    }

    #[test]
    fn font_stack_overflow_preserves_outer_close_and_br_space_and_webvtt_tags() {
        // 18 nested <font> tags (> MAX_FONT_STACK = 16) must close cleanly.
        let mut nested = String::from(r##"<font color="#FF0000">"##);
        for _ in 0..17 {
            nested.push_str(r#"<font size="20">"#);
        }
        nested.push('X');
        for _ in 0..18 {
            nested.push_str("</font>");
        }
        let mut out = String::new();
        srt_text_to_ass_into(&nested, &mut out);
        assert!(out.starts_with(r"{\c&H0000FF&}"));
        assert!(out.ends_with(r"{\c&}") || out.ends_with(r"{\c&\fs}"));

        // <br /> with space and WebVTT ruby/voice-class/bare-c tags.
        srt_text_to_ass_into(
            "A<br />B <c>hi</c> <v.loud Alice>yo</v> <ruby>漢字<rt>かんじ</rt></ruby>",
            &mut out,
        );
        assert_eq!(out, r"A\NB hi yo 漢字かんじ");
    }

    #[test]
    fn find_next_special_swar_matches_scalar_across_alignments_and_utf8() {
        let samples = [
            "plain ascii text with no specials at all 0123456789",
            "Tiếng Việt có dấu và <tag> sau nhiều byte UTF-8",
            "日本語テスト &amp; {i}italic{/i}\r\nnext",
            "<<<<<unclosed",
            "embedded\0nul\0bytes",
        ];
        for s in samples {
            let bytes = s.as_bytes();
            for start in 0..=bytes.len() {
                let swar = find_next_special(bytes, start);
                let mut scalar = start;
                while scalar < bytes.len() && !SPECIAL_BYTE_LUT[usize::from(bytes[scalar])] {
                    scalar += 1;
                }
                assert_eq!(swar, scalar, "mismatch at start={start} on {s:?}");
            }
        }
    }

    #[test]
    fn const_generic_bare_close_vs_explicit_zero_match_expected_ass_tags() {
        let mut explicit = String::new();
        srt_text_to_ass_into("<i>a</i> <b>b</b> {u}c{/u} <s>d</s>", &mut explicit);
        assert_eq!(explicit, r"{\i1}a{\i0} {\b1}b{\b0} {\u1}c{\u0} {\s1}d{\s0}");

        let mut bare = String::new();
        srt_text_to_ass_into_opts::<false, true>("<i>a</i> <b>b</b> {u}c{/u} <s>d</s>", &mut bare);
        assert_eq!(bare, r"{\i1}a{\i} {\b1}b{\b} {\u1}c{\u} {\s1}d{\s}");
    }

    #[test]
    fn g22_font_stack_overflow_does_not_corrupt_cur_state() {
        let mut s = String::new();
        for _ in 0..16 {
            s.push_str(r##"<font color="#FF0000">"##);
        }
        s.push_str(r##"<font color="#00FF00" size="99">Overflow</font>StillRed"##);
        for _ in 0..16 {
            s.push_str("</font>");
        }
        let mut out = String::new();
        srt_plain_text_to_ass_into(&s, &mut out);
        assert!(
            !out.contains(r"\fs99"),
            "overflowing nested <font> must not mutate active state or emit tags: {out}"
        );
        assert!(
            out.contains("OverflowStillRed"),
            "closing overflowed <font> must restore cleanly without emitting stale reset: {out}"
        );
    }

    #[test]
    fn g08_merge_extracted_case_insensitive_styles_rewrites_reset_tags_and_drops_seed_default() {
        let mut s1 = ScriptFile::new_default();
        s1.styles_section_mut()
            .expect("styles")
            .get_style_mut(0)
            .expect("default")
            .set_name("Main");
        let mut sign_st = ass_core::AssStyle::default();
        sign_st.set_name("Sign");
        s1.ensure_styles_section_mut().insert_style(1, sign_st);
        let mut ev1 = AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(100), r"{\rSign\rnd10}Hi");
        ev1.set_style("sign");
        s1.ensure_events_section_mut().push_event(ev1);

        let mut s2 = ScriptFile::new_default();
        s2.styles_section_mut()
            .expect("styles")
            .get_style_mut(0)
            .expect("default")
            .set_name("Alt");
        s2.ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(100),
                "Two",
            ));

        let t1 = TrackInfo {
            number: 1,
            track_type: TrackType::Subtitle,
            codec_id: "S_TEXT/ASS".to_owned(),
            subtitle_codec: SubtitleCodec::Ass,
            language: Some("eng".to_owned()),
            language_bcp47: None,
            name: None,
            is_default: true,
            is_forced: false,
            codec_private: None,
            encodings: Vec::new(),
        };
        let mut t2 = t1.clone();
        t2.number = 2;

        let merged = merge_extracted(vec![
            ExtractedTrack {
                track: t1,
                script: s1,
                event_count: 1,
                warnings: Vec::new(),
            },
            ExtractedTrack {
                track: t2,
                script: s2,
                event_count: 1,
                warnings: Vec::new(),
            },
        ])
        .expect("compatible ASS grids");
        let style_names: Vec<&str> = merged.styles().map(ass_core::AssStyle::name).collect();
        assert!(
            !style_names.contains(&"Default"),
            "seed Default must not remain when tracks supply styles: {style_names:?}"
        );
        assert_eq!(
            style_names,
            vec!["Track1_Main", "Track1_Sign", "Track2_Alt"]
        );
        let evs: Vec<&AssEvent> = merged.events().collect();
        assert_eq!(evs[0].style(), "Track1_Sign");
        assert_eq!(evs[0].text(), r"{\rTrack1_Sign\rnd10}Hi");
    }

    #[test]
    fn merge_extracted_preserves_star_style_transform_r_and_never_matches_rnd_tags() {
        let mut s1 = ScriptFile::new_default();
        s1.styles_section_mut()
            .expect("styles")
            .get_style_mut(0)
            .expect("default")
            .set_name("Main");
        let mut sign_st = ass_core::AssStyle::default();
        sign_st.set_name("Sign");
        s1.ensure_styles_section_mut().insert_style(1, sign_st);
        // Include a decoy style named "nd5" / "ndx10" to prove `\rnd*` never matches `\r`.
        let mut rnd_decoy_st = ass_core::AssStyle::default();
        rnd_decoy_st.set_name("nd5");
        s1.ensure_styles_section_mut().insert_style(2, rnd_decoy_st);
        let mut axis_decoy_st = ass_core::AssStyle::default();
        axis_decoy_st.set_name("ndx10");
        s1.ensure_styles_section_mut()
            .insert_style(3, axis_decoy_st);

        let mut ev = AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{\t(\rSign)\t(0,100,\r*Sign)\rnd5\rndx10\rndy20\rndz30}Hi",
        );
        ev.set_style("*Sign");
        s1.ensure_events_section_mut().push_event(ev);

        let track = TrackInfo {
            number: 1,
            track_type: TrackType::Subtitle,
            codec_id: "S_TEXT/ASS".to_owned(),
            subtitle_codec: SubtitleCodec::Ass,
            language: Some("eng".to_owned()),
            language_bcp47: None,
            name: None,
            is_default: true,
            is_forced: false,
            codec_private: None,
            encodings: Vec::new(),
        };
        let track2 = TrackInfo {
            number: 2,
            is_default: false,
            ..track.clone()
        };
        let merged = merge_extracted(vec![
            ExtractedTrack {
                track,
                script: s1,
                event_count: 1,
                warnings: Vec::new(),
            },
            ExtractedTrack {
                track: track2,
                script: ScriptFile::new_default(),
                event_count: 0,
                warnings: Vec::new(),
            },
        ])
        .expect("compatible ASS grids");
        let out_ev = merged.events().next().expect("ev");
        assert_eq!(out_ev.style(), "*Track1_Sign");
        assert_eq!(
            out_ev.text(),
            r"{\t(\rTrack1_Sign)\t(0,100,\r*Track1_Sign)\rnd5\rndx10\rndy20\rndz30}Hi"
        );
    }

    #[test]
    fn srt_text_to_ass_repeated_unrecognized_lt_before_distant_gt_is_linear_time() {
        let mut s = "<".repeat(200_000);
        s.push('>');
        let mut out = String::new();
        srt_text_to_ass_into(&s, &mut out);
        let min_ms = (0..3)
            .map(|_| {
                let t0 = std::time::Instant::now();
                srt_text_to_ass_into(&s, &mut out);
                t0.elapsed().as_millis()
            })
            .min()
            .unwrap_or_default();
        let budget_ms = if cfg!(debug_assertions) { 250 } else { 30 };
        assert!(
            min_ms < budget_ms,
            "srt_text_to_ass_into min-of-3 took {min_ms}ms (expected < {budget_ms}ms)"
        );
        assert_eq!(out, s);

        let mut spaced = "<x ".repeat(60_000);
        spaced.push('>');
        let min_spaced_ms = (0..3)
            .map(|_| {
                let t0 = std::time::Instant::now();
                srt_text_to_ass_into(&spaced, &mut out);
                t0.elapsed().as_millis()
            })
            .min()
            .unwrap_or_default();
        assert!(
            min_spaced_ms < budget_ms,
            "srt_text_to_ass_into spaced `<x ` min-of-3 took {min_spaced_ms}ms (expected < {budget_ms}ms)"
        );
        assert_eq!(out, spaced);

        srt_text_to_ass_into("<<<<b>bold</b><<<", &mut out);
        assert_eq!(out, r"<<<{\b1}bold{\b0}<<<");
    }

    #[test]
    fn w14_6b_ui_53_cancellable_list_preview_and_import_forward_cancel() {
        use std::io::Cursor;
        use std::sync::atomic::AtomicBool;

        let cancel = AtomicBool::new(true);
        let empty: &[u8] = &[];

        assert!(matches!(
            list_tracks_cancellable(Cursor::new(empty), Some(&cancel)),
            Err(ImportError::Mkv(MkvError::Cancelled))
        ));

        let mut picker = TrackPickerModel::from_tracks(&[fake_track(1, "S_TEXT/ASS", "eng", true)]);
        assert!(matches!(
            picker.load_preview_cancellable(Cursor::new(empty), 1, 5, Some(&cancel)),
            Err(ImportError::Mkv(MkvError::Cancelled))
        ));

        assert!(matches!(
            import_tracks_with_warnings_cancellable(
                Cursor::new(empty),
                &[1],
                MultiTrackMode::MergeSeparateStyles,
                Some(&cancel),
                |_, _| {},
            ),
            Err(ImportError::Mkv(MkvError::Cancelled))
        ));
    }

    #[test]
    fn map_mkv_error_maps_empty_and_unsupported_codecs_consistently_for_preview_and_import() {
        let empty = map_mkv_error(MkvError::EmptyTrack {
            track: 2,
            reason: "no frames".to_owned(),
        });
        assert!(matches!(
            empty,
            ImportError::ZeroEventsTrack { track: 2, .. }
        ));

        let img = map_mkv_error(MkvError::UnsupportedCodec {
            track: 3,
            codec: "S_HDMV/PGS".to_owned(),
        });
        assert!(matches!(
            img,
            ImportError::UnsupportedImageTrack { track: 3, .. }
        ));

        let other = map_mkv_error(MkvError::UnsupportedCodec {
            track: 4,
            codec: "S_TEXT/USF".to_owned(),
        });
        assert!(matches!(
            other,
            ImportError::UnsupportedTrack { track: 4, .. }
        ));
    }
}
