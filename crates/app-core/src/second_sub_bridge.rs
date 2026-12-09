//! Bridge wiring `second-sub` into [`crate::EditorApp`] for both Mode A (Reference only) and
//! Mode B (Editable), including per-main-file settings persistence, MKV track import, isolated
//! undo/redo, close/exit unsaved prompts, autosave/recovery, video switch, waveform markers,
//! Style Manager Main/Second + copy-style, and Karaoke mode / `KaraTemplater` guards.

use crate::{AppError, EditorApp};
use ass_core::{AssStyle, EditCommand};
use autosave::{discover_recoveries, namespaced_second_sub_stem};
use document::CommitType;
use second_sub::{EditTarget, SecondSubController, SecondSubFormat, SecondSubMode, VideoSubTarget};
use std::path::{Path, PathBuf};
use ui_editbox::SecondSubPanelAction;

fn normalized_main_key(path: &Path) -> String {
    let norm = path.to_string_lossy().replace('\\', "/");
    #[cfg(windows)]
    {
        norm.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        norm
    }
}

fn read_per_file_prefs(app: &EditorApp, main_path: &Path) -> Option<settings::SecondSubFilePrefs> {
    let key = normalized_main_key(main_path);
    app.shell
        .settings
        .ui_state
        .second_sub_per_file
        .get(&key)
        .cloned()
}

pub(crate) fn save_per_file_prefs(app: &mut EditorApp) {
    let Some(main_path) = app.current_path.as_ref() else {
        return;
    };
    let key = normalized_main_key(main_path);
    let show_column = app.shell.grid.is_column_shown(ui_grid::GridColumn::Second);
    let rec = app
        .second_sub
        .as_ref()
        .map(|sec| settings::SecondSubFilePrefs {
            path: sec.path.as_ref().map(|p| p.to_string_lossy().into_owned()),
            mkv_path: sec
                .mkv_source
                .as_ref()
                .map(|(p, _)| p.to_string_lossy().into_owned()),
            mkv_track: sec.mkv_source.as_ref().map(|(_, track)| *track),
            editable: sec.mode == SecondSubMode::Editable,
            show_column,
        });
    if let Some(prefs) = rec {
        app.shell
            .settings
            .ui_state
            .record_second_sub_for_sub(key, prefs);
    } else {
        app.shell.settings.ui_state.second_sub_per_file.remove(&key);
        app.shell
            .settings
            .ui_state
            .second_sub_per_file_mru
            .retain(|k| k != &key);
    }
}

/// Synchronizes `file_menu.second_sub_dirty` and `second_sub_dirty_label` from `app.second_sub` (`#123`).
/// Zero heap allocations in steady state (when dirty flag and filename label are unchanged).
pub(crate) fn update_second_sub_dirty_menu_flags(app: &mut EditorApp) {
    let desired_label: Option<&str> = app
        .second_sub
        .as_ref()
        .filter(|sec| sec.has_unsaved_changes())
        .map(|sec| {
            sec.path
                .as_deref()
                .and_then(Path::file_name)
                .and_then(std::ffi::OsStr::to_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("second_subtitle.ass")
        });
    app.shell.file_menu.second_sub_dirty = desired_label.is_some();
    if app.shell.file_menu.second_sub_dirty_label.as_deref() != desired_label {
        app.shell.file_menu.second_sub_dirty_label = desired_label.map(str::to_owned);
    }
}

/// Restores remembered second-subtitle settings for `main_path` (if any exist on disk).
pub(crate) fn restore_per_file_prefs(app: &mut EditorApp, main_path: &Path) {
    if app
        .second_sub
        .as_ref()
        .is_some_and(SecondSubController::has_unsaved_changes)
    {
        return;
    }
    let Some(prefs) = read_per_file_prefs(app, main_path) else {
        return;
    };
    let touch_key = normalized_main_key(main_path);
    app.shell.settings.ui_state.touch_sub_mru(&touch_key);
    let opened = if let Some(ref p) = prefs.path {
        let pb = PathBuf::from(p);
        if pb.exists() {
            app.open_second_subtitle(&pb).is_ok()
        } else {
            false
        }
    } else if let (Some(mkv_p), Some(track)) = (prefs.mkv_path.as_ref(), prefs.mkv_track) {
        let pb = PathBuf::from(mkv_p);
        if pb.exists() {
            app.open_second_subtitle_from_mkv(&pb, track).is_ok()
        } else {
            false
        }
    } else {
        false
    };
    if opened {
        let mode = if prefs.editable {
            SecondSubMode::Editable
        } else {
            SecondSubMode::ReferenceOnly
        };
        app.set_second_subtitle_mode(mode);
        app.set_second_subtitle_column_visible(prefs.show_column);
    }
}

/// Returns `true` when video subtitle rendering should display the second subtitle instead of main.
#[inline]
#[must_use]
pub(crate) fn video_target_is_second(app: &EditorApp) -> bool {
    app.second_sub.as_ref().is_some_and(|sec| {
        sec.mode == SecondSubMode::Editable && sec.video_target == VideoSubTarget::Second
    })
}

/// Returns `true` when the edit box / undo stack currently targets the second subtitle.
#[inline]
#[must_use]
pub(crate) fn edit_target_is_second(app: &EditorApp) -> bool {
    app.second_sub.as_ref().is_some_and(|sec| {
        sec.mode == SecondSubMode::Editable && sec.edit_target == EditTarget::Second
    })
}

/// Synchronizes UI toggles, waveform dashed markers, video switch, and Style Manager availability
/// before `shell.show_with_providers_and_second_sub`. Zero allocations on steady-state frames.
pub(crate) fn sync_pre_show(app: &mut EditorApp) {
    update_second_sub_dirty_menu_flags(app);
    crate::file_menu::poll_video_sub_probe(app);
    let karaoke_on = app.shell.audio.karaoke_mode || app.shell.karaoke.is_some();

    let Some(ref mut sec) = app.second_sub else {
        app.shell.audio.second_sub_range_ms = None;
        app.second_sub_range_sync_key = None;
        app.shell.video.second_sub_switch_visible = false;
        app.shell.video.show_second_sub_on_video = false;
        app.shell.style_manager.second_sub_available = false;
        app.shell.style_manager.target_second_sub = false;
        return;
    };

    // Keep grid line filter and main-script classification synced in O(1) when rev unchanged.
    sec.set_active_line_filter(app.shell.grid.model.line_filter());
    app.shell
        .grid
        .ensure_line_class_fresh(app.shell.doc.script());
    let main_non_text_rev = app.shell.doc.non_text_revision();
    let main_cls = app.shell.grid.model.line_class_index();
    if sec.second_class_index().is_some()
        && main_cls.len()
            == app
                .shell
                .doc
                .script()
                .events_section()
                .map_or(0, ass_core::EventsSection::event_count)
    {
        sec.sync_main_classes_if_changed(main_non_text_rev, main_cls.classes());
    }

    // Karaoke mode works ONLY on the main subtitle; force edit target to Main and hide markers.
    if karaoke_on && sec.edit_target == EditTarget::Second {
        sec.set_edit_target(EditTarget::Main);
    }

    let editable = sec.mode == SecondSubMode::Editable;
    app.shell.video.second_sub_switch_visible = editable;
    app.shell.video.show_second_sub_on_video =
        editable && sec.video_target == VideoSubTarget::Second;
    app.shell.style_manager.second_sub_available = editable;
    if !editable {
        app.shell.style_manager.target_second_sub = false;
    }

    // Clear second_sub_range_sync_key when second_sub disappears; when unchanged on active drag,
    // leave existing matched range untouched (including `None` on unmatched lines).
    if editable && !karaoke_on {
        sec.sync_index();
        let active_main = app.shell.doc.active_line();
        let sync_key = (
            active_main,
            app.shell.doc.non_text_revision(),
            sec.doc.non_text_revision(),
        );
        if app.second_sub_range_sync_key != Some(sync_key) {
            let matched_range = active_main.and_then(|row| {
                let main_ev = app.shell.doc.script().events_section()?.get_event(row)?;
                let hit = sec.best_match_for_main_event(row, main_ev)?;
                Some((i64::from(hit.start_cs) * 10, i64::from(hit.end_cs) * 10))
            });
            app.shell.audio.second_sub_range_ms = matched_range;
            app.second_sub_range_sync_key = Some(sync_key);
        }
    } else {
        app.shell.audio.second_sub_range_ms = None;
        app.second_sub_range_sync_key = None;
    }
}

fn process_pending_second_sort(app: &mut EditorApp) {
    let Some((key, reverse, selected_only)) = app.shell.second_sub_ui.pending_second_sort.take()
    else {
        return;
    };
    let mut sorted_msg = None;
    let mut err_msg = None;
    if let Some(ref mut sec) = app.second_sub {
        let _ = sec.doc.flush_amend();
        let sel: Vec<usize> = sec.doc.selection().to_vec();
        let scope = selected_only.then_some(sel.as_slice());
        match edit_ops::stable_sort(sec.doc.script(), key, reverse, scope) {
            Ok(cmd) => {
                if let Err(err) = sec.commit_edit(cmd, CommitType::ORDER, "sort second subtitles") {
                    err_msg = Some(format!("Sort second subtitles failed: {err}"));
                } else {
                    sec.sync_index();
                    app.shell.file_menu.second_sub_dirty = sec.has_unsaved_changes();
                    sorted_msg = Some(
                        app.shell
                            .catalog
                            .get("status-sorted-second-lines")
                            .unwrap_or("Sorted second subtitle lines.")
                            .to_owned(),
                    );
                }
            }
            Err(err) => {
                err_msg = Some(format!("Sort second subtitles failed: {err}"));
            }
        }
    }
    if let Some(err) = err_msg {
        app.notify_error(err);
    } else if let Some(msg) = sorted_msg {
        if video_target_is_second(app) {
            app.transport.invalidate();
        }
        app.notify_status(msg);
    }
}

/// Processes any panel, video-switch, waveform-drag, or Style Manager actions emitted this frame.
pub(crate) fn process_post_show(app: &mut EditorApp) {
    // 1. Edit-box second-subtitle panel buttons / Main-Second switch.
    let panel_act = std::mem::replace(
        &mut app.shell.second_sub_ui.pending_panel_action,
        SecondSubPanelAction::None,
    );
    match panel_act {
        SecondSubPanelAction::None => {}
        SecondSubPanelAction::CopyText => {
            if let Err(e) = app.second_sub_copy_text() {
                app.notify_error(e.to_string());
            }
        }
        SecondSubPanelAction::UseSecondTiming => {
            if let Err(e) = app.second_sub_use_second_timing() {
                app.notify_error(e.to_string());
            }
        }
        SecondSubPanelAction::UseMainTiming => {
            if let Err(e) = app.second_sub_use_main_timing() {
                app.notify_error(e.to_string());
            }
        }
        SecondSubPanelAction::SetEditTarget(target) => {
            app.set_second_subtitle_edit_target(target);
        }
    }

    // 2. Video Main / Second subtitle toggle.
    if let Some(ui_video::VideoPanelAction::SetSecondSubVideo(show_second)) =
        app.shell.last_video_action
    {
        app.shell.last_video_action = None;
        let target = if show_second {
            VideoSubTarget::Second
        } else {
            VideoSubTarget::Main
        };
        app.set_second_subtitle_video_target(target);
    }

    // 3. Waveform top-strip grab handle drag commit (Mode B only, never in karaoke mode).
    let karaoke_on = app.shell.audio.karaoke_mode || app.shell.karaoke.is_some();
    if let Some(ui_audio::AudioPanelAction::SecondSubTiming {
        start_ms,
        end_ms,
        commit,
    }) = app.shell.last_audio_action
    {
        app.shell.last_audio_action = None;
        if commit
            && !karaoke_on
            && let Some(row) = app.shell.doc.active_line()
            && let Some(main_ev) = app
                .shell
                .doc
                .script()
                .events_section()
                .and_then(|s| s.get_event(row))
            && let Some(ref mut sec) = app.second_sub
            && sec.mode == SecondSubMode::Editable
        {
            sec.sync_index();
            if let Some(hit) = sec.best_match_for_main_event(row, main_ev) {
                if let Err(e) = sec.commit_row_timing_ms(hit.second_row, start_ms, end_ms) {
                    app.notify_error(e.to_string());
                } else {
                    app.second_sub_range_sync_key = None;
                    if video_target_is_second(app) {
                        app.transport.invalidate();
                    }
                }
            }
        }
    }

    // 4. Style Manager commit targeting the second subtitle.
    if let Some((desc, cmd)) = app.shell.second_sub_ui.pending_second_style_edit.take()
        && let Some(ref mut sec) = app.second_sub
    {
        if let Err(e) = sec.commit_edit(cmd, CommitType::STYLES, &desc) {
            app.notify_error(e.to_string());
        } else if video_target_is_second(app) {
            app.transport.invalidate();
        }
    }

    // 5. Style Manager "Copy style to the other subtitle".
    if let Some((style, to_second)) = app.shell.second_sub_ui.pending_copy_style.take()
        && let Err(e) = app.copy_style_between_subtitles(style, to_second)
    {
        app.notify_error(e.to_string());
    }

    // 6. Second-Sub Arrange Lines sort dialog confirmation (`Part A #2`).
    process_pending_second_sort(app);

    // 7. Re-sync second subtitle matcher after Main styles changed (`E-12`).
    if app.shell.second_sub_ui.styles_need_second_sync {
        app.shell.second_sub_ui.styles_need_second_sync = false;
        app.shell
            .grid
            .ensure_line_class_fresh(app.shell.doc.script());
        if let Some(ref mut sec) = app.second_sub {
            sec.sync_index();
            sec.sync_main_classes_from(app.shell.grid.model.line_class_index());
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingSecondSubAction {
    Close,
    OpenFile,
    OpenFromVideo,
}

pub(crate) fn open_second_sub_via_picker(app: &mut EditorApp) -> Result<(), AppError> {
    if let Some(ref mut dialogs) = app.file_dialogs {
        if let Some(path) = dialogs.pick_file(crate::media::PickKind::Subtitles) {
            app.open_second_subtitle(&path)?;
        }
    } else {
        app.notify_status("Open Second Subtitle requires a file dialog or path");
    }
    Ok(())
}

pub(crate) fn open_second_sub_from_video(app: &mut EditorApp) -> Result<(), AppError> {
    let pick_path = if let Some(ref mkv_path) = app.mkv_source_path {
        Some(mkv_path.clone())
    } else if let Some(ref mut dialogs) = app.file_dialogs {
        dialogs.pick_file(crate::media::PickKind::Video)
    } else {
        None
    };
    if let Some(path) = pick_path {
        let resolved_track = std::fs::File::open(&path)
            .ok()
            .and_then(|f| mkv_subs::list_tracks(&mut std::io::BufReader::new(f)).ok())
            .and_then(|tracks| {
                let picker = mkv_import::TrackPickerModel::from_tracks(&tracks);
                picker
                    .rows()
                    .iter()
                    .find(|r| r.selectable)
                    .map(|r| r.track_number)
            })
            .unwrap_or(1);
        app.open_second_subtitle_from_mkv(&path, resolved_track)?;
    } else {
        app.notify_status("Open Second Subtitle from MKV requires a file path");
    }
    Ok(())
}

/// Dispatches `subtitle/second/*` commands. Returns `Ok(true)` if handled.
pub(crate) fn try_run_second_sub_command(
    app: &mut EditorApp,
    cmd_id: &str,
) -> Result<bool, AppError> {
    match cmd_id {
        "subtitle/second/open" => {
            if app
                .second_sub
                .as_ref()
                .is_some_and(SecondSubController::has_unsaved_changes)
            {
                app.pending_second_sub_action = Some(PendingSecondSubAction::OpenFile);
                app.second_sub_close_prompt_open = true;
                return Ok(true);
            }
            open_second_sub_via_picker(app)?;
            Ok(true)
        }
        "subtitle/second/open_video" => {
            if app
                .second_sub
                .as_ref()
                .is_some_and(SecondSubController::has_unsaved_changes)
            {
                app.pending_second_sub_action = Some(PendingSecondSubAction::OpenFromVideo);
                app.second_sub_close_prompt_open = true;
                return Ok(true);
            }
            open_second_sub_from_video(app)?;
            Ok(true)
        }
        "subtitle/second/mode_reference" => {
            app.set_second_subtitle_mode(SecondSubMode::ReferenceOnly);
            Ok(true)
        }
        "subtitle/second/mode_editable" => {
            app.set_second_subtitle_mode(SecondSubMode::Editable);
            Ok(true)
        }
        "subtitle/second/save" => {
            let _ = app.save_second_subtitle_or_save_as()?;
            Ok(true)
        }
        "subtitle/second/close" => {
            let _ = app.request_close_second_subtitle();
            Ok(true)
        }
        "subtitle/second/copy_text" => {
            app.second_sub_copy_text()?;
            Ok(true)
        }
        "subtitle/second/use_second_timing" => {
            app.second_sub_use_second_timing()?;
            Ok(true)
        }
        "subtitle/second/use_main_timing" => {
            app.second_sub_use_main_timing()?;
            Ok(true)
        }
        "subtitle/second/toggle_column" => {
            let cur = app.shell.grid.is_column_shown(ui_grid::GridColumn::Second);
            app.set_second_subtitle_column_visible(!cur);
            Ok(true)
        }
        "subtitle/second/toggle_edit_target" => {
            let next = if edit_target_is_second(app) {
                EditTarget::Main
            } else {
                EditTarget::Second
            };
            app.set_second_subtitle_edit_target(next);
            Ok(true)
        }
        "subtitle/second/toggle_video_target" => {
            let next = if video_target_is_second(app) {
                VideoSubTarget::Main
            } else {
                VideoSubTarget::Second
            };
            app.set_second_subtitle_video_target(next);
            Ok(true)
        }
        _ => Ok(false),
    }
}

#[inline]
fn second_sub_autosave_stem(sec_path: Option<&Path>) -> String {
    namespaced_second_sub_stem(sec_path, "second_sub")
}

/// Enqueues an off-UI-thread autosave snapshot for the second subtitle (Mode B only) onto
/// [`autosave::AutosaveWorker`] using a path-namespaced `.second` stem. Returns `Ok(true)` if a job
/// was enqueued.
pub(crate) fn poll_second_sub_autosave(app: &mut EditorApp, now_ns: u64) -> Result<bool, AppError> {
    if !app.shell.settings.autosave.enabled {
        return Ok(false);
    }
    let on_every_change = app.shell.settings.autosave.on_every_change;
    let interval_ns = app.shell.autosave_interval_ns;
    if !on_every_change
        && (interval_ns == 0
            || now_ns.saturating_sub(app.second_sub_last_autosave_ns) < interval_ns)
    {
        return Ok(false);
    }
    if app.autosave_queue.iter().any(|&(is_sec, _)| is_sec) {
        return Ok(false);
    }
    let (cid, stem, snap) = {
        let Some(ref sec) = app.second_sub else {
            return Ok(false);
        };
        if !sec.has_unsaved_changes() {
            return Ok(false);
        }
        let cid = sec.doc.commit_id();
        if sec.autosave_enqueued_commit == Some(cid) {
            return Ok(false);
        }
        let stem = second_sub_autosave_stem(sec.path.as_deref());
        let snap = sec.doc.snapshot_script_with_pending_amend();
        (cid, stem, snap)
    };
    app.ensure_autosave_worker()?
        .enqueue_snapshot(stem, move || ass_core::serialize_ass_bytes(&snap))
        .map_err(|e| AppError::Autosave(e.to_string()))?;
    app.autosave_in_flight = app.autosave_in_flight.saturating_add(1);
    app.autosave_queue.push_back((true, cid));
    app.second_sub_last_autosave_ns = now_ns;
    if let Some(ref mut sec) = app.second_sub {
        sec.autosave_enqueued_commit = Some(cid);
    }
    Ok(true)
}

/// Discovers crash-recovery candidates for the second subtitle using its namespaced `.second` stem.
pub(crate) fn discover_second_sub_recoveries(app: &EditorApp) -> Vec<autosave::RecoveryCandidate> {
    let sec_path = app.second_sub.as_ref().and_then(|s| s.path.as_deref());
    let stem = second_sub_autosave_stem(sec_path);
    discover_recoveries(&app.autosave_cfg.autosave_dir, &stem, sec_path)
        .map_or_default(|r| r.candidates)
}

impl EditorApp {
    /// Opens a second subtitle from an `.ass`, `.ssa`, `.srt`, or `.vtt` file (Mode A default).
    fn attach_second_sub_ctrl(&mut self, mut ctrl: SecondSubController) {
        let was_video_second = video_target_is_second(self);
        if self.shell.second_sub_ui.editable {
            ctrl.set_mode(SecondSubMode::Editable);
        }
        self.shell
            .grid
            .ensure_line_class_fresh(self.shell.doc.script());
        ctrl.sync_main_classes_from(self.shell.grid.model.line_class_index());
        ctrl.set_active_line_filter(self.shell.grid.model.line_filter());
        self.second_sub = Some(ctrl);
        self.second_sub_close_prompt_open = false;
        self.second_sub_range_sync_key = None;
        self.shell.second_sub_ui.panel_state.cache.clear();
        if was_video_second || video_target_is_second(self) {
            self.transport.invalidate();
        }
        save_per_file_prefs(self);
    }

    /// Opens a second subtitle file (honoring pre-selected Mode A/B in `second_sub_ui.editable`).
    ///
    /// # Errors
    /// Returns [`AppError::Document`] if reading or parsing `path` fails.
    pub fn open_second_subtitle(&mut self, path: &Path) -> Result<(), AppError> {
        let ctrl =
            SecondSubController::open_path(path).map_err(|e| AppError::Document(e.to_string()))?;
        self.attach_second_sub_ctrl(ctrl);
        self.notify_status(format!("Opened second subtitle: {}", path.display()));
        Ok(())
    }

    /// Opens a second subtitle from an in-memory [`ass_core::ScriptFile`] (honoring `editable`).
    pub fn open_second_subtitle_script(
        &mut self,
        script: ass_core::ScriptFile,
        path: Option<PathBuf>,
        format: SecondSubFormat,
    ) {
        let ctrl = SecondSubController::from_script_classified(script, path, format);
        self.attach_second_sub_ctrl(ctrl);
    }

    /// Opens a subtitle track from an MKV container into the second subtitle (reuses `mkv-import`).
    ///
    /// # Errors
    /// Returns [`AppError::Mkv`] if extracting or parsing the track fails.
    pub fn open_second_subtitle_from_mkv(
        &mut self,
        mkv_path: &Path,
        track_number: u64,
    ) -> Result<(), AppError> {
        let ctrl = SecondSubController::open_mkv_track(mkv_path, track_number)
            .map_err(|e| AppError::Mkv(e.to_string()))?;
        self.attach_second_sub_ctrl(ctrl);
        self.notify_status(format!(
            "Opened second subtitle from MKV track {track_number}"
        ));
        Ok(())
    }

    /// Switches the second subtitle between Mode A (`ReferenceOnly`) and Mode B (`Editable`).
    /// Updates `shell.second_sub_ui.editable` even before a second subtitle file is opened.
    pub fn set_second_subtitle_mode(&mut self, mode: SecondSubMode) {
        self.shell.second_sub_ui.editable = mode == SecondSubMode::Editable;
        let was_video_second = video_target_is_second(self);
        if mode == SecondSubMode::ReferenceOnly
            && let Some(ref sec) = self.second_sub
            && sec.edit_target == EditTarget::Second
        {
            self.commit_pending_editbox_time_if_needed();
            if let Err(err) = self.shell.doc.flush_amend() {
                self.notify_error(format!("Failed to flush pending main edit: {err}"));
            }
            self.shell.editbox.set_target_doc_slot(0);
            self.shell.editbox.invalidate_cache();
        }
        let mut flush_err = None;
        if let Some(ref mut sec) = self.second_sub {
            if mode == SecondSubMode::ReferenceOnly
                && let Err(err) = sec.doc.flush_amend()
            {
                flush_err = Some(format!(
                    "Failed to flush pending second subtitle edit: {err}"
                ));
            }
            sec.set_mode(mode);
            self.second_sub_range_sync_key = None;
            if was_video_second && mode == SecondSubMode::ReferenceOnly {
                self.transport.invalidate();
            }
            save_per_file_prefs(self);
        }
        if let Some(err) = flush_err {
            self.notify_error(err);
        }
    }

    /// Switches which subtitle the edit box and undo/redo target (Mode B only).
    pub fn set_second_subtitle_edit_target(&mut self, target: EditTarget) {
        let karaoke_on = self.shell.audio.karaoke_mode || self.shell.karaoke.is_some();
        if karaoke_on && target == EditTarget::Second {
            if let Some(ref mut sec) = self.second_sub {
                sec.set_edit_target(EditTarget::Main);
            }
            self.shell.editbox.set_target_doc_slot(0);
            self.notify_status("Karaoke mode works only on the main subtitle");
            return;
        }
        let mut errs = Vec::new();
        let need_flush = self
            .second_sub
            .as_ref()
            .is_some_and(|sec| sec.edit_target != target);
        if need_flush {
            // Commit any uncommitted EditBox Frame/Time-mode timing edit to the OUTGOING document
            // before switching `edit_target` and invalidating the EditBox cache (B02).
            self.commit_pending_editbox_time_if_needed();
        }
        if need_flush && let Err(err) = self.shell.doc.flush_amend() {
            errs.push(format!("Failed to flush pending main edit: {err}"));
        }
        let mut switched_second = false;
        if let Some(ref mut sec) = self.second_sub {
            if need_flush && let Err(err) = sec.doc.flush_amend() {
                errs.push(format!(
                    "Failed to flush pending second subtitle edit: {err}"
                ));
            }
            sec.set_edit_target(target);
            switched_second = sec.edit_target == EditTarget::Second;
            if switched_second
                && let Some(row) = self.shell.doc.active_line()
                && let Some(main_ev) = self
                    .shell
                    .doc
                    .script()
                    .events_section()
                    .and_then(|s| s.get_event(row))
                && let Some(hit) = sec.best_match_for_main_event(row, main_ev)
            {
                sec.doc
                    .set_selection(Some(hit.second_row), &[hit.second_row]);
            }
        }
        if self.second_sub.is_some() {
            self.shell
                .editbox
                .set_target_doc_slot(u8::from(switched_second));
            self.shell.editbox.invalidate_cache();
        }
        for err in errs {
            self.notify_error(err);
        }
    }

    /// Switches which subtitle script renders onto the video preview (Mode B only; one at a time).
    pub fn set_second_subtitle_video_target(&mut self, target: VideoSubTarget) {
        if let Some(ref mut sec) = self.second_sub {
            sec.set_video_target(target);
            self.transport.invalidate();
        }
    }

    /// Toggles the grid "Second" column visibility and persists per-main-file preference.
    pub fn set_second_subtitle_column_visible(&mut self, visible: bool) {
        self.shell.grid.model.columns.second = visible;
        if let Some(ref mut sec) = self.second_sub {
            sec.show_grid_column = visible;
        }
        save_per_file_prefs(self);
    }

    /// Sets a per-style [`second_sub::StyleClassOverride`] on the open second subtitle and
    /// updates its matcher classes in-place.
    pub fn set_second_subtitle_style_override(
        &mut self,
        style: &str,
        mode: second_sub::StyleClassOverride,
    ) {
        if let Some(ref mut sec) = self.second_sub {
            sec.set_second_style_override(style, mode);
        }
    }

    /// Button 1 (`Alt+Shift+1`): copies matched second-subtitle text into the active main line
    /// (one undo step in the MAIN undo stack).
    pub fn second_sub_copy_text(&mut self) -> Result<bool, AppError> {
        let Some(row) = self.shell.doc.active_line() else {
            return Ok(false);
        };
        let _ = self.shell.doc.flush_amend();
        let Some(ref mut sec) = self.second_sub else {
            return Ok(false);
        };
        let _ = sec.doc.flush_amend();
        sec.sync_index();
        let Some(cmd) = sec.build_copy_text_to_main_cmd(self.shell.doc.script(), row, None) else {
            return Ok(false);
        };
        self.commit_and_sync("Copy text from second subtitle", cmd, CommitType::TEXT)?;
        Ok(true)
    }

    /// Button 2 (`Alt+Shift+2`): applies matched second-subtitle timing to the active main line
    /// (one undo step in MAIN; scales `\k` tags proportionally in centiseconds if present, and
    /// records `AudioOrTyped` Stage-1 provenance).
    pub fn second_sub_use_second_timing(&mut self) -> Result<bool, AppError> {
        let Some(row) = self.shell.doc.active_line() else {
            return Ok(false);
        };
        let _ = self.shell.doc.flush_amend();
        let Some(ref mut sec) = self.second_sub else {
            return Ok(false);
        };
        let _ = sec.doc.flush_amend();
        sec.sync_index();
        let Some(cmd) =
            sec.build_use_second_timing_for_main_cmd(self.shell.doc.script(), row, None)
        else {
            return Ok(false);
        };
        let tracked = self.collect_time_edits_for_cmd(&cmd, |_, _, _| {
            crate::reconcile::TimingProvenance::AudioOrTyped
        });
        self.commit_and_sync_tracked(
            "Use second subtitle timing",
            cmd,
            CommitType::TIMES.union(CommitType::TEXT),
            &tracked,
        )?;
        Ok(true)
    }

    /// Button 3 (`Alt+Shift+3`, Mode B only): applies active main line timing to the matched
    /// second-subtitle line (one undo step in SECOND; scales `\k` tags proportionally if present).
    pub fn second_sub_use_main_timing(&mut self) -> Result<bool, AppError> {
        let Some(row) = self.shell.doc.active_line() else {
            return Ok(false);
        };
        let _ = self.shell.doc.flush_amend();
        let Some(ref mut sec) = self.second_sub else {
            return Ok(false);
        };
        let _ = sec.doc.flush_amend();
        let res = sec
            .apply_main_timing_to_second(self.shell.doc.script(), row, None)
            .map_err(|e| AppError::Edit(e.to_string()))?;
        if res.is_some() {
            self.second_sub_range_sync_key = None;
            if video_target_is_second(self) {
                self.transport.invalidate();
            }
        }
        Ok(res.is_some())
    }

    /// Saves the second subtitle to its current path (Mode B only).
    pub fn save_second_subtitle(&mut self) -> Result<PathBuf, AppError> {
        let dest = self
            .second_sub
            .as_ref()
            .and_then(|s| s.path.clone())
            .ok_or_else(|| {
                AppError::Document("second subtitle has no file path; use Save As".to_owned())
            })?;
        self.save_second_subtitle_as(&dest)?;
        Ok(dest)
    }

    /// Saves the second subtitle to `dest` (Mode B only).
    pub fn save_second_subtitle_as(&mut self, dest: &Path) -> Result<(), AppError> {
        self.commit_pending_editbox_time_if_needed();
        let Some(_save_guard) =
            autosave::SaveLockGuard::try_acquire(&self.autosave_cfg.autosave_dir, dest)
                .map_err(|e| AppError::Autosave(e.to_string()))?
        else {
            let key = "save-document-busy";
            return Err(AppError::Document(
                self.shell.catalog.get(key).unwrap_or(key).to_owned(),
            ));
        };
        let dest_key = autosave::canonical_path_hash(dest);
        if self
            .second_sub
            .as_ref()
            .and_then(|s| s.path.as_deref())
            .is_some_and(|p| p == dest || autosave::canonical_path_hash(p) == dest_key)
            && self
                .second_sub
                .as_ref()
                .is_some_and(|s| s.doc.needs_reload_from_disk())
        {
            let key = "save-document-changed";
            return Err(AppError::Document(
                self.shell.catalog.get(key).unwrap_or(key).to_owned(),
            ));
        }
        if self.shell.settings.autosave.backup_enabled
            && dest.try_exists()?
            && let Err(err) =
                autosave::create_autobackup_namespaced(dest, &self.autosave_cfg.backup_dir)
        {
            self.notify_error(format!("Autobackup failed: {err}"));
        }
        let Some(ref mut sec) = self.second_sub else {
            return Err(AppError::Document("no second subtitle is open".to_owned()));
        };
        sec.save_as(dest)
            .map_err(|e| AppError::Document(e.to_string()))?;
        sec.autosave_enqueued_commit = None;
        save_per_file_prefs(self);
        update_second_sub_dirty_menu_flags(self);
        self.notify_status(format!("Saved second subtitle: {}", dest.display()));
        Ok(())
    }

    /// Saves the second subtitle directly if it has a path, otherwise opens Save As via
    /// `self.file_dialogs`. Returns `Ok(true)` if saved or `Ok(false)` if Save As was cancelled.
    pub fn save_second_subtitle_or_save_as(&mut self) -> Result<bool, AppError> {
        let has_path = self
            .second_sub
            .as_ref()
            .is_some_and(|sec| sec.path.is_some());
        if has_path {
            let _ = self.save_second_subtitle()?;
            return Ok(true);
        }
        if self.second_sub.is_none() {
            return Err(AppError::Document("no second subtitle is open".to_owned()));
        }
        let Some(dialogs) = self.file_dialogs.as_mut() else {
            return Err(AppError::Document(
                "second subtitle has no file path; use Save As".to_owned(),
            ));
        };
        let Some(dest) = dialogs.pick_save("second_subtitle.ass") else {
            return Ok(false);
        };
        self.save_second_subtitle_as(&dest)?;
        Ok(true)
    }

    /// Closes the second subtitle; returns `false` and opens `second_sub_close_prompt_open` if
    /// it has unsaved changes in Mode B.
    pub fn request_close_second_subtitle(&mut self) -> bool {
        if edit_target_is_second(self) {
            self.commit_pending_editbox_time_if_needed();
        }
        if self
            .second_sub
            .as_ref()
            .is_some_and(SecondSubController::has_unsaved_changes)
        {
            self.pending_second_sub_action = Some(PendingSecondSubAction::Close);
            self.second_sub_close_prompt_open = true;
            return false;
        }
        self.force_close_second_subtitle();
        true
    }

    /// Clears second-subtitle state without overwriting remembered per-file prefs (used on
    /// `new_script` or opening another main document so previous file's prefs stay intact).
    pub(crate) fn clear_second_subtitle_state(&mut self) {
        let was_video_second = video_target_is_second(self);
        self.second_sub = None;
        self.second_sub_close_prompt_open = false;
        self.pending_second_sub_action = None;
        self.second_sub_range_sync_key = None;
        self.shell.file_menu.second_sub_dirty = false;
        self.shell.file_menu.second_sub_dirty_label = None;
        self.shell.second_sub_ui.panel_state.cache.clear();
        self.shell.audio.second_sub_range_ms = None;
        self.shell.video.second_sub_switch_visible = false;
        self.shell.video.show_second_sub_on_video = false;
        self.shell.style_manager.second_sub_available = false;
        self.shell.style_manager.target_second_sub = false;
        self.shell.editbox.set_target_doc_slot(0);
        self.shell.editbox.invalidate_cache();
        if was_video_second {
            self.transport.invalidate();
        }
    }

    /// Closes the second subtitle unconditionally (used after Save or Discard in the close prompt).
    pub fn force_close_second_subtitle(&mut self) {
        self.clear_second_subtitle_state();
        save_per_file_prefs(self);
    }

    /// Copies `style` to the other subtitle (`to_second == true` -> Main to Second; `false` ->
    /// Second to Main) as one atomic undo step on the destination subtitle's undo stack.
    pub fn copy_style_between_subtitles(
        &mut self,
        style: AssStyle,
        to_second: bool,
    ) -> Result<(), AppError> {
        let style_name = style.name().to_owned();
        if to_second {
            let Some(ref mut sec) = self.second_sub else {
                return Err(AppError::Document("no second subtitle is open".to_owned()));
            };
            let idx = sec
                .doc
                .script()
                .styles_section()
                .map_or(0, ass_core::StylesSection::style_count);
            let cmd = EditCommand::InsertStyle {
                index: idx,
                style: Box::new(style),
            };
            sec.commit_edit(cmd, CommitType::STYLES, "Copy style from main subtitle")
                .map_err(|e| AppError::Edit(e.to_string()))?;
            if video_target_is_second(self) {
                self.transport.invalidate();
            }
            self.notify_status(format!("Copied style '{style_name}' to second subtitle"));
        } else {
            let idx = self
                .shell
                .doc
                .script()
                .styles_section()
                .map_or(0, ass_core::StylesSection::style_count);
            let cmd = EditCommand::InsertStyle {
                index: idx,
                style: Box::new(style),
            };
            self.commit_and_sync("Copy style from second subtitle", cmd, CommitType::STYLES)?;
            self.notify_status(format!("Copied style '{style_name}' to main subtitle"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::ScriptFile;
    use tempfile::tempdir;

    #[test]
    fn second_sub_autosave_and_recovery_namespace_identical_filenames_across_folders() {
        let dir = tempdir().expect("tempdir");
        let autosave_dir = dir.path().join("autosave");
        let folder_a = dir.path().join("ep01");
        let folder_b = dir.path().join("ep02");
        std::fs::create_dir_all(&folder_a).expect("mkdir a");
        std::fs::create_dir_all(&folder_b).expect("mkdir b");
        let sub_a = folder_a.join("shared.ass");
        let sub_b = folder_b.join("shared.ass");

        let stem_a = second_sub_autosave_stem(Some(&sub_a));
        let stem_b = second_sub_autosave_stem(Some(&sub_b));
        assert_ne!(stem_a, stem_b);
        assert!(stem_a.ends_with(".second"));
        assert!(stem_b.ends_with(".second"));

        let bytes = ass_core::serialize_ass_bytes(&ScriptFile::new_default());
        std::fs::create_dir_all(&autosave_dir).expect("mkdir autosave");
        std::fs::write(
            autosave_dir.join(format!("{stem_a}.20260101-000001.AUTOSAVE.ass")),
            &bytes,
        )
        .expect("write recovery a");

        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        app.autosave_cfg.autosave_dir = autosave_dir;
        let mut ctrl_b = SecondSubController::from_script(
            ScriptFile::new_default(),
            Some(sub_b),
            SecondSubFormat::Ass,
        );
        ctrl_b.set_mode(SecondSubMode::Editable);
        app.second_sub = Some(ctrl_b);
        assert!(
            discover_second_sub_recoveries(&app).is_empty(),
            "recovery from folder A must not collide with same-named second sub in folder B"
        );
    }
}
