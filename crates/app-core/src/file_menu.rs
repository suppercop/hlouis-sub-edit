//! Append-only File menu host integration for `app-core` (Chat N):
//! - Multi-format subtitle open/save (`.ass`, `.ssa`, `.srt`, `.sub`, `.txt`, `.ttxt`, `.vtt`,
//!   and Matroska `.mkv`/`.mks`/`.mka`) via [`subtitle_formats`].
//! - `Open Subtitles with Charset...`, `Open Autosaved Subtitles...`, `Recent >` (10 items),
//!   `New Window`, `Exit` force-close, and Fonts Collector execution.
//! - Immediate autosave on document open + 30 s / 20-version / 14-day retention defaults.

use crate::media::PickKind;
use crate::{AppError, EditorApp};
use document::{CommitType, DiskStamp, DocumentController};
use std::fs;
use std::path::Path;
use subtitle_formats::{
    OpenOptions, SubtitleFormat, WriteOptions, open_subtitle_bytes, write_subtitle_bytes,
};
use ui_dialogs::ActiveDialog;
use ui_dialogs_extra::{ChooseEncodingState, inspect_charset};

/// Opens any subtitle format supported by Aegisub 3.5.1 + `WebVTT` (`.ass`, `.ssa`, `.srt`,
/// `.sub`, `.txt`, `.ttxt`, `.vtt`) or Matroska containers (`.mkv`, `.mks`, `.mka`), optionally
/// forcing `explicit_encoding`. Records the file in the 10-item Recent list.
pub fn open_subtitle_any_format(
    app: &mut EditorApp,
    path: &Path,
    explicit_encoding: Option<&str>,
) -> Result<(), AppError> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    if SubtitleFormat::is_matroska_extension(&ext) {
        let _ = app.open_mkv_subtitles(path)?;
        app.shell.record_recent_file(path.to_path_buf());
        return Ok(());
    }

    if SubtitleFormat::from_extension(&ext).is_none() {
        return app.open_file(path);
    }

    let bytes = fs::read(path)?;
    let stamp = DiskStamp::from_metadata(&fs::metadata(path)?);
    let opts = OpenOptions {
        encoding: explicit_encoding.map(str::to_owned),
        ..OpenOptions::default()
    };
    let opened =
        open_subtitle_bytes(&bytes, &ext, &opts).map_err(|e| AppError::Document(e.to_string()))?;

    let is_ass = opened.format == SubtitleFormat::Ass;
    let mut doc = DocumentController::new(opened.script);
    if is_ass {
        doc.associate_open_file(path, stamp);
    }
    app.shell.doc = doc;
    app.transport.invalidate();
    app.visual_drag.invalidate();
    app.shell.video.overlay.pending_events.clear();
    app.spell_sync.reset_keys();
    app.autosave_enqueued_commit = None;
    app.close_confirmed = false;
    app.stage1_tracker.reset_lines();
    app.pending_reconcile = None;
    app.pending_post_open = None;

    if is_ass {
        app.current_path = Some(path.to_path_buf());
        if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
            name.clone_into(&mut app.shell.script_name);
        }
    } else {
        app.release_session_lock();
        app.current_path = None;
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("imported");
        app.shell.script_name = format!("{stem}.ass");
    }

    app.sync_ui_from_doc();
    app.shell.record_recent_file(path.to_path_buf());
    app.shell.file_menu.autosave_dir = Some(app.autosave_cfg.autosave_dir.clone());
    app.shell.status_message = format!(
        "Opened '{}' ({})",
        app.shell.script_name, opened.detected_encoding
    );
    Ok(())
}

/// Saves or exports the active script to `dest` in any supported subtitle format determined by
/// `dest`'s extension (`.ass`, `.ssa`, `.srt`, `.sub`, `.txt`, `.ttxt`, `.vtt`) using `encoding`.
pub fn save_subtitle_any_format(
    app: &mut EditorApp,
    dest: &Path,
    encoding: &str,
) -> Result<(), AppError> {
    let ext = dest
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("ass")
        .to_ascii_lowercase();
    let fmt = SubtitleFormat::from_extension(&ext).unwrap_or(SubtitleFormat::Ass);
    let opts = WriteOptions {
        encoding: encoding.to_owned(),
        ..WriteOptions::default()
    };
    let bytes = write_subtitle_bytes(app.shell.doc.script(), fmt, &opts)
        .map_err(|e| AppError::Document(e.to_string()))?;
    autosave::write_atomic(dest, &bytes).map_err(|e| AppError::Autosave(e.to_string()))?;
    if fmt == SubtitleFormat::Ass {
        app.current_path = Some(dest.to_path_buf());
        if let Some(name) = dest.file_name().and_then(|s| s.to_str()) {
            name.clone_into(&mut app.shell.script_name);
        }
    }
    app.shell.record_recent_file(dest.to_path_buf());
    Ok(())
}

/// Applies all extended Aegisub 3.5.1 Script Properties (all 8 Script metadata fields, `PlayRes`,
/// `LayoutRes`, YCbCr Matrix, Wrap Style, `ScaledBorderAndShadow`) as one undoable commit.
pub fn apply_extended_properties(app: &mut EditorApp) -> Result<(), AppError> {
    let props = app
        .shell
        .dialogs
        .properties_extra
        .to_script_properties(&app.shell.dialogs.models.properties)
        .map_err(|e| AppError::Edit(e.to_string()))?;
    let edit = props
        .build_edit(app.shell.doc.script())
        .map_err(|e| AppError::Edit(e.to_string()))?;
    if let Some(cmd) = edit.to_command() {
        app.commit_and_sync("update Script Properties", cmd, CommitType::SCRIPT_INFO)?;
    }
    Ok(())
}

/// Spawns a new independent application window using the existing multi-instance process model.
pub fn spawn_new_window() -> Result<(), AppError> {
    let exe = std::env::current_exe()?;
    let _child = std::process::Command::new(exe).spawn()?;
    Ok(())
}

/// Executes append-only File menu host commands queued by `ui-shell`.
pub(crate) fn run_file_menu_host_command(
    app: &mut EditorApp,
    cmd: &str,
    ctx: &egui::Context,
) -> Result<(), AppError> {
    match cmd {
        "subtitle/open/charset" => {
            if let Some(path) = app
                .file_dialogs
                .as_mut()
                .and_then(|d| d.pick_file(PickKind::Subtitles))
            {
                let bytes = fs::read(&path)?;
                let inspection = inspect_charset(&bytes);
                app.shell.choose_encoding =
                    ChooseEncodingState::from_bytes(path, bytes, inspection.detected.name);
                app.shell.dialogs.open = Some(ActiveDialog::ChooseEncoding);
            }
        }
        "subtitle/open/recent" => {
            if let Some(path) = app.shell.file_menu.pending_recent_open.take() {
                open_subtitle_any_format(app, &path, None)?;
            }
        }
        "file/open_autosave_selected" => {
            if let Some(path) = app.shell.file_menu.pending_autosave_open.take() {
                open_subtitle_any_format(app, &path, None)?;
            }
        }
        "app/new_window" => {
            spawn_new_window()?;
        }
        "app/exit/force" => {
            app.close_confirmed = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        "file/fonts_collector/start" => {
            let bridge = crate::dialogs_extra_bridge::FontProviderBridge(app.fonts.as_ref());
            app.shell
                .fonts_check
                .run_check(app.shell.doc.script(), &bridge);
            app.notify_status("Fonts Collector check completed.");
        }
        "file/fonts_collector/browse" => {
            if let Some(dest) = app
                .file_dialogs
                .as_mut()
                .and_then(|d| d.pick_save("fonts.zip"))
            {
                app.shell.fonts_check.destination = dest.to_string_lossy().into_owned();
            }
        }
        _ => {}
    }
    Ok(())
}
