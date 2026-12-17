//! Second-subtitle controller for side-by-side comparison and translation (`[OWN]`).
//!
//! Supports opening ASS, SRT, `WebVTT`, or a subtitle track from an MKV container (reusing
//! `mkv-import`), O(log n) time-overlap matching via a precomputed interval index with
//! incremental updates and `line-class` integration (dialogue <-> dialogue, karaoke <-> karaoke
//! with same-style-first / same-role-second priority, `Template`/`Generated` excluded, and grid
//! filter scoping), Mode A (`ReferenceOnly`) and Mode B (`Editable`) with an isolated
//! [`DocumentController`] / [`ass_core::UndoHistory`], exact centisecond proportional `\k`
//! scaling, and zero-allocation steady-state panel caching.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod index;
pub mod karaoke_scale;
pub mod panel_cache;
pub mod vtt;

use ass_core::{
    AssEvent, AssTime, EditCommand, EventKind, EventTimeChange, ParseWarning, ScriptFile,
    parse_ass_bytes,
};
use autosave::{AtomicPublication, write_atomic_fast, write_atomic_metadata_with_publication};
use document::{CommitType, DiskStamp, DocumentController, DocumentError};
use mkv_import::{ImportError, ImportOutput, MultiTrackMode, import_tracks_with_warnings};
use mkv_subs::MkvError;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use thiserror::Error;

pub use index::{IntervalIndex, KaraokeRole, MatchGroup, MatchHit, style_name_hash};
pub use karaoke_scale::{build_use_timing_command, scale_karaoke_to_duration};
pub use line_class::{LineClass, LineClassIndex, LineFilter, StyleClassOverride};
pub use panel_cache::{CachedMatchRow, SecondSubPanelCache, format_ass_time_cs};
pub use vtt::{parse_vtt, parse_vtt_bytes, write_vtt};

#[inline]
fn script_event_count(script: &ScriptFile) -> usize {
    script
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count)
}

#[inline]
fn index_sync_key(doc: &DocumentController) -> (u64, u64, bool) {
    (
        doc.commit_id(),
        doc.non_text_revision(),
        doc.amended_text_line().is_some(),
    )
}

#[inline]
fn script_get_event(script: &ScriptFile, row: usize) -> Option<&AssEvent> {
    script.events_section().and_then(|s| s.get_event(row))
}

#[inline]
fn starts_with_keyword_ci(s: &str, kw: &[u8]) -> bool {
    let b = s.as_bytes();
    b.len() >= kw.len()
        && b[..kw.len()].eq_ignore_ascii_case(kw)
        && (b.len() == kw.len() || b[kw.len()].is_ascii_whitespace())
}

/// Operating mode for the second subtitle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SecondSubMode {
    /// Mode A (default): second file is never modified; no waveform markers, no video switch.
    #[default]
    ReferenceOnly,
    /// Mode B: second subtitle text, timing, and styles are editable with its own undo stack,
    /// waveform dashed markers + top-strip grab handles, and Main/Second video display toggle.
    Editable,
}

/// Which subtitle document the edit box and undo/redo currently target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EditTarget {
    #[default]
    Main,
    Second,
}

/// Which subtitle script is rendered onto the video preview (one at a time, never both).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoSubTarget {
    #[default]
    Main,
    Second,
}

/// Source format of the loaded second subtitle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecondSubFormat {
    Ass,
    Ssa,
    Srt,
    WebVtt,
    MkvTrack { track_number: u64 },
}

/// Typed, never-silent errors returned by `second-sub`.
#[derive(Debug, Error)]
pub enum SecondSubError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("subtitle format error: {0}")]
    Format(#[from] subtitle_formats::SubtitleFormatError),
    #[error("second subtitle file contains 0 events: {0}")]
    ZeroEvents(String),
    #[error("unsupported subtitle format for second subtitle: {0}")]
    UnsupportedFormat(String),
    #[error("MKV track import failed: {0}")]
    MkvImport(#[from] ImportError),
    #[error("MKV track {track_number} not found in {path}")]
    MkvTrackNotFound { path: String, track_number: u64 },
    #[error("MKV container error: {0}")]
    Mkv(String),
    #[error("second subtitle is in Reference-only mode and cannot be modified or saved")]
    ReadOnly,
    #[error("second subtitle has no file path; choose a destination path to save")]
    NoSavePath,
    #[error("document error: {0}")]
    Document(#[from] DocumentError),
    #[error("atomic save error: {0}")]
    Autosave(#[from] autosave::AutosaveError),
    #[error("event index {0} is out of range in second subtitle")]
    EventIndexOutOfRange(usize),
}

/// Loaded second subtitle script together with metadata and non-fatal parse warnings.
#[derive(Debug, Clone)]
pub struct LoadedSecondSub {
    pub script: ScriptFile,
    pub path: Option<PathBuf>,
    pub format: SecondSubFormat,
    pub warnings: Vec<String>,
}

/// Extended open result carrying charset encoding, BOM flag, disk stamp, and ASS warnings
/// for `SecondSubController::open_path` (`Opus #1`) without altering [`LoadedSecondSub`] layout.
#[derive(Debug, Clone)]
pub struct LoadedSecondSubWithMeta {
    pub loaded: LoadedSecondSub,
    pub encoding: String,
    pub has_bom: bool,
    pub disk_stamp: Option<DiskStamp>,
    pub parse_warnings: Vec<ParseWarning>,
}

/// Detects [`SecondSubFormat`] from a file extension.
#[must_use]
pub fn detect_format(path: &Path) -> Option<SecondSubFormat> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "ass" => Some(SecondSubFormat::Ass),
        "ssa" => Some(SecondSubFormat::Ssa),
        "srt" => Some(SecondSubFormat::Srt),
        "vtt" => Some(SecondSubFormat::WebVtt),
        _ => None,
    }
}

struct DecodedNonAss {
    script: ScriptFile,
    warnings: Vec<String>,
    encoding: String,
    has_bom: bool,
}

fn open_non_ass_text(bytes: &[u8], ext: &str) -> Result<DecodedNonAss, SecondSubError> {
    let opened = subtitle_formats::open_subtitle_bytes(
        bytes,
        ext,
        &subtitle_formats::OpenOptions::default(),
    )?;
    let has_bom = opened.script.has_bom;
    Ok(DecodedNonAss {
        script: opened.script,
        warnings: opened.warnings,
        encoding: opened.detected_encoding,
        has_bom,
    })
}

/// Opens a second subtitle from an `.ass`, `.ssa`, `.srt`, or `.vtt` file on disk, returning full
/// detected charset/BOM/`DiskStamp` metadata (`Opus #1`).
pub fn open_from_path_with_metadata(
    path: &Path,
) -> Result<LoadedSecondSubWithMeta, SecondSubError> {
    let format = detect_format(path)
        .ok_or_else(|| SecondSubError::UnsupportedFormat(path.display().to_string()))?;
    let (bytes, stamp) = DiskStamp::read(path)?;
    if matches!(
        format,
        SecondSubFormat::Ssa | SecondSubFormat::Srt | SecondSubFormat::WebVtt
    ) && subtitle_formats::is_invalid_binary_subtitle(&bytes)
    {
        return Err(SecondSubError::Format(
            subtitle_formats::SubtitleFormatError::ParseError(
                "binary file cannot be loaded as text subtitles".to_owned(),
            ),
        ));
    }

    let (script, warnings, encoding, has_bom, parse_warnings) = match format {
        SecondSubFormat::Ass => {
            let (outcome, enc) = parse_ass_bytes(&bytes);
            let warns = outcome
                .warnings
                .iter()
                .map(|w| format!("line {}: {}", w.line, w.message))
                .collect();
            (
                outcome.value,
                warns,
                enc.name.to_owned(),
                enc.has_bom,
                outcome.warnings,
            )
        }
        SecondSubFormat::Ssa => {
            let d = open_non_ass_text(&bytes, "ssa")?;
            (d.script, d.warnings, d.encoding, d.has_bom, Vec::new())
        }
        SecondSubFormat::Srt => {
            let d = open_non_ass_text(&bytes, "srt")?;
            (d.script, d.warnings, d.encoding, d.has_bom, Vec::new())
        }
        SecondSubFormat::WebVtt => {
            let d = open_non_ass_text(&bytes, "vtt")?;
            (d.script, d.warnings, d.encoding, d.has_bom, Vec::new())
        }
        SecondSubFormat::MkvTrack { .. } => {
            return Err(SecondSubError::UnsupportedFormat(
                path.display().to_string(),
            ));
        }
    };

    if script_event_count(&script) == 0 {
        return Err(SecondSubError::ZeroEvents(path.display().to_string()));
    }

    Ok(LoadedSecondSubWithMeta {
        loaded: LoadedSecondSub {
            script,
            path: Some(path.to_path_buf()),
            format,
            warnings,
        },
        encoding,
        has_bom,
        disk_stamp: Some(stamp),
        parse_warnings,
    })
}

/// Opens a second subtitle from an `.ass`, `.ssa`, `.srt`, or `.vtt` file on disk.
///
/// ASS/SSA files retain their own `[V4+ Styles]` and `PlayResX`/`PlayResY`.
/// SRT and `WebVTT` files use default ASS styles.
/// Never fails silently on 0-event files.
pub fn open_from_path(path: &Path) -> Result<LoadedSecondSub, SecondSubError> {
    open_from_path_with_metadata(path).map(|m| m.loaded)
}

/// Opens a single subtitle track from a Matroska (`.mkv`/`.mks`) file by reusing `mkv-import`.
pub fn open_from_mkv_track(
    mkv_path: &Path,
    track_number: u64,
) -> Result<LoadedSecondSub, SecondSubError> {
    let file = File::open(mkv_path)?;
    let mut reader = BufReader::new(file);
    let (output, raw_warnings) = match import_tracks_with_warnings(
        &mut reader,
        &[track_number],
        MultiTrackMode::SeparateScripts,
    ) {
        Ok(res) => res,
        Err(ImportError::Mkv(MkvError::TrackNotFound(_))) => {
            return Err(SecondSubError::MkvTrackNotFound {
                path: mkv_path.display().to_string(),
                track_number,
            });
        }
        Err(err) => return Err(SecondSubError::MkvImport(err)),
    };

    let script = match output {
        ImportOutput::Merged(s) => s,
        ImportOutput::Separate(mut list) => {
            if let Some((_, s)) = list.pop() {
                s
            } else {
                return Err(SecondSubError::ZeroEvents(mkv_path.display().to_string()));
            }
        }
    };

    if script_event_count(&script) == 0 {
        return Err(SecondSubError::ZeroEvents(mkv_path.display().to_string()));
    }

    let warnings = raw_warnings;

    Ok(LoadedSecondSub {
        script,
        path: None,
        format: SecondSubFormat::MkvTrack { track_number },
        warnings,
    })
}

fn encode_script_for_dest(
    script: &ScriptFile,
    format: SecondSubFormat,
    encoding: &str,
    has_bom: bool,
) -> Result<(Vec<u8>, &'static str, bool), SecondSubError> {
    match format {
        SecondSubFormat::WebVtt => {
            let text = write_vtt(script);
            let bytes = subtitle_formats::encode_text_strict(&text, "UTF-8", has_bom)?;
            Ok((bytes, "UTF-8", has_bom))
        }
        SecondSubFormat::Srt => {
            let opts = subtitle_formats::WriteOptions {
                encoding: encoding.to_owned(),
                ..subtitle_formats::WriteOptions::default()
            };
            let bytes = subtitle_formats::write_subtitle_bytes_with_bom(
                script,
                subtitle_formats::SubtitleFormat::Srt,
                &opts,
                has_bom,
            )?;
            Ok((bytes, "", has_bom))
        }
        SecondSubFormat::Ssa => {
            let opts = subtitle_formats::WriteOptions {
                encoding: encoding.to_owned(),
                ..subtitle_formats::WriteOptions::default()
            };
            let bytes = subtitle_formats::write_subtitle_bytes_with_bom(
                script,
                subtitle_formats::SubtitleFormat::Ssa,
                &opts,
                has_bom,
            )?;
            Ok((bytes, "", has_bom))
        }
        SecondSubFormat::Ass | SecondSubFormat::MkvTrack { .. } => {
            let opts = subtitle_formats::WriteOptions {
                encoding: encoding.to_owned(),
                ..subtitle_formats::WriteOptions::default()
            };
            let bytes = subtitle_formats::write_subtitle_bytes_with_bom(
                script,
                subtitle_formats::SubtitleFormat::Ass,
                &opts,
                has_bom,
            )?;
            Ok((bytes, "", has_bom))
        }
    }
}

/// Writes `script` atomically to `dest`, using the format inferred from `dest` (defaulting to ASS).
pub fn save_script_to_path(script: &ScriptFile, dest: &Path) -> Result<(), SecondSubError> {
    let format = detect_format(dest).unwrap_or(SecondSubFormat::Ass);
    let (bytes, _, _) = encode_script_for_dest(script, format, "UTF-8", script.has_bom)?;
    let _meta = write_atomic_fast(dest, &bytes)?;
    Ok(())
}

/// Complete state controller for an open second subtitle.
///
/// Owns an independent [`DocumentController`] (separate [`ass_core::UndoHistory`], dirty flag,
/// and save path), a precomputed [`IntervalIndex`], incremental [`LineClassIndex`] for the
/// second subtitle, cached main-script [`LineClass`] vector, active [`LineFilter`], mode/target
/// switches, and reusable scratch buffers for zero-allocation hot-path matching.
pub struct SecondSubController {
    /// Completely isolated document + undo stack for the second subtitle.
    pub doc: DocumentController,
    /// Current file path on disk (for saving in ASS/SRT/VTT).
    pub path: Option<PathBuf>,
    /// Current mode (default: [`SecondSubMode::ReferenceOnly`]).
    pub mode: SecondSubMode,
    /// Active edit-box target (always [`EditTarget::Main`] in `ReferenceOnly` mode).
    pub edit_target: EditTarget,
    /// Active video subtitle target (always [`VideoSubTarget::Main`] in `ReferenceOnly` mode).
    pub video_target: VideoSubTarget,
    /// Source format of the loaded second subtitle.
    pub format: SecondSubFormat,
    /// Original MKV path if loaded from an MKV track.
    pub mkv_source: Option<(PathBuf, u64)>,
    /// Non-fatal warnings from opening.
    pub warnings: Vec<String>,
    /// Precomputed interval index for O(log n) time-overlap matching.
    pub index: IntervalIndex,
    /// Optional plugged-in group classification for main-script rows.
    main_groups: Vec<MatchGroup>,
    /// Optional `line-class` classification index for the second subtitle (incl. its own overrides).
    second_class: Option<LineClassIndex>,
    /// Preserved non-`Auto` per-style overrides so `sync_index` / `undo` never wipes them.
    second_style_overrides: Vec<(String, StyleClassOverride)>,
    /// Cached per-row [`LineClass`] for the main subtitle (updated incrementally per row).
    main_classes: Vec<LineClass>,
    /// Last main-script classification revision synced via [`Self::sync_main_classes_if_changed`].
    main_classes_rev: Option<u64>,
    /// Active grid line filter (`All` / `Dialogue` / `Karaoke`) scoping matches (Rule 5).
    active_filter: LineFilter,
    /// Last `(commit_id, non_text_revision, amend_text_active)` synchronized into `index`.
    last_indexed_state: (u64, u64, bool),
    /// Monotonic revision counter bumped whenever the second-subtitle content or index is updated,
    /// used by [`SecondSubPanelCache`] so consecutive keystrokes never freeze the preview (`[C3]`).
    amend_revision: u64,
    /// Reusable scratch vector for zero-alloc queries.
    match_scratch: Vec<MatchHit>,
    /// Last commit ID enqueued for background autosave.
    pub autosave_enqueued_commit: Option<u64>,
    /// Whether the grid "Second" column is visible (default `false`).
    pub show_grid_column: bool,
}

impl SecondSubController {
    /// Creates an unclassified controller from a [`LoadedSecondSub`] in Mode A (`ReferenceOnly`).
    #[must_use]
    pub fn from_loaded(loaded: LoadedSecondSub) -> Self {
        let doc = DocumentController::new(loaded.script);
        let mut index = IntervalIndex::new();
        index.rebuild_from_script(doc.script());
        let sync_state = index_sync_key(&doc);
        Self {
            doc,
            path: loaded.path,
            mode: SecondSubMode::ReferenceOnly,
            edit_target: EditTarget::Main,
            video_target: VideoSubTarget::Main,
            format: loaded.format,
            mkv_source: None,
            warnings: loaded.warnings,
            index,
            main_groups: Vec::new(),
            second_class: None,
            second_style_overrides: Vec::new(),
            main_classes: Vec::new(),
            main_classes_rev: None,
            active_filter: LineFilter::All,
            last_indexed_state: sync_state,
            amend_revision: 0,
            match_scratch: Vec::with_capacity(8),
            autosave_enqueued_commit: None,
            show_grid_column: false,
        }
    }

    /// Creates a `line-class`-classified controller from a [`LoadedSecondSub`] in Mode A
    /// (`ReferenceOnly`), classifying the second script with its own per-style overrides.
    #[must_use]
    pub fn from_loaded_classified(loaded: LoadedSecondSub) -> Self {
        let doc = DocumentController::new(loaded.script);
        let second_class = LineClassIndex::from_script(doc.script());
        let mut index = IntervalIndex::new();
        index.rebuild_from_script_classified(doc.script(), second_class.classes());
        let sync_state = index_sync_key(&doc);
        Self {
            doc,
            path: loaded.path,
            mode: SecondSubMode::ReferenceOnly,
            edit_target: EditTarget::Main,
            video_target: VideoSubTarget::Main,
            format: loaded.format,
            mkv_source: None,
            warnings: loaded.warnings,
            index,
            main_groups: Vec::new(),
            second_class: Some(second_class),
            second_style_overrides: Vec::new(),
            main_classes: Vec::new(),
            main_classes_rev: None,
            active_filter: LineFilter::All,
            last_indexed_state: sync_state,
            amend_revision: 0,
            match_scratch: Vec::with_capacity(8),
            autosave_enqueued_commit: None,
            show_grid_column: false,
        }
    }

    /// Creates a controller directly from an in-memory [`ScriptFile`] (fast unclassified path).
    #[must_use]
    pub fn from_script(script: ScriptFile, path: Option<PathBuf>, format: SecondSubFormat) -> Self {
        Self::from_loaded(LoadedSecondSub {
            script,
            path,
            format,
            warnings: Vec::new(),
        })
    }

    /// Creates a `line-class`-classified controller directly from an in-memory [`ScriptFile`].
    #[must_use]
    pub fn from_script_classified(
        script: ScriptFile,
        path: Option<PathBuf>,
        format: SecondSubFormat,
    ) -> Self {
        Self::from_loaded_classified(LoadedSecondSub {
            script,
            path,
            format,
            warnings: Vec::new(),
        })
    }

    /// Opens a second subtitle from a file path (`.ass`, `.ssa`, `.srt`, `.vtt`) with full
    /// `line-class` classification and charset/BOM/`DiskStamp` metadata tracking (`Opus #1`).
    pub fn open_path(path: &Path) -> Result<Self, SecondSubError> {
        let meta = open_from_path_with_metadata(path)?;
        let mut ctrl = Self::from_loaded_classified(meta.loaded);
        if let Some(stamp) = meta.disk_stamp {
            ctrl.doc.associate_open_file_with_metadata(
                path,
                stamp,
                &meta.encoding,
                meta.has_bom,
                meta.parse_warnings,
            );
        } else {
            ctrl.doc.set_encoding_metadata(&meta.encoding, meta.has_bom);
        }
        Ok(ctrl)
    }

    /// Opens a second subtitle track from an MKV container with full `line-class` classification.
    pub fn open_mkv_track(mkv_path: &Path, track_number: u64) -> Result<Self, SecondSubError> {
        let loaded = open_from_mkv_track(mkv_path, track_number)?;
        let mut ctrl = Self::from_loaded_classified(loaded);
        ctrl.mkv_source = Some((mkv_path.to_path_buf(), track_number));
        Ok(ctrl)
    }

    /// Enables `line-class` classification on an existing controller (no-op if already enabled).
    pub fn enable_line_classification(&mut self) {
        if self.second_class.is_none() {
            let cls = LineClassIndex::from_script(self.doc.script());
            self.index
                .rebuild_from_script_classified(self.doc.script(), cls.classes());
            self.second_class = Some(cls);
            self.last_indexed_state = index_sync_key(&self.doc);
        }
    }

    /// Returns the second subtitle's [`LineClassIndex`], if classification is enabled.
    #[inline]
    #[must_use]
    pub const fn second_class_index(&self) -> Option<&LineClassIndex> {
        self.second_class.as_ref()
    }

    /// Locked to [`StyleClassOverride::Auto`] per `W18-UI-14`: keeps classification automatic and
    /// ignores manual overrides while preserving the public method signature for downstream stages.
    pub fn set_second_style_override(&mut self, style: &str, mode: StyleClassOverride) {
        let _ = (style, mode);
        self.second_style_overrides.clear();
        self.enable_line_classification();
    }

    /// Syncs main-script [`LineClass`] values from `main_class` (reusing buffer capacity;
    /// bumps `index.revision()` only when classes actually changed).
    pub fn sync_main_classes_from(&mut self, main_class: &LineClassIndex) {
        let src = main_class.classes();
        if self.main_classes.as_slice() == src {
            return;
        }
        self.main_classes_rev = None;
        self.main_classes.clear();
        self.main_classes.extend_from_slice(src);
        self.index.bump_revision();
    }

    /// Syncs main-script [`LineClass`] values only when `main_rev` changed (O(1) no-op on
    /// steady frames, skipping the O(N) slice comparison).
    #[inline]
    pub fn sync_main_classes_if_changed(&mut self, main_rev: u64, src: &[LineClass]) {
        if self.main_classes_rev == Some(main_rev) && self.main_classes.len() == src.len() {
            return;
        }
        self.main_classes_rev = Some(main_rev);
        if self.main_classes.as_slice() == src {
            return;
        }
        self.main_classes.clear();
        self.main_classes.extend_from_slice(src);
        self.index.bump_revision();
    }

    /// Incrementally updates a single main-script row's [`LineClass`] in O(1) with **zero heap
    /// allocations** (bumps `index.revision()` only if the class changed).
    #[inline]
    pub fn update_main_row_class(&mut self, row: usize, cls: LineClass) {
        if let Some(slot) = self.main_classes.get_mut(row)
            && *slot != cls
        {
            *slot = cls;
            self.index.bump_revision();
        }
    }

    /// Incrementally updates a single edited row in the second subtitle (reclassifies via
    /// [`LineClassIndex::update_line_fields_with_times`] and updates [`IntervalIndex::update_row_classified`])
    /// with **zero heap allocations** and no full rebuild.
    #[inline]
    pub fn update_second_row(&mut self, row: usize) {
        let Some(ev) = script_get_event(self.doc.script(), row) else {
            return;
        };
        let effective_text = self
            .doc
            .effective_event_text(row)
            .unwrap_or_else(|| ev.text());
        let start_cs = ev.start().as_cs();
        let end_cs = ev.end().as_cs();
        if let Some(ref mut sec_cls) = self.second_class {
            let class_changed = sec_cls.update_line_fields_with_times(
                row,
                ev.style(),
                ev.effect(),
                effective_text,
                Some((start_cs, end_cs)),
            );
            let cls = sec_cls.class_of(row).unwrap_or(LineClass::Dialogue);
            let sh = style_name_hash(ev.style());
            self.index
                .update_row_classified(row, start_cs, end_cs, cls, sh);
            if class_changed {
                // Re-sync classifications in case a style's karaoke majority flipped sibling rows.
                self.index
                    .apply_classifications(sec_cls.classes(), self.doc.script());
            }
        } else {
            self.index.update_row(row, start_cs, end_cs, None);
        }
        self.last_indexed_state = index_sync_key(&self.doc);
        self.amend_revision = self.amend_revision.wrapping_add(1);
    }

    /// Monotonic revision counter incremented on every second-subtitle mutation or index sync.
    #[inline]
    #[must_use]
    pub const fn amend_revision(&self) -> u64 {
        self.amend_revision
    }

    /// Sets the active grid [`LineFilter`] (`All` / `Dialogue` / `Karaoke`) scoping panel and
    /// `"Second"` column matches (Rule 5). Zero heap allocations.
    #[inline]
    pub fn set_active_line_filter(&mut self, filter: LineFilter) {
        if self.active_filter != filter {
            self.active_filter = filter;
            self.index.bump_revision();
        }
    }

    /// Returns the currently active grid [`LineFilter`].
    #[inline]
    #[must_use]
    pub const fn active_line_filter(&self) -> LineFilter {
        self.active_filter
    }

    /// Switches between Mode A (`ReferenceOnly`) and Mode B (`Editable`).
    ///
    /// Switching back to `ReferenceOnly` resets `edit_target` and `video_target` to `Main`.
    pub fn set_mode(&mut self, mode: SecondSubMode) {
        self.mode = mode;
        if mode == SecondSubMode::ReferenceOnly {
            self.edit_target = EditTarget::Main;
            self.video_target = VideoSubTarget::Main;
        }
    }

    /// Sets the edit-box target; ignored if in `ReferenceOnly` mode.
    pub fn set_edit_target(&mut self, target: EditTarget) {
        if self.mode == SecondSubMode::Editable {
            self.edit_target = target;
        } else {
            self.edit_target = EditTarget::Main;
        }
    }

    /// Sets the video subtitle target; ignored if in `ReferenceOnly` mode.
    pub fn set_video_target(&mut self, target: VideoSubTarget) {
        if self.mode == SecondSubMode::Editable {
            self.video_target = target;
        } else {
            self.video_target = VideoSubTarget::Main;
        }
    }

    /// Returns `true` if the second subtitle is in Editable mode and has unsaved edits.
    #[inline]
    #[must_use]
    pub fn has_unsaved_changes(&self) -> bool {
        self.mode == SecondSubMode::Editable
            && (self.doc.is_dirty() || self.doc.amended_text_line().is_some())
    }

    /// Single-call hook to plug in per-line matching groups.
    ///
    /// Pass `main_groups` for the main script and `second_groups` for the second script.
    /// `Template` and `Generated` lines should be mapped to [`MatchGroup::Excluded`].
    pub fn set_group_filter(&mut self, main_groups: &[MatchGroup], second_groups: &[MatchGroup]) {
        let main_changed =
            !self.main_classes.is_empty() || self.main_groups.as_slice() != main_groups;
        self.main_classes.clear();
        self.main_classes_rev = None;
        self.main_groups.clear();
        self.main_groups.extend_from_slice(main_groups);
        let rev_before = self.index.revision();
        self.index.set_groups(second_groups);
        if main_changed && self.index.revision() == rev_before {
            self.index.bump_revision();
        }
    }

    #[inline]
    fn resolve_main_query(
        &self,
        main_row: usize,
        main_ev: &AssEvent,
    ) -> (MatchGroup, KaraokeRole, u32) {
        let (raw_group, role) = if let Some(&cls) = self.main_classes.get(main_row) {
            (
                MatchGroup::from_line_class(cls),
                KaraokeRole::from_line_class(cls),
            )
        } else if let Some(&g) = self.main_groups.get(main_row) {
            (g, KaraokeRole::None)
        } else if self.second_class.is_some() {
            // Fallback intrinsic classification if main_classes wasn't synced yet.
            let eff = main_ev.effect().trim();
            if main_ev.kind() == EventKind::Comment
                || starts_with_keyword_ci(eff, b"template")
                || starts_with_keyword_ci(eff, b"code")
                || eff.eq_ignore_ascii_case("fx")
            {
                (MatchGroup::Excluded, KaraokeRole::None)
            } else if eff.eq_ignore_ascii_case("karaoke")
                || line_class::has_karaoke_override_tag(main_ev.text())
            {
                (MatchGroup::Karaoke, KaraokeRole::Karaoke)
            } else {
                (MatchGroup::Dialogue, KaraokeRole::None)
            }
        } else {
            (
                MatchGroup::default_for_kind(main_ev.kind()),
                KaraokeRole::None,
            )
        };

        let group = match self.active_filter {
            LineFilter::All => raw_group,
            LineFilter::Dialogue => {
                if raw_group == MatchGroup::Dialogue {
                    MatchGroup::Dialogue
                } else {
                    MatchGroup::Excluded
                }
            }
            LineFilter::Karaoke => {
                if raw_group == MatchGroup::Karaoke {
                    MatchGroup::Karaoke
                } else {
                    MatchGroup::Excluded
                }
            }
        };

        let style_hash = if matches!(group, MatchGroup::Karaoke) {
            style_name_hash(main_ev.style())
        } else {
            0
        };
        (group, role, style_hash)
    }

    /// Ensures the interval index (and `second_class` when enabled) is up to date with `self.doc`.
    /// O(1) no-op when `(commit_id, non_text_revision, amended_text_line().is_some())` has not changed.
    #[inline]
    pub fn sync_index(&mut self) {
        let state = index_sync_key(&self.doc);
        if state == self.last_indexed_state {
            return;
        }
        if let Some(ref mut sec_cls) = self.second_class {
            *sec_cls = LineClassIndex::from_script(self.doc.script());
            if let Some((amend_idx, amend_txt)) = self.doc.amended_text_line()
                && let Some(ev) = script_get_event(self.doc.script(), amend_idx)
            {
                sec_cls.update_line_fields(amend_idx, ev.style(), ev.effect(), amend_txt);
            }
            self.index
                .rebuild_from_script_classified(self.doc.script(), sec_cls.classes());
        } else {
            self.index.rebuild_from_script(self.doc.script());
        }
        self.last_indexed_state = state;
        self.amend_revision = self.amend_revision.wrapping_add(1);
    }

    /// Queries all matching second-subtitle lines for `main_ev` at `main_row`, sorted by
    /// karaoke style/role priority (Rules 1–3) then best overlap first.
    /// Zero allocation when `out` has sufficient capacity.
    #[inline]
    pub fn match_for_main_event_into(
        &self,
        main_row: usize,
        main_ev: &AssEvent,
        out: &mut Vec<MatchHit>,
    ) {
        let (group, role, style_hash) = self.resolve_main_query(main_row, main_ev);
        self.index.query_overlaps_classified_into(
            main_ev.start().as_cs(),
            main_ev.end().as_cs(),
            group,
            role,
            style_hash,
            out,
        );
    }

    /// Queries all matching second-subtitle lines into internal scratch and returns the slice.
    pub fn match_for_main_event(&mut self, main_row: usize, main_ev: &AssEvent) -> &[MatchHit] {
        self.sync_index();
        let (group, role, style_hash) = self.resolve_main_query(main_row, main_ev);
        self.index.query_overlaps_classified_into(
            main_ev.start().as_cs(),
            main_ev.end().as_cs(),
            group,
            role,
            style_hash,
            &mut self.match_scratch,
        );
        &self.match_scratch
    }

    /// Returns the single best overlapping match for a main event (zero heap allocation).
    #[inline]
    #[must_use]
    pub fn best_match_for_main_event(
        &self,
        main_row: usize,
        main_ev: &AssEvent,
    ) -> Option<MatchHit> {
        let (group, role, style_hash) = self.resolve_main_query(main_row, main_ev);
        self.index.best_match_classified(
            main_ev.start().as_cs(),
            main_ev.end().as_cs(),
            group,
            role,
            style_hash,
        )
    }

    /// Returns the best matched second-subtitle text for a main event (zero heap allocation).
    #[inline]
    #[must_use]
    pub fn best_match_text_for_main_event(
        &self,
        main_row: usize,
        main_ev: &AssEvent,
    ) -> Option<(usize, &str)> {
        let hit = self.best_match_for_main_event(main_row, main_ev)?;
        if let Some(text) = self.doc.effective_event_text(hit.second_row) {
            return Some((hit.second_row, text));
        }
        let ev = script_get_event(self.doc.script(), hit.second_row)?;
        Some((hit.second_row, ev.text()))
    }

    /// Button 1: builds a single-undo-step command copying the best-matched second-subtitle
    /// line's text into `main_row` of the main script.
    #[must_use]
    pub fn build_copy_text_to_main_cmd(
        &self,
        main_script: &ScriptFile,
        main_row: usize,
        override_second_row: Option<usize>,
    ) -> Option<EditCommand> {
        let main_ev = script_get_event(main_script, main_row)?;
        let sec_row = match override_second_row {
            Some(r) => r,
            None => {
                self.best_match_for_main_event(main_row, main_ev)?
                    .second_row
            }
        };
        let sec_ev = script_get_event(self.doc.script(), sec_row)?;
        let sec_text = self
            .doc
            .effective_event_text(sec_row)
            .unwrap_or_else(|| sec_ev.text());
        let after = edit_ops::copy_text_body(main_ev.text(), sec_text)?;
        Some(EditCommand::ModifyEventText {
            index: main_row,
            before: main_ev.text().to_owned(),
            after,
        })
    }

    /// Button 2: builds a single-undo-step command applying the matched second-subtitle line's
    /// start/end timing to `main_row` of the main script, proportionally scaling `\k` tags if
    /// present.
    #[must_use]
    pub fn build_use_second_timing_for_main_cmd(
        &self,
        main_script: &ScriptFile,
        main_row: usize,
        override_second_row: Option<usize>,
    ) -> Option<EditCommand> {
        let main_ev = script_get_event(main_script, main_row)?;
        let sec_row = match override_second_row {
            Some(r) => r,
            None => {
                self.best_match_for_main_event(main_row, main_ev)?
                    .second_row
            }
        };
        let sec_ev = script_get_event(self.doc.script(), sec_row)?;
        Some(build_use_timing_command(
            main_row,
            main_ev,
            sec_ev.start(),
            sec_ev.end(),
        ))
    }

    /// Button 3 (Mode B only): applies `main_row`'s start/end timing to the matched second
    /// subtitle line in one undo step on the **second** undo stack, proportionally scaling `\k`
    /// tags if present.
    pub fn apply_main_timing_to_second(
        &mut self,
        main_script: &ScriptFile,
        main_row: usize,
        override_second_row: Option<usize>,
    ) -> Result<Option<usize>, SecondSubError> {
        if self.mode != SecondSubMode::Editable {
            return Err(SecondSubError::ReadOnly);
        }
        self.sync_index();
        let Some(main_ev) = script_get_event(main_script, main_row) else {
            return Ok(None);
        };
        let sec_row = match override_second_row {
            Some(r) => r,
            None => match self.best_match_for_main_event(main_row, main_ev) {
                Some(hit) => hit.second_row,
                None => return Ok(None),
            },
        };
        let Some(sec_ev) = script_get_event(self.doc.script(), sec_row) else {
            return Err(SecondSubError::EventIndexOutOfRange(sec_row));
        };
        let cmd = build_use_timing_command(sec_row, sec_ev, main_ev.start(), main_ev.end());
        self.doc.commit(
            "Use main timing",
            cmd,
            CommitType::TIMES.union(CommitType::TEXT),
        )?;
        self.update_second_row(sec_row);
        Ok(Some(sec_row))
    }

    /// Multi-row variant of [`Self::apply_main_timing_to_second`] (`[H6]`): applies each selected
    /// main row's timing to its best-matched second-subtitle row in a single atomic undo step on
    /// the second undo stack (deduplicating repeated matches to the same second row).
    pub fn apply_main_timings_to_second(
        &mut self,
        main_script: &ScriptFile,
        main_rows: &[usize],
    ) -> Result<Vec<usize>, SecondSubError> {
        if self.mode != SecondSubMode::Editable {
            return Err(SecondSubError::ReadOnly);
        }
        self.sync_index();
        let mut seen_sec: Vec<usize> = Vec::with_capacity(main_rows.len());
        let mut cmds: Vec<EditCommand> = Vec::with_capacity(main_rows.len());
        for &main_row in main_rows {
            let Some(main_ev) = script_get_event(main_script, main_row) else {
                continue;
            };
            let Some(hit) = self.best_match_for_main_event(main_row, main_ev) else {
                continue;
            };
            if seen_sec.contains(&hit.second_row) {
                continue;
            }
            let Some(sec_ev) = script_get_event(self.doc.script(), hit.second_row) else {
                continue;
            };
            seen_sec.push(hit.second_row);
            cmds.push(build_use_timing_command(
                hit.second_row,
                sec_ev,
                main_ev.start(),
                main_ev.end(),
            ));
        }
        if cmds.is_empty() {
            return Ok(Vec::new());
        }
        let batch = if cmds.len() == 1 {
            cmds.remove(0)
        } else {
            EditCommand::Batch(cmds)
        };
        self.doc.commit(
            "Use main timing",
            batch,
            CommitType::TIMES.union(CommitType::TEXT),
        )?;
        if seen_sec.len() == 1 {
            self.update_second_row(seen_sec[0]);
        } else {
            self.sync_index();
        }
        Ok(seen_sec)
    }

    /// Applies an edit command to the second subtitle (rejected in `ReferenceOnly` mode).
    pub fn commit_edit(
        &mut self,
        cmd: EditCommand,
        commit_type: CommitType,
        description: &str,
    ) -> Result<u64, SecondSubError> {
        if self.mode != SecondSubMode::Editable {
            return Err(SecondSubError::ReadOnly);
        }
        // Fast incremental single-row path for single-line text, event, or timing edits.
        let single_row = match &cmd {
            EditCommand::ModifyEventText { index, .. } | EditCommand::ModifyEvent { index, .. } => {
                Some(*index)
            }
            EditCommand::ModifyEventTime(change) => Some(change.index),
            EditCommand::ModifyEventTimes(changes) if changes.len() == 1 => Some(changes[0].index),
            _ => None,
        };
        let touches_events_or_meta = cmd_touches_events_or_meta(&cmd);
        let cid = self.doc.commit(description, cmd, commit_type)?;
        if let Some(row) = single_row {
            self.update_second_row(row);
        } else if commit_type.contains(CommitType::TIMES)
            || commit_type.contains(CommitType::ORDER)
            || (self.second_class.is_some()
                && (commit_type.contains(CommitType::TEXT)
                    || commit_type.contains(CommitType::STYLES)
                    || touches_events_or_meta))
        {
            self.sync_index();
        } else {
            self.last_indexed_state = index_sync_key(&self.doc);
        }
        Ok(cid)
    }

    /// Undoes one step on the **second** subtitle's independent undo stack.
    pub fn undo(&mut self) -> Result<bool, SecondSubError> {
        if self.mode != SecondSubMode::Editable {
            return Err(SecondSubError::ReadOnly);
        }
        let undone = self.doc.undo()?.is_some();
        if undone {
            self.sync_index();
        }
        Ok(undone)
    }

    /// Redoes one step on the **second** subtitle's independent undo stack.
    pub fn redo(&mut self) -> Result<bool, SecondSubError> {
        if self.mode != SecondSubMode::Editable {
            return Err(SecondSubError::ReadOnly);
        }
        let redone = self.doc.redo()?.is_some();
        if redone {
            self.sync_index();
        }
        Ok(redone)
    }

    /// Active output character encoding label for the second subtitle.
    #[inline]
    #[must_use]
    pub fn encoding(&self) -> &str {
        self.doc.encoding()
    }

    /// Originally detected or last persisted encoding label on disk.
    #[inline]
    #[must_use]
    pub fn detected_encoding(&self) -> &str {
        self.doc.detected_encoding()
    }

    /// Whether the second subtitle uses a BOM.
    #[inline]
    #[must_use]
    pub fn has_bom(&self) -> bool {
        self.doc.has_bom()
    }

    /// Last observed file metadata stamp on disk, if opened or saved on disk.
    #[inline]
    #[must_use]
    pub const fn disk_stamp(&self) -> Option<&DiskStamp> {
        self.doc.disk_stamp()
    }

    /// Updates character encoding and BOM metadata on the underlying second subtitle document.
    pub fn set_encoding_metadata(&mut self, encoding: &str, has_bom: bool) {
        self.doc.set_encoding_metadata(encoding, has_bom);
    }

    /// Non-destructive pre-save representability check against `target_encoding` (defaults to
    /// `self.encoding()`), including any pending un-flushed amend text (`Opus #1`).
    pub fn check_save_encoding_lossless(
        &self,
        target_encoding: Option<&str>,
    ) -> Result<(), SecondSubError> {
        self.doc.check_save_encoding_lossless(target_encoding)?;
        Ok(())
    }

    /// Saves the second subtitle to its current path (Mode B only), preserving its tracked
    /// encoding and BOM without silent lossy substitution.
    pub fn save(&mut self) -> Result<PathBuf, SecondSubError> {
        if self.mode != SecondSubMode::Editable {
            return Err(SecondSubError::ReadOnly);
        }
        let dest = self.path.clone().ok_or(SecondSubError::NoSavePath)?;
        self.save_as(&dest)?;
        Ok(dest)
    }

    /// Saves the second subtitle atomically to `dest` under explicit `encoding` and `has_bom` ONLY
    /// when every character is strictly representable (`Opus #1`).
    pub fn save_as_strict(
        &mut self,
        dest: &Path,
        encoding: &str,
        has_bom: bool,
    ) -> Result<(), SecondSubError> {
        self.save_as_strict_with_publication(dest, encoding, has_bom, AtomicPublication::Replace)
    }

    /// Strict Save As with the observed destination publication policy.
    pub fn save_as_strict_with_publication(
        &mut self,
        dest: &Path,
        encoding: &str,
        has_bom: bool,
        publication: AtomicPublication,
    ) -> Result<(), SecondSubError> {
        if self.mode != SecondSubMode::Editable {
            return Err(SecondSubError::ReadOnly);
        }
        let format = detect_format(dest).unwrap_or(SecondSubFormat::Ass);
        if format == SecondSubFormat::Ass {
            self.doc.save_as_strict_with_publication(
                dest,
                encoding,
                has_bom,
                false,
                publication,
            )?;
        } else {
            let snap = self.doc.snapshot_script_with_pending_amend();
            let (bytes, fixed_enc, saved_bom) =
                encode_script_for_dest(&snap, format, encoding, has_bom)?;
            let meta = write_atomic_metadata_with_publication(dest, &bytes, false, publication)?;
            self.doc.flush_amend()?;
            let eff_enc = if fixed_enc.is_empty() {
                encoding
            } else {
                fixed_enc
            };
            self.doc.mark_saved_at_with_bom(
                dest,
                eff_enc,
                saved_bom,
                Some(DiskStamp::from_bytes(&meta, bytes)),
            );
        }
        self.path = Some(dest.to_path_buf());
        self.format = format;
        Ok(())
    }

    /// Saves the second subtitle to `dest` (Mode B only), preserving its active encoding & BOM.
    pub fn save_as(&mut self, dest: &Path) -> Result<(), SecondSubError> {
        self.save_as_with_publication(dest, AtomicPublication::Replace)
    }

    /// Saves Second with its active encoding and the observed destination publication policy.
    pub fn save_as_with_publication(
        &mut self,
        dest: &Path,
        publication: AtomicPublication,
    ) -> Result<(), SecondSubError> {
        let enc = self.doc.encoding().to_owned();
        let bom = self.doc.has_bom();
        self.save_as_strict_with_publication(dest, &enc, bom, publication)
    }

    /// Records an external save (such as encoded non-UTF-8 `save_as_utf8`) so `path`, `format`,
    /// and `doc.is_dirty()` stay in sync without re-serializing via UTF-8.
    pub fn mark_saved_at_path(
        &mut self,
        dest: &Path,
        format: SecondSubFormat,
        encoding: &str,
        stamp: Option<DiskStamp>,
    ) {
        self.doc.mark_saved_at(dest, encoding, stamp);
        self.path = Some(dest.to_path_buf());
        self.format = format;
    }

    /// Records an external save including explicit BOM status (`Opus #1`).
    pub fn mark_saved_at_path_with_bom(
        &mut self,
        dest: &Path,
        format: SecondSubFormat,
        encoding: &str,
        has_bom: bool,
        stamp: Option<DiskStamp>,
    ) {
        self.doc
            .mark_saved_at_with_bom(dest, encoding, has_bom, stamp);
        self.path = Some(dest.to_path_buf());
        self.format = format;
    }

    /// Updates a single row's start/end timing directly (e.g. from waveform drag commit in Mode B).
    pub fn commit_row_timing_ms(
        &mut self,
        row: usize,
        start_ms: i64,
        end_ms: i64,
    ) -> Result<(), SecondSubError> {
        if self.mode != SecondSubMode::Editable {
            return Err(SecondSubError::ReadOnly);
        }
        let Some(ev) = script_get_event(self.doc.script(), row) else {
            return Err(SecondSubError::EventIndexOutOfRange(row));
        };
        let new_start = AssTime::from_ms_rounded(u64::try_from(start_ms.max(0)).unwrap_or(0));
        let new_end =
            AssTime::from_ms_rounded(u64::try_from(end_ms.max(start_ms).max(0)).unwrap_or(0));
        let cmd = EditCommand::ModifyEventTimes(vec![EventTimeChange {
            index: row,
            before_start: ev.start(),
            before_end: ev.end(),
            after_start: new_start,
            after_end: new_end,
        }]);
        self.doc
            .commit("Adjust second subtitle timing", cmd, CommitType::TIMES)?;
        self.update_second_row(row);
        Ok(())
    }
}

fn cmd_touches_events_or_meta(cmd: &EditCommand) -> bool {
    match cmd {
        EditCommand::ModifyEvent { .. }
        | EditCommand::ModifyEventText { .. }
        | EditCommand::ModifyEventTime(_)
        | EditCommand::ModifyEventTimes(_)
        | EditCommand::InsertEvent { .. }
        | EditCommand::DeleteEvent { .. }
        | EditCommand::DeleteEvents(_)
        | EditCommand::PermuteEvents(_)
        | EditCommand::InsertStyle { .. }
        | EditCommand::DeleteStyle { .. }
        | EditCommand::ModifyStyle { .. } => true,
        EditCommand::Batch(cmds) => cmds.iter().any(cmd_touches_events_or_meta),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::{AssTime, parse_ass};
    use std::fs;

    fn sample_script(lines: &[(u32, u32, &str)]) -> ScriptFile {
        let mut s = ScriptFile::new_default();
        let sec = s.ensure_events_section_mut();
        for (i, &(st, en, txt)) in lines.iter().enumerate() {
            sec.insert_event(
                i,
                AssEvent::dialogue(AssTime::from_cs(st), AssTime::from_cs(en), txt.to_owned()),
            );
        }
        s
    }

    #[test]
    fn split_and_merge_overlap_matching_best_first() {
        let second = sample_script(&[
            (50, 180, "Part A"),
            (180, 420, "Part B (best)"),
            (420, 600, "Part C"),
            (700, 900, "Unrelated"),
        ]);
        let mut ctrl = SecondSubController::from_script(second, None, SecondSubFormat::Ass);
        let main_ev = AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(500), "Merged");
        let hits = ctrl.match_for_main_event(0, &main_ev);
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0].second_row, 1);
        assert_eq!(hits[0].overlap_cs, 240);
        assert_eq!(hits[1].second_row, 0);
        assert_eq!(hits[1].overlap_cs, 80);
        assert_eq!(hits[2].second_row, 2);
        assert_eq!(hits[2].overlap_cs, 80);
    }

    #[test]
    fn pluggable_group_filter_excludes_template_and_generated() {
        let second = sample_script(&[
            (100, 300, "Dialogue line"),
            (100, 300, "Karaoke line"),
            (100, 300, "Template line"),
        ]);
        let mut ctrl = SecondSubController::from_script(second, None, SecondSubFormat::Ass);
        ctrl.set_group_filter(
            &[MatchGroup::Karaoke, MatchGroup::Excluded],
            &[
                MatchGroup::Dialogue,
                MatchGroup::Karaoke,
                MatchGroup::Excluded,
            ],
        );

        let main_kara = AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(300), "Main K");
        let hits_k = ctrl.match_for_main_event(0, &main_kara);
        assert_eq!(hits_k.len(), 1);
        assert_eq!(hits_k[0].second_row, 1);

        let hits_excluded = ctrl.match_for_main_event(1, &main_kara);
        assert_eq!(hits_excluded, []);
    }

    #[test]
    fn class_aware_karaoke_style_and_role_priority_and_filter_scoping() {
        let main = parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Comment: 0,0:00:01.00,0:00:04.00,OP-Romaji,,0,0,0,code once,x = 1\n\
             Comment: 0,0:00:01.00,0:00:04.00,OP-Romaji,,0,0,0,template syl,!retime(\"syl\")!\n\
             Dialogue: 0,0:00:01.00,0:00:04.00,OP-Romaji,,0,0,0,,{\\k50}A{\\k50}i\n\
             Dialogue: 0,0:00:01.00,0:00:04.00,OP-TL,,0,0,0,,Love\n\
             Dialogue: 0,0:00:01.00,0:00:04.00,OP-Romaji,,0,0,0,fx,Generated FX\n\
             Dialogue: 0,0:00:01.00,0:00:04.00,Default,,0,0,0,,Overlapping dialogue\n",
        )
        .value;

        let second = parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Comment: 0,0:00:01.00,0:00:04.00,OP-Romaji,,0,0,0,template line,tmpl\n\
             Dialogue: 0,0:00:01.00,0:00:04.00,OP-Romaji,,0,0,0,fx,Sec FX\n\
             Dialogue: 0,0:00:01.00,0:00:04.00,OP-AltKara,,0,0,0,,{\\k50}A{\\k50}i\n\
             Dialogue: 0,0:00:01.00,0:00:04.00,OP-Romaji,,0,0,0,,{\\k50}A{\\k50}i same style\n\
             Dialogue: 0,0:00:01.00,0:00:04.00,OP-AltTL,,0,0,0,,Alt translation\n\
             Dialogue: 0,0:00:01.00,0:00:04.00,Default,,0,0,0,,Second dialogue\n",
        )
        .value;

        let main_cls = LineClassIndex::from_script(&main);
        let mut ctrl =
            SecondSubController::from_script_classified(second, None, SecondSubFormat::Ass);
        ctrl.sync_main_classes_from(&main_cls);

        let ev = |r: usize| script_get_event(&main, r).expect("ev");

        // Template / code / fx lines in main NEVER match anything.
        assert_eq!(ctrl.match_for_main_event(0, ev(0)), []);
        assert_eq!(ctrl.match_for_main_event(1, ev(1)), []);
        assert_eq!(ctrl.match_for_main_event(4, ev(4)), []);

        // Dialogue matches ONLY dialogue (row 5), ignoring all overlapping OP lines.
        let dlg_hits = ctrl.match_for_main_event(5, ev(5));
        assert_eq!(dlg_hits.len(), 1);
        assert_eq!(dlg_hits[0].second_row, 5);

        // Karaoke OP-Romaji matches ONLY karaoke/translation rows (2, 3, 4), NEVER template(0)/fx(1)/dialogue(5),
        // with same-style OP-Romaji (row 3) first, then same-role \k OP-AltKara (row 2), then translation (row 4).
        let kara_hits = ctrl.match_for_main_event(2, ev(2));
        assert_eq!(
            kara_hits.iter().map(|h| h.second_row).collect::<Vec<_>>(),
            vec![3, 2, 4]
        );

        // KaraokeTranslation OP-TL (no exact style match in second) prefers same-role translation (row 4) over \k rows.
        let tl_hits = ctrl.match_for_main_event(3, ev(3));
        assert_eq!(tl_hits[0].second_row, 4);

        // Grid filter on Karaoke hides Dialogue matches; filter on Dialogue hides Karaoke matches.
        ctrl.set_active_line_filter(LineFilter::Karaoke);
        assert_eq!(ctrl.match_for_main_event(5, ev(5)), []);
        assert_ne!(ctrl.match_for_main_event(2, ev(2)), []);

        ctrl.set_active_line_filter(LineFilter::Dialogue);
        assert_eq!(ctrl.match_for_main_event(2, ev(2)), []);
        assert_eq!(ctrl.match_for_main_event(5, ev(5)).len(), 1);
    }

    #[test]
    fn incremental_row_update_matches_full_rebuild() {
        let second = sample_script(&[(100, 200, "A"), (300, 400, "B"), (500, 600, "C")]);
        let mut ctrl = SecondSubController::from_script(second, None, SecondSubFormat::Ass);
        ctrl.set_mode(SecondSubMode::Editable);
        ctrl.commit_row_timing_ms(2, 1200, 2500).expect("commit");

        let main_ev = AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(250), "Query");
        let hits = ctrl.match_for_main_event(0, &main_ev).to_vec();

        let mut rebuilt = IntervalIndex::new();
        rebuilt.rebuild_from_script(ctrl.doc.script());
        let mut rebuilt_hits = Vec::new();
        rebuilt.query_overlaps_into(100, 250, MatchGroup::Dialogue, &mut rebuilt_hits);
        assert_eq!(hits, rebuilt_hits);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].second_row, 2);
        assert_eq!(hits[0].overlap_cs, 130);
        assert_eq!(hits[1].second_row, 0);
        assert_eq!(hits[1].overlap_cs, 100);
    }

    #[test]
    fn karaoke_scaling_exact_in_centiseconds() {
        let line = r"{\k30}Ka{\kf40}ra{\ko30}oke";
        let scaled = scale_karaoke_to_duration(line, 137).expect("has karaoke");
        let syls = ass_tools::parse_karaoke_syllables(&scaled);
        let sum: u32 = syls
            .iter()
            .filter(|s| s.kind.is_some())
            .map(|s| s.duration_cs)
            .sum();
        assert_eq!(sum, 137);
        assert_eq!(syls.len(), 3);
        assert_eq!(syls[0].duration_cs, 41);
        assert_eq!(syls[1].duration_cs, 55);
        assert_eq!(syls[2].duration_cs, 41);

        assert!(scale_karaoke_to_duration("Plain dialogue line", 200).is_none());
    }

    #[test]
    fn vtt_round_trip_and_zero_event_error() {
        let vtt = "WEBVTT\n\n00:00:01.200 --> 00:00:03.500\n<i>Hello</i> world\n\n00:04.000 --> 00:06.000\nSecond cue\n";
        let (script, warns) = parse_vtt(vtt);
        assert_eq!(warns, Vec::<String>::new());
        assert_eq!(script_event_count(&script), 2);
        assert_eq!(
            script_get_event(&script, 0).expect("ev0").start().as_cs(),
            120
        );
        assert_eq!(
            script_get_event(&script, 0).expect("ev0").text(),
            r"{\i1}Hello{\i0} world"
        );
        assert_eq!(
            script_get_event(&script, 1).expect("ev1").start().as_cs(),
            400
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let empty = dir.path().join("empty.vtt");
        fs::write(&empty, "WEBVTT\n\n").expect("write");
        let err = open_from_path(&empty).expect_err("0 events must error");
        assert!(matches!(err, SecondSubError::ZeroEvents(_)));
    }

    #[test]
    fn mode_a_blocks_edits_and_save_mode_b_allows_separate_undo() {
        let main = sample_script(&[(100, 300, "Main 1")]);
        let second = sample_script(&[(120, 280, "Second 1")]);
        let mut ctrl = SecondSubController::from_script(second, None, SecondSubFormat::Ass);

        assert_eq!(ctrl.mode, SecondSubMode::ReferenceOnly);
        assert!(matches!(
            ctrl.apply_main_timing_to_second(&main, 0, None),
            Err(SecondSubError::ReadOnly)
        ));
        assert!(matches!(ctrl.save(), Err(SecondSubError::ReadOnly)));

        ctrl.set_mode(SecondSubMode::Editable);
        let edited = ctrl
            .apply_main_timing_to_second(&main, 0, None)
            .expect("ok");
        assert_eq!(edited, Some(0));
        assert_eq!(
            script_get_event(ctrl.doc.script(), 0)
                .expect("e")
                .start()
                .as_cs(),
            100
        );
        assert!(ctrl.has_unsaved_changes());

        assert!(ctrl.undo().expect("undo"));
        assert!(!ctrl.has_unsaved_changes());
        assert_eq!(
            script_get_event(ctrl.doc.script(), 0)
                .expect("e")
                .start()
                .as_cs(),
            120
        );
    }

    #[test]
    fn save_as_srt_and_vtt_clears_unsaved_changes() {
        let second = sample_script(&[(100, 300, "Before")]);
        let mut ctrl = SecondSubController::from_script(second, None, SecondSubFormat::Srt);
        ctrl.set_mode(SecondSubMode::Editable);
        ctrl.commit_row_timing_ms(0, 1500, 3500).expect("commit");
        assert!(ctrl.has_unsaved_changes());

        let dir = tempfile::tempdir().expect("tempdir");
        let srt_path = dir.path().join("out.srt");
        ctrl.save_as(&srt_path).expect("save srt");
        assert!(!ctrl.has_unsaved_changes());

        ctrl.commit_row_timing_ms(0, 1600, 3600).expect("commit2");
        assert!(ctrl.has_unsaved_changes());
        let vtt_path = dir.path().join("out.vtt");
        ctrl.save_as(&vtt_path).expect("save vtt");
        assert!(!ctrl.has_unsaved_changes());
    }

    #[test]
    fn style_override_locked_to_auto_survives_undo_and_sync_index() {
        let second = sample_script(&[(100, 300, "Plain line"), (400, 600, r"{\k30}Kara")]);
        let mut ctrl =
            SecondSubController::from_script_classified(second, None, SecondSubFormat::Ass);
        ctrl.set_mode(SecondSubMode::Editable);
        ctrl.set_second_style_override("Default", StyleClassOverride::Karaoke);
        assert_eq!(
            ctrl.second_class_index().and_then(|c| c.class_of(0)),
            Some(LineClass::Dialogue)
        );
        assert_eq!(
            ctrl.second_class_index().and_then(|c| c.class_of(1)),
            Some(LineClass::Karaoke)
        );

        ctrl.commit_row_timing_ms(0, 1200, 3200).expect("commit");
        ctrl.undo().expect("undo");
        assert_eq!(
            ctrl.second_class_index().and_then(|c| c.class_of(0)),
            Some(LineClass::Dialogue)
        );
        assert_eq!(
            ctrl.second_class_index().and_then(|c| c.class_of(1)),
            Some(LineClass::Karaoke)
        );
    }

    #[test]
    fn set_group_filter_bumps_revision_when_only_main_groups_change() {
        let second = sample_script(&[(100, 300, "S")]);
        let mut ctrl = SecondSubController::from_script(second, None, SecondSubFormat::Ass);
        let rev0 = ctrl.index.revision();
        ctrl.set_group_filter(&[MatchGroup::Excluded], &[MatchGroup::Dialogue]);
        assert_ne!(ctrl.index.revision(), rev0);
    }

    #[test]
    fn sync_index_tracks_amend_text_and_flush_amend_state_transitions() {
        let second = sample_script(&[(100, 300, "Plain line")]);
        let mut ctrl =
            SecondSubController::from_script_classified(second, None, SecondSubFormat::Ass);
        ctrl.set_mode(SecondSubMode::Editable);
        assert_eq!(
            ctrl.second_class_index().and_then(|c| c.class_of(0)),
            Some(LineClass::Dialogue)
        );

        // Un-flushed amend to karaoke tag reclassifies row 0 via `effective_event_text`.
        ctrl.doc
            .amend_text(0, "typing", r"{\k50}Updated")
            .expect("amend");
        ctrl.sync_index();
        assert_eq!(
            ctrl.second_class_index().and_then(|c| c.class_of(0)),
            Some(LineClass::Karaoke)
        );

        // Flushing commits to ScriptFile without bumping `commit_id`; `sync_index` keeps tracking.
        ctrl.doc.flush_amend().expect("flush");
        ctrl.sync_index();
        assert_eq!(ctrl.last_indexed_state, index_sync_key(&ctrl.doc));
        assert_eq!(
            ctrl.second_class_index().and_then(|c| c.class_of(0)),
            Some(LineClass::Karaoke)
        );
    }

    #[test]
    fn g10_save_as_ssa_writes_v4_ssa_and_clears_dirty() {
        let second = sample_script(&[(100, 300, "SsaText")]);
        let mut ctrl = SecondSubController::from_script(second, None, SecondSubFormat::Ssa);
        ctrl.set_mode(SecondSubMode::Editable);
        ctrl.commit_row_timing_ms(0, 150, 350).expect("commit");
        assert!(ctrl.has_unsaved_changes());

        let dir = tempfile::tempdir().expect("tempdir");
        let ssa_path = dir.path().join("out.ssa");
        ctrl.save_as(&ssa_path).expect("save ssa");
        assert!(!ctrl.has_unsaved_changes());
        assert_eq!(ctrl.format, SecondSubFormat::Ssa);

        let raw = fs::read_to_string(&ssa_path).expect("read ssa");
        assert!(raw.contains("[V4 Styles]"), "expected SSA v4 header: {raw}");
        assert!(raw.contains("ScriptType: v4.00\n") || raw.contains("ScriptType: v4.00\r\n"));
        assert!(!raw.contains("ScriptType: v4.00+"));
    }

    #[test]
    fn copy_second_text_keeps_only_destination_metadata_through_undo_redo() {
        let second = sample_script(&[(100, 180, "Old")]);
        let mut ctrl = SecondSubController::from_script(second, None, SecondSubFormat::Ass);
        ctrl.set_mode(SecondSubMode::Editable);
        let source = "{=91}{=99}{=literal}Translated";
        ctrl.doc.amend_text(0, "edit", source).unwrap();
        for prefix in ["", "{=17=10}", "{=17}{=10}"] {
            let original = format!("{prefix}Original");
            let expected = format!("{prefix}{{=literal}}Translated");
            let mut main = DocumentController::new(sample_script(&[(100, 180, &original)]));
            let cmd = ctrl
                .build_copy_text_to_main_cmd(main.script(), 0, Some(0))
                .unwrap();
            main.commit("Copy text", cmd, CommitType::TEXT).unwrap();
            assert_eq!(script_get_event(main.script(), 0).unwrap().text(), expected);
            assert!(
                ctrl.build_copy_text_to_main_cmd(main.script(), 0, Some(0))
                    .is_none()
            );
            main.undo().unwrap();
            assert_eq!(script_get_event(main.script(), 0).unwrap().text(), original);
            main.redo().unwrap();
            assert_eq!(script_get_event(main.script(), 0).unwrap().text(), expected);
        }
        assert_eq!(ctrl.doc.effective_event_text(0), Some(source));
    }

    #[test]
    fn retiming_either_second_row_refreshes_karaoke_pairing_and_matches() {
        let main = sample_script(&[(500, 580, "Main")]);
        let mut second = sample_script(&[(100, 180, r"{\k20}OP"), (100, 180, "Translation")]);
        let sec = second.ensure_events_section_mut();
        sec.get_event_mut(0).unwrap().set_style_str("OP-Romaji");
        sec.get_event_mut(1).unwrap().set_style_str("OP-VI");
        let mut ctrl =
            SecondSubController::from_script_classified(second, None, SecondSubFormat::Ass);
        ctrl.set_mode(SecondSubMode::Editable);
        let check = |ctrl: &SecondSubController, expected| {
            let fresh = LineClassIndex::from_script(ctrl.doc.script());
            assert_eq!(
                ctrl.second_class_index().unwrap().classes(),
                fresh.classes()
            );
            let hit = ctrl.best_match_text_for_main_event(0, script_get_event(&main, 0).unwrap());
            assert_eq!(hit.map(|(row, _)| row), expected);
        };
        ctrl.apply_main_timing_to_second(&main, 0, Some(1)).unwrap();
        check(&ctrl, Some(1));
        assert!(ctrl.undo().unwrap());
        check(&ctrl, None);
        assert!(ctrl.redo().unwrap());
        check(&ctrl, Some(1));
        ctrl.commit_row_timing_ms(0, 5000, 5800).unwrap();
        check(&ctrl, None);
        ctrl.commit_row_timing_ms(0, 1000, 1800).unwrap();
        check(&ctrl, Some(1));
    }

    #[test]
    fn g11_amend_text_helpers_and_modify_event_meta_sync_classification() {
        let main = sample_script(&[(100, 300, "Main")]);
        let main_ev = script_get_event(&main, 0).unwrap();
        let second = sample_script(&[(100, 300, "OldText")]);
        let mut ctrl =
            SecondSubController::from_script_classified(second, None, SecondSubFormat::Ass);
        ctrl.set_mode(SecondSubMode::Editable);

        // Un-flushed amend_text must be visible to best_match_text_for_main_event and copy command.
        ctrl.doc
            .amend_text(0, "edit", "AmendedText")
            .expect("amend");
        let (row, text) = ctrl
            .best_match_text_for_main_event(0, main_ev)
            .expect("match");
        assert_eq!(row, 0);
        assert_eq!(text, "AmendedText");
        let copy_cmd = ctrl
            .build_copy_text_to_main_cmd(&main, 0, None)
            .expect("copy cmd");
        assert!(matches!(
            copy_cmd,
            EditCommand::ModifyEventText { ref after, .. } if after == "AmendedText"
        ));
        ctrl.doc.flush_amend().expect("flush");

        // ModifyEvent changing kind/effect to "template" with CommitType::NONE updates second_class.
        let ev = script_get_event(ctrl.doc.script(), 0).unwrap().clone();
        let mut after_ev = ev.clone();
        after_ev.set_kind(EventKind::Comment);
        after_ev.set_effect("template");
        let meta_cmd = EditCommand::ModifyEvent {
            index: 0,
            before: Box::new(ev),
            after: Box::new(after_ev),
        };
        ctrl.commit_edit(meta_cmd, CommitType::NONE, "mark template")
            .expect("commit meta");
        assert_eq!(
            ctrl.second_class_index().and_then(|c| c.class_of(0)),
            Some(LineClass::Template)
        );
    }

    #[test]
    fn has_unsaved_changes_tracks_recovered_dirty_and_mark_saved_at_path() {
        let script = sample_script(&[(100, 300, "Recovered")]);
        let mut ctrl =
            SecondSubController::from_script_classified(script, None, SecondSubFormat::Ass);
        ctrl.set_mode(SecondSubMode::Editable);
        assert!(!ctrl.has_unsaved_changes());

        ctrl.doc.mark_recovered_dirty();
        assert!(
            ctrl.has_unsaved_changes(),
            "crash-recovered editable second subtitle must report unsaved changes"
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("recovered.srt");
        ctrl.save_as(&dest).expect("save_as srt");
        assert!(
            !ctrl.has_unsaved_changes(),
            "save_as must clear doc dirty state even for non-ASS formats"
        );

        ctrl.doc.mark_recovered_dirty();
        assert!(ctrl.has_unsaved_changes());
        let ass_dest = dir.path().join("encoded.ass");
        ctrl.mark_saved_at_path(&ass_dest, SecondSubFormat::Ass, "Shift_JIS", None);
        assert!(!ctrl.has_unsaved_changes());
        assert_eq!(ctrl.path.as_deref(), Some(ass_dest.as_path()));
    }

    #[test]
    fn sync_main_classes_if_changed_is_o1_on_matching_rev_and_updates_on_new_rev() {
        let second = sample_script(&[(100, 300, "S")]);
        let mut ctrl =
            SecondSubController::from_script_classified(second, None, SecondSubFormat::Ass);

        let initial = vec![LineClass::Dialogue; 512];
        let rev0 = ctrl.index.revision();
        ctrl.sync_main_classes_if_changed(10, &initial);
        let rev1 = ctrl.index.revision();
        assert_ne!(rev1, rev0);
        assert_eq!(ctrl.main_classes.len(), 512);

        // With identical rev (10) and equal length, sync_main_classes_if_changed must skip
        // scanning the slice in O(1) without bumping index.revision() or mutating main_classes.
        let mut modified = initial.clone();
        modified[256] = LineClass::Karaoke;
        ctrl.sync_main_classes_if_changed(10, &modified);
        assert_eq!(ctrl.index.revision(), rev1);
        assert_eq!(ctrl.main_classes[256], LineClass::Dialogue);

        // Advancing rev (11) picks up the updated classification and bumps index.revision().
        ctrl.sync_main_classes_if_changed(11, &modified);
        assert_ne!(ctrl.index.revision(), rev1);
        assert_eq!(ctrl.main_classes[256], LineClass::Karaoke);

        // Calling with the same rev again does not re-bump revision.
        let rev2 = ctrl.index.revision();
        ctrl.sync_main_classes_if_changed(11, &modified);
        assert_eq!(ctrl.index.revision(), rev2);

        // set_group_filter clears main_classes_rev so subsequent sync repopulates cleanly.
        ctrl.set_group_filter(&[], &[MatchGroup::Dialogue]);
        assert_eq!(ctrl.main_classes_rev, None);
        ctrl.sync_main_classes_if_changed(11, &modified);
        assert_eq!(ctrl.main_classes[256], LineClass::Karaoke);
    }

    #[test]
    fn srt_open_and_save_route_through_subtitle_formats_handling_tags_clamps_and_encoding() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("edge.srt");
        // Includes: Shift-JIS (Japanese text), inverted times (end < start), seconds >= 60,
        // ASS {\an8} + HTML <font face="Arial" size="24"> tags, and paragraph gap.
        let mut sjis = Vec::from(
            b"1\r\n00:01:70,000 --> 00:00:10,000\r\n{\\an8}<font face=\"Arial\" size=\"24\">"
                .as_slice(),
        );
        sjis.extend_from_slice(&[0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA]);
        sjis.extend_from_slice(
            b"</font>\r\n\r\n2\r\n00:02:00,000 --> 00:02:05,000\r\nFirst\\N\\NSecond\r\n",
        );
        std::fs::write(&path, &sjis).expect("write sjis srt");

        let loaded = open_from_path(&path).expect("open srt");
        let evs: Vec<_> = loaded.script.events().collect();
        assert_eq!(evs.len(), 2);
        // minutes/seconds >= 60 normalized (01:70 -> 02:10 = 130_00 cs), end clamped >= start.
        assert_eq!(evs[0].start(), AssTime::from_cs(13_000));
        assert!(evs[0].end() >= evs[0].start());
        assert!(evs[0].text().contains("日本語"), "got: {}", evs[0].text());
        assert!(evs[0].text().contains(r"\an8"), "got: {}", evs[0].text());
        assert!(
            evs[0].text().contains(r"\fnArial"),
            "got: {}",
            evs[0].text()
        );

        // Saving ASS tags & `\N\N` to SRT uses subtitle_formats::srt converter (strips ASS tags, compacts blank cue lines).
        let out_srt = dir.path().join("roundtrip.srt");
        save_script_to_path(&loaded.script, &out_srt).expect("save srt");
        let saved = std::fs::read_to_string(&out_srt).expect("read saved");
        assert!(
            !saved.contains(r"\fnArial"),
            "SRT must strip ASS override tags: {saved}"
        );
        assert!(
            saved.contains("First\nSecond") || saved.contains("First\r\nSecond"),
            "got: {saved}"
        );
    }

    #[test]
    fn opus_01_open_path_preserves_encoding_bom_disk_stamp_and_blocks_lossy_ass_save() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sjis_second.ass");
        let ass_utf8 = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,日本語\n";
        let sjis_bytes = subtitle_formats::encode_text_strict(ass_utf8, "Shift_JIS", false)
            .expect("encode sjis");
        std::fs::write(&path, &sjis_bytes).expect("write sjis");

        let mut ctrl = SecondSubController::open_path(&path).expect("open_path");
        ctrl.set_mode(SecondSubMode::Editable);
        assert!(ctrl.encoding().eq_ignore_ascii_case("Shift_JIS"));
        assert!(!ctrl.has_bom());
        assert!(ctrl.disk_stamp().is_some());

        // Saving representable Shift_JIS edit must preserve Shift_JIS bytes on disk.
        ctrl.doc
            .amend_text(0, "edit", "日本語テスト")
            .expect("amend");
        ctrl.save().expect("save sjis");
        let on_disk_1 = std::fs::read(&path).expect("read sjis 1");
        let (_, enc_after) = parse_ass_bytes(&on_disk_1);
        assert!(enc_after.name.eq_ignore_ascii_case("Shift_JIS"));

        // Adding unrepresentable Vietnamese text fails strictly WITHOUT overwriting Shift_JIS on disk or clearing dirty.
        ctrl.doc
            .amend_text(0, "edit", "Xin chào ♪")
            .expect("amend vi");
        assert!(ctrl.check_save_encoding_lossless(None).is_err());
        assert!(ctrl.save().is_err());
        assert!(ctrl.has_unsaved_changes());
        assert_eq!(std::fs::read(&path).expect("unchanged on disk"), on_disk_1);

        // Switching metadata to UTF-8 (with optional BOM) saves cleanly.
        ctrl.set_encoding_metadata("UTF-8", true);
        ctrl.save().expect("save utf8 bom");
        let saved_utf8 = std::fs::read(&path).expect("read utf8");
        assert!(saved_utf8.starts_with(&[0xEF, 0xBB, 0xBF]));
        assert!(ctrl.has_bom());
        assert!(!ctrl.has_unsaved_changes());
    }

    #[test]
    fn w23_live_qa_d29_open_path_rejects_binary_and_control_vtt_files() {
        let dir = tempfile::tempdir().expect("tempdir");

        let bin_vtt = dir.path().join("binary_cues.vtt");
        std::fs::write(
            &bin_vtt,
            b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHello\x00\x01\x02\x03Binary\n",
        )
        .expect("write bin vtt");
        let Err(err_bin) = SecondSubController::open_path(&bin_vtt) else {
            panic!("binary .vtt must fail");
        };
        assert!(
            matches!(err_bin, SecondSubError::Format(_)),
            "expected Format error for binary .vtt, got {err_bin:?}"
        );

        let invalid_utf8_vtt = dir.path().join("corrupt_bytes.vtt");
        std::fs::write(
            &invalid_utf8_vtt,
            b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\n\x07\x08\xFF\xFE\x80\x00\n",
        )
        .expect("write corrupt vtt");
        let Err(err_corrupt) = SecondSubController::open_path(&invalid_utf8_vtt) else {
            panic!("corrupt .vtt must fail");
        };
        assert!(
            matches!(err_corrupt, SecondSubError::Format(_)),
            "expected Format error for corrupt .vtt, got {err_corrupt:?}"
        );

        // Valid UTF-16LE BOM .vtt opens cleanly and tracks BOM metadata via open_subtitle_bytes.
        let wide_vtt = dir.path().join("utf16le.vtt");
        let encoded = subtitle_formats::encode_text_strict(
            "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nXin ch\u{00E0}o\n",
            "UTF-16LE",
            true,
        )
        .expect("encode utf16le vtt");
        std::fs::write(&wide_vtt, encoded).expect("write wide vtt");
        let opened = SecondSubController::open_path(&wide_vtt).expect("wide .vtt opens");
        assert!(opened.has_bom());
        assert!(
            opened.encoding().eq_ignore_ascii_case("UTF-16LE"),
            "open_subtitle_bytes must report UTF-16LE for UTF-16LE BOM .vtt, got {:?}",
            opened.encoding()
        );
        assert_eq!(
            opened.doc.script().events().next().expect("cue").text(),
            "Xin chào"
        );
    }

    #[test]
    fn w24_h6_apply_main_timings_to_second_supports_multi_selection_and_undo() {
        let mut main = ScriptFile::new_default();
        let msec = main.ensure_events_section_mut();
        msec.push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(250),
            "M1",
        ));
        msec.push_event(AssEvent::dialogue(
            AssTime::from_cs(400),
            AssTime::from_cs(550),
            "M2",
        ));

        let mut second = ScriptFile::new_default();
        let ssec = second.ensure_events_section_mut();
        ssec.push_event(AssEvent::dialogue(
            AssTime::from_cs(120),
            AssTime::from_cs(280),
            "S1",
        ));
        ssec.push_event(AssEvent::dialogue(
            AssTime::from_cs(420),
            AssTime::from_cs(580),
            "S2",
        ));

        let mut ctrl = SecondSubController::from_script(second, None, SecondSubFormat::Ass);
        ctrl.set_mode(SecondSubMode::Editable);
        let updated = ctrl
            .apply_main_timings_to_second(&main, &[0, 1])
            .expect("multi-row apply");
        assert_eq!(updated, vec![0, 1]);
        let evs: Vec<_> = ctrl.doc.script().events().collect();
        assert_eq!((evs[0].start().as_cs(), evs[0].end().as_cs()), (100, 250));
        assert_eq!((evs[1].start().as_cs(), evs[1].end().as_cs()), (400, 550));

        // Single undo restores both rows atomically.
        assert!(ctrl.undo().expect("undo"));
        let evs: Vec<_> = ctrl.doc.script().events().collect();
        assert_eq!((evs[0].start().as_cs(), evs[0].end().as_cs()), (120, 280));
        assert_eq!((evs[1].start().as_cs(), evs[1].end().as_cs()), (420, 580));
    }
}
