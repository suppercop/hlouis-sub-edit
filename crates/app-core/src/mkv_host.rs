//! Non-blocking, cancellable Matroska (`MKV`/`MKA`/`MKS`) scan, preview, and import workers
//! (`#50` & `#53`) connecting `mkv-import` / `ui-mkv-import` to `EditorApp`.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, TryRecvError};

use document::DocumentController;
use mkv_import::{
    ImportError, ImportOutput, MultiTrackMode, TrackPickerModel,
    import_tracks_with_warnings_cancellable,
};
use mkv_subs::{MkvError, TrackInfo, list_tracks_cancellable};
use ui_dialogs::ActiveDialog;
use ui_mkv_import::{MAX_SEPARATE_TRACKS, MkvImportDialogState, separate_track_limit_message};
use ui_shell::file_menu_state::UnsavedPendingAction;

use crate::{AppError, EditorApp};

pub(crate) enum MkvScanResult {
    AutoImported {
        path: PathBuf,
        output: ImportOutput,
        warnings: Vec<String>,
    },
    ShowPicker {
        path: PathBuf,
        tracks: Vec<TrackInfo>,
        picker: TrackPickerModel,
    },
    NoSubtitleTracks,
    Cancelled,
    Err(String),
}

pub(crate) struct MkvScanJob {
    pub doc_instance_id: u64,
    pub record_recent: bool,
    pub from_video: bool,
    pub cancel: Arc<AtomicBool>,
    pub progress_bits: Arc<AtomicU32>,
    pub rx: mpsc::Receiver<MkvScanResult>,
    pub handle: Option<std::thread::JoinHandle<()>>,
}

pub(crate) struct MkvPreviewResult {
    pub path: PathBuf,
    pub track_number: u64,
    pub picker: TrackPickerModel,
    pub error: Option<String>,
}

pub(crate) struct MkvPreviewJob {
    pub track_number: u64,
    pub cancel: Arc<AtomicBool>,
    pub rx: mpsc::Receiver<MkvPreviewResult>,
    pub handle: Option<std::thread::JoinHandle<()>>,
}

pub(crate) struct MkvImportJob {
    pub doc_instance_id: u64,
    pub path: PathBuf,
    record_recent: bool,
    merge_is_edit: bool,
    from_video: bool,
    pub cancel: Arc<AtomicBool>,
    pub progress_bits: Arc<AtomicU32>,
    pub rx: mpsc::Receiver<Result<(ImportOutput, Vec<String>), ImportError>>,
    pub handle: Option<std::thread::JoinHandle<()>>,
}

#[inline]
fn request_wake(wake: Option<&egui::Context>) {
    if let Some(ctx) = wake {
        ctx.request_repaint();
    }
}

fn retire_handle(app: &mut EditorApp, handle: Option<std::thread::JoinHandle<()>>) {
    app.transport
        .retired_mkv_handles
        .retain(|h| !h.is_finished());
    if let Some(h) = handle
        && !h.is_finished()
    {
        app.transport.retired_mkv_handles.push(h);
    }
}

fn is_import_cancelled(err: &ImportError) -> bool {
    matches!(err, ImportError::Mkv(MkvError::Cancelled))
}

fn update_atomic_progress(bits: &AtomicU32, done: u64, total: u64, wake: Option<&egui::Context>) {
    #[allow(clippy::cast_possible_truncation)]
    let frac = if total > 0 {
        (done as f64 / total as f64).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    bits.store(frac.to_bits(), Ordering::Relaxed);
    request_wake(wake);
}

fn run_mkv_scan_worker(
    path: PathBuf,
    cancel: &AtomicBool,
    progress_bits: &Arc<AtomicU32>,
    wake: Option<&egui::Context>,
) -> MkvScanResult {
    let file = match File::open(&path) {
        Ok(f) => f,
        Err(e) => return MkvScanResult::Err(e.to_string()),
    };
    let mut reader = BufReader::new(file);
    let tracks = match list_tracks_cancellable(&mut reader, Some(cancel)) {
        Ok(t) => t,
        Err(MkvError::Cancelled) => return MkvScanResult::Cancelled,
        Err(e) => return MkvScanResult::Err(e.to_string()),
    };
    let mut picker = TrackPickerModel::from_tracks(&tracks);
    if picker.rows().is_empty() {
        return MkvScanResult::NoSubtitleTracks;
    }
    let selectable: Vec<u64> = picker
        .rows()
        .iter()
        .filter(|r| r.selectable)
        .map(|r| r.track_number)
        .collect();

    if selectable.len() == 1 {
        if let Err(e) = reader.seek(SeekFrom::Start(0)) {
            return MkvScanResult::Err(e.to_string());
        }
        let wake_cb = wake.cloned();
        let prog_cb = Arc::clone(progress_bits);
        return match import_tracks_with_warnings_cancellable(
            reader,
            &selectable,
            MultiTrackMode::MergeSeparateStyles,
            Some(cancel),
            move |done, total| {
                update_atomic_progress(&prog_cb, done, total, wake_cb.as_ref());
            },
        ) {
            Ok((output, warnings)) => MkvScanResult::AutoImported {
                path,
                output,
                warnings,
            },
            Err(ref e) if is_import_cancelled(e) => MkvScanResult::Cancelled,
            Err(e) => MkvScanResult::Err(e.to_string()),
        };
    }

    if let Some(first_num) = selectable.first().copied()
        && let Ok(file2) = File::open(&path)
        && let Err(ref e) =
            picker.load_preview_cancellable(BufReader::new(file2), first_num, 5, Some(cancel))
        && is_import_cancelled(e)
    {
        return MkvScanResult::Cancelled;
    }
    MkvScanResult::ShowPicker {
        path,
        tracks,
        picker,
    }
}

fn format_mkv_scan_failed(app: &EditorApp, err: &str) -> String {
    app.fmt_msg(
        "err-mkv-scan-failed",
        &[("error", err)],
        &format!("MKV scan failed: {err}"),
    )
}

pub(crate) fn format_mkv_import_failed(app: &EditorApp, err: &str) -> String {
    app.fmt_msg(
        "err-mkv-import-failed",
        &[("error", err)],
        &format!("MKV import failed: {err}"),
    )
}

fn start_mkv_scan_job_inner(
    app: &mut EditorApp,
    path: &Path,
    record_recent: bool,
    from_video: bool,
) {
    cancel_scan_and_preview_jobs(app);
    if let Some(mut job) = app.transport.mkv_import_job.take() {
        job.cancel.store(true, Ordering::Relaxed);
        retire_handle(app, job.handle.take());
    }

    app.transport.pending_mkv_replacement = None;
    let path_owned = path.to_path_buf();
    let cancel = Arc::new(AtomicBool::new(false));
    let progress_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
    app.shell.mkv_dialog = MkvImportDialogState::default();
    app.shell.mkv_dialog.in_progress = true;
    app.shell.mkv_dialog.progress = 0.0;
    app.shell.mkv_dialog.cancel_flag = Arc::clone(&cancel);
    // Defer mutating `app.mkv_source_path`, `mkv_picker_records_recent`, and
    // `mkv_picker_from_video` until scan succeeds (`FILE-NEW-05`).
    app.shell.dialogs.open = Some(ActiveDialog::MkvImport);
    app.last_open_dialog = app.shell.dialogs.open;

    let doc_instance_id = app.shell.doc.instance_id();
    let wake = app.wake_ctx.clone();
    let cancel_t = Arc::clone(&cancel);
    let progress_t = Arc::clone(&progress_bits);
    let path_t = path_owned;
    let (tx, rx) = mpsc::channel();

    let spawn_res = std::thread::Builder::new()
        .name("hlouis-mkv-scan".to_owned())
        .spawn(move || {
            let outcome = run_mkv_scan_worker(path_t, &cancel_t, &progress_t, wake.as_ref());
            let _ = tx.send(outcome);
            request_wake(wake.as_ref());
        });

    match spawn_res {
        Ok(handle) => {
            app.transport.mkv_scan_job = Some(MkvScanJob {
                doc_instance_id,
                record_recent,
                from_video,
                cancel,
                progress_bits,
                rx,
                handle: Some(handle),
            });
        }
        Err(err) => {
            app.shell.mkv_dialog.in_progress = false;
            if app.shell.dialogs.open == Some(ActiveDialog::MkvImport) {
                app.shell.dialogs.open = None;
                app.last_open_dialog = None;
            }
            let err_s = err.to_string();
            let msg = format_mkv_scan_failed(app, &err_s);
            app.shell.mkv_dialog.status_warning = Some(msg.clone());
            app.notify_error(msg);
        }
    }
}

/// Starts a background MKV subtitle scan from the active video (and auto-imports if 1 selectable
/// track exists).
pub fn start_mkv_scan_job(app: &mut EditorApp, path: &Path) {
    start_mkv_scan_job_inner(app, path, false, true);
}

/// Starts a background MKV subtitle scan for `Open Subtitles` / direct file open, recording
/// `recent_files` only once import/picker succeeds when `record_recent` is `true` (`FILE-NEW-05`).
pub fn start_mkv_scan_job_for_open(app: &mut EditorApp, path: &Path, record_recent: bool) {
    start_mkv_scan_job_inner(app, path, record_recent, false);
}

/// Starts a background track preview load (`load_preview_cancellable`) for `track_num`.
pub fn start_mkv_preview_job(app: &mut EditorApp, track_num: u64) {
    if let Some(mut old) = app.transport.mkv_preview_job.take() {
        old.cancel.store(true, Ordering::Relaxed);
        retire_handle(app, old.handle.take());
    }
    let Some(path) = app.mkv_source_path.clone() else {
        return;
    };

    let cancel = Arc::new(AtomicBool::new(false));
    app.shell.mkv_dialog.cancel_flag = Arc::new(AtomicBool::new(false));
    let mut worker_picker = app.shell.mkv_dialog.picker.clone();
    let wake = app.wake_ctx.clone();
    let cancel_t = Arc::clone(&cancel);
    let path_t = path.clone();
    let (tx, rx) = mpsc::channel();

    if let Ok(handle) = std::thread::Builder::new()
        .name("hlouis-mkv-preview".to_owned())
        .spawn(move || {
            let error = match File::open(&path_t) {
                Ok(file) => match worker_picker.load_preview_cancellable(
                    BufReader::new(file),
                    track_num,
                    5,
                    Some(&cancel_t),
                ) {
                    Ok(_) => None,
                    Err(ref e) if is_import_cancelled(e) => return,
                    Err(e) => Some(e.to_string()),
                },
                Err(e) => Some(e.to_string()),
            };
            let _ = tx.send(MkvPreviewResult {
                path: path_t,
                track_number: track_num,
                picker: worker_picker,
                error,
            });
            request_wake(wake.as_ref());
        })
    {
        app.transport.mkv_preview_job = Some(MkvPreviewJob {
            track_number: track_num,
            cancel,
            rx,
            handle: Some(handle),
        });
    }
}

fn separate_capacity_error(app: &EditorApp) -> AppError {
    AppError::Mkv(separate_track_limit_message(&app.shell.catalog).to_owned())
}

pub(crate) fn validate_mkv_separate_selection(
    app: &EditorApp,
    selected: &[u64],
    mode: MultiTrackMode,
) -> Result<(), AppError> {
    if mode != MultiTrackMode::SeparateScripts || selected.len() <= MAX_SEPARATE_TRACKS {
        return Ok(());
    }

    // Preserve the extractor's deduplication for direct callers. Picker rows are already unique.
    let mut seen = [0; MAX_SEPARATE_TRACKS];
    let mut count = 0;
    for &track in selected {
        if seen[..count].contains(&track) {
            continue;
        }
        let Some(slot) = seen.get_mut(count) else {
            return Err(separate_capacity_error(app));
        };
        *slot = track;
        count += 1;
    }
    Ok(())
}

/// Only a user-selected multi-track merge is an edit. Both ordinary single-track Open and
/// explicit separate-track opening otherwise produce new documents, even if extraction uses
/// the same Merged output representation.
pub(crate) fn merge_selection_is_edit(selected: &[u64], mode: MultiTrackMode) -> bool {
    mode == MultiTrackMode::MergeSeparateStyles
        && selected
            .first()
            .is_some_and(|first| selected[1..].iter().any(|n| n != first))
}

/// Dispatches `mkv/import` to either the Second Subtitle MKV picker target or the Main import job.
pub(crate) fn run_mkv_import_command(app: &mut EditorApp) -> Result<(), AppError> {
    if app.transport.mkv_picker_for_second_sub.is_some() {
        crate::second_sub_bridge::import_selected_second_sub_mkv_track(app)
    } else {
        start_mkv_import_job(app)
    }
}

/// Starts a non-blocking cancellable MKV track import worker for `mkv/import` (`#50` & `#53`).
pub fn start_mkv_import_job(app: &mut EditorApp) -> Result<(), AppError> {
    let mkv_path = app.mkv_source_path.clone().ok_or_else(|| {
        let msg = app
            .shell
            .catalog
            .get("err-mkv-no-source")
            .unwrap_or("No MKV source path set.")
            .to_owned();
        AppError::Mkv(msg)
    })?;
    let (selected, mode) =
        if let Some((pending_sel, pending_mode)) = app.shell.pending_mkv_import.take() {
            (pending_sel, pending_mode)
        } else {
            (
                app.shell.mkv_dialog.selected_track_numbers(),
                app.shell.mkv_dialog.multi_mode,
            )
        };
    if selected.is_empty() {
        let msg = app
            .shell
            .catalog
            .get("err-mkv-no-tracks")
            .unwrap_or("Please select at least one subtitle track to import.")
            .to_owned();
        return Err(AppError::Mkv(msg));
    }

    validate_mkv_separate_selection(app, &selected, mode)?;
    let merge_is_edit = merge_selection_is_edit(&selected, mode);

    if let Some(mut old) = app.transport.mkv_import_job.take() {
        old.cancel.store(true, Ordering::Relaxed);
        retire_handle(app, old.handle.take());
    }

    let cancel = Arc::new(AtomicBool::new(false));
    let progress_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
    app.shell.mkv_dialog.cancel_flag = Arc::clone(&cancel);
    app.shell.mkv_dialog.in_progress = true;
    app.shell.mkv_dialog.progress = 0.0;
    app.shell.mkv_dialog.status_warning = None;
    app.shell.mkv_dialog.import_warnings.clear();
    app.shell.dialogs.open = Some(ActiveDialog::MkvImport);
    app.last_open_dialog = app.shell.dialogs.open;

    let doc_instance_id = app.shell.doc.instance_id();
    let wake = app.wake_ctx.clone();
    let cancel_t = Arc::clone(&cancel);
    let progress_t = Arc::clone(&progress_bits);
    let path_t = mkv_path.clone();
    let (tx, rx) = mpsc::channel();

    let handle = std::thread::Builder::new()
        .name("hlouis-mkv-import".to_owned())
        .spawn(move || {
            let res = match File::open(&path_t) {
                Ok(file) => {
                    let wake_cb = wake.clone();
                    let prog_cb = Arc::clone(&progress_t);
                    import_tracks_with_warnings_cancellable(
                        BufReader::new(file),
                        &selected,
                        mode,
                        Some(&cancel_t),
                        move |done, total| {
                            update_atomic_progress(&prog_cb, done, total, wake_cb.as_ref());
                        },
                    )
                }
                Err(e) => Err(ImportError::Mkv(MkvError::Io(e))),
            };
            let _ = tx.send(res);
            request_wake(wake.as_ref());
        })
        .map_err(|e| AppError::Mkv(e.to_string()))?;

    app.transport.mkv_import_job = Some(MkvImportJob {
        doc_instance_id,
        path: mkv_path,
        record_recent: app.mkv_picker_records_recent,
        merge_is_edit,
        from_video: app.transport.mkv_picker_from_video,
        cancel,
        progress_bits,
        rx,
        handle: Some(handle),
    });
    Ok(())
}

/// Cancels any active MKV scan/preview/import job cleanly (`mkv/cancel_reading`).
pub fn cancel_mkv_jobs(app: &mut EditorApp) {
    // Cancelling a running import can leave the picker open to retry; closing it ends that intent.
    if app.shell.dialogs.open != Some(ActiveDialog::MkvImport) {
        app.mkv_picker_records_recent = false;
        app.transport.mkv_picker_from_video = false;
    }
    app.shell
        .mkv_dialog
        .cancel_flag
        .store(true, Ordering::Relaxed);
    let was_initial_scan =
        app.transport.mkv_scan_job.is_some() && app.shell.mkv_dialog.picker.rows().is_empty();
    cancel_scan_and_preview_jobs(app);
    if let Some(mut job) = app.transport.mkv_import_job.take() {
        job.cancel.store(true, Ordering::Relaxed);
        retire_handle(app, job.handle.take());
    }
    app.shell.mkv_dialog.in_progress = false;
    if was_initial_scan && app.shell.dialogs.open == Some(ActiveDialog::MkvImport) {
        app.shell.dialogs.open = None;
        app.last_open_dialog = None;
        let msg = app
            .shell
            .catalog
            .get("status-mkv-scan-cancelled")
            .unwrap_or("MKV scan cancelled")
            .to_owned();
        app.notify_status(msg);
    }
}

pub(crate) fn cancel_scan_and_preview_jobs(app: &mut EditorApp) {
    if let Some(mut job) = app.transport.mkv_scan_job.take() {
        job.cancel.store(true, Ordering::Relaxed);
        retire_handle(app, job.handle.take());
    }
    if let Some(mut job) = app.transport.mkv_preview_job.take() {
        job.cancel.store(true, Ordering::Relaxed);
        retire_handle(app, job.handle.take());
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MkvInstall {
    ReplaceBoth,
    ReplaceMain,
    UndoableMerge { keep_active_second: bool },
}

#[derive(Clone, Copy)]
enum SecondReplacement {
    Preserve,
    Replace(Option<u64>),
}

// Hold the already extracted content until the exact replacement is confirmed.
pub(crate) struct PendingVideoReplacement {
    main_id: u64,
    second: SecondReplacement,
    path: PathBuf,
    output: ImportOutput,
    warnings: Vec<String>,
}

fn second_instance_id(app: &EditorApp) -> Option<u64> {
    app.second_sub.as_ref().map(|sec| sec.doc.instance_id())
}

fn replacement_error(app: &EditorApp) -> AppError {
    AppError::Mkv(app.fmt_msg(
        "err-mkv-replacement-stale",
        &[],
        "The subtitle documents changed while this import was waiting. No documents were replaced.",
    ))
}

pub(crate) fn validate_pending_video_replacement(app: &mut EditorApp) -> Result<(), AppError> {
    let current = app.transport.pending_mkv_replacement.as_ref();
    if current.is_some_and(|pending| {
        pending.main_id == app.shell.doc.instance_id()
            && match pending.second {
                SecondReplacement::Preserve => true,
                SecondReplacement::Replace(second) => second == second_instance_id(app),
            }
    }) {
        return Ok(());
    }
    app.transport.pending_mkv_replacement = None;
    if matches!(
        app.shell.file_menu.pending_unsaved_action.as_ref(),
        Some(UnsavedPendingAction::ApplyMkvReplacement { .. })
    ) {
        app.shell.file_menu.pending_unsaved_action = None;
    }
    Err(replacement_error(app))
}

pub(crate) fn clear_cancelled_video_replacement(app: &mut EditorApp) {
    if app.transport.pending_mkv_replacement.is_some()
        && !matches!(
            app.shell.file_menu.pending_unsaved_action.as_ref(),
            Some(UnsavedPendingAction::ApplyMkvReplacement { .. })
        )
    {
        app.transport.pending_mkv_replacement = None;
    }
}

pub(crate) fn confirm_video_replacement_without_save(app: &mut EditorApp) -> Result<(), AppError> {
    if matches!(
        app.shell.file_menu.pending_unsaved_action.as_ref(),
        Some(UnsavedPendingAction::ApplyMkvReplacement { .. })
    ) {
        app.shell.file_menu.pending_unsaved_action = None;
        apply_confirmed_video_replacement(app)?;
    }
    Ok(())
}

pub(crate) fn apply_confirmed_video_replacement(app: &mut EditorApp) -> Result<(), AppError> {
    validate_pending_video_replacement(app)?;
    let Some(pending) = app.transport.pending_mkv_replacement.take() else {
        return Err(replacement_error(app));
    };
    let PendingVideoReplacement {
        second,
        path,
        output,
        warnings,
        ..
    } = *pending;
    let install = if matches!(second, SecondReplacement::Replace(_)) {
        MkvInstall::ReplaceBoth
    } else {
        MkvInstall::ReplaceMain
    };
    // Preserve the import dialog's existing warning/retry behavior after an intervening prompt.
    app.shell.dialogs.open = Some(ActiveDialog::MkvImport);
    app.last_open_dialog = app.shell.dialogs.open;
    let source_path = path.clone();
    apply_mkv_output(app, &path, output, &warnings, false, install)?;
    app.mkv_source_path = Some(source_path);
    Ok(())
}

fn apply_file_video_output(
    app: &mut EditorApp,
    path: PathBuf,
    output: ImportOutput,
    warnings: Vec<String>,
    merge_is_edit: bool,
) -> Result<(), AppError> {
    let editing_second = crate::second_sub_bridge::edit_target_is_second(app);
    if merge_is_edit && matches!(&output, ImportOutput::Merged(_)) {
        // Valid Main drafts become part of the previous script state and are recovered by Undo.
        // Never flush the independent Second edit box into either document here.
        if !editing_second {
            app.commit_pending_editbox_time_if_needed();
        }
        let _ = app.commit_pending_karaoke_if_dirty()?;
        return apply_mkv_output(
            app,
            &path,
            output,
            &warnings,
            false,
            MkvInstall::UndoableMerge {
                keep_active_second: true,
            },
        )
        .map(|_| ());
    }

    let replaces_second = matches!(&output, ImportOutput::Separate(tracks) if tracks.len() >= 2);
    let pending_time = app.shell.editbox.has_pending_time_edit();
    let main = app.shell.doc.is_dirty()
        || app.shell.doc.amended_text_line().is_some()
        || (!editing_second && pending_time)
        || app
            .shell
            .karaoke
            .as_ref()
            .is_some_and(ui_audio::KaraokeTimingController::is_dirty);
    let second = replaces_second
        && ((editing_second && pending_time)
            || app
                .second_sub
                .as_ref()
                .is_some_and(crate::second_sub_bridge::second_sub_has_unsaved_changes));
    if main || second {
        app.transport.pending_mkv_replacement = Some(Box::new(PendingVideoReplacement {
            main_id: app.shell.doc.instance_id(),
            second: if replaces_second {
                SecondReplacement::Replace(second_instance_id(app))
            } else {
                SecondReplacement::Preserve
            },
            path,
            output,
            warnings,
        }));
        app.shell.file_menu.pending_unsaved_action =
            Some(UnsavedPendingAction::ApplyMkvReplacement { main, second });
        app.shell.dialogs.open = Some(ActiveDialog::UnsavedChangesPrompt);
        app.last_open_dialog = app.shell.dialogs.open;
        return Ok(());
    }
    let install = if replaces_second {
        MkvInstall::ReplaceBoth
    } else {
        MkvInstall::ReplaceMain
    };
    apply_mkv_output(app, &path, output, &warnings, false, install).map(|_| ())
}

/// Applies extracted MKV subtitle script(s) and extraction warnings onto `EditorApp`.
pub(crate) fn apply_imported_mkv_output(
    app: &mut EditorApp,
    mkv_path: &Path,
    out: ImportOutput,
    warnings: &[String],
    record_recent: bool,
) -> Result<usize, AppError> {
    apply_mkv_selection_output(app, mkv_path, out, warnings, record_recent, false)
}

pub(crate) fn apply_mkv_selection_output(
    app: &mut EditorApp,
    mkv_path: &Path,
    out: ImportOutput,
    warnings: &[String],
    record_recent: bool,
    merge_is_edit: bool,
) -> Result<usize, AppError> {
    let install = if merge_is_edit && matches!(&out, ImportOutput::Merged(_)) {
        MkvInstall::UndoableMerge {
            keep_active_second: false,
        }
    } else {
        MkvInstall::ReplaceBoth
    };
    apply_mkv_output(app, mkv_path, out, warnings, record_recent, install)
}

fn apply_mkv_output(
    app: &mut EditorApp,
    mkv_path: &Path,
    out: ImportOutput,
    warnings: &[String],
    record_recent: bool,
    install: MkvInstall,
) -> Result<usize, AppError> {
    // Defend the apply boundary as well: no partial document installation, even if a
    // caller supplies ready-made output without going through either host import route.
    if matches!(&out, ImportOutput::Separate(tracks) if tracks.len() > MAX_SEPARATE_TRACKS) {
        return Err(separate_capacity_error(app));
    }

    app.shell
        .mkv_dialog
        .record_import_result_with_warnings(Ok(&out), warnings, &app.shell.catalog);
    for warn in warnings {
        let trimmed = warn.trim();
        if !trimmed.is_empty() {
            app.shell.dialogs.log_lines.push(format!("WARN  {trimmed}"));
        }
    }

    let no_tracks_msg = app
        .shell
        .catalog
        .get("err-mkv-no-tracks-imported")
        .unwrap_or("no tracks imported")
        .to_owned();

    let (primary_script, secondary_track) = match out {
        ImportOutput::Merged(s) => (s, None),
        ImportOutput::Separate(list) => {
            let mut tracks = list.into_iter();
            let Some((_, first)) = tracks.next() else {
                return Err(AppError::Mkv(no_tracks_msg));
            };
            (first, tracks.next())
        }
    };

    let reopen_mkv_on_warning = app.shell.dialogs.open == Some(ActiveDialog::MkvImport);
    app.shell
        .editbox
        .rollback_color_dialog_on(&mut app.shell.doc);
    app.shell
        .editbox
        .rollback_font_dialog_on(&mut app.shell.doc);
    let imported_lines = primary_script.events().count();
    let stem = mkv_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("mkv_subtitles");
    install_mkv_primary(app, primary_script, stem, install)?;

    if let Some((info, script)) = secondary_track {
        let label = mkv_path.with_file_name(format!("{stem}.track{}.ass", info.number));
        app.open_second_subtitle_script(script, Some(label), second_sub::SecondSubFormat::Ass);
        app.set_second_subtitle_mode(second_sub::SecondSubMode::Editable);
        crate::second_sub_bridge::update_second_sub_dirty_menu_flags(app);
    }

    let lines_str = imported_lines.to_string();
    let path_disp = mkv_path.display().to_string();
    let mut msg = String::new();
    if !app.shell.catalog.format_into(
        "status-imported-lines",
        &[("lines", &lines_str), ("path", &path_disp)],
        &mut msg,
    ) {
        msg = format!("Imported {imported_lines} subtitle line(s) from '{path_disp}'");
    }
    if !app.shell.mkv_dialog.import_warnings.is_empty() {
        let w_len = app.shell.mkv_dialog.import_warnings.len().to_string();
        let suffix = app.fmt_msg(
            "status-mkv-warnings-suffix",
            &[("count", &w_len)],
            &format!("({w_len} warning(s))"),
        );
        if !msg.is_empty() && !msg.ends_with(' ') {
            msg.push(' ');
        }
        msg.push_str(suffix.trim_start());
    }
    app.notify_status(msg);

    if app.shell.mkv_dialog.status_warning.is_some() {
        if reopen_mkv_on_warning {
            app.shell.dialogs.open = Some(ActiveDialog::MkvImport);
            app.last_open_dialog = app.shell.dialogs.open;
        }
    } else if app.shell.dialogs.open == Some(ActiveDialog::MkvImport) {
        app.shell.dialogs.open = None;
        app.last_open_dialog = None;
    }

    if record_recent {
        app.shell.record_recent_file(mkv_path.to_path_buf());
    }

    Ok(imported_lines)
}

fn install_mkv_primary(
    app: &mut EditorApp,
    primary_script: ass_core::ScriptFile,
    stem: &str,
    install: MkvInstall,
) -> Result<(), AppError> {
    let preserve_second_target = matches!(
        install,
        MkvInstall::ReplaceMain
            | MkvInstall::UndoableMerge {
                keep_active_second: true,
            }
    ) && crate::second_sub_bridge::edit_target_is_second(app);
    if let MkvInstall::UndoableMerge { keep_active_second } = install {
        let description = app
            .shell
            .catalog
            .get("mkv-import-merge")
            .unwrap_or("Merge selected tracks into one script");
        app.shell
            .doc
            .replace_script_as_import(
                primary_script,
                description,
                &app.shell.script_name,
                app.current_path.as_deref(),
                format!("{stem}.ass"),
            )
            .map_err(|e| AppError::Document(e.to_string()))?;
        if !keep_active_second && crate::second_sub_bridge::edit_target_is_second(app) {
            app.set_second_subtitle_edit_target(second_sub::EditTarget::Main);
        }
        activate_mkv_history_side(app);
    } else {
        if install == MkvInstall::ReplaceMain {
            // Cancel only the outgoing Main work, before losing its document identity.
            app.on_main_mkv_history_side_changed();
            app.shell.grid.filter.clear();
            app.shell.grid.model.clear_filter();
            app.shell
                .install_doc(DocumentController::new(primary_script));
        } else {
            app.clear_second_subtitle_state();
            app.shell
                .install_doc(DocumentController::new(primary_script));
            app.on_new_subtitle_doc_loaded();
        }
        app.transport.invalidate();
        app.visual_drag.invalidate();
        app.shell.video.overlay.pending_events.clear();
        app.spell_sync.reset_keys();
        app.close_confirmed = false;
        app.stage1_tracker.reset_lines();
        app.pending_reconcile = None;
        app.pending_post_open = None;
        app.current_path = None;
        app.shell.script_name = format!("{stem}.ass");
        app.acquire_session_lock_inner(false);
    }
    app.sync_ui_from_doc_refreshing_editbox(!preserve_second_target);
    app.shell.file_menu.autosave_dir = Some(app.autosave_cfg.autosave_dir.clone());
    Ok(())
}

/// Updates the host after the active side of an undoable import changes. The document and its
/// earlier history stay installed; only the current disk/GUI identity and stale jobs change.
pub(crate) fn activate_mkv_history_side(app: &mut EditorApp) {
    let Some((title, path)) = app.shell.doc.imported_script_identity() else {
        debug_assert!(false, "an MKV history swap must have a file identity");
        return;
    };
    let title = title.to_owned();
    let path = path.map(Path::to_path_buf);
    app.on_main_mkv_history_side_changed();
    app.shell.script_name = title;
    app.current_path = path;
    app.transport.invalidate();
    app.visual_drag.invalidate();
    app.shell.video.overlay.pending_events.clear();
    app.spell_sync.reset_keys();
    app.close_confirmed = false;
    app.pending_reconcile = None;
    app.pending_post_open = None;
    app.acquire_session_lock_inner(false);
}

/// Polls active background MKV scan, preview, and import jobs without blocking the UI thread.
pub fn poll_mkv_jobs(app: &mut EditorApp) {
    poll_scan_job(app);
    poll_preview_job(app);
    poll_import_job(app);
}

fn poll_scan_job(app: &mut EditorApp) {
    let Some(ref job) = app.transport.mkv_scan_job else {
        return;
    };
    if job.doc_instance_id != app.shell.doc.instance_id() {
        let mut stale = app.transport.mkv_scan_job.take();
        if let Some(ref mut j) = stale {
            j.cancel.store(true, Ordering::Relaxed);
            retire_handle(app, j.handle.take());
        }
        app.shell.mkv_dialog.in_progress = false;
        return;
    }
    let dismissed = job.cancel.load(Ordering::Relaxed)
        || app.shell.dialogs.open != Some(ActiveDialog::MkvImport);
    if dismissed {
        if let Some(mut cancelled_job) = app.transport.mkv_scan_job.take() {
            cancelled_job.cancel.store(true, Ordering::Relaxed);
            retire_handle(app, cancelled_job.handle.take());
        }
        app.shell.mkv_dialog.in_progress = false;
        if app.shell.dialogs.open == Some(ActiveDialog::MkvImport)
            && app.shell.mkv_dialog.picker.rows().is_empty()
        {
            app.shell.dialogs.open = None;
            app.last_open_dialog = None;
        }
        let msg = app
            .shell
            .catalog
            .get("status-mkv-scan-cancelled")
            .unwrap_or("MKV scan cancelled")
            .to_owned();
        app.notify_status(msg);
        return;
    }
    app.shell.mkv_dialog.progress =
        f32::from_bits(job.progress_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0);

    match job.rx.try_recv() {
        Ok(res) => {
            let mut record_recent = false;
            let mut from_video = true;
            if let Some(mut done_job) = app.transport.mkv_scan_job.take() {
                record_recent = done_job.record_recent;
                from_video = done_job.from_video;
                retire_handle(app, done_job.handle.take());
            }
            app.shell.mkv_dialog.in_progress = false;
            app.shell.mkv_dialog.progress = 1.0;
            if app.shell.mkv_dialog.cancel_flag.load(Ordering::Relaxed)
                || app.shell.dialogs.open != Some(ActiveDialog::MkvImport)
            {
                let msg = app
                    .shell
                    .catalog
                    .get("status-mkv-scan-cancelled")
                    .unwrap_or("MKV scan cancelled")
                    .to_owned();
                app.notify_status(msg);
                return;
            }
            handle_mkv_scan_result(app, res, record_recent, from_video);
        }
        Err(TryRecvError::Empty) => {}
        Err(TryRecvError::Disconnected) => {
            if let Some(mut done_job) = app.transport.mkv_scan_job.take() {
                retire_handle(app, done_job.handle.take());
            }
            app.shell.mkv_dialog.in_progress = false;
        }
    }
}

fn handle_mkv_scan_result(
    app: &mut EditorApp,
    res: MkvScanResult,
    record_recent: bool,
    from_video: bool,
) {
    match res {
        MkvScanResult::AutoImported {
            path,
            output,
            warnings,
        } => {
            let source_path = path.clone();
            let apply_res = if from_video {
                apply_file_video_output(app, path, output, warnings, false)
            } else {
                apply_imported_mkv_output(app, &path, output, &warnings, record_recent).map(|_| ())
            };
            match apply_res {
                Ok(()) => {
                    app.mkv_picker_records_recent = record_recent;
                    app.transport.mkv_picker_from_video = from_video;
                    if app.transport.pending_mkv_replacement.is_none() {
                        app.mkv_source_path = Some(source_path);
                    }
                }
                Err(err) => {
                    let err_s = err.to_string();
                    app.notify_error(format_mkv_import_failed(app, &err_s));
                }
            }
        }
        MkvScanResult::ShowPicker {
            path,
            tracks,
            picker,
        } => {
            app.mkv_picker_records_recent = record_recent;
            app.transport.mkv_picker_from_video = from_video;
            app.transport.pending_mkv_replacement = None;
            let cancel = Arc::clone(&app.shell.mkv_dialog.cancel_flag);
            cancel.store(false, Ordering::Relaxed);
            let mut dlg = MkvImportDialogState::from_picker(picker);
            dlg.set_grids_from_tracks(&tracks);
            app.shell.mkv_dialog = dlg;
            app.shell.mkv_dialog.cancel_flag = cancel;
            app.mkv_source_path = Some(path);
            app.shell.dialogs.open = Some(ActiveDialog::MkvImport);
            app.last_open_dialog = app.shell.dialogs.open;
        }
        MkvScanResult::NoSubtitleTracks => {
            if app.shell.dialogs.open == Some(ActiveDialog::MkvImport) {
                app.shell.dialogs.open = None;
                app.last_open_dialog = None;
            }
            let msg = app
                .shell
                .catalog
                .get("err-mkv-no-sub-tracks")
                .unwrap_or("This Matroska file contains no subtitle tracks.")
                .to_owned();
            crate::file_menu::show_error_loading_modal(app, &msg);
        }
        MkvScanResult::Cancelled => {
            if app.shell.dialogs.open == Some(ActiveDialog::MkvImport) {
                app.shell.dialogs.open = None;
                app.last_open_dialog = None;
            }
            let msg = app
                .shell
                .catalog
                .get("status-mkv-scan-cancelled")
                .unwrap_or("MKV scan cancelled")
                .to_owned();
            app.notify_status(msg);
        }
        MkvScanResult::Err(err) => {
            if app.shell.dialogs.open == Some(ActiveDialog::MkvImport) {
                app.shell.dialogs.open = None;
                app.last_open_dialog = None;
            }
            crate::file_menu::show_error_loading_modal(app, &err);
        }
    }
}

fn poll_preview_job(app: &mut EditorApp) {
    let Some(ref job) = app.transport.mkv_preview_job else {
        return;
    };
    let dismissed = job.cancel.load(Ordering::Relaxed)
        || app.shell.dialogs.open != Some(ActiveDialog::MkvImport);
    if dismissed {
        if let Some(mut cancelled_job) = app.transport.mkv_preview_job.take() {
            cancelled_job.cancel.store(true, Ordering::Relaxed);
            retire_handle(app, cancelled_job.handle.take());
        }
        return;
    }
    match job.rx.try_recv() {
        Ok(res) => {
            let expected_track = job.track_number;
            if let Some(mut done_job) = app.transport.mkv_preview_job.take() {
                retire_handle(app, done_job.handle.take());
            }
            if app.shell.dialogs.open != Some(ActiveDialog::MkvImport)
                || app.mkv_source_path.as_ref() != Some(&res.path)
                || res.track_number != expected_track
            {
                return;
            }
            if let Some(err) = res.error {
                let track_s = expected_track.to_string();
                let log_msg = app.fmt_msg(
                    "log-mkv-preview-failed",
                    &[("track", &track_s), ("error", &err)],
                    &format!("MKV preview #{expected_track}: {err}"),
                );
                app.shell.dialogs.log_lines.push(format!("WARN  {log_msg}"));
                return;
            }
            // Preserve user's current checkbox selection state across preview worker update.
            let sel_map: HashMap<u64, bool> = app
                .shell
                .mkv_dialog
                .picker
                .rows()
                .iter()
                .map(|r| (r.track_number, r.selected))
                .collect();
            let mut updated = res.picker;
            for row in updated.rows_mut() {
                if let Some(&sel) = sel_map.get(&row.track_number) {
                    row.selected = sel;
                }
            }
            app.shell.mkv_dialog.picker = updated;
        }
        Err(TryRecvError::Empty) => {}
        Err(TryRecvError::Disconnected) => {
            if let Some(mut done_job) = app.transport.mkv_preview_job.take() {
                retire_handle(app, done_job.handle.take());
            }
        }
    }
}

fn notify_mkv_import_cancelled(app: &mut EditorApp) {
    let msg = app
        .shell
        .catalog
        .get("status-mkv-import-cancelled")
        .unwrap_or("MKV import cancelled")
        .to_owned();
    app.notify_status(msg);
}

fn handle_mkv_import_result(
    app: &mut EditorApp,
    res: Result<(ImportOutput, Vec<String>), ImportError>,
    path: PathBuf,
    record_recent: bool,
    merge_is_edit: bool,
    from_video: bool,
) {
    match res {
        Ok((out, warnings)) => {
            let result = if from_video {
                apply_file_video_output(app, path, out, warnings, merge_is_edit)
            } else {
                apply_mkv_selection_output(app, &path, out, &warnings, record_recent, merge_is_edit)
                    .map(|_| ())
            };
            if let Err(err) = result {
                let err_s = err.to_string();
                app.notify_error(format_mkv_import_failed(app, &err_s));
            }
            app.transport.invalidate();
        }
        Err(ref err) if is_import_cancelled(err) => notify_mkv_import_cancelled(app),
        Err(err) => {
            app.shell.mkv_dialog.record_import_result_with_warnings(
                Err(&err),
                &[],
                &app.shell.catalog,
            );
            app.shell.dialogs.open = Some(ActiveDialog::MkvImport);
            app.last_open_dialog = app.shell.dialogs.open;
            let message = ui_mkv_import::import_error_message(&err, &app.shell.catalog);
            app.notify_error(format_mkv_import_failed(app, &message));
        }
    }
}

fn poll_import_job(app: &mut EditorApp) {
    let Some(ref job) = app.transport.mkv_import_job else {
        return;
    };
    if job.doc_instance_id != app.shell.doc.instance_id() {
        let mut stale = app.transport.mkv_import_job.take();
        if let Some(ref mut j) = stale {
            j.cancel.store(true, Ordering::Relaxed);
            retire_handle(app, j.handle.take());
        }
        app.shell.mkv_dialog.in_progress = false;
        return;
    }
    let dismissed = job.cancel.load(Ordering::Relaxed)
        || app.shell.dialogs.open != Some(ActiveDialog::MkvImport);
    if dismissed {
        if let Some(mut cancelled_job) = app.transport.mkv_import_job.take() {
            cancelled_job.cancel.store(true, Ordering::Relaxed);
            retire_handle(app, cancelled_job.handle.take());
        }
        app.shell.mkv_dialog.in_progress = false;
        notify_mkv_import_cancelled(app);
        return;
    }
    app.shell.mkv_dialog.progress =
        f32::from_bits(job.progress_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0);

    match job.rx.try_recv() {
        Ok(res) => {
            let path = job.path.clone();
            let record_recent = job.record_recent;
            let merge_is_edit = job.merge_is_edit;
            let from_video = job.from_video;
            if let Some(mut done_job) = app.transport.mkv_import_job.take() {
                retire_handle(app, done_job.handle.take());
            }
            app.shell.mkv_dialog.in_progress = false;
            app.shell.mkv_dialog.progress = 1.0;
            if app.shell.mkv_dialog.cancel_flag.load(Ordering::Relaxed)
                || app.shell.dialogs.open != Some(ActiveDialog::MkvImport)
            {
                notify_mkv_import_cancelled(app);
                return;
            }
            handle_mkv_import_result(app, res, path, record_recent, merge_is_edit, from_video);
        }
        Err(TryRecvError::Empty) => {}
        Err(TryRecvError::Disconnected) => {
            if let Some(mut done_job) = app.transport.mkv_import_job.take() {
                retire_handle(app, done_job.handle.take());
            }
            app.shell.mkv_dialog.in_progress = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::ScriptFile;
    use mkv_import::TrackPickerModel;
    use ui_mkv_import::MkvImportDialogState;

    #[test]
    fn mkv_preview_works_after_cancel_reading() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bad_mkv = dir.path().join("sample.mkv");
        std::fs::write(&bad_mkv, b"not an mkv").expect("write");

        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        app.mkv_source_path = Some(bad_mkv.clone());
        app.shell.dialogs.open = Some(ActiveDialog::MkvImport);
        app.shell.mkv_dialog = MkvImportDialogState::from_picker(TrackPickerModel::default());

        // Cancel reading sets the current cancel_flag so callers and active jobs observe cancellation.
        cancel_mkv_jobs(&mut app);
        assert!(app.shell.mkv_dialog.cancel_flag.load(Ordering::Relaxed));

        // Simulate stale shared cancel flag left true before a preview request.
        app.shell
            .mkv_dialog
            .cancel_flag
            .store(true, Ordering::Relaxed);
        start_mkv_preview_job(&mut app, 1);
        assert!(app.transport.mkv_preview_job.is_some());
        assert!(!app.shell.mkv_dialog.cancel_flag.load(Ordering::Relaxed));

        // Even if the UI flag flips before delivery, poll_preview_job relies on job.cancel only.
        app.shell
            .mkv_dialog
            .cancel_flag
            .store(true, Ordering::Relaxed);
        poll_preview_job(&mut app);
        // Either finished with logged error or still waiting on job.cancel == false (never aborted by shared flag).
        if let Some(ref job) = app.transport.mkv_preview_job {
            assert!(!job.cancel.load(Ordering::Relaxed));
        }
    }

    #[test]
    fn h03_02_and_v02_new_04_mkv_import_clears_second_sub_and_keeps_warning_dialog_open() {
        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        app.open_second_subtitle_script(
            ScriptFile::new_default(),
            Some(PathBuf::from("stale_second.ass")),
            second_sub::SecondSubFormat::Ass,
        );
        assert!(app.second_sub.is_some());

        app.shell.dialogs.open = Some(ActiveDialog::MkvImport);
        app.last_open_dialog = Some(ActiveDialog::MkvImport);

        let make_track = |number: u64, lang: &str, is_default: bool| mkv_subs::TrackInfo {
            number,
            track_type: mkv_subs::TrackType::Subtitle,
            codec_id: "S_TEXT/ASS".to_owned(),
            subtitle_codec: mkv_subs::SubtitleCodec::Ass,
            language: Some(lang.to_owned()),
            language_bcp47: None,
            name: None,
            is_default,
            is_forced: false,
            codec_private: None,
            encodings: Vec::new(),
        };
        let make_non_empty_script = |text: &str| {
            let mut s = ScriptFile::new_default();
            s.ensure_events_section_mut()
                .push_event(ass_core::AssEvent::dialogue(
                    ass_core::AssTime::ZERO,
                    ass_core::AssTime::from_cs(200),
                    text,
                ));
            s
        };
        let before = app.shell.doc.instance_id();
        let tracks = vec![
            (make_track(1, "eng", true), make_non_empty_script("Track 1")),
            (
                make_track(2, "jpn", false),
                make_non_empty_script("Track 2"),
            ),
            (
                make_track(3, "vie", false),
                make_non_empty_script("Track 3"),
            ),
        ];
        let err = apply_imported_mkv_output(
            &mut app,
            Path::new("movie.mkv"),
            ImportOutput::Separate(tracks),
            &[],
            false,
        )
        .expect_err("defensive apply boundary must reject excess separate tracks");
        assert!(err.to_string().contains("at most 2"));
        assert_eq!(app.shell.doc.instance_id(), before);
        assert_eq!(
            app.second_sub.as_ref().and_then(|s| s.path.as_deref()),
            Some(Path::new("stale_second.ass")),
        );

        // Keep showing real import warnings, including a zero-events result if supplied.
        apply_imported_mkv_output(
            &mut app,
            Path::new("movie.mkv"),
            ImportOutput::Separate(vec![
                (make_track(1, "eng", true), make_non_empty_script("Track 1")),
                (make_track(2, "jpn", false), ScriptFile::new_default()),
            ]),
            &["track 2 had a minor warning".to_owned()],
            false,
        )
        .expect("apply a two-track result with warnings");
        assert!(app.shell.mkv_dialog.status_warning.is_some());
        assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::MkvImport));

        // Now import a clean Merged track -> stale secondary track from track #2 MUST be cleared
        // and MkvImport dialog closes cleanly.
        apply_imported_mkv_output(
            &mut app,
            Path::new("movie2.mkv"),
            ImportOutput::Merged(make_non_empty_script("Merged clean")),
            &[],
            false,
        )
        .expect("import merged mkv");
        assert!(app.second_sub.is_none());
        assert_eq!(app.shell.dialogs.open, None);
    }

    #[test]
    fn file_new05_start_mkv_scan_job_for_open_auto_imports_and_tracks_recent() {
        use mkv_subs::ebml::id;

        fn elem(element_id: u32, payload: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(8 + payload.len());
            if element_id <= 0xFF {
                out.push(u8::try_from(element_id).expect("u8"));
            } else if element_id <= 0xFFFF {
                out.extend_from_slice(&u16::try_from(element_id).expect("u16").to_be_bytes());
            } else if element_id <= 0x00FF_FFFF {
                out.extend_from_slice(&element_id.to_be_bytes()[1..]);
            } else {
                out.extend_from_slice(&element_id.to_be_bytes());
            }
            let len = payload.len() as u64;
            if len < 0x7F {
                out.push(u8::try_from(len).expect("< 0x7F") | 0x80);
            } else {
                out.extend_from_slice(&(u16::try_from(len).expect("u16") | 0x4000).to_be_bytes());
            }
            out.extend_from_slice(payload);
            out
        }
        fn elem_u(element_id: u32, val: u64) -> Vec<u8> {
            let b = val.to_be_bytes();
            let nz = b.iter().position(|&x| x != 0).unwrap_or(7);
            elem(element_id, &b[nz..])
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let mkv_path = dir.path().join("single_open.mkv");
        let ass_priv = b"[Script Info]\nScriptType: v4.00+\n[V4+ Styles]\n\
            Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, \
            BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, \
            BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
            Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,\
            100,0,0,1,2,2,2,10,10,10,1\n";
        let mut te = elem_u(id::TRACK_NUMBER, 1);
        te.extend(elem_u(id::TRACK_TYPE, 17));
        te.extend(elem(id::CODEC_ID, b"S_TEXT/ASS"));
        te.extend(elem(id::CODEC_PRIVATE, ass_priv));
        let mut blk = vec![0x81, 0x00, 0x00, 0x00];
        blk.extend_from_slice(b"0,0,Default,,0,0,0,,AutoOpenLine");
        let mut cluster = elem_u(id::CLUSTER_TIMESTAMP, 0);
        cluster.extend(elem(id::SIMPLE_BLOCK, &blk));
        let mut seg = elem(id::INFO, &elem_u(id::TIMESTAMP_SCALE, 1_000_000));
        seg.extend(elem(id::TRACKS, &elem(id::TRACK_ENTRY, &te)));
        seg.extend(elem(id::CLUSTER, &cluster));
        let mut mkv = elem(id::EBML, &elem(0x4282, b"matroska"));
        mkv.extend(elem(id::SEGMENT, &seg));
        std::fs::write(&mkv_path, mkv).expect("write mkv");

        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        app.autosave_cfg.autosave_dir = dir.path().join("autosave");
        app.autosave_cfg.backup_dir = dir.path().join("backup");
        start_mkv_scan_job_for_open(&mut app, &mkv_path, true);
        let dl = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < dl && app.shell.mkv_dialog.in_progress {
            poll_mkv_jobs(&mut app);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        poll_mkv_jobs(&mut app);
        assert!(!app.shell.mkv_dialog.in_progress);
        assert_eq!(app.mkv_source_path.as_deref(), Some(mkv_path.as_path()));
        assert_eq!(app.shell.file_menu.recent_files, vec![mkv_path]);
        assert_eq!(
            app.shell.doc.script().events().next().expect("ev").text(),
            "AutoOpenLine"
        );
    }
}
