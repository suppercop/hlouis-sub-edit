//! Second-subtitle controller for side-by-side comparison and translation (`[OWN]`).
//!
//! Supports opening ASS, SRT, `WebVTT`, or a subtitle track from an MKV container (reusing
//! `mkv-import`), O(log n) time-overlap matching via a precomputed interval index with
//! incremental updates and a single-call pluggable per-line group filter, Mode A
//! (`ReferenceOnly`) and Mode B (`Editable`) with an isolated [`DocumentController`] /
//! [`ass_core::UndoHistory`], exact centisecond proportional `\k` scaling, and zero-allocation
//! steady-state panel caching.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod index;
pub mod karaoke_scale;
pub mod panel_cache;
pub mod vtt;

use ass_core::{
    AssEvent, AssTime, EditCommand, EventTimeChange, ScriptFile, parse_ass_bytes, parse_srt_bytes,
    serialize_ass_bytes, write_srt,
};
use autosave::write_atomic;
use document::{CommitType, DocumentController, DocumentError};
use mkv_import::{ImportError, ImportOutput, MultiTrackMode, import_tracks};
use mkv_subs::list_tracks;
use std::fs::{self, File};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use thiserror::Error;

pub use index::{IntervalIndex, MatchGroup, MatchHit};
pub use karaoke_scale::{build_use_timing_command, has_karaoke_tags, scale_karaoke_to_duration};
pub use panel_cache::{CachedMatchRow, SecondSubPanelCache, format_ass_time_cs};
pub use vtt::{parse_vtt, parse_vtt_bytes, write_vtt};

#[inline]
fn script_event_count(script: &ScriptFile) -> usize {
    script
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count)
}

#[inline]
fn script_get_event(script: &ScriptFile, row: usize) -> Option<&AssEvent> {
    script.events_section().and_then(|s| s.get_event(row))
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
    Srt,
    WebVtt,
    MkvTrack { track_number: u64 },
}

/// Typed, never-silent errors returned by `second-sub`.
#[derive(Debug, Error)]
pub enum SecondSubError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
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

/// Detects [`SecondSubFormat`] from a file extension.
#[must_use]
pub fn detect_format(path: &Path) -> Option<SecondSubFormat> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "ass" | "ssa" => Some(SecondSubFormat::Ass),
        "srt" => Some(SecondSubFormat::Srt),
        "vtt" => Some(SecondSubFormat::WebVtt),
        _ => None,
    }
}

/// Opens a second subtitle from an `.ass`, `.ssa`, `.srt`, or `.vtt` file on disk.
///
/// ASS/SSA files retain their own `[V4+ Styles]` and `PlayResX`/`PlayResY`.
/// SRT and `WebVTT` files use default ASS styles.
/// Never fails silently on 0-event files.
pub fn open_from_path(path: &Path) -> Result<LoadedSecondSub, SecondSubError> {
    let format = detect_format(path)
        .ok_or_else(|| SecondSubError::UnsupportedFormat(path.display().to_string()))?;
    let bytes = fs::read(path)?;
    let (script, warnings) = match format {
        SecondSubFormat::Ass => {
            let (outcome, _enc) = parse_ass_bytes(&bytes);
            let warns = outcome
                .warnings
                .into_iter()
                .map(|w| format!("line {}: {}", w.line, w.message))
                .collect();
            (outcome.value, warns)
        }
        SecondSubFormat::Srt => {
            let (outcome, _enc) = parse_srt_bytes(&bytes);
            let warns = outcome
                .warnings
                .into_iter()
                .map(|w| format!("line {}: {}", w.line, w.message))
                .collect();
            (outcome.value, warns)
        }
        SecondSubFormat::WebVtt => parse_vtt_bytes(&bytes),
        SecondSubFormat::MkvTrack { .. } => {
            return Err(SecondSubError::UnsupportedFormat(
                path.display().to_string(),
            ));
        }
    };

    if script_event_count(&script) == 0 {
        return Err(SecondSubError::ZeroEvents(path.display().to_string()));
    }

    Ok(LoadedSecondSub {
        script,
        path: Some(path.to_path_buf()),
        format,
        warnings,
    })
}

/// Opens a single subtitle track from a Matroska (`.mkv`/`.mks`) file by reusing `mkv-import`.
pub fn open_from_mkv_track(
    mkv_path: &Path,
    track_number: u64,
) -> Result<LoadedSecondSub, SecondSubError> {
    let file = File::open(mkv_path)?;
    let mut reader = BufReader::new(file);
    let tracks = list_tracks(&mut reader).map_err(|e| SecondSubError::Mkv(e.to_string()))?;
    if !tracks.iter().any(|t| t.number == track_number) {
        return Err(SecondSubError::MkvTrackNotFound {
            path: mkv_path.display().to_string(),
            track_number,
        });
    }

    let file2 = File::open(mkv_path)?;
    let mut reader2 = BufReader::new(file2);
    let output = import_tracks(
        &mut reader2,
        &[track_number],
        MultiTrackMode::SeparateScripts,
    )?;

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

    Ok(LoadedSecondSub {
        script,
        path: None,
        format: SecondSubFormat::MkvTrack { track_number },
        warnings: Vec::new(),
    })
}

/// Writes `script` atomically to `dest`, using the format inferred from `dest` (defaulting to ASS).
pub fn save_script_to_path(script: &ScriptFile, dest: &Path) -> Result<(), SecondSubError> {
    let format = detect_format(dest).unwrap_or(SecondSubFormat::Ass);
    let bytes = match format {
        SecondSubFormat::Srt => write_srt(script).into_bytes(),
        SecondSubFormat::WebVtt => write_vtt(script).into_bytes(),
        SecondSubFormat::Ass | SecondSubFormat::MkvTrack { .. } => serialize_ass_bytes(script),
    };
    write_atomic(dest, &bytes)?;
    Ok(())
}

/// Complete state controller for an open second subtitle.
///
/// Owns an independent [`DocumentController`] (separate [`ass_core::UndoHistory`], dirty flag,
/// and save path), a precomputed [`IntervalIndex`], mode/target switches, and reusable scratch
/// buffers for zero-allocation hot-path matching.
pub struct SecondSubController {
    /// Completely isolated document + undo stack for the second subtitle.
    pub doc: DocumentController,
    /// Current file path on disk (for saving in ASS/SRT/VTT).
    pub path: Option<PathBuf>,
    /// Commit ID at the time of last open or save (for exact dirty tracking across all formats).
    saved_commit_id: u64,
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
    /// Last `doc.commit_id()` synchronized into `index`.
    last_indexed_commit: u64,
    /// Reusable scratch vector for zero-alloc queries.
    match_scratch: Vec<MatchHit>,
    /// Last commit ID enqueued for background autosave.
    pub autosave_enqueued_commit: Option<u64>,
    /// Whether the grid "Second" column is visible (default `false`).
    pub show_grid_column: bool,
}

impl SecondSubController {
    /// Creates a controller from a [`LoadedSecondSub`] in Mode A (`ReferenceOnly`).
    #[must_use]
    pub fn from_loaded(loaded: LoadedSecondSub) -> Self {
        let doc = DocumentController::new(loaded.script);
        let mut index = IntervalIndex::new();
        index.rebuild_from_script(doc.script());
        let cid = doc.commit_id();
        Self {
            doc,
            path: loaded.path,
            saved_commit_id: cid,
            mode: SecondSubMode::ReferenceOnly,
            edit_target: EditTarget::Main,
            video_target: VideoSubTarget::Main,
            format: loaded.format,
            mkv_source: None,
            warnings: loaded.warnings,
            index,
            main_groups: Vec::new(),
            last_indexed_commit: cid,
            match_scratch: Vec::with_capacity(8),
            autosave_enqueued_commit: None,
            show_grid_column: false,
        }
    }

    /// Creates a controller directly from an in-memory [`ScriptFile`].
    #[must_use]
    pub fn from_script(script: ScriptFile, path: Option<PathBuf>, format: SecondSubFormat) -> Self {
        Self::from_loaded(LoadedSecondSub {
            script,
            path,
            format,
            warnings: Vec::new(),
        })
    }

    /// Opens a second subtitle from a file path (`.ass`, `.ssa`, `.srt`, `.vtt`).
    pub fn open_path(path: &Path) -> Result<Self, SecondSubError> {
        let loaded = open_from_path(path)?;
        Ok(Self::from_loaded(loaded))
    }

    /// Opens a second subtitle track from an MKV container.
    pub fn open_mkv_track(mkv_path: &Path, track_number: u64) -> Result<Self, SecondSubError> {
        let loaded = open_from_mkv_track(mkv_path, track_number)?;
        let mut ctrl = Self::from_loaded(loaded);
        ctrl.mkv_source = Some((mkv_path.to_path_buf(), track_number));
        Ok(ctrl)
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
            && (self.doc.commit_id() != self.saved_commit_id || self.doc.is_dirty())
    }

    /// Single-call hook to plug in per-line matching groups (e.g. from `line-class`).
    ///
    /// Pass `main_groups` for the main script and `second_groups` for the second script.
    /// `Template` and `Generated` lines should be mapped to [`MatchGroup::Excluded`].
    pub fn set_group_filter(&mut self, main_groups: &[MatchGroup], second_groups: &[MatchGroup]) {
        self.main_groups.clear();
        self.main_groups.extend_from_slice(main_groups);
        self.index.set_groups(second_groups);
    }

    /// Resolves the [`MatchGroup`] for a main-script row.
    #[inline]
    #[must_use]
    pub fn main_group_for(&self, main_row: usize, main_ev: &AssEvent) -> MatchGroup {
        self.main_groups
            .get(main_row)
            .copied()
            .unwrap_or_else(|| MatchGroup::default_for_kind(main_ev.kind()))
    }

    /// Ensures the interval index is up to date with `self.doc`.
    /// O(1) no-op when `self.doc.commit_id()` has not changed.
    #[inline]
    pub fn sync_index(&mut self) {
        let cid = self.doc.commit_id();
        if cid == self.last_indexed_commit {
            return;
        }
        self.index.rebuild_from_script(self.doc.script());
        self.last_indexed_commit = cid;
    }

    /// Incrementally updates a single edited row in the interval index and records `doc.commit_id()`.
    #[inline]
    pub fn notify_row_timing_edited(&mut self, row: usize) {
        if let Some(ev) = script_get_event(self.doc.script(), row) {
            self.index
                .update_row(row, ev.start().as_cs(), ev.end().as_cs(), None);
            self.last_indexed_commit = self.doc.commit_id();
        }
    }

    /// Queries all matching second-subtitle lines for `main_ev` at `main_row`, sorted best
    /// overlap first. Zero allocation when `out` has sufficient capacity.
    #[inline]
    pub fn match_for_main_event_into(
        &self,
        main_row: usize,
        main_ev: &AssEvent,
        out: &mut Vec<MatchHit>,
    ) {
        let group = self.main_group_for(main_row, main_ev);
        self.index
            .query_overlaps_into(main_ev.start().as_cs(), main_ev.end().as_cs(), group, out);
    }

    /// Queries all matching second-subtitle lines into internal scratch and returns the slice.
    pub fn match_for_main_event(&mut self, main_row: usize, main_ev: &AssEvent) -> &[MatchHit] {
        self.sync_index();
        let group = self.main_group_for(main_row, main_ev);
        self.index.query_overlaps_into(
            main_ev.start().as_cs(),
            main_ev.end().as_cs(),
            group,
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
        let group = self.main_group_for(main_row, main_ev);
        self.index
            .best_match(main_ev.start().as_cs(), main_ev.end().as_cs(), group)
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
        if main_ev.text() == sec_ev.text() {
            return None;
        }
        Some(EditCommand::ModifyEventText {
            index: main_row,
            before: main_ev.text().to_owned(),
            after: sec_ev.text().to_owned(),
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
        self.notify_row_timing_edited(sec_row);
        Ok(Some(sec_row))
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
        let cid = self.doc.commit(description, cmd, commit_type)?;
        if commit_type.contains(CommitType::TIMES) || commit_type.contains(CommitType::ORDER) {
            self.sync_index();
        } else {
            self.last_indexed_commit = cid;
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

    /// Saves the second subtitle to its current path (Mode B only).
    pub fn save(&mut self) -> Result<PathBuf, SecondSubError> {
        if self.mode != SecondSubMode::Editable {
            return Err(SecondSubError::ReadOnly);
        }
        let dest = self.path.clone().ok_or(SecondSubError::NoSavePath)?;
        self.save_as(&dest)?;
        Ok(dest)
    }

    /// Saves the second subtitle to `dest` (Mode B only).
    pub fn save_as(&mut self, dest: &Path) -> Result<(), SecondSubError> {
        if self.mode != SecondSubMode::Editable {
            return Err(SecondSubError::ReadOnly);
        }
        self.doc.flush_amend()?;
        let format = detect_format(dest).unwrap_or(SecondSubFormat::Ass);
        if format == SecondSubFormat::Ass {
            self.doc.save_as(dest)?;
        } else {
            save_script_to_path(self.doc.script(), dest)?;
        }
        self.path = Some(dest.to_path_buf());
        self.format = format;
        self.saved_commit_id = self.doc.commit_id();
        Ok(())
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
        self.notify_row_timing_edited(row);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::AssTime;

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
    fn incremental_row_update_matches_full_rebuild() {
        let second = sample_script(&[(100, 200, "A"), (300, 400, "B"), (500, 600, "C")]);
        let mut ctrl = SecondSubController::from_script(second, None, SecondSubFormat::Ass);
        ctrl.set_mode(SecondSubMode::Editable);
        ctrl.commit_row_timing_ms(2, 1200, 2500).expect("commit");

        let main_ev = AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(250), "Query");
        let hits = ctrl.match_for_main_event(0, &main_ev);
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
        assert_eq!(
            script_get_event(ctrl.doc.script(), 0)
                .expect("e")
                .start()
                .as_cs(),
            120
        );
    }
}
