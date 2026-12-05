//! Append-only File menu host integration for `app-core` (Chat N):
//! - Multi-format subtitle open/save (`.ass`, `.ssa`, `.srt`, `.sub`, `.txt`, `.ttxt`, `.vtt`,
//!   `.stl`, and Matroska `.mkv`/`.mks`/`.mka`) via [`subtitle_formats`].
//! - `Open Subtitles with Charset...`, `Open Autosaved Subtitles...`, `Recent >` (10 items),
//!   `New Window`, `Exit` force-close, Unsaved Changes Save+Continue, and all 5 Fonts Collector actions.
//! - Background MKV subtitle stream probe on video load, silent YCbCr Matrix auto-apply, and
//!   single-track `.mka`/`.mkv` auto-import without picker.

use crate::dialogs_extra_bridge::FontFileProviderBridge;
use crate::media::PickKind;
use crate::{AppError, EditorApp};
use ass_core::ScriptFile;
use document::{CommitType, DiskStamp, DocumentController};
use fonts::{CollectorAction, CollectorLogSeverity, run_fonts_collector_localized};
use i18n_catalog::{Catalog, Locale};
use mkv_import::{MultiTrackMode, TrackPickerModel, import_tracks};
use mkv_subs::list_tracks;
use script_props::{ScriptProperties, YCbCrMatrix};
use std::fs;
use std::io::{BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, mpsc};
use subtitle_formats::{
    OpenOptions, SubtitleFormat, SubtitleFormatError, WriteOptions, open_subtitle_bytes,
    write_subtitle_bytes,
};
use ui_dialogs::ActiveDialog;
use ui_dialogs_extra::{
    AttachmentKind, ChooseEncodingState, FontsCollectorMode, FontsLogLine, build_attach_command,
    inspect_charset,
};
use ui_shell::file_menu_state::{FileModal, UnsavedPendingAction};

static VIDEO_SUB_PROBE_RX: Mutex<Vec<(PathBuf, mpsc::Receiver<bool>)>> = Mutex::new(Vec::new());

const OPEN_ALL_SUB_EXTS: &[&str] = &[
    "ass", "ssa", "srt", "sub", "txt", "ttxt", "vtt", "mkv", "mks", "mka",
];
const OPEN_AUDIO_EXTS: &[&str] = &[
    "wav", "flac", "mp3", "aac", "m4a", "ogg", "opus", "wma", "mka", "ac3", "eac3", "dts", "aif",
    "aiff", "ape", "wv", "tta", "amr", "caf", "mp2", "mpa", "thd", "truehd", "mlp", "dtshd", "oga",
    "w64", "mkv", "mp4", "m4v", "mov", "webm", "avi", "ts", "m2ts", "mts", "flv", "wmv", "ogv",
    "3gp", "mxf",
];
const OPEN_MKV_EXTS: &[&str] = &["mkv", "mks", "mka"];

/// Subtitle save/export filters matching Aegisub 3.5.1.
pub const SUBTITLE_SAVE_FILTERS: &[(&str, &[&str])] = &[
    ("Advanced Substation Alpha (*.ass)", &["ass"]),
    ("SubStation Alpha (*.ssa)", &["ssa"]),
    ("SubRip (*.srt)", &["srt"]),
    ("MicroDVD (*.sub)", &["sub"]),
    ("Plaintext (*.txt)", &["txt"]),
    ("MPEG-4 Timed Text (*.ttxt)", &["ttxt"]),
    ("WebVTT (*.vtt)", &["vtt"]),
    ("EBU STL (*.stl)", &["stl"]),
    ("Adobe Encore (*.encore.txt)", &["encore.txt"]),
    ("TranStation (*.transtation.txt)", &["transtation.txt"]),
];

/// Returns localized Save As subtitle filters for native file dialogs.
#[must_use]
pub fn subtitle_save_filters_localized(
    catalog: &Catalog,
) -> Vec<(&'static str, &'static [&'static str])> {
    let keys: [(&str, &str, &[&str]); 10] = [
        ("dlg-fmt-ass", "Advanced Substation Alpha (*.ass)", &["ass"]),
        ("dlg-fmt-ssa", "SubStation Alpha (*.ssa)", &["ssa"]),
        ("dlg-fmt-srt", "SubRip (*.srt)", &["srt"]),
        ("dlg-fmt-microdvd", "MicroDVD (*.sub)", &["sub"]),
        ("dlg-fmt-txt", "Plaintext (*.txt)", &["txt"]),
        ("dlg-fmt-ttxt", "MPEG-4 Timed Text (*.ttxt)", &["ttxt"]),
        ("dlg-fmt-vtt", "WebVTT (*.vtt)", &["vtt"]),
        ("dlg-fmt-stl", "EBU STL (*.stl)", &["stl"]),
        (
            "dlg-fmt-encore",
            "Adobe Encore (*.encore.txt)",
            &["encore.txt"],
        ),
        (
            "dlg-fmt-transtation",
            "TranStation (*.transtation.txt)",
            &["transtation.txt"],
        ),
    ];
    keys.into_iter()
        .map(|(k, fallback, exts)| (catalog.get(k).unwrap_or(fallback), exts))
        .collect()
}

/// Returns localized Open file filters for `kind`.
#[must_use]
pub fn open_filters_localized(
    kind: PickKind,
    catalog: &Catalog,
) -> Vec<(&'static str, &'static [&'static str])> {
    match kind {
        PickKind::Subtitles => vec![
            (
                catalog
                    .get("dlg-pick-all-supported-types")
                    .unwrap_or("All Supported Types"),
                OPEN_ALL_SUB_EXTS,
            ),
            (
                catalog
                    .get("dlg-fmt-ass")
                    .unwrap_or("Advanced Substation Alpha (*.ass)"),
                &["ass"],
            ),
            (
                catalog
                    .get("dlg-fmt-ssa")
                    .unwrap_or("SubStation Alpha (*.ssa)"),
                &["ssa"],
            ),
            (
                catalog.get("dlg-fmt-srt").unwrap_or("SubRip (*.srt)"),
                &["srt"],
            ),
            (
                catalog
                    .get("dlg-fmt-microdvd")
                    .unwrap_or("MicroDVD (*.sub)"),
                &["sub"],
            ),
            (
                catalog.get("dlg-fmt-txt").unwrap_or("Plaintext (*.txt)"),
                &["txt"],
            ),
            (
                catalog
                    .get("dlg-fmt-ttxt")
                    .unwrap_or("MPEG-4 Timed Text (*.ttxt)"),
                &["ttxt"],
            ),
            (
                catalog.get("dlg-fmt-vtt").unwrap_or("WebVTT (*.vtt)"),
                &["vtt"],
            ),
            (
                catalog
                    .get("dlg-fmt-mkv")
                    .unwrap_or("Matroska (*.mkv, *.mks, *.mka)"),
                OPEN_MKV_EXTS,
            ),
        ],
        PickKind::Video => vec![(
            catalog.get("dlg-fmt-video").unwrap_or("Video"),
            crate::transport::VIDEO_EXTENSIONS,
        )],
        PickKind::Audio => vec![(
            catalog.get("dlg-fmt-audio").unwrap_or("Audio / video"),
            OPEN_AUDIO_EXTS,
        )],
        PickKind::Mkv => vec![(
            catalog
                .get("dlg-fmt-mkv")
                .unwrap_or("Matroska (*.mkv, *.mks, *.mka)"),
            OPEN_MKV_EXTS,
        )],
    }
}

/// Picks an open file using localized title and localized filter specs.
pub(crate) fn pick_file_localized_filtered(
    app: &mut EditorApp,
    kind: PickKind,
    title_key: &str,
    title_fallback: &str,
) -> Option<PathBuf> {
    let title = app
        .shell
        .catalog
        .get(title_key)
        .unwrap_or(title_fallback)
        .to_owned();
    let filters = open_filters_localized(kind, &app.shell.catalog);
    app.file_dialogs
        .as_mut()
        .and_then(|d| d.pick_file_with_filters(kind, &title, &filters))
}

/// Strips internal error prefixes and opens the modal `"Error loading file"` dialog while
/// keeping the existing open document completely untouched.
pub fn show_error_loading_modal(app: &mut EditorApp, raw_err: &str) {
    let mut msg = raw_err.trim();
    for prefix in [
        "subtitle/open/recent:",
        "subtitle/open/charset:",
        "subtitle/open/video:",
        "subtitle/open:",
        "file/open_autosave_selected:",
        "document error:",
        "subtitle parse error:",
        "Mkv(",
    ] {
        if let Some(rest) = msg.strip_prefix(prefix) {
            msg = rest.trim();
        }
    }
    let clean = if msg.is_empty() {
        app.shell
            .catalog
            .get("err-unable-load-subtitle")
            .unwrap_or("Unable to load subtitle file.")
            .to_owned()
    } else {
        msg.to_owned()
    };
    let title = app
        .shell
        .catalog
        .get("dlg-error-loading-title")
        .unwrap_or("Error loading file")
        .to_owned();
    app.shell.file_menu.modal = Some(FileModal::ErrorLoading {
        title,
        message: clean.clone(),
    });
    app.shell.status_message = clean;
}

/// Opens a Matroska container (`.mkv`, `.mks`, `.mka`). If it contains exactly 1 subtitle track,
/// imports it directly into the document without opening the picker; otherwise opens `MkvImport`.
pub fn open_mkv_subtitles_or_auto_import(app: &mut EditorApp, path: &Path) -> Result<(), AppError> {
    let file = fs::File::open(path)?;
    let mut reader = BufReader::new(file);
    let tracks = list_tracks(&mut reader).map_err(|e| AppError::Mkv(e.to_string()))?;
    let picker = TrackPickerModel::from_tracks(&tracks);
    let selectable: Vec<u64> = picker
        .rows()
        .iter()
        .filter(|r| r.selectable)
        .map(|r| r.track_number)
        .collect();
    if selectable.len() == 1 {
        reader.seek(SeekFrom::Start(0))?;
        let out = import_tracks(reader, &selectable, MultiTrackMode::MergeSeparateStyles)
            .map_err(|e| AppError::Mkv(e.to_string()))?;
        let no_tracks_msg = app
            .shell
            .catalog
            .get("err-mkv-no-tracks-imported")
            .unwrap_or("no tracks imported")
            .to_owned();
        let script = match out {
            mkv_import::ImportOutput::Merged(s) => s,
            mkv_import::ImportOutput::Separate(mut list) => list
                .drain(..)
                .next()
                .map(|(_, s)| s)
                .ok_or(AppError::Mkv(no_tracks_msg))?,
        };
        let imported_lines = script.events().count();
        app.shell.doc = DocumentController::new(script);
        app.transport.invalidate();
        app.visual_drag.invalidate();
        app.shell.video.overlay.pending_events.clear();
        app.spell_sync.reset_keys();
        app.autosave_enqueued_commit = None;
        app.close_confirmed = false;
        app.stage1_tracker.reset_lines();
        app.pending_reconcile = None;
        app.pending_post_open = None;
        app.release_session_lock();
        app.current_path = None;
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("imported");
        app.shell.script_name = format!("{stem}.ass");
        app.sync_ui_from_doc();
        app.shell.file_menu.autosave_dir = Some(app.autosave_cfg.autosave_dir.clone());
        app.shell.dialogs.open = None;
        let lines_str = imported_lines.to_string();
        let path_disp = path.display().to_string();
        let mut msg = String::new();
        if !app.shell.catalog.format_into(
            "status-imported-lines",
            &[("lines", &lines_str), ("path", &path_disp)],
            &mut msg,
        ) {
            msg = format!("Imported {imported_lines} subtitle line(s) from '{path_disp}'");
        }
        app.notify_status(msg);
        return Ok(());
    }
    let _ = app.open_mkv_subtitles(path)?;
    Ok(())
}

/// Interactive open helper: handles `.sub` missing-FPS prompt and `.txt` import options modal
/// before delegating to [`open_subtitle_any_format_with_options`].
pub fn open_subtitle_interactive(
    app: &mut EditorApp,
    path: &Path,
    explicit_encoding: Option<&str>,
) -> Result<(), AppError> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if ext == "txt" {
        app.shell.file_menu.modal = Some(FileModal::TxtImportOptions {
            path: path.to_path_buf(),
            encoding: explicit_encoding.map(str::to_owned),
        });
        return Ok(());
    }
    let opts = OpenOptions {
        encoding: explicit_encoding.map(str::to_owned),
        ..OpenOptions::default()
    };
    if !open_subtitle_any_format_inner(app, path, &opts, true)? {
        app.shell.file_menu.modal = Some(FileModal::MicroDvdFps {
            path: path.to_path_buf(),
            encoding: explicit_encoding.map(str::to_owned),
            is_save: false,
            is_second: false,
        });
    }
    Ok(())
}

/// Opens any subtitle format supported by Aegisub 3.5.1 + `WebVTT` (`.ass`, `.ssa`, `.srt`,
/// `.sub`, `.txt`, `.ttxt`, `.vtt`) or Matroska containers (`.mkv`, `.mks`, `.mka`), optionally
/// forcing `explicit_encoding`. Records the file in the 10-item Recent list.
pub fn open_subtitle_any_format(
    app: &mut EditorApp,
    path: &Path,
    explicit_encoding: Option<&str>,
) -> Result<(), AppError> {
    let opts = OpenOptions {
        encoding: explicit_encoding.map(str::to_owned),
        ..OpenOptions::default()
    };
    open_subtitle_any_format_with_options(app, path, &opts)
}

/// Opens any subtitle format with explicit [`OpenOptions`] (e.g. `MicroDVD` FPS or TXT options).
pub fn open_subtitle_any_format_with_options(
    app: &mut EditorApp,
    path: &Path,
    opts: &OpenOptions,
) -> Result<(), AppError> {
    let _ = open_subtitle_any_format_inner(app, path, opts, false)?;
    Ok(())
}

fn open_subtitle_any_format_inner(
    app: &mut EditorApp,
    path: &Path,
    opts: &OpenOptions,
    defer_microdvd_fps: bool,
) -> Result<bool, AppError> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    if SubtitleFormat::is_matroska_extension(&ext) {
        open_mkv_subtitles_or_auto_import(app, path)?;
        app.shell.record_recent_file(path.to_path_buf());
        return Ok(true);
    }

    if SubtitleFormat::from_extension(&ext).is_none() {
        app.open_file(path)?;
        return Ok(true);
    }

    let bytes = fs::read(path)?;
    let stamp = DiskStamp::from_metadata(&fs::metadata(path)?);
    let (script, format, detected_encoding) = if ext == "srt" && bytes.is_empty() {
        (
            ScriptFile::new_default(),
            SubtitleFormat::Srt,
            "UTF-8".to_owned(),
        )
    } else {
        match open_subtitle_bytes(&bytes, &ext, opts) {
            Ok(opened) => {
                if opened.format == SubtitleFormat::Srt && opened.script.events().count() == 0 {
                    let text_only = std::str::from_utf8(&bytes).is_ok_and(|s| !s.trim().is_empty());
                    if text_only || !bytes.iter().all(u8::is_ascii_whitespace) {
                        return Err(AppError::Document(
                            app.shell
                                .catalog
                                .get("err-invalid-srt")
                                .unwrap_or(
                                    "Not a valid SubRip (.srt) file: no subtitle timestamps found.",
                                )
                                .to_owned(),
                        ));
                    }
                }
                if matches!(opened.format, SubtitleFormat::Ass | SubtitleFormat::Ssa)
                    && opened.script.events().count() == 0
                    && !bytes.is_empty()
                {
                    let raw = String::from_utf8_lossy(&bytes);
                    let is_binary = !bytes.starts_with(&[0xFF, 0xFE])
                        && !bytes.starts_with(&[0xFE, 0xFF])
                        && bytes.iter().any(|&b| {
                            b == 0 || (b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r' | 0x1B))
                        });
                    let looks_like_ass = raw.contains("[Script Info]")
                        || raw.contains("[V4+ Styles]")
                        || raw.contains("[V4 Styles]")
                        || raw.contains("[Events]")
                        || raw.contains("Dialogue:")
                        || raw.contains("Comment:");
                    if is_binary || !looks_like_ass {
                        return Err(AppError::Document(
                            app.shell
                                .catalog
                                .get("err-invalid-ass-ssa")
                                .unwrap_or("Not a valid ASS/SSA subtitle file.")
                                .to_owned(),
                        ));
                    }
                }
                (opened.script, opened.format, opened.detected_encoding)
            }
            Err(SubtitleFormatError::EmptyInput) if ext == "srt" => (
                ScriptFile::new_default(),
                SubtitleFormat::Srt,
                "UTF-8".to_owned(),
            ),
            Err(SubtitleFormatError::MicroDvdFpsRequired) => {
                if defer_microdvd_fps {
                    return Ok(false);
                }
                return Err(AppError::Document(
                    app.shell
                        .catalog
                        .get("err-microdvd-no-fps")
                        .unwrap_or("MicroDVD file has no FPS header; please choose a framerate")
                        .to_owned(),
                ));
            }
            Err(e) => return Err(AppError::Document(e.to_string())),
        }
    };

    apply_opened_subtitle_script(app, path, stamp, script, format, &detected_encoding);
    Ok(true)
}

fn apply_opened_subtitle_script(
    app: &mut EditorApp,
    path: &Path,
    stamp: DiskStamp,
    script: ScriptFile,
    format: SubtitleFormat,
    detected_encoding: &str,
) {
    let is_ass = format == SubtitleFormat::Ass;
    let mut doc = DocumentController::new(script);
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
    let mut opened_msg = String::new();
    if !app.shell.catalog.format_into(
        "status-opened-with-encoding",
        &[
            ("file", app.shell.script_name.as_str()),
            ("encoding", detected_encoding),
        ],
        &mut opened_msg,
    ) {
        opened_msg = format!("Opened '{}' ({detected_encoding})", app.shell.script_name);
    }
    app.shell.status_message = opened_msg;
}

/// Saves or exports the active script to `dest` in any supported subtitle format determined by
/// `dest`'s extension using `encoding`.
pub fn save_subtitle_any_format(
    app: &mut EditorApp,
    dest: &Path,
    encoding: &str,
) -> Result<(), AppError> {
    save_subtitle_any_format_for(app, dest, encoding, false, None)
}

/// Saves or exports either the main script (`is_second == false`) or the second subtitle
/// (`is_second == true`) in any supported format, preserving ASS in memory and dirty state when
/// writing a non-ASS format.
pub fn save_subtitle_any_format_for(
    app: &mut EditorApp,
    dest: &Path,
    encoding: &str,
    is_second: bool,
    microdvd_fps: Option<f64>,
) -> Result<(), AppError> {
    let fmt = SubtitleFormat::from_path(dest).unwrap_or(SubtitleFormat::Ass);
    let opts = WriteOptions {
        encoding: encoding.to_owned(),
        microdvd_fps: microdvd_fps.unwrap_or(23.976),
    };
    let bytes = if is_second {
        let sec = app.second_sub.as_ref().ok_or_else(|| {
            AppError::Document(
                app.shell
                    .catalog
                    .get("err-no-second-subtitle")
                    .unwrap_or("no second subtitle is open")
                    .to_owned(),
            )
        })?;
        write_subtitle_bytes(sec.doc.script(), fmt, &opts)
            .map_err(|e| AppError::Document(e.to_string()))?
    } else {
        write_subtitle_bytes(app.shell.doc.script(), fmt, &opts)
            .map_err(|e| AppError::Document(e.to_string()))?
    };
    autosave::write_atomic(dest, &bytes).map_err(|e| AppError::Autosave(e.to_string()))?;
    if fmt == SubtitleFormat::Ass {
        if is_second {
            if let Some(ref mut sec) = app.second_sub {
                sec.path = Some(dest.to_path_buf());
            }
        } else {
            app.current_path = Some(dest.to_path_buf());
            if let Some(name) = dest.file_name().and_then(|s| s.to_str()) {
                name.clone_into(&mut app.shell.script_name);
            }
        }
    }
    app.shell.record_recent_file(dest.to_path_buf());
    Ok(())
}

/// Interactive Save As handler for both main and second subtitle: prompts for `MicroDVD` FPS on
/// `.sub` and shows the localized non-ASS loss notice (unless suppressed) before writing.
pub fn save_as_interactive(app: &mut EditorApp, is_second: bool) -> Result<bool, AppError> {
    let suggested = if is_second {
        app.second_sub
            .as_ref()
            .and_then(|s| s.path.as_ref())
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("second_subtitle.ass")
            .to_owned()
    } else {
        app.shell.script_name.clone()
    };
    let title = app
        .shell
        .catalog
        .get("dlg-pick-save-subtitles-as")
        .unwrap_or("Save subtitles as")
        .to_owned();
    let filters = subtitle_save_filters_localized(&app.shell.catalog);
    let Some(dest) = app
        .file_dialogs
        .as_mut()
        .and_then(|d| d.pick_save_filtered(&title, &suggested, &filters))
    else {
        return Ok(false);
    };
    let fmt = SubtitleFormat::from_path(&dest).unwrap_or(SubtitleFormat::Ass);
    if fmt == SubtitleFormat::Ass {
        if is_second {
            app.save_second_subtitle_as(&dest)?;
        } else {
            app.save_as(&dest)?;
        }
        app.shell.record_recent_file(dest);
        return Ok(true);
    }
    if fmt == SubtitleFormat::MicroDvd {
        app.shell.file_menu.modal = Some(FileModal::MicroDvdFps {
            path: dest,
            encoding: Some("UTF-8".to_owned()),
            is_save: true,
            is_second,
        });
        return Ok(false);
    }
    if !app.shell.file_menu.suppress_non_ass_save_notice {
        app.shell.file_menu.modal = Some(FileModal::NonAssSaveNotice {
            dest,
            encoding: "UTF-8".to_owned(),
            is_second,
            microdvd_fps: None,
        });
        return Ok(false);
    }
    save_subtitle_any_format_for(app, &dest, "UTF-8", is_second, None)?;
    Ok(true)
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

/// Captures a live settings snapshot on the UI thread, persists it on a background thread before
/// spawning a new window so child windows inherit the exact active theme, language, layout,
/// grid widths, and audio/video preferences with zero UI hitch.
///
/// # Errors
/// Returns [`AppError::Io`] if resolving the executable or spawning the launcher thread fails.
pub fn persist_live_settings_and_spawn_new_window(app: &mut EditorApp) -> Result<(), AppError> {
    let exe = std::env::current_exe()?;
    let (settings_path, base, live) = app.prepare_new_window_settings_snapshot();
    if let Some(path) = settings_path {
        std::thread::Builder::new()
            .name("hlouis-new-window".to_owned())
            .spawn(move || {
                let _ = settings::merge_settings_file(&path, &base, &live);
                let _ = std::process::Command::new(exe).spawn();
            })?;
    } else {
        let _child = std::process::Command::new(exe).spawn()?;
    }
    Ok(())
}

/// Called when a video finishes attaching in `EditorApp::attach_video_and_sync`:
/// 1. Silently applies the video's `YCbCr Matrix` to `[Script Info]` when `video_path.is_some()` and
///    `video_matrix != YCbCrMatrix::None` (without opening any mismatch popup).
/// 2. Starts a background thread to probe Matroska subtitle streams for `Open Subtitles from Video`.
pub(crate) fn on_video_attached(app: &mut EditorApp) {
    app.shell.file_menu.video_has_subtitles = false;
    app.ensure_default_untitled_line();
    if let Some(vpath) = app.video_path.clone() {
        let video_mat = app.shell.video_details.ycbcr_matrix;
        if video_mat != YCbCrMatrix::None {
            let mut props = ScriptProperties::from_script(app.shell.doc.script());
            if props.ycbcr_matrix != Some(video_mat) {
                let untouched_blank_untitled = app.current_path.is_none()
                    && !app.shell.doc.is_dirty()
                    && app.shell.doc.undo_len() == 0
                    && props.ycbcr_matrix.is_none()
                    && app.shell.doc.script().events().count() <= 1
                    && app.shell.doc.script().events().all(|e| e.text().is_empty());
                props.ycbcr_matrix = Some(video_mat);
                if untouched_blank_untitled {
                    let mut script = app.shell.doc.script().clone();
                    if let Ok(edit) = props.build_edit(&script)
                        && edit.apply(&mut script).is_ok()
                    {
                        app.shell.doc = DocumentController::new(script);
                        app.sync_ui_from_doc();
                    }
                } else if let Ok(edit) = props.build_edit(app.shell.doc.script())
                    && let Some(cmd) = edit.to_command()
                {
                    let _ = app.commit_and_sync(
                        "auto-apply video YCbCr Matrix",
                        cmd,
                        CommitType::SCRIPT_INFO,
                    );
                }
            }
        }
        let ext = vpath
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if SubtitleFormat::is_matroska_extension(&ext) {
            let probe_path = vpath.clone();
            let (tx, rx) = mpsc::channel();
            if let Ok(mut slot) = VIDEO_SUB_PROBE_RX.lock() {
                slot.retain(|(p, _)| p != &vpath);
                slot.push((vpath, rx));
            }
            let _ = std::thread::Builder::new()
                .name("hlouis-mkv-sub-probe".to_owned())
                .spawn(move || {
                    let has_subs = fs::File::open(&probe_path)
                        .ok()
                        .and_then(|f| list_tracks(&mut BufReader::new(f)).ok())
                        .is_some_and(|tracks| {
                            TrackPickerModel::from_tracks(&tracks)
                                .rows()
                                .iter()
                                .any(|r| r.selectable)
                        });
                    let _ = tx.send(has_subs);
                });
        }
    }
}

/// Polls any background MKV subtitle stream probe result without blocking the UI thread.
pub(crate) fn poll_video_sub_probe(app: &mut EditorApp) {
    let Some(vpath) = app.video_path.as_ref() else {
        return;
    };
    if let Ok(mut slot) = VIDEO_SUB_PROBE_RX.try_lock()
        && let Some(idx) = slot.iter().position(|(p, _)| p == vpath)
    {
        match slot[idx].1.try_recv() {
            Ok(has_subs) => {
                app.shell.file_menu.video_has_subtitles = has_subs;
                slot.swap_remove(idx);
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                slot.swap_remove(idx);
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
}

fn run_fonts_collector_action(app: &mut EditorApp) -> Result<(), AppError> {
    let mode = app.shell.fonts_check.mode;
    let action = match mode {
        FontsCollectorMode::CheckOnly => CollectorAction::CheckOnly,
        FontsCollectorMode::CopyToFolder => CollectorAction::CopyToFolder,
        FontsCollectorMode::CopyToScriptFolder => CollectorAction::CopyToScriptFolder,
        FontsCollectorMode::CopyToZip => CollectorAction::CopyToZip,
        FontsCollectorMode::AttachToSubtitles => CollectorAction::AttachToSubtitles,
    };
    let dest_str = app.shell.fonts_check.destination.trim().to_owned();
    let dest_opt = (!dest_str.is_empty()).then(|| Path::new(dest_str.as_str()));
    let script_path = app.current_path.as_deref();
    let provider = FontFileProviderBridge(app.fonts.as_ref());
    let is_vi = app.shell.catalog.locale() == Locale::Vi;
    let res = run_fonts_collector_localized(
        app.shell.doc.script(),
        &provider,
        action,
        dest_opt,
        script_path,
        is_vi,
    )
    .map_err(|e| AppError::Document(e.to_string()))?;

    app.shell.fonts_check.log_lines = res
        .log
        .iter()
        .map(|entry| FontsLogLine {
            text: entry.message.clone(),
            is_error: entry.severity != CollectorLogSeverity::Info,
        })
        .collect();
    app.shell.fonts_check.report = Some(res.report);

    if action == CollectorAction::AttachToSubtitles && !res.attached_fonts.is_empty() {
        for (filename, bytes) in &res.attached_fonts {
            let cmd = build_attach_command(
                app.shell.doc.script(),
                AttachmentKind::Font,
                filename,
                bytes,
            );
            app.commit_and_sync(
                &format!("attach font {filename}"),
                cmd,
                CommitType::ATTACHMENTS,
            )?;
        }
    }
    let done_msg = app
        .shell
        .catalog
        .get("status-fonts-collector-done")
        .unwrap_or("Fonts Collector completed.")
        .to_owned();
    app.notify_status(done_msg);
    Ok(())
}

/// Executes append-only File menu host commands queued by `ui-shell`.
#[allow(clippy::too_many_lines)]
pub(crate) fn run_file_menu_host_command(
    app: &mut EditorApp,
    cmd: &str,
    ctx: &egui::Context,
) -> Result<(), AppError> {
    match cmd {
        "subtitle/open/charset" => {
            if let Some(path) = pick_file_localized_filtered(
                app,
                PickKind::Subtitles,
                "dlg-pick-open-subtitles",
                "Open subtitles",
            ) {
                let bytes = fs::read(&path)?;
                let inspection = inspect_charset(&bytes);
                app.shell.choose_encoding =
                    ChooseEncodingState::from_bytes(path, bytes, inspection.detected.name);
                app.shell.dialogs.open = Some(ActiveDialog::ChooseEncoding);
            }
        }
        "subtitle/open/recent" => {
            if let Some(path) = app.shell.file_menu.pending_recent_open.take() {
                open_subtitle_interactive(app, &path, None)?;
            }
        }
        "file/open_autosave_selected" => {
            if let Some(path) = app.shell.file_menu.pending_autosave_open.take() {
                open_subtitle_any_format(app, &path, None)?;
            }
        }
        "file/unsaved/save_and_continue" => {
            let saved = if crate::second_sub_bridge::edit_target_is_second(app) {
                app.save_second_subtitle_or_save_as()?
            } else {
                app.save_or_save_as()?
            };
            if !saved {
                app.shell.file_menu.pending_unsaved_action = None;
                return Ok(());
            }
            if let Some(next) = app.shell.file_menu.pending_unsaved_action.take() {
                match next {
                    UnsavedPendingAction::NewSubtitles => {
                        app.execute_command("subtitle/new")?;
                    }
                    UnsavedPendingAction::OpenSubtitles => {
                        if let Some(p) = pick_file_localized_filtered(
                            app,
                            PickKind::Subtitles,
                            "dlg-pick-open-subtitles",
                            "Open subtitles",
                        ) {
                            open_subtitle_interactive(app, &p, None)?;
                        }
                    }
                    UnsavedPendingAction::OpenCharset => {
                        run_file_menu_host_command(app, "subtitle/open/charset", ctx)?;
                    }
                    UnsavedPendingAction::OpenAutosaved => {
                        if let Some(dir) = app.shell.file_menu.autosave_dir.clone() {
                            app.shell.file_menu.open_autosave.open_for_dir(dir);
                        }
                        app.shell.dialogs.open = Some(ActiveDialog::OpenAutosave);
                    }
                    UnsavedPendingAction::OpenFromVideo => {
                        let src = app
                            .video_path
                            .clone()
                            .filter(|p| {
                                p.extension()
                                    .and_then(|e| e.to_str())
                                    .is_some_and(SubtitleFormat::is_matroska_extension)
                            })
                            .or_else(|| {
                                pick_file_localized_filtered(
                                    app,
                                    PickKind::Mkv,
                                    "dlg-pick-open-mkv",
                                    "Open subtitles from video",
                                )
                            });
                        if let Some(p) = src {
                            open_mkv_subtitles_or_auto_import(app, &p)?;
                        }
                    }
                    UnsavedPendingAction::OpenRecent(path) => {
                        open_subtitle_interactive(app, &path, None)?;
                    }
                    UnsavedPendingAction::Exit => {
                        app.close_confirmed = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            }
        }
        "file/microdvd_fps_confirmed" => {
            if let Some((path, enc, fps, is_save, is_second)) =
                app.shell.file_menu.confirmed_microdvd.take()
            {
                let chosen_fps = fps.or_else(|| {
                    let tc = app.video.timecodes();
                    let ms = tc.frame_to_time_ms(1, keyframes::TimeType::Exact);
                    (ms > 0).then(|| 1000.0 / (ms as f64))
                });
                if is_save {
                    if app.shell.file_menu.suppress_non_ass_save_notice {
                        save_subtitle_any_format_for(
                            app,
                            &path,
                            enc.as_deref().unwrap_or("UTF-8"),
                            is_second,
                            chosen_fps,
                        )?;
                    } else {
                        app.shell.file_menu.modal = Some(FileModal::NonAssSaveNotice {
                            dest: path,
                            encoding: enc.unwrap_or_else(|| "UTF-8".to_owned()),
                            is_second,
                            microdvd_fps: chosen_fps,
                        });
                    }
                } else {
                    let opts = OpenOptions {
                        encoding: enc,
                        microdvd_fps: Some(chosen_fps.unwrap_or(23.976)),
                        ..OpenOptions::default()
                    };
                    open_subtitle_any_format_with_options(app, &path, &opts)?;
                }
            }
        }
        "file/txt_import_confirmed" => {
            if let Some((path, enc, actor_sep, comment_starter, include_blank)) =
                app.shell.file_menu.confirmed_txt_import.take()
            {
                let opts = OpenOptions {
                    encoding: enc,
                    txt_actor_separator: actor_sep.chars().next().unwrap_or(':'),
                    txt_comment_starter: comment_starter.chars().next().unwrap_or('#'),
                    txt_include_blank_lines: include_blank,
                    ..OpenOptions::default()
                };
                open_subtitle_any_format_with_options(app, &path, &opts)?;
            }
        }
        "file/non_ass_save_confirmed" => {
            if let Some((dest, encoding, is_second, microdvd_fps)) =
                app.shell.file_menu.confirmed_non_ass_save.take()
            {
                save_subtitle_any_format_for(app, &dest, &encoding, is_second, microdvd_fps)?;
            }
        }
        "app/new_window" => {
            persist_live_settings_and_spawn_new_window(app)?;
        }
        "app/exit/force" => {
            app.close_confirmed = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        "file/fonts_collector/start" => {
            if let Err(err) = run_fonts_collector_action(app) {
                app.shell.fonts_check.log_lines.push(FontsLogLine {
                    text: err.to_string(),
                    is_error: true,
                });
                app.notify_error(err.to_string());
            }
        }
        "file/fonts_collector/browse" => {
            if app.shell.fonts_check.mode == FontsCollectorMode::CopyToFolder {
                let title = app
                    .shell
                    .catalog
                    .get("dlg-pick-select-folder")
                    .unwrap_or("Select folder")
                    .to_owned();
                if let Some(dest) = app
                    .file_dialogs
                    .as_mut()
                    .and_then(|d| d.pick_folder_localized(&title))
                {
                    app.shell.fonts_check.destination = dest.to_string_lossy().into_owned();
                }
            } else {
                let title = app
                    .shell
                    .catalog
                    .get("dlg-pick-save-fonts-zip")
                    .unwrap_or("Save fonts archive")
                    .to_owned();
                let zip_lbl = app
                    .shell
                    .catalog
                    .get("dlg-fmt-zip")
                    .unwrap_or("ZIP Archive (*.zip)");
                if let Some(dest) = app
                    .file_dialogs
                    .as_mut()
                    .and_then(|d| d.pick_save_filtered(&title, "fonts.zip", &[(zip_lbl, &["zip"])]))
                {
                    app.shell.fonts_check.destination = dest.to_string_lossy().into_owned();
                }
            }
        }
        _ => {}
    }
    Ok(())
}
