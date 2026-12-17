//! Bridge wiring `second-sub` into [`crate::EditorApp`] for both Mode A (Reference only) and
//! Mode B (Editable), including per-main-file settings persistence, MKV track import, isolated
//! undo/redo, close/exit unsaved prompts, autosave/recovery, video switch, waveform markers,
//! Style Manager Main/Second + copy-style, and Karaoke mode / `KaraTemplater` guards.

use crate::{AppError, EditorApp};
use ass_core::{AssStyle, EditCommand};
use autosave::{discover_recoveries, namespaced_second_sub_stem};
use document::CommitType;
use second_sub::{
    EditTarget, SecondSubController, SecondSubError, SecondSubFormat, SecondSubMode, VideoSubTarget,
};
use std::path::{Path, PathBuf};
use subtitle_formats::SubtitleFormatError;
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

/// Returns `true` when `sec` is in Mode B (`Editable`) and has unsaved edits relative to the
/// last open or save (honoring undo/redo back to the saved depth rather than monotonic `commit_id`).
#[inline]
#[must_use]
pub(crate) fn second_sub_has_unsaved_changes(sec: &SecondSubController) -> bool {
    sec.mode == SecondSubMode::Editable
        && (sec.doc.is_dirty() || sec.doc.amended_text_line().is_some())
}

/// The same mode gate as the editor, but only counting persistable edits for recovery.
#[inline]
#[must_use]
pub(crate) fn second_sub_has_recoverable_changes(sec: &SecondSubController) -> bool {
    sec.mode == SecondSubMode::Editable && sec.doc.has_recoverable_unsaved_changes()
}

/// Synchronizes `file_menu.second_sub_dirty` and `second_sub_dirty_label` from `app.second_sub` (`#123`).
/// Zero heap allocations in steady state (when dirty flag and filename label are unchanged).
pub(crate) fn update_second_sub_dirty_menu_flags(app: &mut EditorApp) {
    let desired_label: Option<&str> = app
        .second_sub
        .as_ref()
        .filter(|sec| second_sub_has_unsaved_changes(sec))
        .map(|sec| {
            sec.path
                .as_deref()
                .and_then(Path::file_name)
                .and_then(std::ffi::OsStr::to_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("second_subtitle.ass")
        });
    app.shell.file_menu.second_sub_dirty = desired_label.is_some();
    app.shell.file_menu.second_sub_has_path = app
        .second_sub
        .as_ref()
        .is_some_and(|sec| sec.path.is_some());
    if app.shell.file_menu.second_sub_dirty_label.as_deref() != desired_label {
        app.shell.file_menu.second_sub_dirty_label = desired_label.map(str::to_owned);
    }
}

/// Restores remembered second-subtitle settings for `main_path` (if any exist on disk).
pub(crate) fn restore_per_file_prefs(app: &mut EditorApp, main_path: &Path) {
    if app.preserving_second_on_revert
        || app
            .second_sub
            .as_ref()
            .is_some_and(second_sub_has_unsaved_changes)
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
        app.shell.editbox.target_row_unmapped = false;
        app.sync_cross_doc_undo_menu_labels();
        return;
    };

    // Keep grid line filter and main-script classification synced in O(1) when rev unchanged.
    sec.set_active_line_filter(app.shell.grid.model.line_filter());
    app.shell
        .grid
        .ensure_line_class_fresh(app.shell.doc.script());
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
        sec.sync_main_classes_if_changed(app.shell.grid.model.line_class_rev(), main_cls.classes());
    }

    // Karaoke mode works ONLY on the main subtitle; rollback floating Color/Font dialogs and
    // flush pending edits on the outgoing Second doc before forcing edit target back to Main.
    if karaoke_on && sec.edit_target == EditTarget::Second {
        let mut errs = Vec::new();
        let _ = app.shell.editbox.rollback_color_dialog_on(&mut sec.doc);
        let _ = app.shell.editbox.rollback_font_dialog_on(&mut sec.doc);
        if let Err(err) = sec.doc.flush_amend() {
            let err_text = err.to_string();
            let msg = app.shell.format_catalog(
                "err-flush-second-sub-edit",
                &[("error", &err_text)],
                || format!("Failed to flush pending second subtitle edit: {err_text}"),
            );
            errs.push(msg);
        }
        sec.set_edit_target(EditTarget::Main);
        app.shell.editbox.set_target_doc_slot(0);
        app.shell.editbox.target_row_unmapped = false;
        app.shell.editbox.invalidate_cache();
        for err in errs {
            app.notify_error(err);
        }
        let Some(ref mut sec) = app.second_sub else {
            return;
        };
        let editable = sec.mode == SecondSubMode::Editable;
        app.shell.video.second_sub_switch_visible = editable;
        app.shell.video.show_second_sub_on_video =
            editable && sec.video_target == VideoSubTarget::Second;
        app.shell.style_manager.second_sub_available = editable;
        if !editable {
            app.shell.style_manager.target_second_sub = false;
        }
        app.shell.audio.second_sub_range_ms = None;
        app.second_sub_range_sync_key = None;
        return;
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
            sec.index.revision(),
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
    app.sync_cross_doc_undo_menu_labels();
}

fn process_pending_second_sort(app: &mut EditorApp) {
    let Some((key, reverse, selected_only)) = app.shell.second_sub_ui.pending_second_sort.take()
    else {
        return;
    };
    app.commit_pending_editbox_time_if_needed();
    let mut sorted_key = false;
    let mut raw_err: Option<String> = None;
    let mut invalidate_editbox = false;
    if let Some(ref mut sec) = app.second_sub {
        if let Err(err) = sec.doc.flush_amend() {
            raw_err = Some(err.to_string());
        } else {
            let sel: Vec<usize> = sec.doc.selection().to_vec();
            let scope = selected_only.then_some(sel.as_slice());
            match edit_ops::stable_sort(sec.doc.script(), key, reverse, scope) {
                Ok(cmd) => {
                    let wrapped =
                        ass_core::wrap_permute_command_preserving_folds(sec.doc.script(), cmd);
                    if let Err(err) =
                        sec.commit_edit(wrapped, CommitType::ORDER, "sort second subtitles")
                    {
                        raw_err = Some(err.to_string());
                    } else {
                        sec.sync_index();
                        invalidate_editbox = sec.mode == SecondSubMode::Editable
                            && sec.edit_target == EditTarget::Second;
                        sorted_key = true;
                    }
                }
                Err(err) => {
                    raw_err = Some(err.to_string());
                }
            }
        }
    }
    update_second_sub_dirty_menu_flags(app);
    if let Some(err_str) = raw_err {
        let msg = app.fmt_msg(
            "err-sort-second-failed",
            &[("error", &err_str)],
            &format!("Sort second subtitles failed: {err_str}"),
        );
        app.notify_error(msg);
    } else if sorted_key {
        if invalidate_editbox {
            app.shell.editbox.invalidate_cache();
        }
        if video_target_is_second(app) {
            app.transport.invalidate();
        }
        let msg = app
            .shell
            .catalog
            .get("status-sorted-second-lines")
            .unwrap_or("Sorted second subtitle lines.")
            .to_owned();
        app.notify_status(msg);
    }
}

/// Processes any panel, video-switch, waveform-drag, or Style Manager actions emitted this frame.
#[allow(clippy::too_many_lines)]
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
    if let Some((desc, cmd)) = app.shell.second_sub_ui.pending_second_style_edit.take() {
        let mut style_err = None;
        let mut style_committed = false;
        if let Some(ref mut sec) = app.second_sub {
            if let Err(e) = sec.commit_edit(cmd, CommitType::STYLES, &desc) {
                style_err = Some(e.to_string());
            } else {
                style_committed = true;
            }
        }
        if let Some(err) = style_err {
            app.notify_error(err);
        } else if style_committed {
            app.second_sub_range_sync_key = None;
            update_second_sub_dirty_menu_flags(app);
            if edit_target_is_second(app) {
                app.shell.editbox.invalidate_cache();
            }
            if video_target_is_second(app) {
                app.transport.invalidate();
            }
        }
    }

    // 4b. Style Editor commit targeting the second subtitle (`Opus #17`).
    if app.shell.second_sub_ui.second_style_committed {
        app.shell.second_sub_ui.second_style_committed = false;
        app.second_sub_range_sync_key = None;
        update_second_sub_dirty_menu_flags(app);
        if edit_target_is_second(app) {
            app.shell.editbox.invalidate_cache();
        }
        if video_target_is_second(app) {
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
    ReferenceOnly,
}

pub(crate) fn open_second_sub_via_picker(app: &mut EditorApp) -> Result<(), AppError> {
    if let Some(ref mut dialogs) = app.file_dialogs {
        if let Some(path) = dialogs.pick_file(crate::media::PickKind::Subtitles) {
            app.open_second_subtitle(&path)?;
        }
    } else {
        let msg = app
            .shell
            .catalog
            .get("status-second-sub-need-picker")
            .unwrap_or("Open Second Subtitle requires a file dialog or path")
            .to_owned();
        app.notify_status(msg);
    }
    Ok(())
}

pub(crate) fn open_second_sub_from_video(app: &mut EditorApp) -> Result<(), AppError> {
    let video_mkv_path = app.video_path.as_ref().filter(|p| {
        p.extension().is_some_and(|e| {
            e.eq_ignore_ascii_case("mkv")
                || e.eq_ignore_ascii_case("mka")
                || e.eq_ignore_ascii_case("mks")
                || e.eq_ignore_ascii_case("webm")
        })
    });
    let pick_path = if let Some(vpath) = video_mkv_path {
        Some(vpath.clone())
    } else if app.video_path.is_some() {
        // Active loaded video is not a Matroska container; never fall back to a stale MKV picker.
        if let Some(ref mut dialogs) = app.file_dialogs {
            dialogs.pick_file(crate::media::PickKind::Mkv)
        } else {
            let msg = app
                .shell
                .catalog
                .get("err-open-subtitles-from-video-missing")
                .unwrap_or("Current video has no subtitle tracks.")
                .to_owned();
            return Err(AppError::Mkv(msg));
        }
    } else if let Some(ref mkv_path) = app.mkv_source_path {
        Some(mkv_path.clone())
    } else if let Some(ref mut dialogs) = app.file_dialogs {
        dialogs.pick_file(crate::media::PickKind::Video)
    } else {
        None
    };
    let Some(path) = pick_path else {
        let msg = app
            .shell
            .catalog
            .get("status-second-sub-need-picker")
            .unwrap_or("Open Second Subtitle requires a file dialog or path")
            .to_owned();
        app.notify_status(msg);
        return Ok(());
    };
    crate::file_menu::reject_directory_open(app, &path)?;
    let f = std::fs::File::open(&path).map_err(|e| AppError::Mkv(e.to_string()))?;
    let tracks = mkv_subs::list_tracks(&mut std::io::BufReader::new(f))
        .map_err(|e| AppError::Mkv(e.to_string()))?;
    let mut picker = mkv_import::TrackPickerModel::from_tracks(&tracks);
    let selectable: Vec<u64> = picker
        .rows()
        .iter()
        .filter(|r| r.selectable)
        .map(|r| r.track_number)
        .collect();
    if selectable.is_empty() {
        let msg = app
            .shell
            .catalog
            .get("err-open-subtitles-from-video-missing")
            .unwrap_or("Current video has no subtitle tracks.")
            .to_owned();
        return Err(AppError::Mkv(msg));
    }
    if selectable.len() == 1 {
        app.transport.mkv_picker_for_second_sub = None;
        app.open_second_subtitle_from_mkv(&path, selectable[0])?;
        return Ok(());
    }
    if let Some(&first_num) = selectable.first()
        && let Ok(file2) = std::fs::File::open(&path)
    {
        let _ = picker.load_preview_cancellable(std::io::BufReader::new(file2), first_num, 5, None);
    }
    crate::mkv_host::cancel_mkv_jobs(app);
    app.mkv_picker_records_recent = false;
    app.transport.mkv_picker_from_video = true;
    app.transport.mkv_picker_for_second_sub = Some(path.clone());
    app.mkv_source_path = Some(path);
    let mut dialog_state = ui_mkv_import::MkvImportDialogState::from_picker(picker);
    dialog_state.set_grids_from_tracks(&tracks);
    app.shell.mkv_dialog = dialog_state;
    app.shell.dialogs.open = Some(ui_dialogs::ActiveDialog::MkvImport);
    Ok(())
}

/// Completes track selection from `ActiveDialog::MkvImport` for
/// `Subtitle -> Second Subtitle -> From Video`.
pub(crate) fn import_selected_second_sub_mkv_track(app: &mut EditorApp) -> Result<(), AppError> {
    let selected = if let Some((pending_sel, _)) = app.shell.pending_mkv_import.take() {
        pending_sel
    } else {
        app.shell.mkv_dialog.selected_track_numbers()
    };
    if selected.is_empty() {
        let msg = app
            .shell
            .catalog
            .get("err-open-subtitles-from-video-missing")
            .unwrap_or("Current video has no subtitle tracks.")
            .to_owned();
        return Err(AppError::Mkv(msg));
    }
    if selected.len() > 1 {
        let msg = app
            .shell
            .catalog
            .get("err-second-sub-mkv-single-track")
            .unwrap_or("Please select a single subtitle track for the second subtitle.")
            .to_owned();
        app.shell.mkv_dialog.status_warning = Some(msg.clone());
        app.shell.dialogs.open = Some(ui_dialogs::ActiveDialog::MkvImport);
        return Err(AppError::Mkv(msg));
    }
    let Some(mkv_path) = app.transport.mkv_picker_for_second_sub.take() else {
        let msg = app
            .shell
            .catalog
            .get("err-mkv-no-source")
            .unwrap_or("No MKV source path set.")
            .to_owned();
        return Err(AppError::Mkv(msg));
    };
    app.open_second_subtitle_from_mkv(&mkv_path, selected[0])?;
    app.shell.dialogs.open = None;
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
                .is_some_and(second_sub_has_unsaved_changes)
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
                .is_some_and(second_sub_has_unsaved_changes)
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
pub(crate) fn second_sub_autosave_stem(sec_path: Option<&Path>, untitled_seq: u64) -> String {
    if sec_path.is_some() {
        namespaced_second_sub_stem(sec_path, "second_sub")
    } else {
        autosave::untitled_instance_stem(true, untitled_seq)
    }
}

/// Enqueues an off-UI-thread autosave snapshot for the second subtitle (Mode B only) onto
/// [`autosave::AutosaveWorker`] using a path-namespaced `.second` stem. Returns `Ok(true)` if a job
/// was enqueued.
pub(crate) fn poll_second_sub_autosave(app: &mut EditorApp, now_ns: u64) -> Result<bool, AppError> {
    let auto = &app.shell.applied_settings().autosave;
    if !auto.enabled {
        return Ok(false);
    }
    if now_ns < app.autosave_backoff_until_ns {
        return Ok(false);
    }
    let on_every_change = auto.on_every_change;
    let interval_ns = app.shell.autosave_interval_ns;
    let elapsed_ns = now_ns.saturating_sub(app.second_sub_last_autosave_ns);
    let due = if on_every_change {
        app.second_sub_last_autosave_ns == 0 || elapsed_ns >= ui_shell::ON_EVERY_CHANGE_MIN_GAP_NS
    } else {
        interval_ns > 0 && elapsed_ns >= interval_ns
    };
    if !due {
        return Ok(false);
    }
    if app.has_active_second_autosave_job() {
        return Ok(false);
    }
    let untitled_seq = app.second_sub_untitled_seq;
    let locked_stem = app
        .second_sub_session_lock
        .as_ref()
        .map(|l| l.autosave_stem().to_owned());
    let draft_changed = app.recovery_draft_changed(true);
    let (cid, stem, snap) = {
        let Some(ref sec) = app.second_sub else {
            return Ok(false);
        };
        if sec.mode != SecondSubMode::Editable
            || (!draft_changed
                && (!second_sub_has_recoverable_changes(sec)
                    || sec.autosave_enqueued_commit == Some(sec.doc.autosave_commit_id())))
        {
            return Ok(false);
        }
        let cid = sec.doc.autosave_commit_id();
        let stem = locked_stem
            .unwrap_or_else(|| second_sub_autosave_stem(sec.path.as_deref(), untitled_seq));
        let snap = sec.doc.snapshot_script_for_recovery();
        (cid, stem, snap)
    };
    let draft = app.capture_recovery_draft(true);
    app.enqueue_autosave_snapshot(stem, snap, cid, now_ns, true, draft)?;
    Ok(true)
}

/// Discovers crash-recovery candidates for the second subtitle using its namespaced `.second` stem.
///
/// Only offered after a real unclean end: the lock of this second subtitle was stale, or the
/// previous session ended uncleanly. A `.second` autosave kept after a clean exit is not a crash.
/// Only second-subtitle autosave files are returned, never the autosaves of the same file edited
/// as the main document.
pub(crate) fn discover_second_sub_recoveries(
    app: &EditorApp,
) -> Result<Vec<autosave::RecoveryCandidate>, AppError> {
    if !(app.second_sub_lock_had_stale || app.previous_session_unclean == Some(true)) {
        return Ok(Vec::new());
    }
    let mut locks = autosave::RecoveryLockIndex::scan(&app.autosave_cfg.autosave_dir)
        .map_err(|e| AppError::Autosave(e.to_string()))?;
    discover_second_sub_recoveries_with(app, &mut locks)
}

pub(crate) fn discover_second_sub_recoveries_with(
    app: &EditorApp,
    locks: &mut autosave::RecoveryLockIndex,
) -> Result<Vec<autosave::RecoveryCandidate>, AppError> {
    if !(app.second_sub_lock_had_stale || app.previous_session_unclean == Some(true)) {
        return Ok(Vec::new());
    }
    let sec_path = app.second_sub.as_ref().and_then(|s| s.path.as_deref());
    let stem = second_sub_autosave_stem(sec_path, app.second_sub_untitled_seq);
    let mut candidates = discover_recoveries(&app.autosave_cfg.autosave_dir, &stem, sec_path)
        .map(|r| r.candidates)
        .map_err(|e| AppError::Autosave(e.to_string()))?;
    candidates.retain(|c| {
        c.path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(autosave::is_second_sub_autosave_filename)
            && locks.may_offer(c, app.second_sub_session_lock.as_ref())
    });
    Ok(candidates)
}

impl EditorApp {
    pub(crate) fn acquire_second_sub_session_lock(&mut self) {
        self.acquire_second_sub_session_lock_with_context(false);
    }

    fn acquire_second_sub_session_lock_with_context(&mut self, after_manual_save: bool) {
        self.second_sub_session_lock = None;
        self.second_sub_lock_had_stale = false;
        let Some(sec_path) = self
            .second_sub
            .as_ref()
            .and_then(|s| s.path.as_deref())
            .map(Path::to_path_buf)
        else {
            return;
        };
        let stem = namespaced_second_sub_stem(Some(&sec_path), "second_sub");
        let (lock, had_stale) =
            match autosave::SessionLock::acquire(&self.autosave_cfg.autosave_dir, &stem) {
                Ok(acquired) => acquired,
                Err(err) => {
                    self.push_log_line(format!("ERROR second sub session lock: {err}"));
                    self.offer_second_recovery_after_lock_issue();
                    if after_manual_save {
                        self.notify_saved_recovery_warning(&err.to_string());
                    }
                    return;
                }
            };
        let should_check_recovery = had_stale || !lock.recovery_warnings().is_empty();
        for warning in lock.recovery_warnings() {
            self.push_log_line(format!("WARN {warning}"));
        }
        if let Some(other_pid) = lock.other_live_pid() {
            let fname = sec_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("second_subtitle.ass");
            let mut msg = String::new();
            if self.shell.catalog.format_into(
                "document-open-elsewhere",
                &[("file", fname), ("pid", &other_pid.to_string())],
                &mut msg,
            ) {
                self.notify_status(msg);
            }
        }
        self.second_sub_session_lock = Some(lock);
        if should_check_recovery {
            self.offer_second_recovery_after_lock_issue();
        }
    }

    fn offer_second_recovery_after_lock_issue(&mut self) {
        // Keep offering a snapshot as an unsaved copy even if we couldn't claim
        // the marker. The ownership gate still decides which rows may be discarded.
        self.second_sub_lock_had_stale = true;
        match discover_second_sub_recoveries(self) {
            Ok(cands) => self.append_unique_recovery_candidates(cands),
            Err(err) => self.push_log_line(format!("ERROR second sub recovery scan: {err}")),
        }
    }

    /// Opens a second subtitle from an `.ass`, `.ssa`, `.srt`, or `.vtt` file (Mode A default).
    fn attach_second_sub_ctrl(&mut self, mut ctrl: SecondSubController) {
        let was_video_second = video_target_is_second(self);
        if self
            .second_sub
            .as_ref()
            .is_some_and(|s| s.edit_target == EditTarget::Second)
        {
            self.commit_pending_editbox_time_if_needed();
        }
        if let Some(ref mut old_sec) = self.second_sub {
            let _ = self
                .shell
                .editbox
                .rollback_color_dialog_on(&mut old_sec.doc);
            let _ = self.shell.editbox.rollback_font_dialog_on(&mut old_sec.doc);
            if let Err(err) = old_sec.doc.flush_amend() {
                let err_s = err.to_string();
                let msg = self.fmt_msg(
                    "err-flush-second-sub-edit",
                    &[("error", &err_s)],
                    &format!("Failed to flush pending second subtitle edit: {err_s}"),
                );
                self.notify_error(msg);
            }
        }
        self.shell.editbox.set_target_doc_slot(0);
        self.shell.editbox.target_row_unmapped = false;
        self.shell.editbox.invalidate_cache();
        self.clear_cross_doc_undo_state();
        if ctrl.path.is_none() {
            self.second_sub_untitled_seq = self.second_sub_untitled_seq.saturating_add(1);
        }
        if std::mem::take(&mut self.second_sub_editable_by_recovery) {
            // Mode B was forced for recovered content, not chosen by the user.
            self.shell.second_sub_ui.editable = false;
        }
        if self.shell.second_sub_ui.editable {
            ctrl.set_mode(SecondSubMode::Editable);
        }
        self.shell
            .grid
            .ensure_line_class_fresh(self.shell.doc.script());
        ctrl.sync_main_classes_from(self.shell.grid.model.line_class_index());
        ctrl.set_active_line_filter(self.shell.grid.model.line_filter());
        self.shell.apply_undo_budget_to(&mut ctrl.doc);
        self.second_sub = Some(ctrl);
        self.second_sub_last_autosave_ns = 0;
        self.second_sub_close_prompt_open = false;
        self.pending_second_sub_action = None;
        self.shell.style_manager.target_second_sub = false;
        self.second_sub_range_sync_key = None;
        self.invalidate_audio_inactive_cache();
        self.shell.second_sub_ui.panel_state.cache.clear();
        self.acquire_second_sub_session_lock();
        update_second_sub_dirty_menu_flags(self);
        if was_video_second || video_target_is_second(self) {
            self.transport.invalidate();
        }
        save_per_file_prefs(self);
    }

    fn second_sub_error_to_app(&self, err: SecondSubError) -> AppError {
        match err {
            SecondSubError::Io(io_err) => AppError::Document(self.localized_io_reason(&io_err)),
            SecondSubError::Format(fmt_err) => {
                AppError::Document(fmt_err.localized_message(&self.shell.catalog))
            }
            SecondSubError::ZeroEvents(path) => AppError::Document(self.fmt_msg(
                "err-second-sub-zero-events",
                &[("path", &path)],
                &format!("No subtitle cues or lines found in {path}."),
            )),
            SecondSubError::UnsupportedFormat(fmt) => AppError::Document(self.fmt_msg(
                "err-second-sub-unsupported",
                &[("format", &fmt)],
                &format!("Unsupported second subtitle format: {fmt}"),
            )),
            SecondSubError::MkvImport(imp_err) => AppError::Mkv(
                crate::mkv_host::format_mkv_import_failed(self, &imp_err.to_string()),
            ),
            SecondSubError::MkvTrackNotFound { .. } | SecondSubError::Mkv(_) => {
                let msg = err.to_string();
                AppError::Mkv(msg)
            }
            SecondSubError::ReadOnly => AppError::Document(
                self.shell
                    .catalog
                    .get("err-second-sub-readonly")
                    .unwrap_or("Second subtitle is read-only; switch to editable mode first.")
                    .to_owned(),
            ),
            SecondSubError::NoSavePath => AppError::Document(
                self.shell
                    .catalog
                    .get("err-second-sub-no-path")
                    .unwrap_or("Second subtitle has no file path; use Save As.")
                    .to_owned(),
            ),
            SecondSubError::Document(doc_err) => {
                AppError::Document(self.format_document_error(&doc_err))
            }
            SecondSubError::Autosave(auto_err) => {
                AppError::Autosave(self.localized_autosave_error(&auto_err))
            }
            SecondSubError::EventIndexOutOfRange(_) => AppError::Edit(err.to_string()),
        }
    }

    /// Opens a second subtitle file (honoring pre-selected Mode A/B in `second_sub_ui.editable`).
    ///
    /// # Errors
    /// Returns [`AppError`] if reading or parsing `path` fails.
    pub fn open_second_subtitle(&mut self, path: &Path) -> Result<(), AppError> {
        crate::file_menu::reject_directory_open(self, path)?;
        let ctrl =
            SecondSubController::open_path(path).map_err(|e| self.second_sub_error_to_app(e))?;
        self.second_sub_recovery_origin_dir = None;
        self.attach_second_sub_ctrl(ctrl);
        let path_s = path.display().to_string();
        let msg = self.fmt_msg(
            "status-opened-second-sub",
            &[("path", &path_s)],
            &format!("Opened second subtitle: {path_s}"),
        );
        self.notify_status(msg);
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
        let track_s = track_number.to_string();
        let msg = self.fmt_msg(
            "status-opened-second-sub-mkv",
            &[("track", &track_s)],
            &format!("Opened second subtitle from MKV track {track_s}"),
        );
        self.notify_status(msg);
        Ok(())
    }

    /// Switches the second subtitle between Mode A (`ReferenceOnly`) and Mode B (`Editable`).
    /// Updates `shell.second_sub_ui.editable` even before a second subtitle file is opened.
    /// A dirty document must remain editable until its save succeeds.
    pub fn set_second_subtitle_mode(&mut self, mode: SecondSubMode) {
        let was_video_second = video_target_is_second(self);
        if mode == SecondSubMode::ReferenceOnly && edit_target_is_second(self) {
            self.commit_pending_editbox_time_if_needed();
        }
        if mode == SecondSubMode::ReferenceOnly
            && let Some(ref mut sec) = self.second_sub
        {
            // The menu may already have toggled its checkbox. Keep the actual mode, targets,
            // Save command and recovery state intact on Cancel, Save As cancellation or error.
            self.shell.second_sub_ui.editable = sec.mode == SecondSubMode::Editable;
            if sec.edit_target == EditTarget::Second {
                let _ = self.shell.editbox.rollback_color_dialog_on(&mut sec.doc);
                let _ = self.shell.editbox.rollback_font_dialog_on(&mut sec.doc);
            }
            sec.doc.break_coalescing();
            if let Err(err) = sec.doc.flush_amend() {
                let err_s = err.to_string();
                let msg = self.shell.format_catalog(
                    "err-flush-second-sub-edit",
                    &[("error", &err_s)],
                    || format!("Failed to flush pending second subtitle edit: {err_s}"),
                );
                self.notify_error(msg);
                return;
            }
            if second_sub_has_unsaved_changes(sec) {
                self.pending_second_sub_action = Some(PendingSecondSubAction::ReferenceOnly);
                self.second_sub_close_prompt_open = true;
                update_second_sub_dirty_menu_flags(self);
                return;
            }
            if sec.edit_target == EditTarget::Second {
                self.shell.editbox.set_target_doc_slot(0);
                self.shell.editbox.target_row_unmapped = false;
                self.shell.editbox.invalidate_cache();
            }
        }
        self.shell.second_sub_ui.editable = mode == SecondSubMode::Editable;
        self.second_sub_editable_by_recovery = false;
        if mode == SecondSubMode::ReferenceOnly {
            self.shell.editbox.target_row_unmapped = false;
            self.clear_cross_doc_undo_state();
        }
        if let Some(ref mut sec) = self.second_sub {
            sec.set_mode(mode);
            self.second_sub_range_sync_key = None;
            if was_video_second && mode == SecondSubMode::ReferenceOnly {
                self.transport.invalidate();
            }
            update_second_sub_dirty_menu_flags(self);
            save_per_file_prefs(self);
        }
    }

    /// Switches which subtitle the edit box and undo/redo target (Mode B only).
    pub fn set_second_subtitle_edit_target(&mut self, target: EditTarget) {
        let karaoke_on = self.shell.audio.karaoke_mode || self.shell.karaoke.is_some();
        if karaoke_on && target == EditTarget::Second {
            self.enforce_karaoke_main_edit_target();
            return;
        }
        let mut errs = Vec::new();
        let prev_target = self.second_sub.as_ref().map(|sec| sec.edit_target);
        let need_flush = prev_target.is_some_and(|prev| prev != target);
        if need_flush {
            self.rollback_outgoing_edit_target(prev_target);
            // Commit any uncommitted EditBox Frame/Time-mode timing edit to the OUTGOING document
            // before switching `edit_target` and invalidating the EditBox cache (B02).
            self.commit_pending_editbox_time_if_needed();
            self.shell.doc.break_coalescing();
        }
        if need_flush && let Err(err) = self.shell.doc.flush_amend() {
            let err_text = err.to_string();
            errs.push(self.fmt_msg(
                "err-flush-main-edit",
                &[("error", &err_text)],
                &format!("Failed to flush pending main edit: {err_text}"),
            ));
        }
        let mut switched_second = false;
        let mut target_unmapped = false;
        if let Some(ref mut sec) = self.second_sub {
            if need_flush {
                sec.doc.break_coalescing();
                if let Err(err) = sec.doc.flush_amend() {
                    let err_text = err.to_string();
                    errs.push(self.shell.format_catalog(
                        "err-flush-second-sub-edit",
                        &[("error", &err_text)],
                        || format!("Failed to flush pending second subtitle edit: {err_text}"),
                    ));
                }
            }
            sec.set_edit_target(target);
            switched_second = sec.edit_target == EditTarget::Second;
            if switched_second {
                sec.sync_index();
                let matched = self.shell.doc.active_line().and_then(|row| {
                    let main_ev = self.shell.doc.script().events_section()?.get_event(row)?;
                    sec.best_match_for_main_event(row, main_ev)
                        .map(|h| h.second_row)
                });
                if let Some(sec_row) = matched {
                    sec.doc.set_selection(Some(sec_row), &[sec_row]);
                } else {
                    target_unmapped = true;
                }
            }
        }
        if self.second_sub.is_some() {
            self.shell
                .editbox
                .set_target_doc_slot(u8::from(switched_second));
            self.shell.editbox.target_row_unmapped = switched_second && target_unmapped;
            self.shell.editbox.invalidate_cache();
        }
        self.sync_cross_doc_undo_menu_labels();
        for err in errs {
            self.notify_error(err);
        }
    }

    fn enforce_karaoke_main_edit_target(&mut self) {
        let mut errs = Vec::new();
        let was_second = self
            .second_sub
            .as_ref()
            .is_some_and(|s| s.edit_target == EditTarget::Second);
        if was_second {
            self.commit_pending_editbox_time_if_needed();
        }
        if let Some(ref mut sec) = self.second_sub {
            let _ = self.shell.editbox.rollback_color_dialog_on(&mut sec.doc);
            let _ = self.shell.editbox.rollback_font_dialog_on(&mut sec.doc);
            sec.doc.break_coalescing();
            if was_second && let Err(err) = sec.doc.flush_amend() {
                let err_text = err.to_string();
                errs.push(self.shell.format_catalog(
                    "err-flush-second-sub-edit",
                    &[("error", &err_text)],
                    || format!("Failed to flush pending second subtitle edit: {err_text}"),
                ));
            }
            sec.set_edit_target(EditTarget::Main);
        }
        self.shell.editbox.set_target_doc_slot(0);
        self.shell.editbox.target_row_unmapped = false;
        if was_second {
            self.shell.editbox.invalidate_cache();
        }
        self.sync_cross_doc_undo_menu_labels();
        for err in errs {
            self.notify_error(err);
        }
        self.notify_cat(
            "status-second-sub-karaoke-main-only",
            "Karaoke mode works only on the main subtitle",
        );
    }

    fn rollback_outgoing_edit_target(&mut self, prev_target: Option<EditTarget>) {
        match prev_target {
            Some(EditTarget::Main) => {
                let _ = self
                    .shell
                    .editbox
                    .rollback_color_dialog_on(&mut self.shell.doc);
                let _ = self
                    .shell
                    .editbox
                    .rollback_font_dialog_on(&mut self.shell.doc);
            }
            Some(EditTarget::Second) => {
                if let Some(ref mut sec) = self.second_sub {
                    let _ = self.shell.editbox.rollback_color_dialog_on(&mut sec.doc);
                    let _ = self.shell.editbox.rollback_font_dialog_on(&mut sec.doc);
                }
            }
            None => {}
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

    fn collect_second_sub_target_main_rows(&self) -> Vec<usize> {
        let mut rows: Vec<usize> = self.shell.doc.selection().to_vec();
        if rows.is_empty()
            && let Some(active) = self.shell.doc.active_line()
        {
            rows.push(active);
        }
        if let Some(vis) = self.shell.grid.model.visible_slice() {
            rows.retain(|r| vis.binary_search(r).is_ok());
        }
        rows.sort_unstable();
        rows.dedup();
        rows
    }

    /// Button 1 (`Alt+Shift+1`): copies matched second-subtitle text into the selected main line(s)
    /// (one atomic undo step in the MAIN undo stack).
    pub fn second_sub_copy_text(&mut self) -> Result<bool, AppError> {
        if self.shell.is_filtered_empty() {
            self.shell.notify_filter_no_visible_rows();
            return Ok(false);
        }
        self.commit_pending_editbox_time_if_needed();
        let rows = self.collect_second_sub_target_main_rows();
        if rows.is_empty() {
            return Ok(false);
        }
        self.shell
            .doc
            .flush_amend()
            .map_err(|e| AppError::Document(self.format_document_error(&e)))?;
        let Some(ref mut sec) = self.second_sub else {
            return Ok(false);
        };
        sec.doc.flush_amend().map_err(|e| {
            AppError::Document(crate::EditorApp::format_document_error_with_catalog(
                &self.shell.catalog,
                &e,
            ))
        })?;
        sec.sync_index();
        let main_script = self.shell.doc.script();
        let mut cmds = Vec::with_capacity(rows.len());
        for &row in &rows {
            if let Some(cmd) = sec.build_copy_text_to_main_cmd(main_script, row, None) {
                cmds.push(cmd);
            }
        }
        let cmd = match cmds.len() {
            0 => return Ok(false),
            1 => cmds.pop().unwrap_or(EditCommand::Batch(Vec::new())),
            _ => EditCommand::Batch(cmds),
        };
        self.commit_and_sync("Copy text from second subtitle", cmd, CommitType::TEXT)?;
        Ok(true)
    }

    /// Button 2 (`Alt+Shift+2`): applies matched second-subtitle timing to the selected main line(s)
    /// (one atomic undo step in MAIN; scales `\k` tags proportionally in centiseconds if present, and
    /// records `AudioOrTyped` Stage-1 provenance).
    pub fn second_sub_use_second_timing(&mut self) -> Result<bool, AppError> {
        if self.shell.is_filtered_empty() {
            self.shell.notify_filter_no_visible_rows();
            return Ok(false);
        }
        self.commit_pending_editbox_time_if_needed();
        let rows = self.collect_second_sub_target_main_rows();
        if rows.is_empty() {
            return Ok(false);
        }
        self.shell
            .doc
            .flush_amend()
            .map_err(|e| AppError::Document(self.format_document_error(&e)))?;
        let Some(ref mut sec) = self.second_sub else {
            return Ok(false);
        };
        sec.doc.flush_amend().map_err(|e| {
            AppError::Document(crate::EditorApp::format_document_error_with_catalog(
                &self.shell.catalog,
                &e,
            ))
        })?;
        sec.sync_index();
        let main_script = self.shell.doc.script();
        let mut cmds = Vec::with_capacity(rows.len());
        for &row in &rows {
            if let Some(cmd) = sec.build_use_second_timing_for_main_cmd(main_script, row, None) {
                cmds.push(cmd);
            }
        }
        let cmd = match cmds.len() {
            0 => return Ok(false),
            1 => cmds.pop().unwrap_or(EditCommand::Batch(Vec::new())),
            _ => EditCommand::Batch(cmds),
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

    /// Button 3 (`Alt+Shift+3`, Mode B only): applies selected main line timing(s) to the matched
    /// second-subtitle line(s) (one atomic undo step in SECOND; scales `\k` tags proportionally if
    /// present; records cross-document Undo when invoked while editing Main so `Ctrl+Z` reverts it).
    pub fn second_sub_use_main_timing(&mut self) -> Result<bool, AppError> {
        if self.shell.is_filtered_empty() {
            self.shell.notify_filter_no_visible_rows();
            return Ok(false);
        }
        self.commit_pending_editbox_time_if_needed();
        let rows = self.collect_second_sub_target_main_rows();
        if rows.is_empty() {
            return Ok(false);
        }
        self.shell
            .doc
            .flush_amend()
            .map_err(|e| AppError::Document(self.format_document_error(&e)))?;
        let main_cid = self.shell.doc.commit_id();
        let (changed, sec_cid, was_target_second) = {
            let Some(ref mut sec) = self.second_sub else {
                return Ok(false);
            };
            sec.doc.flush_amend().map_err(|e| {
                AppError::Document(crate::EditorApp::format_document_error_with_catalog(
                    &self.shell.catalog,
                    &e,
                ))
            })?;
            let updated = sec
                .apply_main_timings_to_second(self.shell.doc.script(), &rows)
                .map_err(|e| AppError::Edit(e.to_string()))?;
            (
                updated.len(),
                sec.doc.commit_id(),
                sec.mode == SecondSubMode::Editable && sec.edit_target == EditTarget::Second,
            )
        };
        if changed > 0 {
            self.second_sub_range_sync_key = None;
            update_second_sub_dirty_menu_flags(self);
            if was_target_second {
                self.shell.editbox.invalidate_cache();
                self.clear_cross_doc_undo_state();
            } else {
                self.record_cross_doc_undo_pair(main_cid, sec_cid);
            }
            if video_target_is_second(self) {
                self.transport.invalidate();
            }
        }
        Ok(changed > 0)
    }

    /// Saves the second subtitle to its current path (Mode B only).
    pub fn save_second_subtitle(&mut self) -> Result<PathBuf, AppError> {
        let dest = self
            .second_sub
            .as_ref()
            .and_then(|s| s.path.clone())
            .ok_or_else(|| {
                AppError::Document(
                    self.shell
                        .catalog
                        .get("err-second-sub-no-path")
                        .unwrap_or("second subtitle has no file path; use Save As")
                        .to_owned(),
                )
            })?;
        self.save_second_subtitle_as(&dest)?;
        Ok(dest)
    }

    /// Saves the second subtitle to `dest` (Mode B only).
    /// Rejects immediate `WebVTT` writes: use interactive Save As for explicit confirmation.
    pub fn save_second_subtitle_as(&mut self, dest: &Path) -> Result<(), AppError> {
        if second_sub::detect_format(dest) == Some(second_sub::SecondSubFormat::WebVtt) {
            // This immediate API cannot defer. Interactive callers use the review gate.
            let key = "err-second-vtt-confirm";
            return Err(AppError::Document(
                self.shell.catalog.get(key).unwrap_or(key).to_owned(),
            ));
        }
        self.save_second_subtitle_as_inner(dest, None)
    }

    pub(crate) fn save_second_subtitle_as_with_encoding(
        &mut self,
        dest: &Path,
        encoding: &str,
        has_bom: bool,
    ) -> Result<(), AppError> {
        self.save_second_subtitle_as_inner(dest, Some((encoding, has_bom)))
    }

    /// Steps every successful second-subtitle save must run once the file is written and the
    /// controller already records the new path: forget the autosave marker, move the session lock
    /// when the path changed, remember the per-file prefs and refresh the dirty menu flags.
    pub(crate) fn finish_second_sub_save(&mut self, path_changed: bool) {
        self.second_sub_recovery_origin_dir = None;
        if let Some(ref mut sec) = self.second_sub {
            sec.autosave_enqueued_commit = None;
        }
        if path_changed || self.second_sub_session_lock.is_none() {
            self.acquire_second_sub_session_lock_with_context(true);
        }
        save_per_file_prefs(self);
        update_second_sub_dirty_menu_flags(self);
    }

    fn prepare_second_sub_rebased_garbage(
        &self,
        dest: &Path,
    ) -> Result<project::GarbageSectionPatch, AppError> {
        let fmt_is_ass = matches!(
            second_sub::detect_format(dest),
            None | Some(second_sub::SecondSubFormat::Ass)
        );
        let Some(ref sec) = self.second_sub else {
            return Err(AppError::Document(
                self.shell
                    .catalog
                    .get("err-no-second-subtitle")
                    .unwrap_or("no second subtitle is open")
                    .to_owned(),
            ));
        };
        if sec.mode != SecondSubMode::Editable {
            return Err(self.second_sub_error_to_app(SecondSubError::ReadOnly));
        }
        if !fmt_is_ass {
            return Ok(project::GarbageSectionPatch::Unchanged);
        }
        let old_dir = sec
            .path
            .as_deref()
            .and_then(Path::parent)
            .and_then(Path::to_str);
        let origin_dir = self
            .second_sub_recovery_origin_dir
            .as_deref()
            .and_then(Path::to_str);
        Ok(match dest.parent().and_then(Path::to_str) {
            Some(nd) => project::patch_rebased_project_links_for_save(
                sec.doc.script(),
                old_dir.or(origin_dir),
                nd,
            ),
            None => project::GarbageSectionPatch::Unchanged,
        })
    }

    fn encode_rebased_second_ass_bytes(
        &mut self,
        dest: &Path,
        encoding_override: Option<(&str, bool)>,
        rebased_garbage: &project::GarbageSectionPatch,
        save_lock: &mut crate::LockedSaveDestination,
        autobackup_err: Option<&str>,
    ) -> Result<(String, bool, Vec<u8>), AppError> {
        let (enc, has_bom, payload_res) = {
            let Some(ref mut sec) = self.second_sub else {
                return Err(AppError::Document(
                    self.shell
                        .catalog
                        .get("err-no-second-subtitle")
                        .unwrap_or("no second subtitle is open")
                        .to_owned(),
                ));
            };
            sec.doc.flush_amend().map_err(|e| {
                AppError::Document(crate::EditorApp::format_document_error_with_catalog(
                    &self.shell.catalog,
                    &e,
                ))
            })?;
            let (enc, bom) = match encoding_override {
                Some((e, b)) => (e.to_owned(), b),
                None => (sec.doc.encoding().to_owned(), sec.doc.has_bom()),
            };
            let res = Self::encode_ass_payload_bytes(
                sec.doc.script(),
                &enc,
                bom,
                rebased_garbage.clone(),
            );
            (enc, bom, res)
        };
        match payload_res {
            Ok(bytes) => Ok((enc, has_bom, bytes)),
            Err(crate::AssEncodeError::Unmappable { encoding, snap }) => {
                if let Some(msg) = autobackup_err {
                    self.push_log_line(format!("ERROR {msg}"));
                }
                self.pending_save_destination = save_lock.observation.take();
                let message = self.open_lossy_encoding_prompt(
                    dialogs_model::LossyEncodingTarget::Second,
                    dest,
                    &encoding,
                    &snap,
                );
                Err(AppError::UnmappableEncoding { encoding, message })
            }
            Err(crate::AssEncodeError::Format { message }) => {
                if let Some(msg) = autobackup_err {
                    self.push_log_line(format!("ERROR {msg}"));
                }
                let dest_s = dest.display().to_string();
                let msg = self.fmt_msg(
                    "warn-save-unmappable-chars",
                    &[("encoding", &enc), ("path", &dest_s)],
                    &format!(
                        "Cannot save cleanly in {enc}: some characters cannot be \
                         represented when saving '{dest_s}'."
                    ),
                );
                self.shell.status_message.clone_from(&msg);
                self.notice = Some(msg.clone());
                Err(AppError::Document(format!("{msg}: {message}")))
            }
        }
    }

    fn finish_rebased_second_ass_save(
        &mut self,
        dest: &Path,
        encoding_override: Option<(&str, bool)>,
        rebased_garbage: project::GarbageSectionPatch,
        mut save_lock: crate::LockedSaveDestination,
        autobackup_err: Option<String>,
    ) -> Result<(), AppError> {
        let (enc, has_bom, bytes) = self.encode_rebased_second_ass_bytes(
            dest,
            encoding_override,
            &rebased_garbage,
            &mut save_lock,
            autobackup_err.as_deref(),
        )?;
        let meta = match autosave::write_atomic_metadata_with_publication(
            dest,
            &bytes,
            false,
            save_lock.publication,
        ) {
            Ok(m) => m,
            Err(error) => {
                if let Some(msg) = autobackup_err {
                    self.push_log_line(format!("ERROR {msg}"));
                }
                return Err(self.manual_atomic_save_error(dest, &error));
            }
        };
        let stamp = document::DiskStamp::from_bytes(&meta, bytes);
        if let Some(ref mut sec) = self.second_sub {
            crate::EditorApp::apply_garbage_patch_to_doc(&mut sec.doc, rebased_garbage);
            sec.mark_saved_at_path_with_bom(dest, SecondSubFormat::Ass, &enc, has_bom, Some(stamp));
        }
        let path_changed = save_lock.path_changed;
        drop(save_lock);
        self.finish_second_sub_save(path_changed);
        self.notify_second_sub_saved(dest, autobackup_err);
        Ok(())
    }

    fn notify_second_sub_saved(&mut self, dest: &Path, autobackup_err: Option<String>) {
        let dest_s = dest.display().to_string();
        let saved_msg = self.fmt_msg(
            "status-saved-second-sub",
            &[("path", &dest_s)],
            &format!("Saved second subtitle: {dest_s}"),
        );
        self.notify_status(saved_msg);
        if let Some(msg) = autobackup_err {
            self.notify_error(msg);
        }
    }

    fn map_second_sub_save_error(
        &mut self,
        dest: &Path,
        save_lock: &mut crate::LockedSaveDestination,
        autobackup_err: Option<String>,
        e: SecondSubError,
    ) -> AppError {
        if let Some(msg) = autobackup_err {
            self.push_log_line(format!("ERROR {msg}"));
        }
        let unmappable_enc = match e {
            SecondSubError::Format(SubtitleFormatError::UnmappableCharacters { ref encoding })
            | SecondSubError::Document(document::DocumentError::SubtitleFormat(
                SubtitleFormatError::UnmappableCharacters { ref encoding },
            )) => Some(encoding.clone()),
            _ => None,
        };
        if let Some(encoding) = unmappable_enc {
            let snap_text = self.second_sub.as_ref().map_or_else(String::new, |sec| {
                let snap = sec.doc.snapshot_script_with_pending_amend();
                ass_core::serialize_ass(&snap)
            });
            self.pending_save_destination = save_lock.observation.take();
            let message = self.open_lossy_encoding_prompt(
                dialogs_model::LossyEncodingTarget::Second,
                dest,
                &encoding,
                &snap_text,
            );
            return AppError::UnmappableEncoding { encoding, message };
        }
        match e {
            SecondSubError::Autosave(ref error)
            | SecondSubError::Document(document::DocumentError::Autosave(ref error)) => {
                self.manual_atomic_save_error(dest, error)
            }
            SecondSubError::Io(ref io_err) => self.map_manual_io_error(dest, io_err),
            other => {
                let msg = self.second_sub_error_to_app(other).user_message();
                self.manual_save_error(dest, &msg)
            }
        }
    }

    fn save_second_subtitle_as_inner(
        &mut self,
        dest: &Path,
        encoding_override: Option<(&str, bool)>,
    ) -> Result<(), AppError> {
        crate::file_menu::commit_pending_time_before_save(self, true);
        let rebased_garbage = self.prepare_second_sub_rebased_garbage(dest)?;
        let mut save_lock = self.lock_save_destination(dest, true)?;
        let mut autobackup_err: Option<String> = None;
        if self.shell.applied_settings().autosave.backup_enabled
            && std::fs::symlink_metadata(dest).is_ok_and(|m| m.is_file())
            && let Err(err) =
                autosave::create_autobackup_namespaced(dest, &self.autosave_cfg.backup_dir)
        {
            let msg = self.fmt_msg(
                "err-autobackup-failed",
                &[("error", &err.to_string())],
                &format!("Autobackup failed: {err}"),
            );
            autobackup_err = Some(msg);
        }
        if !matches!(rebased_garbage, project::GarbageSectionPatch::Unchanged) {
            return self.finish_rebased_second_ass_save(
                dest,
                encoding_override,
                rebased_garbage,
                save_lock,
                autobackup_err,
            );
        }
        let save_res = {
            let Some(ref mut sec) = self.second_sub else {
                return Err(AppError::Document(
                    self.shell
                        .catalog
                        .get("err-no-second-subtitle")
                        .unwrap_or("no second subtitle is open")
                        .to_owned(),
                ));
            };
            match encoding_override {
                Some((enc, bom)) => {
                    sec.save_as_strict_with_publication(dest, enc, bom, save_lock.publication)
                }
                None => sec.save_as_with_publication(dest, save_lock.publication),
            }
        };
        if let Err(e) = save_res {
            return Err(self.map_second_sub_save_error(dest, &mut save_lock, autobackup_err, e));
        }
        let path_changed = save_lock.path_changed;
        drop(save_lock);
        self.finish_second_sub_save(path_changed);
        self.notify_second_sub_saved(dest, autobackup_err);
        Ok(())
    }

    /// Returns true only once saved. Save As cancellation and pending `WebVTT` or non-ASS
    /// confirmation both leave the document open and return false (`CORE-16`).
    pub fn save_second_subtitle_or_save_as(&mut self) -> Result<bool, AppError> {
        if let Some(dest) = self.second_sub.as_ref().and_then(|sec| sec.path.clone()) {
            let fmt = second_sub::detect_format(&dest);
            if fmt == Some(second_sub::SecondSubFormat::WebVtt) {
                return crate::file_menu::prompt_second_vtt_save(self, dest);
            }
            if matches!(
                fmt,
                Some(second_sub::SecondSubFormat::Srt | second_sub::SecondSubFormat::Ssa)
            ) && !self.shell.file_menu.suppress_non_ass_save_notice
            {
                self.remember_save_destination(&dest, true)?;
                let enc = self
                    .second_sub
                    .as_ref()
                    .map_or_else(|| "UTF-8".to_owned(), |s| s.encoding().to_owned());
                self.shell.file_menu.modal =
                    Some(ui_shell::file_menu_state::FileModal::NonAssSaveNotice(
                        ui_shell::file_menu_state::NonAssSaveRequest::new(dest, enc, true, None),
                    ));
                return Ok(false);
            }
            let _ = self.save_second_subtitle()?;
            return Ok(true);
        }
        if self.second_sub.is_none() {
            return Err(AppError::Document(
                self.shell
                    .catalog
                    .get("err-no-second-subtitle")
                    .unwrap_or("no second subtitle is open")
                    .to_owned(),
            ));
        }
        if self.file_dialogs.is_none() {
            return Err(AppError::Document(
                self.shell
                    .catalog
                    .get("err-second-sub-no-path")
                    .unwrap_or("second subtitle has no file path; use Save As")
                    .to_owned(),
            ));
        }
        crate::file_menu::save_as_interactive(self, true)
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
            .is_some_and(second_sub_has_unsaved_changes)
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
        if self.preserving_second_on_revert {
            return;
        }
        self.second_sub_recovery_origin_dir = None;
        let was_video_second = video_target_is_second(self);
        if let Some(mut old_sec) = self.second_sub.take() {
            let _ = self
                .shell
                .editbox
                .rollback_color_dialog_on(&mut old_sec.doc);
            let _ = self.shell.editbox.rollback_font_dialog_on(&mut old_sec.doc);
        }
        self.second_sub_session_lock = None;
        self.second_sub_lock_had_stale = false;
        self.second_sub_last_autosave_ns = 0;
        self.second_sub_close_prompt_open = false;
        self.pending_second_sub_action = None;
        self.second_sub_range_sync_key = None;
        self.invalidate_audio_inactive_cache();
        self.shell.file_menu.second_sub_dirty = false;
        self.shell.file_menu.second_sub_dirty_label = None;
        self.shell.file_menu.second_sub_has_path = false;
        self.shell.second_sub_ui.panel_state.cache.clear();
        self.shell.audio.second_sub_range_ms = None;
        self.shell.video.second_sub_switch_visible = false;
        self.shell.video.show_second_sub_on_video = false;
        self.shell.style_manager.second_sub_available = false;
        self.shell.style_manager.target_second_sub = false;
        self.shell.editbox.set_target_doc_slot(0);
        self.shell.editbox.target_row_unmapped = false;
        self.shell.editbox.invalidate_cache();
        self.clear_cross_doc_undo_state();
        if was_video_second {
            self.transport.invalidate();
        }
    }

    /// Closes the second subtitle unconditionally (used after Save or Discard in the close prompt).
    pub fn force_close_second_subtitle(&mut self) {
        self.clear_second_subtitle_state();
        save_per_file_prefs(self);
    }

    /// Dismisses the second-subtitle unsaved-changes confirmation prompt without closing.
    pub fn cancel_second_sub_close_prompt(&mut self) {
        self.second_sub_close_prompt_open = false;
        self.pending_second_sub_action = None;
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
            {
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
            }
            update_second_sub_dirty_menu_flags(self);
            if edit_target_is_second(self) {
                self.shell.editbox.invalidate_cache();
            }
            if video_target_is_second(self) {
                self.transport.invalidate();
            }
            let msg = self.fmt_msg(
                "status-copied-style-to-second",
                &[("name", &style_name)],
                &format!("Copied style '{style_name}' to second subtitle"),
            );
            self.notify_status(msg);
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
            let msg = self.fmt_msg(
                "status-copied-style-to-main",
                &[("name", &style_name)],
                &format!("Copied style '{style_name}' to main subtitle"),
            );
            self.notify_status(msg);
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
    fn text_only_karaoke_change_updates_sibling_match_and_waveform() {
        use ass_core::{AssEvent, AssTime};
        let script = |rows: [(&str, u32, &str); 2]| {
            let mut script = ScriptFile::new_default();
            let sec = script.ensure_events_section_mut();
            for (style, start, text) in rows {
                let mut ev =
                    AssEvent::dialogue(AssTime::from_cs(start), AssTime::from_cs(180), text);
                ev.set_style_str(style);
                sec.push_event(ev);
            }
            script
        };
        let main = script([("OP-Romaji", 100, "Main"), ("OP-VI", 100, "Lyrics")]);
        let second = script([
            ("Default", 100, "Dialogue"),
            ("OP-Romaji", 110, r"{\k20}Kana"),
        ]);
        let mut app = EditorApp::new_without_demo_media(main);
        app.shell.doc.set_selection(Some(1), &[1]);
        app.set_second_subtitle_mode(SecondSubMode::Editable);
        app.open_second_subtitle_script(second, None, SecondSubFormat::Ass);
        sync_pre_show(&mut app);
        assert_eq!(app.shell.audio.second_sub_range_ms, Some((1000, 1800)));
        for (text, expected, changed) in [
            (r"{\k20}Main", 1, true),
            (r"{\k20}Edited", 1, false),
            ("Main", 0, true),
        ] {
            let before = app.second_sub.as_ref().unwrap().index.revision();
            app.shell.doc.amend_text(0, "edit", text).unwrap();
            let ev = app.shell.doc.script().events().next().unwrap();
            app.shell.grid.sync_row_text_only(0, ev, text);
            sync_pre_show(&mut app);
            let ctrl = app.second_sub.as_ref().unwrap();
            let sibling = app.shell.doc.script().events().nth(1).unwrap();
            assert_eq!(
                ctrl.best_match_for_main_event(1, sibling)
                    .unwrap()
                    .second_row,
                expected
            );
            assert_eq!(ctrl.index.revision() != before, changed);
            let start = if expected == 1 { 1100 } else { 1000 };
            assert_eq!(app.shell.audio.second_sub_range_ms, Some((start, 1800)));
        }
    }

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

        let stem_a = second_sub_autosave_stem(Some(&sub_a), 0);
        let stem_b = second_sub_autosave_stem(Some(&sub_b), 0);
        assert_ne!(stem_a, stem_b);
        assert!(stem_a.ends_with(".second"));
        assert!(stem_b.ends_with(".second"));
        let untitled_stem = second_sub_autosave_stem(None, 3);
        assert!(autosave::is_second_sub_autosave_filename(&format!(
            "{untitled_stem}.2026-01-01-00-00-01.AUTOSAVE.ass"
        )));
        assert!(untitled_stem.contains(".p"));

        let bytes = ass_core::serialize_ass_bytes(&ScriptFile::new_default());
        std::fs::create_dir_all(&autosave_dir).expect("mkdir autosave");
        std::fs::write(
            autosave_dir.join(format!("{stem_a}.2026-01-01-00-00-01.AUTOSAVE.ass")),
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
            discover_second_sub_recoveries(&app)
                .expect("discover second recoveries")
                .is_empty(),
            "recovery from folder A must not collide with same-named second sub in folder B"
        );
    }

    const H06_ASS: &str = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Invented\n";

    /// Writes `sec.ass`, then a newer autosave named `stem`; returns the second path.
    fn h06_setup(dir: &Path, stem: &str, stale_lock: Option<&str>) -> (PathBuf, PathBuf) {
        let autosave_dir = dir.join("autosave");
        std::fs::create_dir_all(&autosave_dir).expect("mkdir");
        let sec_path = dir.join("sec.ass");
        std::fs::write(&sec_path, H06_ASS).expect("write second");
        std::thread::sleep(std::time::Duration::from_millis(30));
        let snap = autosave_dir.join(format!("{stem}.AUTOSAVE.0000000001000-0001.ass"));
        std::fs::write(&snap, H06_ASS).expect("write autosave");
        if let Some(lock_stem) = stale_lock {
            std::fs::write(
                autosave_dir.join(format!("{lock_stem}.session.lock")),
                "pid=999999999\nstart_time=1\nts=1\n",
            )
            .expect("stale lock");
        }
        (sec_path, snap)
    }

    fn h06_app(dir: &Path) -> EditorApp {
        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        app.autosave_cfg.autosave_dir = dir.join("autosave");
        app
    }

    #[test]
    fn h06a_clean_exit_leftover_second_autosave_is_not_offered() {
        let dir = tempdir().expect("tempdir");
        let sec_probe = dir.path().join("sec.ass");
        let stem = namespaced_second_sub_stem(Some(&sec_probe), "second_sub");
        let (sec_path, snap) = h06_setup(dir.path(), &stem, None);
        let mut app = h06_app(dir.path());
        app.open_second_subtitle(&sec_path).expect("open second");
        app.finish_subtitle_open_hooks(&dir.path().join("main.ass"));
        assert!(
            app.recovery_candidates.iter().all(|c| c.path != snap),
            "no crash happened, so no recovery dialog: {:?}",
            app.recovery_candidates
        );
        assert_ne!(
            app.shell.dialogs.open,
            Some(ui_dialogs::ActiveDialog::CrashRecovery)
        );
    }

    #[test]
    fn h06a_real_crash_is_offered_whatever_the_order_of_events() {
        // Stale lock: the second subtitle is opened first (manual open), then the hooks run.
        let dir = tempdir().expect("tempdir");
        let sec_probe = dir.path().join("sec.ass");
        let stem = namespaced_second_sub_stem(Some(&sec_probe), "second_sub");
        let (sec_path, snap) = h06_setup(dir.path(), &stem, Some(&stem));
        let mut app = h06_app(dir.path());
        app.open_second_subtitle(&sec_path).expect("open second");
        assert!(
            app.recovery_candidates.iter().any(|c| c.path == snap),
            "the stale lock is consumed by the open, so it must be offered right away"
        );
        app.finish_subtitle_open_hooks(&dir.path().join("main.ass"));
        assert_eq!(
            app.recovery_candidates
                .iter()
                .filter(|c| c.path == snap)
                .count(),
            1,
            "never offered twice"
        );

        // Unclean previous session, no stale lock for this file.
        let dir2 = tempdir().expect("tempdir");
        let probe2 = dir2.path().join("sec.ass");
        let stem2 = namespaced_second_sub_stem(Some(&probe2), "second_sub");
        let (sec2, snap2) = h06_setup(dir2.path(), &stem2, None);
        let mut app2 = h06_app(dir2.path());
        app2.previous_session_unclean = Some(true);
        app2.open_second_subtitle(&sec2).expect("open second");
        app2.finish_subtitle_open_hooks(&dir2.path().join("main.ass"));
        assert!(app2.recovery_candidates.iter().any(|c| c.path == snap2));
    }

    #[test]
    fn h06b_second_discovery_never_returns_main_autosaves_of_the_same_file() {
        let dir = tempdir().expect("tempdir");
        let sec_probe = dir.path().join("sec.ass");
        let main_stem = autosave::namespaced_doc_stem(Some(&sec_probe), "sec");
        let (sec_path, main_snap) = h06_setup(dir.path(), &main_stem, None);
        let second_stem = namespaced_second_sub_stem(Some(&sec_path), "second_sub");
        let second_snap = dir
            .path()
            .join("autosave")
            .join(format!("{second_stem}.AUTOSAVE.0000000001000-0002.ass"));
        std::fs::write(&second_snap, H06_ASS).expect("write second autosave");
        let mut app = h06_app(dir.path());
        app.previous_session_unclean = Some(true);
        app.open_second_subtitle(&sec_path).expect("open second");
        let found = discover_second_sub_recoveries(&app).expect("discover");
        assert!(found.iter().all(|c| c.path != main_snap), "{found:?}");
        assert!(found.iter().any(|c| c.path == second_snap), "{found:?}");
        assert!(found.iter().all(|c| {
            c.path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(autosave::is_second_sub_autosave_filename)
        }));
    }

    #[test]
    fn opus2_v03_new_02_h03_01_and_v02_new_01_second_sub_bridge_guards() {
        let raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,5,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,{=fold1}Second\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,First\n";
        let sec_script = ass_core::parse_ass(raw).value;
        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        app.set_second_subtitle_mode(SecondSubMode::Editable);
        app.open_second_subtitle_script(sec_script, None, SecondSubFormat::Ass);

        // Switching edit target to Second and opening color dialog on sec.doc, then enabling karaoke
        // must roll back color dialog on sec.doc cleanly and return editbox target to slot 0.
        app.set_second_subtitle_edit_target(EditTarget::Second);
        if let Some(ref mut sec) = app.second_sub {
            app.shell.editbox.open_color_dialog_for_doc(&mut sec.doc, 1);
            assert!(
                app.shell
                    .editbox
                    .apply_color_dialog_eyedropper_rgba([255, 0, 0], &mut sec.doc)
            );
            assert_ne!(sec.doc.effective_event_text(0), Some("{=fold1}Second"));
        }
        assert!(app.shell.editbox.has_open_helper_dialog());
        app.shell.audio.karaoke_mode = true;
        sync_pre_show(&mut app);
        assert!(!app.shell.editbox.has_open_helper_dialog());
        assert_eq!(app.shell.editbox.target_doc_slot, 0);
        assert_eq!(
            app.second_sub.as_ref().unwrap().doc.effective_event_text(0),
            Some("{=fold1}Second")
        );
        app.shell.audio.karaoke_mode = false;

        // V02-NEW-01: pending_second_style_edit marks second_sub_dirty.
        let mut new_style = AssStyle::default();
        new_style.set_name("Alt");
        let insert_idx = app
            .second_sub
            .as_ref()
            .unwrap()
            .doc
            .script()
            .styles_section()
            .map_or(0, ass_core::StylesSection::style_count);
        app.shell.second_sub_ui.pending_second_style_edit = Some((
            "Add style".to_owned(),
            EditCommand::InsertStyle {
                index: insert_idx,
                style: Box::new(new_style),
            },
        ));
        process_post_show(&mut app);
        assert!(app.shell.file_menu.second_sub_dirty);

        // H03-04: open_second_sub_from_video surfaces missing tracks error instead of guessing track 1.
        let dir = tempdir().expect("tempdir");
        let not_mkv = dir.path().join("bad.mkv");
        std::fs::write(&not_mkv, b"not an mkv").expect("write");
        app.mkv_source_path = Some(not_mkv);
        assert!(open_second_sub_from_video(&mut app).is_err());

        // V03-NEW-02: sorting second subtitles wraps fold markers across permutation.
        app.shell.second_sub_ui.pending_second_sort =
            Some((edit_ops::SortKey::Start, false, false));
        process_post_show(&mut app);
        let evs: Vec<String> = app
            .second_sub
            .as_ref()
            .unwrap()
            .doc
            .script()
            .events()
            .map(|e| e.text().to_owned())
            .collect();
        assert_eq!(evs[0], "First");
        assert!(evs[1].contains("Second"));
    }

    #[test]
    fn opus8_opus17_second_sub_session_lock_has_path_and_style_editor_invalidation() {
        let dir = tempdir().expect("tempdir");
        let sec_path = dir.path().join("ep01_second.ass");
        let raw = "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Second\n";
        std::fs::write(&sec_path, raw).expect("write sec");

        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        app.autosave_cfg.autosave_dir = dir.path().join("autosave");
        app.set_second_subtitle_mode(SecondSubMode::Editable);
        app.open_second_subtitle(&sec_path).expect("open sec");

        assert!(app.second_sub_session_lock.is_some());
        assert!(app.shell.file_menu.second_sub_has_path);
        let lock_file = app
            .second_sub_session_lock
            .as_ref()
            .expect("lock")
            .path()
            .to_path_buf();
        assert!(lock_file.exists());

        app.set_second_subtitle_edit_target(EditTarget::Second);
        app.set_second_subtitle_video_target(VideoSubTarget::Second);
        app.transport.last_commit = Some(999);
        app.shell.second_sub_ui.second_style_committed = true;
        process_post_show(&mut app);
        assert!(!app.shell.second_sub_ui.second_style_committed);
        assert!(app.transport.last_commit.is_none());

        app.force_close_second_subtitle();
        assert!(app.second_sub_session_lock.is_none());
        assert!(!app.shell.file_menu.second_sub_has_path);
    }
}
