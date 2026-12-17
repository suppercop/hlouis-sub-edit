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
use ass_tools::{AspectRatioMode, ResampleOptions};
use document::{CommitType, DiskStamp, DocumentController};
use fonts::{
    CollectorAction, CollectorLogSeverity, FontFileProvider, FontProvider as CoreFontProvider,
    FontSpec, FontsCollectorError, run_fonts_collector_localized_cancellable,
};
use i18n_catalog::{Catalog, Locale};
use mkv_import::{MultiTrackMode, TrackPickerModel};
use mkv_subs::list_tracks;
use script_props::{
    ResCheckPolicy, ResMismatchDecision, ScriptProperties, YCbCrMatrix, YCbCrMismatchDecision,
    check_script_resolution_mismatch, check_ycbcr_mismatch,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use subtitle_formats::{
    OpenOptions, SubtitleFormat, SubtitleFormatError, WriteOptions, open_subtitle_bytes,
};
use ui_dialogs::ActiveDialog;
use ui_dialogs_extra::{AttachmentKind, FontsCollectorMode, FontsLogLine};
use ui_shell::file_menu_state::{
    FileModal, NonAssSaveRequest, SecondVttChoice, UnsavedPendingAction,
};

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

pub(crate) fn reject_directory_open(app: &EditorApp, path: &Path) -> Result<(), AppError> {
    if fs::metadata(path).is_ok_and(|m| m.is_dir()) {
        return Err(AppError::Document(
            app.shell
                .catalog
                .get("err-open-directory-as-subtitle")
                .unwrap_or("Selected path is a folder, not a subtitle file.")
                .to_owned(),
        ));
    }
    Ok(())
}

pub(crate) fn invalid_binary_subtitle_error(app: &EditorApp) -> AppError {
    AppError::Document(
        app.shell
            .catalog
            .get("err-invalid-binary-subtitle")
            .unwrap_or("Binary data cannot be loaded as text subtitles.")
            .to_owned(),
    )
}

pub(crate) fn validate_dropped_subtitle_candidate(
    app: &EditorApp,
    path: &Path,
) -> Result<(), AppError> {
    reject_directory_open(app, path)?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if SubtitleFormat::is_matroska_extension(&ext)
        || SubtitleFormat::from_extension(&ext) == Some(SubtitleFormat::EbuStl)
    {
        let _ = fs::File::open(path)?;
        return Ok(());
    }
    let bytes = fs::read(path)?;
    if matches!(ext.as_str(), "ass" | "ssa") {
        if let Some((decoded, _)) = ass_core::charset::decode_bomless_wide(&bytes) {
            if !decoded.trim().is_empty()
                && !crate::dialogs_extra_bridge::looks_like_ass_or_ssa(&decoded)
            {
                return Err(invalid_binary_subtitle_error(app));
            }
            return Ok(());
        }
        if subtitle_formats::is_invalid_binary_subtitle(&bytes) {
            return Err(invalid_binary_subtitle_error(app));
        }
        return Ok(());
    }
    if subtitle_formats::is_invalid_binary_subtitle(&bytes) {
        return Err(invalid_binary_subtitle_error(app));
    }
    Ok(())
}

/// Opens a Matroska container (`.mkv`, `.mks`, `.mka`). If it contains exactly 1 subtitle track,
/// imports it directly into the document without opening the picker; otherwise opens `MkvImport`.
/// Records the container in Recent Subtitles only after the import is applied.
pub fn open_mkv_subtitles_or_auto_import(app: &mut EditorApp, path: &Path) -> Result<(), AppError> {
    reject_directory_open(app, path)?;
    app.transport.mkv_picker_for_second_sub = None;
    if app.wake_ctx.is_some() {
        crate::mkv_host::start_mkv_scan_job_for_open(app, path, true);
        app.mkv_picker_records_recent = true;
        return Ok(());
    }
    let file = fs::File::open(path)?;
    let mut reader = BufReader::new(file);
    let tracks = mkv_subs::list_tracks_cancellable(&mut reader, None).map_err(|e| {
        let err_text = e.to_string();
        AppError::Mkv(app.fmt_msg(
            "err-mkv-scan-failed",
            &[("error", &err_text)],
            &format!("MKV scan failed: {err_text}"),
        ))
    })?;
    let picker = TrackPickerModel::from_tracks(&tracks);
    let selectable: Vec<u64> = picker
        .rows()
        .iter()
        .filter(|r| r.selectable)
        .map(|r| r.track_number)
        .collect();
    if selectable.len() == 1 {
        reader.seek(SeekFrom::Start(0))?;
        let (out, warnings) = match mkv_import::import_tracks_with_warnings_cancellable(
            reader,
            &selectable,
            MultiTrackMode::MergeSeparateStyles,
            None,
            |_, _| {},
        ) {
            Ok(pair) => pair,
            Err(err) => {
                app.shell.mkv_dialog.record_import_result_with_warnings(
                    Err(&err),
                    &[],
                    &app.shell.catalog,
                );
                let err_text = err.to_string();
                return Err(AppError::Mkv(app.fmt_msg(
                    "err-mkv-import-failed",
                    &[("error", &err_text)],
                    &format!("MKV import failed: {err_text}"),
                )));
            }
        };
        let _ = crate::mkv_host::apply_imported_mkv_output(app, path, out, &warnings, true)?;
        return Ok(());
    }
    let _ = app.open_mkv_subtitles(path)?;
    app.mkv_picker_records_recent = true;
    Ok(())
}

/// A scalar `MicroDVD` rate cannot represent arbitrary PTS. External
/// timecodes supersede the provider; never infer FPS from a rounded timestamp.
fn microdvd_video_rate(app: &EditorApp) -> Option<(u64, u64)> {
    if !app.shell.has_loaded_video() || app.shell.playback.is_none() {
        return None;
    }
    let tc = app.shell.loaded_timecodes.as_ref()?;
    let rate = if app.shell.timecodes_path.is_some() {
        tc.cfr_rational()?
    } else {
        app.video.verified_cfr()?
    };
    microdvd_fps(rate).map(|_| rate)
}

fn microdvd_fps((num, den): (u64, u64)) -> Option<f64> {
    let rate = num as f64 / den as f64;
    (1.0..=1000.0).contains(&rate).then_some(rate)
}

pub(crate) fn microdvd_save_rate(app: &EditorApp) -> Result<f64, AppError> {
    microdvd_video_rate(app)
        .and_then(microdvd_fps)
        .ok_or_else(|| {
            AppError::Document(
                app.shell
                    .catalog
                    .get("err-microdvd-cfr-required")
                    .unwrap_or("No confirmed constant frame rate. Choose an FPS manually.")
                    .to_owned(),
            )
        })
}

fn prompt_microdvd(
    app: &mut EditorApp,
    path: PathBuf,
    encoding: Option<String>,
    is_save: bool,
    is_second: bool,
) {
    app.shell.file_menu.microdvd_video_rate = microdvd_video_rate(app);
    app.shell.file_menu.modal = Some(FileModal::MicroDvdFps {
        path,
        encoding,
        is_save,
        is_second,
    });
}

/// A quick-open preview may be replaced by the exact index while the
/// modal is open. Only update the available row; keep confirmed choices frozen.
pub(crate) fn refresh_microdvd_prompt(app: &mut EditorApp) {
    if matches!(
        app.shell.file_menu.modal,
        Some(FileModal::MicroDvdFps { .. })
    ) && app.shell.file_menu.confirmed_microdvd.is_none()
    {
        app.shell.file_menu.microdvd_video_rate = microdvd_video_rate(app);
    }
}

/// Interactive open helper: handles `.sub` missing-FPS prompt and `.txt` import options modal
/// before delegating to [`open_subtitle_any_format_with_options`].
pub fn open_subtitle_interactive(
    app: &mut EditorApp,
    path: &Path,
    explicit_encoding: Option<&str>,
) -> Result<(), AppError> {
    reject_directory_open(app, path)?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if explicit_encoding.is_none() && (ext == "ass" || ext == "ssa") {
        return app.open_file(path);
    }
    if ext == "txt" {
        let (bytes, _stamp) = DiskStamp::read(path)?;
        if explicit_encoding.is_none() && subtitle_formats::is_invalid_binary_subtitle(&bytes) {
            return Err(invalid_binary_subtitle_error(app));
        }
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
        prompt_microdvd(
            app,
            path.to_path_buf(),
            explicit_encoding.map(str::to_owned),
            false,
            false,
        );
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

fn validate_or_decode_zero_event_ass(
    app: &EditorApp,
    bytes: &[u8],
) -> Result<Option<(&'static str, bool, String)>, AppError> {
    if bytes.starts_with(&[0xFF, 0xFE, 0x00, 0x00])
        || bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF])
        || bytes.starts_with(&[0xFF, 0xFE])
        || bytes.starts_with(&[0xFE, 0xFF])
    {
        let (decoded, enc) = ass_core::charset::decode_bytes_cow(bytes);
        if !crate::dialogs_extra_bridge::looks_like_ass_or_ssa(&decoded) {
            return Err(AppError::Document(
                app.shell
                    .catalog
                    .get("err-invalid-ass-ssa")
                    .unwrap_or("Not a valid ASS/SSA subtitle file.")
                    .to_owned(),
            ));
        }
        return Ok(Some((enc.name, enc.has_bom, decoded.into_owned())));
    }
    if let Some((decoded, enc)) = ass_core::charset::decode_bomless_wide(bytes) {
        if !decoded.trim().is_empty()
            && !crate::dialogs_extra_bridge::looks_like_ass_or_ssa(&decoded)
        {
            return Err(AppError::Document(
                app.shell
                    .catalog
                    .get("err-invalid-ass-ssa")
                    .unwrap_or("Not a valid ASS/SSA subtitle file.")
                    .to_owned(),
            ));
        }
        return Ok(Some((enc.name, enc.has_bom, decoded.into_owned())));
    }
    let decoded_raw = String::from_utf8_lossy(bytes);
    let is_binary = subtitle_formats::is_invalid_binary_subtitle(bytes);
    if is_binary || !crate::dialogs_extra_bridge::looks_like_ass_or_ssa(&decoded_raw) {
        return Err(AppError::Document(
            app.shell
                .catalog
                .get("err-invalid-ass-ssa")
                .unwrap_or("Not a valid ASS/SSA subtitle file.")
                .to_owned(),
        ));
    }
    Ok(None)
}

#[allow(clippy::too_many_lines)]
fn open_subtitle_any_format_inner(
    app: &mut EditorApp,
    path: &Path,
    opts: &OpenOptions,
    defer_microdvd_fps: bool,
) -> Result<bool, AppError> {
    reject_directory_open(app, path)?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    if SubtitleFormat::is_matroska_extension(&ext) {
        open_mkv_subtitles_or_auto_import(app, path)?;
        return Ok(true);
    }

    if SubtitleFormat::from_extension(&ext).is_none() {
        app.open_file(path)?;
        return Ok(true);
    }

    let (bytes, stamp) = DiskStamp::read(path)?;
    if !matches!(
        SubtitleFormat::from_extension(&ext),
        Some(SubtitleFormat::Ass | SubtitleFormat::Ssa | SubtitleFormat::EbuStl)
    ) && opts.encoding.is_none()
        && subtitle_formats::is_invalid_binary_subtitle(&bytes)
    {
        return Err(invalid_binary_subtitle_error(app));
    }
    let (script, format, detected_encoding, warnings) = if ext == "srt" && bytes.is_empty() {
        (
            ScriptFile::new_default(),
            SubtitleFormat::Srt,
            "UTF-8".to_owned(),
            Vec::new(),
        )
    } else {
        // If the file gained a header while the FPS prompt was open, use
        // that rate, not the video. Read both attempts from the same snapshot.
        let opened = if defer_microdvd_fps && opts.microdvd_fps.is_some() {
            let detect = OpenOptions {
                microdvd_fps: None,
                ..opts.clone()
            };
            match open_subtitle_bytes(&bytes, &ext, &detect) {
                Err(SubtitleFormatError::MicroDvdFpsRequired) => {
                    open_subtitle_bytes(&bytes, &ext, opts)
                }
                other => other,
            }
        } else {
            open_subtitle_bytes(&bytes, &ext, opts)
        };
        match opened {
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
                    && let Some((enc_name, has_bom, decoded)) =
                        validate_or_decode_zero_event_ass(app, &bytes)?
                {
                    let mut all_warns = opened.warnings;
                    let mut script = if opened.format == SubtitleFormat::Ssa {
                        match subtitle_formats::ssa::open_ssa(&decoded) {
                            Ok((script, warns)) => {
                                all_warns.extend(warns);
                                script
                            }
                            Err(e) => return Err(AppError::Document(e.to_string())),
                        }
                    } else {
                        let parsed = ass_core::parse_ass(&decoded);
                        all_warns.extend(parsed.warnings.into_iter().map(|w| {
                            if w.line > 0 {
                                format!("line {}: {}", w.line, w.message)
                            } else {
                                w.message
                            }
                        }));
                        parsed.value
                    };
                    script.has_bom = has_bom || decoded.starts_with('\u{FEFF}');
                    apply_opened_subtitle_script(
                        app,
                        path,
                        stamp,
                        script,
                        opened.format,
                        enc_name,
                        all_warns,
                    );
                    return Ok(true);
                }
                (
                    opened.script,
                    opened.format,
                    opened.detected_encoding,
                    opened.warnings,
                )
            }
            Err(SubtitleFormatError::EmptyInput) if ext == "srt" => (
                ScriptFile::new_default(),
                SubtitleFormat::Srt,
                "UTF-8".to_owned(),
                Vec::new(),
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
            Err(e) => return Err(AppError::Document(e.localized_message(&app.shell.catalog))),
        }
    };

    apply_opened_subtitle_script(
        app,
        path,
        stamp,
        script,
        format,
        &detected_encoding,
        warnings,
    );
    Ok(true)
}

pub(crate) fn apply_opened_subtitle_script(
    app: &mut EditorApp,
    path: &Path,
    stamp: DiskStamp,
    script: ScriptFile,
    format: SubtitleFormat,
    detected_encoding: &str,
    warnings: Vec<String>,
) {
    let norm_enc = crate::dialogs_extra_bridge::normalize_encoding_label(detected_encoding);
    let has_bom = script.has_bom;
    let is_ass = format == SubtitleFormat::Ass;
    let localized_warnings: Vec<String> = warnings
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|w| !w.is_empty())
        .map(|w| subtitle_formats::localize_warning(w, &app.shell.catalog))
        .collect();
    for w in &localized_warnings {
        app.push_log_line(format!("WARN  {w}"));
    }
    if !localized_warnings.is_empty() {
        let path_s = path.display().to_string();
        let warns_s = localized_warnings.join("; ");
        let joined = app.fmt_msg(
            "warn-sub-open-warnings",
            &[("path", &path_s), ("warnings", &warns_s)],
            &format!("Subtitle open warnings ({path_s}): {warns_s}"),
        );
        match app.notice {
            Some(ref mut existing) => {
                existing.push('\n');
                existing.push_str(&joined);
            }
            None => app.notice = Some(joined),
        }
    }
    let mut doc = DocumentController::new(script);
    if is_ass {
        let parse_warnings: Vec<ass_core::ParseWarning> = warnings
            .into_iter()
            .map(|message| ass_core::ParseWarning { line: 0, message })
            .collect();
        doc.associate_open_file_with_metadata(path, stamp, norm_enc, has_bom, parse_warnings);
    } else {
        doc.set_encoding_metadata(norm_enc, has_bom);
    }
    app.shell
        .editbox
        .rollback_color_dialog_on(&mut app.shell.doc);
    app.shell
        .editbox
        .rollback_font_dialog_on(&mut app.shell.doc);
    app.clear_second_subtitle_state();
    app.shell.install_doc(doc);
    app.on_new_subtitle_doc_loaded();
    app.transport.invalidate();
    app.visual_drag.invalidate();
    app.shell.video.overlay.pending_events.clear();
    app.spell_sync.reset_keys();
    app.close_confirmed = false;
    app.stage1_tracker.reset_lines();
    app.pending_reconcile = None;
    app.pending_post_open = None;

    let event_count = app
        .shell
        .doc
        .script()
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);

    app.recovery_origin_dir = None;
    if is_ass {
        app.current_path = Some(path.to_path_buf());
        if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
            name.clone_into(&mut app.shell.script_name);
        }
        app.sync_ui_from_doc();
        app.acquire_session_lock_for_current_doc();
        crate::dialogs_extra_bridge::restore_ui_state_links_on_open(app, event_count, path);
        app.finish_subtitle_open_hooks(path);
    } else {
        app.current_path = None;
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("imported");
        app.shell.script_name = format!("{stem}.ass");
        app.acquire_session_lock_inner(false);
        app.sync_ui_from_doc();
        app.shell.record_recent_file(path.to_path_buf());
        app.shell.file_menu.autosave_dir = Some(app.autosave_cfg.autosave_dir.clone());
        crate::dialogs_extra_bridge::restore_ui_state_links_on_open(app, event_count, path);
        crate::dialogs_extra_bridge::apply_pending_project_video_view(app);
    }
    let script_name = app.shell.script_name.clone();
    let fallback = format!("Opened '{script_name}' ({detected_encoding})");
    app.shell.set_status_localized(
        "status-opened-with-encoding",
        &[("file", &script_name), ("encoding", detected_encoding)],
        &fallback,
    );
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

fn map_write_subtitle_error(
    app: &mut EditorApp,
    target: dialogs_model::LossyEncodingTarget,
    dest: &Path,
    microdvd_fps: Option<f64>,
    err: &SubtitleFormatError,
    save_lock: &mut crate::LockedSaveDestination,
) -> AppError {
    match err {
        SubtitleFormatError::UnmappableCharacters { encoding } => {
            let preview_text = if target == dialogs_model::LossyEncodingTarget::Second {
                app.second_sub
                    .as_ref()
                    .map_or_else(String::new, |sec| ass_core::serialize_ass(sec.doc.script()))
            } else {
                ass_core::serialize_ass(app.shell.doc.script())
            };
            app.pending_lossy_microdvd_fps = microdvd_fps;
            app.pending_save_destination = save_lock.observation.take();
            let message = app.open_lossy_encoding_prompt(target, dest, encoding, &preview_text);
            AppError::UnmappableEncoding {
                encoding: encoding.clone(),
                message,
            }
        }
        other => AppError::Document(other.localized_message(&app.shell.catalog)),
    }
}

/// A confirmed MKV replacement must save only its addressed side. Ordinary save routes retain
/// their existing handling of the active edit target.
pub(crate) fn commit_pending_time_before_save(app: &mut EditorApp, is_second: bool) {
    if app.transport.pending_mkv_replacement.is_none()
        || crate::second_sub_bridge::edit_target_is_second(app) == is_second
    {
        app.commit_pending_editbox_time_if_needed();
    }
}

/// Saves or exports either the main script (`is_second == false`) or the second subtitle
/// (`is_second == true`) in any supported format, preserving ASS in memory and dirty state when
/// writing a non-ASS format.
#[allow(clippy::too_many_lines)]
pub fn save_subtitle_any_format_for(
    app: &mut EditorApp,
    dest: &Path,
    encoding: &str,
    is_second: bool,
    microdvd_fps: Option<f64>,
) -> Result<(), AppError> {
    commit_pending_time_before_save(app, is_second);
    if !is_second {
        let draft_result = app.commit_pending_karaoke_if_dirty();
        if app.transport.pending_mkv_replacement.is_some() {
            let _ = draft_result?;
        }
    }
    let norm_enc = crate::dialogs_extra_bridge::normalize_encoding_label(encoding);
    let fmt = SubtitleFormat::from_path(dest).unwrap_or(SubtitleFormat::Ass);
    if is_second
        && fmt == SubtitleFormat::Ass
        && norm_enc.eq_ignore_ascii_case("UTF-8")
        && app
            .second_sub
            .as_ref()
            .is_some_and(|s| s.mode == second_sub::SecondSubMode::Editable)
    {
        // Same BOM rule as the main document path: keep the document's own BOM flag.
        let has_bom = app.second_sub.as_ref().is_some_and(|s| s.doc.has_bom());
        app.save_second_subtitle_as_with_encoding(dest, norm_enc, has_bom)?;
        crate::second_sub_bridge::update_second_sub_dirty_menu_flags(app);
        return Ok(());
    }
    let opts = WriteOptions {
        encoding: norm_enc.to_owned(),
        microdvd_fps: microdvd_fps.unwrap_or(23.976),
    };
    let mut save_lock = app.lock_save_destination(dest, is_second)?;
    let mut autobackup_err: Option<String> = None;
    if app.shell.applied_settings().autosave.backup_enabled
        && fs::symlink_metadata(dest).is_ok_and(|m| m.is_file())
        && let Err(err) = autosave::create_autobackup_namespaced(dest, &app.autosave_cfg.backup_dir)
    {
        let msg = app.fmt_msg(
            "err-autobackup-failed",
            &[("error", &err.to_string())],
            &format!("Autobackup failed: {err}"),
        );
        autobackup_err = Some(msg);
    }
    if !is_second && fmt == SubtitleFormat::Ass {
        app.cancel_pending_main_autosaves();
    }
    let mut rebased_garbage = project::GarbageSectionPatch::Unchanged;
    let (bytes, has_bom) = if is_second {
        let write_res = {
            let second_origin = app.second_sub_recovery_origin_dir.as_deref();
            let sec = app.second_sub.as_mut().ok_or_else(|| {
                AppError::Document(
                    app.shell
                        .catalog
                        .get("err-no-second-subtitle")
                        .unwrap_or("no second subtitle is open")
                        .to_owned(),
                )
            })?;
            sec.doc.flush_amend().map_err(|e| {
                AppError::Document(EditorApp::format_document_error_with_catalog(
                    &app.shell.catalog,
                    &e,
                ))
            })?;
            let bom = sec.doc.has_bom();
            if fmt == SubtitleFormat::Ass {
                let old_dir = sec
                    .path
                    .as_deref()
                    .and_then(Path::parent)
                    .and_then(Path::to_str);
                let origin_dir = second_origin.and_then(Path::to_str);
                rebased_garbage = match dest.parent().and_then(Path::to_str) {
                    Some(nd) => project::patch_rebased_project_links_for_save(
                        sec.doc.script(),
                        old_dir.or(origin_dir),
                        nd,
                    ),
                    None => project::GarbageSectionPatch::Unchanged,
                };
            }
            if matches!(rebased_garbage, project::GarbageSectionPatch::Unchanged) {
                subtitle_formats::write_subtitle_bytes_with_bom(sec.doc.script(), fmt, &opts, bom)
                    .map(|written| (written, bom))
            } else {
                let mut patched_script = sec.doc.script().clone();
                crate::EditorApp::apply_garbage_patch_to_script(
                    &mut patched_script,
                    rebased_garbage.clone(),
                );
                subtitle_formats::write_subtitle_bytes_with_bom(&patched_script, fmt, &opts, bom)
                    .map(|written| (written, bom))
            }
        };
        write_res.map_err(|e| {
            map_write_subtitle_error(
                app,
                dialogs_model::LossyEncodingTarget::Second,
                dest,
                microdvd_fps,
                &e,
                &mut save_lock,
            )
        })?
    } else {
        app.shell
            .doc
            .flush_amend()
            .map_err(|e| AppError::Document(app.format_document_error(&e)))?;
        let bom = app.shell.doc.has_bom();
        if fmt == SubtitleFormat::Ass {
            rebased_garbage = app.save_garbage_patch_for_dest(Some(dest));
        }
        let write_res = if matches!(rebased_garbage, project::GarbageSectionPatch::Unchanged) {
            subtitle_formats::write_subtitle_bytes_with_bom(app.shell.doc.script(), fmt, &opts, bom)
        } else {
            let mut patched_script = app.shell.doc.script().clone();
            crate::EditorApp::apply_garbage_patch_to_script(
                &mut patched_script,
                rebased_garbage.clone(),
            );
            subtitle_formats::write_subtitle_bytes_with_bom(&patched_script, fmt, &opts, bom)
        };
        let written = write_res.map_err(|e| {
            map_write_subtitle_error(
                app,
                dialogs_model::LossyEncodingTarget::Main,
                dest,
                microdvd_fps,
                &e,
                &mut save_lock,
            )
        })?;
        (written, bom)
    };
    if let Err(e) = autosave::write_atomic_with_publication(dest, &bytes, save_lock.publication) {
        if let Some(msg) = autobackup_err {
            app.push_log_line(format!("ERROR {msg}"));
        }
        return Err(app.manual_atomic_save_error(dest, &e));
    }
    let meta = fs::metadata(dest).map_err(|err| app.map_manual_io_error(dest, &err))?;
    let stamp = Some(DiskStamp::from_bytes(&meta, bytes));
    let second_path_changed = save_lock.path_changed;
    drop(save_lock);
    if fmt == SubtitleFormat::Ass {
        if is_second {
            if let Some(ref mut sec) = app.second_sub {
                if !matches!(rebased_garbage, project::GarbageSectionPatch::Unchanged) {
                    crate::EditorApp::apply_garbage_patch_to_doc(&mut sec.doc, rebased_garbage);
                }
                sec.mark_saved_at_path(dest, second_sub::SecondSubFormat::Ass, norm_enc, stamp);
                sec.doc.set_encoding_metadata(norm_enc, has_bom);
            }
            app.second_sub_recovery_origin_dir = None;
            app.finish_second_sub_save(second_path_changed);
        } else {
            if !matches!(rebased_garbage, project::GarbageSectionPatch::Unchanged) {
                crate::EditorApp::apply_garbage_patch_to_doc(&mut app.shell.doc, rebased_garbage);
            }
            app.shell
                .doc
                .mark_saved_at_with_bom(dest, norm_enc, has_bom, stamp);
            app.current_path = Some(dest.to_path_buf());
            app.recovery_origin_dir = None;
            if let Some(name) = dest.file_name().and_then(|s| s.to_str()) {
                name.clone_into(&mut app.shell.script_name);
            }
            app.acquire_session_lock_after_manual_save(true);
        }
    } else if is_second
        && let Some(sec_fmt) = match fmt {
            SubtitleFormat::Ssa => Some(second_sub::SecondSubFormat::Ssa),
            SubtitleFormat::Srt => Some(second_sub::SecondSubFormat::Srt),
            SubtitleFormat::WebVtt => Some(second_sub::SecondSubFormat::WebVtt),
            _ => None,
        }
        && let Some(ref mut sec) = app.second_sub
    {
        sec.mark_saved_at_path(dest, sec_fmt, norm_enc, stamp);
        sec.doc.set_encoding_metadata(norm_enc, has_bom);
        app.finish_second_sub_save(second_path_changed);
    }
    if !is_second && fmt == SubtitleFormat::Ass {
        app.shell.record_recent_file(dest.to_path_buf());
    }
    if let Some(msg) = autobackup_err {
        app.notify_error(msg);
    } else if !is_second {
        app.notify_saved_file_status(dest);
    }
    Ok(())
}

/// Interactive Save As handler for both main and second subtitle: prompts for `MicroDVD` FPS on
/// `.sub` and shows the localized non-ASS loss notice (unless suppressed) before writing.
/// Secondary `WebVTT` destinations require a separate, non-suppressible decision.
pub fn save_as_interactive(app: &mut EditorApp, is_second: bool) -> Result<bool, AppError> {
    app.pending_save_destination = None;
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
    // Exporting a copy leaves Second dirty and would reopen the same prompt.
    let reference_save = is_second
        && app.pending_second_sub_action
            == Some(crate::second_sub_bridge::PendingSecondSubAction::ReferenceOnly)
        && app
            .second_sub
            .as_ref()
            .is_some_and(|sec| sec.path.is_none());
    let mut filters = subtitle_save_filters_localized(&app.shell.catalog);
    if reference_save {
        filters.retain(|(_, exts)| matches!(*exts, ["ass" | "ssa" | "srt" | "vtt"]));
    }
    let Some(dest) = app
        .file_dialogs
        .as_mut()
        .and_then(|d| d.pick_save_filtered(&title, &suggested, &filters))
    else {
        return Ok(false);
    };
    // The native picker also accepts manually typed extensions.
    if reference_save && second_sub::detect_format(&dest).is_none() {
        let key = "err-second-reference-save-format";
        return Err(AppError::Document(
            app.shell.catalog.get(key).unwrap_or(key).to_owned(),
        ));
    }
    let fmt = SubtitleFormat::from_path(&dest).unwrap_or(SubtitleFormat::Ass);
    if is_second && fmt == SubtitleFormat::WebVtt {
        return prompt_second_vtt_save(app, dest);
    }
    app.remember_save_destination(&dest, is_second)?;
    if fmt == SubtitleFormat::Ass {
        if is_second {
            app.save_second_subtitle_as(&dest)?;
        } else {
            app.save_as(&dest)?;
            app.shell.record_recent_file(dest);
        }
        return Ok(true);
    }
    if fmt == SubtitleFormat::MicroDvd {
        prompt_microdvd(app, dest, Some("UTF-8".to_owned()), true, is_second);
        return Ok(false);
    }
    if !app.shell.file_menu.suppress_non_ass_save_notice {
        app.shell.file_menu.modal = Some(FileModal::NonAssSaveNotice(NonAssSaveRequest::new(
            dest,
            "UTF-8".to_owned(),
            is_second,
            None,
        )));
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

/// Persists live UI settings, spawns a new window, and closes without blocking UI.
///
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
        let (tx, rx) = mpsc::channel();
        let locale = app.shell.catalog.locale();
        let handle = std::thread::Builder::new()
            .name("hlouis-new-window".to_owned())
            .spawn(move || {
                let outcome = match settings::merge_settings_file(&path, &base, &live) {
                    Ok(()) => {
                        let error = std::process::Command::new(&exe).spawn().err().map(|e| {
                            let cat = Catalog::for_locale(locale);
                            let err_text = e.to_string();
                            let mut msg = String::new();
                            if !cat.format_into(
                                "err-new-window-spawn",
                                &[("error", &err_text)],
                                &mut msg,
                            ) {
                                msg = format!("Failed to spawn new window: {err_text}");
                            }
                            msg
                        });
                        crate::transport::NewWindowLaunchOutcome {
                            saved_settings: Some((path, live)),
                            error,
                        }
                    }
                    Err(e) => {
                        let cat = Catalog::for_locale(locale);
                        let err_text = e.to_string();
                        let mut msg = String::new();
                        if !cat.format_into(
                            "err-new-window-persist-settings",
                            &[("error", &err_text)],
                            &mut msg,
                        ) {
                            msg = format!("Failed to persist settings for new window: {err_text}");
                        }
                        crate::transport::NewWindowLaunchOutcome {
                            saved_settings: None,
                            error: Some(msg),
                        }
                    }
                };
                let _ = tx.send(outcome);
            })?;
        app.transport.new_window_launchers.push((rx, handle));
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
    app.shell.apply_default_video_zoom_from_prefs();
    app.ensure_default_untitled_line();
    if let Some(vpath) = app.video_path.clone() {
        apply_video_attachment_script_props(app);
        spawn_mkv_subtitle_probe(app, &vpath);
    } else {
        app.transport.video_sub_probe_rx = None;
    }
}

fn apply_video_attachment_script_props(app: &mut EditorApp) {
    let video_mat = app.shell.video_details.ycbcr_matrix;
    let (vw, vh) = app.video_script_dimensions();
    let policy = ResCheckPolicy::from_pref_value(app.shell.settings.video.check_script_res);
    let mut props = ScriptProperties::from_script(app.shell.doc.script());
    let res_decision =
        check_script_resolution_mismatch(app.shell.doc.script(), &props, vw, vh, policy);
    let untouched_blank_untitled = app.current_path.is_none()
        && !app.shell.doc.is_dirty()
        && app.shell.doc.undo_len() == 0
        && props.ycbcr_matrix.is_none()
        && app.shell.doc.script().events().count() <= 1
        && app.shell.doc.script().events().all(|e| e.text().is_empty());

    let use_first_video_res = app.shell.settings.video.use_first_video_res;
    if untouched_blank_untitled {
        if (props.play_res_x != 0 || props.play_res_y != 0)
            && policy == ResCheckPolicy::ResampleToVideo
            && vw > 0
            && vh > 0
            && (props.play_res_x != vw || props.play_res_y != vh)
        {
            apply_video_mismatch_decision(
                app,
                &mut props,
                video_mat,
                ResMismatchDecision::ResampleToVideo {
                    video_w: vw,
                    video_h: vh,
                },
            );
            return;
        }
        let mut changed = false;
        if let YCbCrMismatchDecision::SetHeader(m) = check_ycbcr_mismatch(&props, video_mat) {
            props.ycbcr_matrix = Some(m);
            changed = true;
        }
        let adopt_video_res = if props.play_res_x == 0 && props.play_res_y == 0 {
            policy != ResCheckPolicy::Never
        } else {
            match policy {
                ResCheckPolicy::Never | ResCheckPolicy::Ask => false,
                ResCheckPolicy::AutoBlankAskOtherwise => use_first_video_res,
                ResCheckPolicy::SetToVideo | ResCheckPolicy::ResampleToVideo => true,
            }
        };
        if adopt_video_res && (props.play_res_x != vw || props.play_res_y != vh) && vw > 0 && vh > 0
        {
            props.play_res_x = vw;
            props.play_res_y = vh;
            changed = true;
        } else if !adopt_video_res
            && policy == ResCheckPolicy::Ask
            && vw > 0
            && vh > 0
            && (props.play_res_x != vw || props.play_res_y != vh)
        {
            let (script_w, script_h) = (props.play_res_x, props.play_res_y);
            apply_video_mismatch_decision(
                app,
                &mut props,
                video_mat,
                ResMismatchDecision::PromptUser {
                    script_w,
                    script_h,
                    video_w: vw,
                    video_h: vh,
                },
            );
            return;
        }
        if changed {
            let mut script = app.shell.doc.script().clone();
            if let Ok(edit) = props.build_edit(&script)
                && edit.apply(&mut script).is_ok()
            {
                app.shell.install_doc(DocumentController::new(script));
                app.sync_ui_from_doc();
            }
        }
    } else {
        apply_video_mismatch_decision(app, &mut props, video_mat, res_decision);
    }
}

fn apply_video_mismatch_decision(
    app: &mut EditorApp,
    props: &mut ScriptProperties,
    video_mat: YCbCrMatrix,
    res_decision: ResMismatchDecision,
) {
    let apply_ycbcr = |app: &mut EditorApp, props: &mut ScriptProperties, label: &str| {
        if let Ok(edit) = props.build_edit(app.shell.doc.script())
            && let Some(cmd) = edit.to_command()
        {
            let _ = app.commit_and_sync(label, cmd, CommitType::SCRIPT_INFO);
        }
    };
    let ycbcr_decision = check_ycbcr_mismatch(props, video_mat);
    match res_decision {
        ResMismatchDecision::ResampleToVideo { video_w, video_h } => {
            let opts = ResampleOptions {
                dest_x: video_w,
                dest_y: video_h,
                source_override: None,
                ar_mode: AspectRatioMode::AddBorders,
                margin_left: 0,
                margin_right: 0,
                margin_top: 0,
                margin_bottom: 0,
                ycbcr_matrix: match ycbcr_decision {
                    YCbCrMismatchDecision::SetHeader(m) => Some(m.as_str().to_owned()),
                    YCbCrMismatchDecision::PromptUser { .. } => {
                        (video_mat != YCbCrMatrix::None).then(|| video_mat.as_str().to_owned())
                    }
                    YCbCrMismatchDecision::NoAction => None,
                },
            };
            if crate::resample_source::handle_automatic_missing_layout(app, &opts) {
                return;
            }
            if script_props::is_script_blank_for_res_check(app.shell.doc.script())
                || !crate::dialogs_exec::prompt_for_resample_mode(app, &opts)
            {
                let _ = app.apply_resample(&opts);
            }
        }
        ResMismatchDecision::PromptUser {
            script_w,
            script_h,
            video_w,
            video_h,
        } => {
            app.shell.ycbcr_mismatch = ui_dialogs_extra::YCbCrMismatchInfo {
                script_matrix: props.ycbcr_matrix.unwrap_or(YCbCrMatrix::None),
                video_matrix: video_mat,
                script_res: format!("{script_w}x{script_h}"),
                video_res: format!("{video_w}x{video_h}"),
            };
            app.shell.dialogs.open = Some(ActiveDialog::MismatchPrompt);
        }
        ResMismatchDecision::SetToVideo { video_w, video_h } => {
            let mut changed = false;
            if props.play_res_x != video_w || props.play_res_y != video_h {
                props.play_res_x = video_w;
                props.play_res_y = video_h;
                changed = true;
            }
            if let YCbCrMismatchDecision::SetHeader(m) = ycbcr_decision {
                props.ycbcr_matrix = Some(m);
                changed = true;
            }
            if changed {
                apply_ycbcr(app, props, "auto-apply video resolution and YCbCr Matrix");
            }
        }
        ResMismatchDecision::NoAction => {
            if let YCbCrMismatchDecision::SetHeader(m) = ycbcr_decision {
                props.ycbcr_matrix = Some(m);
                apply_ycbcr(app, props, "auto-apply video YCbCr Matrix");
            }
        }
    }
}

fn spawn_mkv_subtitle_probe(app: &mut EditorApp, vpath: &Path) {
    let ext = vpath
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if SubtitleFormat::is_matroska_extension(&ext) {
        let probe_path = vpath.to_path_buf();
        let (tx, rx) = mpsc::channel();
        app.transport.video_sub_probe_rx = Some((vpath.to_path_buf(), rx));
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
    } else {
        app.transport.video_sub_probe_rx = None;
    }
}

/// Polls any per-instance background MKV subtitle stream probe result without blocking the UI thread.
pub(crate) fn poll_video_sub_probe(app: &mut EditorApp) {
    let Some((probe_path, rx)) = app.transport.video_sub_probe_rx.take() else {
        return;
    };
    if app.video_path.as_deref() != Some(probe_path.as_path()) {
        return;
    }
    match rx.try_recv() {
        Ok(has_subs) => {
            app.shell.file_menu.video_has_subtitles = has_subs;
        }
        Err(mpsc::TryRecvError::Empty) => {
            app.transport.video_sub_probe_rx = Some((probe_path, rx));
        }
        Err(mpsc::TryRecvError::Disconnected) => {}
    }
}

pub(crate) struct FontsCollectProgress {
    pub fraction: f32,
    pub status: String,
}

pub(crate) struct FontsCollectOutcome {
    pub report: fonts::FontCheckReport,
    pub log_lines: Vec<FontsLogLine>,
    pub attached_fonts: Vec<(String, Vec<u8>)>,
    pub output_dir: Option<String>,
    pub cancelled: bool,
}

pub(crate) struct FontsCollectJob {
    pub doc_instance_id: u64,
    pub cancel: Arc<AtomicBool>,
    pub progress_rx: mpsc::Receiver<FontsCollectProgress>,
    pub done_rx: mpsc::Receiver<Result<FontsCollectOutcome, String>>,
}

struct SnapshotFontProvider {
    available: HashSet<(String, u16, bool)>,
    missing_glyphs_map: BTreeMap<(String, u16, bool), Vec<char>>,
    files_map: HashMap<(String, u16, bool), Vec<PathBuf>>,
}

impl CoreFontProvider for SnapshotFontProvider {
    fn has_font(&self, spec: &FontSpec) -> bool {
        self.available
            .contains(&(spec.family.to_ascii_lowercase(), spec.weight, spec.italic))
    }

    fn missing_glyphs(&self, spec: &FontSpec, _glyphs: &BTreeSet<char>) -> Vec<char> {
        self.missing_glyphs_map
            .get(&(spec.family.to_ascii_lowercase(), spec.weight, spec.italic))
            .cloned()
            .unwrap_or_default()
    }
}

impl FontFileProvider for SnapshotFontProvider {
    fn font_files(&self, spec: &FontSpec) -> Vec<PathBuf> {
        self.files_map
            .get(&(spec.family.to_ascii_lowercase(), spec.weight, spec.italic))
            .cloned()
            .unwrap_or_default()
    }
}

fn build_snapshot_font_provider(
    script: &ScriptFile,
    provider: &dyn crate::media::FontProvider,
) -> (SnapshotFontProvider, fonts::FontCheckReport) {
    let provider_bridge = FontFileProviderBridge(provider);
    let pre_report = fonts::check_fonts(script, &provider_bridge);
    let mut available = HashSet::new();
    let mut missing_glyphs_map = BTreeMap::new();
    let mut files_map = HashMap::new();
    for used in &pre_report.used_fonts {
        let key = (
            used.spec.family.to_ascii_lowercase(),
            used.spec.weight,
            used.spec.italic,
        );
        if provider_bridge.has_font(&used.spec) {
            available.insert(key.clone());
        }
        let paths = provider_bridge.font_files(&used.spec);
        files_map.insert(key, paths);
    }
    for mg in &pre_report.missing_glyphs {
        if !mg.missing.is_empty() {
            let key = (
                mg.spec.family.to_ascii_lowercase(),
                mg.spec.weight,
                mg.spec.italic,
            );
            missing_glyphs_map.insert(key, mg.missing.clone());
        }
    }
    (
        SnapshotFontProvider {
            available,
            missing_glyphs_map,
            files_map,
        },
        pre_report,
    )
}

fn run_standard_fonts_collect<P: CoreFontProvider + FontFileProvider>(
    mode: FontsCollectorMode,
    script: &ScriptFile,
    provider: &P,
    dest_opt: Option<&Path>,
    script_path: Option<&Path>,
    is_vi: bool,
    cancel: Option<&AtomicBool>,
) -> Result<FontsCollectOutcome, String> {
    let action = match mode {
        FontsCollectorMode::CheckOnly => CollectorAction::CheckOnly,
        FontsCollectorMode::CopyToFolder => CollectorAction::CopyToFolder,
        FontsCollectorMode::SymlinkToFolder => CollectorAction::SymlinkToFolder,
        FontsCollectorMode::CopyToScriptFolder => CollectorAction::CopyToScriptFolder,
        FontsCollectorMode::CopyToZip => CollectorAction::CopyToZip,
        FontsCollectorMode::AttachToSubtitles => CollectorAction::AttachToSubtitles,
    };
    let res = match run_fonts_collector_localized_cancellable(
        script,
        provider,
        action,
        dest_opt,
        script_path,
        is_vi,
        cancel,
    ) {
        Ok(res) => res,
        Err(FontsCollectorError::Cancelled) => {
            return Ok(FontsCollectOutcome {
                report: fonts::FontCheckReport::default(),
                log_lines: Vec::new(),
                attached_fonts: Vec::new(),
                output_dir: None,
                cancelled: true,
            });
        }
        Err(err) => return Err(err.localized_message(is_vi)),
    };
    let out_dir = match mode {
        FontsCollectorMode::CopyToFolder | FontsCollectorMode::SymlinkToFolder => {
            dest_opt.map(|p| p.to_string_lossy().into_owned())
        }
        FontsCollectorMode::CopyToScriptFolder => script_path
            .and_then(Path::parent)
            .map(|p| p.to_string_lossy().into_owned()),
        FontsCollectorMode::CopyToZip => res
            .zip_path
            .as_deref()
            .and_then(Path::parent)
            .map(|p| p.to_string_lossy().into_owned()),
        _ => None,
    };
    let mut log_lines: Vec<FontsLogLine> = res
        .log
        .into_iter()
        .map(|entry| FontsLogLine {
            text: entry.message,
            is_error: entry.severity != CollectorLogSeverity::Info,
        })
        .collect();
    let unused_styles = styles_catalog::find_unused_styles(script);
    if !unused_styles.is_empty() {
        let cat = Catalog::for_locale(if is_vi { Locale::Vi } else { Locale::En });
        let count_str = unused_styles.len().to_string();
        let joined = unused_styles.join(", ");
        let mut msg = String::new();
        if !cat.format_into(
            "dlg-fonts-unused-styles",
            &[("count", count_str.as_str()), ("styles", joined.as_str())],
            &mut msg,
        ) {
            msg = format!(
                "Unused styles in script ({}): {joined}",
                unused_styles.len()
            );
        }
        log_lines.push(FontsLogLine {
            text: msg,
            is_error: false,
        });
    }
    Ok(FontsCollectOutcome {
        report: res.report,
        log_lines,
        attached_fonts: res.attached_fonts,
        output_dir: out_dir,
        cancelled: false,
    })
}

#[allow(clippy::too_many_lines)]
pub(crate) fn start_background_fonts_collect(app: &mut EditorApp) -> Result<(), AppError> {
    app.shell
        .doc
        .flush_amend()
        .map_err(|e| AppError::Document(app.format_document_error(&e)))?;
    let mode = app.shell.fonts_check.mode;
    let dest_str = app.shell.fonts_check.destination.trim().to_owned();
    let script_path = app.current_path.clone();
    if matches!(
        mode,
        FontsCollectorMode::CopyToFolder
            | FontsCollectorMode::CopyToZip
            | FontsCollectorMode::SymlinkToFolder
    ) && dest_str.is_empty()
    {
        return Err(AppError::Document(
            app.shell
                .catalog
                .get("err-fonts-missing-dest")
                .unwrap_or("Please select a destination folder or file.")
                .to_owned(),
        ));
    }
    if mode == FontsCollectorMode::CopyToScriptFolder && script_path.is_none() {
        return Err(AppError::Document(
            app.shell
                .catalog
                .get("err-fonts-script-unsaved")
                .unwrap_or("Please save the subtitle script before collecting to script folder.")
                .to_owned(),
        ));
    }

    let doc_instance_id = app.shell.doc.instance_id();
    let script = app.shell.doc.script().clone();
    let worker_factory = app.fonts.worker_factory();
    let sync_snapshot = if worker_factory.is_none() {
        Some(build_snapshot_font_provider(&script, app.fonts.as_ref()))
    } else {
        None
    };
    let is_vi = app.shell.catalog.locale() == Locale::Vi;

    app.shell.fonts_check.running = true;
    app.shell.fonts_check.cancel_requested = false;
    app.shell.fonts_check.progress = 0.0;
    let collecting_status = app
        .shell
        .catalog
        .get("dlg-fonts-collecting")
        .unwrap_or("Collecting fonts...")
        .to_owned();
    app.shell
        .fonts_check
        .progress_status
        .clone_from(&collecting_status);
    app.shell.fonts_check.log_lines.clear();
    app.shell.fonts_check.report = None;
    app.shell.fonts_check.bump_generation();

    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);
    let (progress_tx, progress_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();

    std::thread::Builder::new()
        .name("hlouis-fonts-collector".to_owned())
        .spawn(move || {
            let dest_opt = (!dest_str.is_empty()).then(|| PathBuf::from(&dest_str));
            let res = if worker_cancel.load(Ordering::Relaxed) {
                let empty_report = sync_snapshot.map_or_default(|(_, rep)| rep);
                Ok(FontsCollectOutcome {
                    report: empty_report,
                    log_lines: Vec::new(),
                    attached_fonts: Vec::new(),
                    output_dir: None,
                    cancelled: true,
                })
            } else {
                let _ = progress_tx.send(FontsCollectProgress {
                    fraction: 0.25,
                    status: collecting_status,
                });
                let out = if let Some((snap, _)) = sync_snapshot {
                    run_standard_fonts_collect(
                        mode,
                        &script,
                        &snap,
                        dest_opt.as_deref(),
                        script_path.as_deref(),
                        is_vi,
                        Some(&worker_cancel),
                    )
                } else if let Some(factory) = worker_factory
                    && let Some(prov) = factory()
                {
                    let bridge = FontFileProviderBridge(prov.as_ref());
                    run_standard_fonts_collect(
                        mode,
                        &script,
                        &bridge,
                        dest_opt.as_deref(),
                        script_path.as_deref(),
                        is_vi,
                        Some(&worker_cancel),
                    )
                } else {
                    let empty = SnapshotFontProvider {
                        available: HashSet::new(),
                        missing_glyphs_map: BTreeMap::new(),
                        files_map: HashMap::new(),
                    };
                    run_standard_fonts_collect(
                        mode,
                        &script,
                        &empty,
                        dest_opt.as_deref(),
                        script_path.as_deref(),
                        is_vi,
                        Some(&worker_cancel),
                    )
                }
                .map(|mut outcome| {
                    outcome.cancelled = outcome.cancelled || worker_cancel.load(Ordering::Relaxed);
                    outcome
                });
                let _ = progress_tx.send(FontsCollectProgress {
                    fraction: 1.0,
                    status: String::new(),
                });
                out
            };
            let _ = done_tx.send(res);
        })?;

    app.transport.fonts_collect_job = Some(FontsCollectJob {
        doc_instance_id,
        cancel,
        progress_rx,
        done_rx,
    });
    Ok(())
}

pub(crate) fn poll_fonts_collector(app: &mut EditorApp) {
    let Some(ref job) = app.transport.fonts_collect_job else {
        return;
    };
    if job.doc_instance_id != app.shell.doc.instance_id() {
        job.cancel.store(true, Ordering::Relaxed);
        app.transport.fonts_collect_job = None;
        app.shell.fonts_check.running = false;
        app.shell.fonts_check.cancel_requested = false;
        return;
    }
    if app.shell.fonts_check.cancel_requested {
        job.cancel.store(true, Ordering::Relaxed);
    }
    while let Ok(p) = job.progress_rx.try_recv() {
        app.shell.fonts_check.progress = p.fraction;
        app.shell.fonts_check.progress_status = p.status;
        app.shell.fonts_check.bump_generation();
    }
    match job.done_rx.try_recv() {
        Ok(res) => {
            app.transport.fonts_collect_job = None;
            app.shell.fonts_check.running = false;
            app.shell.fonts_check.cancel_requested = false;
            match res {
                Ok(out) => {
                    app.shell.fonts_check.progress = 1.0;
                    app.shell.fonts_check.progress_status.clear();
                    app.shell.fonts_check.log_lines = out.log_lines;
                    app.shell.fonts_check.report_locale = Some(app.shell.catalog.locale());
                    app.shell.fonts_check.report = Some(out.report);
                    if out.output_dir.is_some() {
                        app.shell.fonts_check.last_output_dir = out.output_dir;
                    }
                    if out.cancelled {
                        let msg = app
                            .shell
                            .catalog
                            .get("status-fonts-collector-cancelled")
                            .unwrap_or("Fonts Collector cancelled.")
                            .to_owned();
                        app.shell.fonts_check.log_lines.push(FontsLogLine {
                            text: msg.clone(),
                            is_error: false,
                        });
                        app.notify_status(msg);
                    } else {
                        let done_msg = app
                            .shell
                            .catalog
                            .get("status-fonts-collector-done")
                            .unwrap_or("Fonts Collector completed.")
                            .to_owned();
                        app.notify_status(done_msg);
                        app.shell
                            .submit_attachment_batch(AttachmentKind::Font, out.attached_fonts);
                    }
                    app.shell.fonts_check.bump_generation();
                }
                Err(err) => {
                    app.shell.fonts_check.log_lines.push(FontsLogLine {
                        text: err.clone(),
                        is_error: true,
                    });
                    app.shell.fonts_check.bump_generation();
                    app.notify_error(err);
                }
            }
        }
        Err(mpsc::TryRecvError::Empty) => {}
        Err(mpsc::TryRecvError::Disconnected) => {
            app.transport.fonts_collect_job = None;
            app.shell.fonts_check.running = false;
        }
    }
}

pub(crate) fn open_folder_in_explorer(dir: &str) {
    let trimmed = dir.trim();
    if trimmed.is_empty() || cfg!(test) {
        return;
    }
    #[cfg(windows)]
    {
        let target = PathBuf::from(trimmed);
        let _ = std::thread::Builder::new()
            .name("hlouis-open-folder".to_owned())
            .spawn(move || {
                let _ = std::process::Command::new("explorer.exe")
                    .arg(&target)
                    .spawn();
            });
    }
    #[cfg(not(windows))]
    {
        let target = PathBuf::from(trimmed);
        let _ = std::thread::Builder::new()
            .name("hlouis-open-folder".to_owned())
            .spawn(move || {
                let _ = std::process::Command::new("xdg-open").arg(&target).spawn();
            });
    }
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
                reject_directory_open(app, &path)?;
                crate::dialogs_extra_bridge::choose_subtitle_encoding(app, &path)?;
            }
        }
        "subtitle/open/recent" => {
            if let Some(path) = app.shell.file_menu.pending_recent_open.take() {
                open_recent_or_drop_batch(app, &path, ctx)?;
            }
        }
        "file/open_autosave_selected" => {
            if let Some(path) = app.shell.file_menu.pending_autosave_open.take() {
                app.require_recovery_snapshot(&path)?;
                let bytes = fs::read(&path)?;
                let is_second = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(autosave::is_second_sub_autosave_filename);
                app.recover_from_path_bytes(&path, &bytes, is_second);
                let name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("autosave")
                    .to_owned();
                let fallback = format!("Recovered autosave snapshot '{name}' (Save As to save)");
                app.shell.set_status_localized(
                    "status-opened-autosave",
                    &[("file", &name)],
                    &fallback,
                );
            }
        }
        "file/unsaved/save_and_continue" => {
            run_unsaved_save_and_continue(app, ctx, false, false)?;
        }
        "file/microdvd_fps_confirmed" => {
            if let Some((path, enc, fps, is_save, is_second)) =
                app.shell.file_menu.confirmed_microdvd.take()
            {
                let offered = app.shell.file_menu.microdvd_video_rate.take();
                let chosen_fps = match fps {
                    Some(rate) => (1.0..=1000.0).contains(&rate).then_some(rate),
                    None => offered
                        .filter(|r| Some(*r) == microdvd_video_rate(app))
                        .and_then(microdvd_fps),
                };
                let Some(rate) = chosen_fps else {
                    prompt_microdvd(app, path, enc, is_save, is_second);
                    app.shell.set_status_localized(
                        "err-microdvd-cfr-required",
                        &[],
                        "No confirmed constant frame rate. Choose an FPS manually.",
                    );
                    return Ok(());
                };
                if is_save {
                    if app.shell.file_menu.suppress_non_ass_save_notice {
                        finish_non_ass_save_and_continue(
                            app,
                            ctx,
                            &path,
                            enc.as_deref().unwrap_or("UTF-8"),
                            is_second,
                            Some(rate),
                            false,
                        )?;
                    } else {
                        app.shell.file_menu.modal =
                            Some(FileModal::NonAssSaveNotice(NonAssSaveRequest::new(
                                path,
                                enc.unwrap_or_else(|| "UTF-8".to_owned()),
                                is_second,
                                Some(rate),
                            )));
                    }
                } else {
                    let opts = OpenOptions {
                        encoding: enc,
                        microdvd_fps: Some(rate),
                        ..OpenOptions::default()
                    };
                    if fps.is_none() {
                        open_subtitle_any_format_inner(app, &path, &opts, true)?;
                    } else {
                        open_subtitle_any_format_with_options(app, &path, &opts)?;
                    }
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
            if let Some((doc_id, dest, choice)) = app.shell.file_menu.confirmed_second_vtt.take() {
                finish_second_vtt_choice(app, ctx, doc_id, &dest, choice)?;
            } else if let Some(request) = app.shell.file_menu.confirmed_non_ass_save.take() {
                finish_non_ass_save_and_continue(
                    app,
                    ctx,
                    &request.dest,
                    &request.encoding,
                    request.is_second,
                    request.microdvd_fps,
                    request.dont_show_again,
                )?;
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
            if let Err(err) = start_background_fonts_collect(app) {
                let msg = err.user_message();
                app.shell.fonts_check.running = false;
                app.shell.fonts_check.log_lines.push(FontsLogLine {
                    text: msg.clone(),
                    is_error: true,
                });
                app.shell.fonts_check.bump_generation();
                app.notify_error(msg);
            }
        }
        "file/fonts_collector/cancel" => {
            app.shell.fonts_check.cancel_requested = true;
            if let Some(ref job) = app.transport.fonts_collect_job {
                job.cancel.store(true, Ordering::Relaxed);
            }
        }
        "file/fonts_collector/open_dest" => {
            if let Some(dir) = app
                .shell
                .fonts_check
                .resolved_output_folder()
                .map(str::to_owned)
            {
                open_folder_in_explorer(&dir);
            }
        }
        "file/fonts_collector/browse" => {
            if matches!(
                app.shell.fonts_check.mode,
                FontsCollectorMode::CopyToFolder | FontsCollectorMode::SymlinkToFolder
            ) {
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
            } else if app.shell.fonts_check.mode == FontsCollectorMode::CopyToZip {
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
                if let Some(dialogs) = app.file_dialogs.as_mut()
                    && let Some(dest) = dialogs
                        .pick_fonts_zip_destination(&title, "fonts.zip", zip_lbl)
                        .map_err(AppError::Document)?
                {
                    app.shell.fonts_check.destination = dest.to_string_lossy().into_owned();
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// Opens `path`; when it belongs to a drop that waited for the unsaved-changes prompt, the media
/// dropped with it opens first and the keyframes/timecodes last.
fn open_recent_or_drop_batch(
    app: &mut EditorApp,
    path: &Path,
    ctx: &egui::Context,
) -> Result<(), AppError> {
    match app.pending_drop_batch.take() {
        Some(batch) if batch.subs.first().is_some_and(|p| p == path) => {
            app.open_drop_batch(batch, ctx);
            Ok(())
        }
        _ => open_subtitle_interactive(app, path, None),
    }
}

/// The `WebVTT` reader doesn't retain every source field. This gate must come
/// before any backup, disk write, dirty-state change or close continuation.
pub(crate) fn prompt_second_vtt_save(app: &mut EditorApp, dest: PathBuf) -> Result<bool, AppError> {
    let Some(sec) = app
        .second_sub
        .as_ref()
        .filter(|s| s.mode == second_sub::SecondSubMode::Editable)
    else {
        let key = "err-second-vtt-confirm";
        return Err(AppError::Document(
            app.shell.catalog.get(key).unwrap_or(key).to_owned(),
        ));
    };
    let doc_id = sec.doc.instance_id();
    app.remember_save_destination(&dest, true)?;
    app.shell.file_menu.modal = Some(FileModal::SecondVttSave { dest, doc_id });
    Ok(false)
}

fn finish_second_vtt_choice(
    app: &mut EditorApp,
    ctx: &egui::Context,
    doc_id: u64,
    dest: &Path,
    choice: SecondVttChoice,
) -> Result<(), AppError> {
    let cancel = |app: &mut EditorApp| {
        app.pending_save_destination = None;
        app.pending_non_ass_continuation = None;
        app.shell.file_menu.pending_unsaved_action = None;
    };
    // A queued answer must not apply to a replacement subtitle.
    if !app.second_sub.as_ref().is_some_and(|sec| {
        sec.doc.instance_id() == doc_id && sec.mode == second_sub::SecondSubMode::Editable
    }) {
        cancel(app);
        return Ok(());
    }
    if choice == SecondVttChoice::WriteVtt {
        return finish_non_ass_save_and_continue(app, ctx, dest, "UTF-8", true, None, false);
    }
    let title = app
        .shell
        .catalog
        .get("dlg-second-vtt-save-ass")
        .unwrap_or("Save As ASS…");
    let name = dest.with_extension("ass");
    let suggested = name
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("second_subtitle.ass");
    let filters = [(
        app.shell
            .catalog
            .get("dlg-fmt-ass")
            .unwrap_or("Advanced Substation Alpha (*.ass)"),
        &["ass"][..],
    )];
    let Some(output) = app
        .file_dialogs
        .as_mut()
        .and_then(|picker| picker.pick_save_filtered(title, suggested, &filters))
    else {
        cancel(app);
        return Ok(());
    };
    // The native picker also permits manually typed extensions.
    if SubtitleFormat::from_path(&output) != Some(SubtitleFormat::Ass) {
        cancel(app);
        let key = "err-second-vtt-ass-extension";
        return Err(AppError::Document(
            app.shell.catalog.get(key).unwrap_or(key).to_owned(),
        ));
    }
    if let Err(err) = app.remember_save_destination(&output, true) {
        cancel(app);
        return Err(err);
    }
    finish_non_ass_save_and_continue(app, ctx, &output, "UTF-8", true, None, false)
}

fn finish_non_ass_save_and_continue(
    app: &mut EditorApp,
    ctx: &egui::Context,
    dest: &Path,
    encoding: &str,
    is_second: bool,
    microdvd_fps: Option<f64>,
    dont_show_again: bool,
) -> Result<(), AppError> {
    match save_subtitle_any_format_for(app, dest, encoding, is_second, microdvd_fps) {
        Ok(()) => {
            app.shell.file_menu.suppress_non_ass_save_notice |= dont_show_again;
            if let Some(cont) = app.pending_non_ass_continuation.take() {
                app.continue_after_non_ass_save(cont, is_second, Some(ctx))?;
            }
            Ok(())
        }
        Err(e @ AppError::UnmappableEncoding { .. }) => {
            app.pending_lossy_non_ass_opt_out = dont_show_again;
            if let Some(cont) = app.pending_non_ass_continuation.take() {
                app.pending_lossy_continuation = Some(cont);
            }
            Err(e)
        }
        Err(e) => {
            app.pending_non_ass_continuation = None;
            app.shell.file_menu.pending_unsaved_action = None;
            Err(e)
        }
    }
}

pub(crate) fn run_unsaved_save_and_continue(
    app: &mut EditorApp,
    ctx: &egui::Context,
    skip_main_save: bool,
    skip_second_save: bool,
) -> Result<(), AppError> {
    let revert_main_only = matches!(
        app.shell.file_menu.pending_unsaved_action.as_ref(),
        Some(UnsavedPendingAction::Revert)
    );
    let mkv_targets = match app.shell.file_menu.pending_unsaved_action.as_ref() {
        Some(UnsavedPendingAction::ApplyMkvReplacement { main, second }) => Some((*main, *second)),
        _ => None,
    };
    if mkv_targets.is_some() {
        crate::mkv_host::validate_pending_video_replacement(app)?;
    } else {
        app.commit_pending_editbox_time_if_needed();
        let _ = app.commit_pending_karaoke_if_dirty()?;
    }
    let pending_action = app.shell.file_menu.pending_unsaved_action.take();
    let save_main = mkv_targets.map_or_else(|| app.shell.doc.is_dirty(), |(main, _)| main);
    if !skip_main_save && save_main {
        match app.save_or_save_as() {
            Ok(true) => {}
            Ok(false) => {
                if app.shell.file_menu.modal.is_some() {
                    app.shell.file_menu.pending_unsaved_action = pending_action;
                    app.pending_non_ass_continuation =
                        Some(crate::LossySaveContinuation::PendingUnsavedAction);
                }
                return Ok(());
            }
            Err(e @ AppError::UnmappableEncoding { .. }) => {
                app.shell.file_menu.pending_unsaved_action = pending_action;
                app.pending_lossy_continuation =
                    Some(crate::LossySaveContinuation::PendingUnsavedAction);
                return Err(e);
            }
            Err(e) => return Err(e),
        }
    }
    let save_second = if revert_main_only {
        false
    } else {
        mkv_targets.map_or_else(
            || {
                app.second_sub
                    .as_ref()
                    .is_some_and(crate::second_sub_bridge::second_sub_has_unsaved_changes)
            },
            |(_, second)| second,
        )
    };
    if !skip_second_save && save_second {
        match app.save_second_subtitle_or_save_as() {
            Ok(true) => {}
            Ok(false) => {
                if app.shell.file_menu.modal.is_some() {
                    app.shell.file_menu.pending_unsaved_action = pending_action;
                    app.pending_non_ass_continuation =
                        Some(crate::LossySaveContinuation::PendingUnsavedAction);
                }
                return Ok(());
            }
            Err(e @ AppError::UnmappableEncoding { .. }) => {
                app.shell.file_menu.pending_unsaved_action = pending_action;
                app.pending_lossy_continuation =
                    Some(crate::LossySaveContinuation::PendingUnsavedAction);
                return Err(e);
            }
            Err(e) => return Err(e),
        }
    }
    match pending_action {
        Some(next) => run_pending_unsaved_action(app, ctx, next),
        None => Ok(()),
    }
}

/// Runs the action that was waiting for the unsaved-changes prompt.
fn run_pending_unsaved_action(
    app: &mut EditorApp,
    ctx: &egui::Context,
    next: UnsavedPendingAction,
) -> Result<(), AppError> {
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
                app.shell
                    .file_menu
                    .open_autosave
                    .open_for_dirs(dir, Some(recovery::fallback_recovery_dir()));
            }
            app.shell.dialogs.open = Some(ActiveDialog::OpenAutosave);
        }
        UnsavedPendingAction::ApplyMkvReplacement { .. } => {
            crate::mkv_host::apply_confirmed_video_replacement(app)?;
        }
        UnsavedPendingAction::OpenRecent(path) => {
            open_recent_or_drop_batch(app, &path, ctx)?;
        }
        UnsavedPendingAction::Revert => {
            app.execute_command("edit/revert_confirmed")?;
        }
        UnsavedPendingAction::Exit => {
            app.close_confirmed = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::{AssEvent, AssTime};
    use tempfile::tempdir;

    struct FontsZipPicker {
        title: &'static str,
        filter_label: &'static str,
        result: Option<Result<Option<PathBuf>, String>>,
    }

    impl crate::media::FileDialogs for FontsZipPicker {
        fn pick_file(&mut self, _kind: PickKind) -> Option<PathBuf> {
            panic!("ZIP Browse must preserve a filename, not open an existing file")
        }

        fn pick_save(&mut self, _suggested_name: &str) -> Option<PathBuf> {
            panic!(
                "ZIP Browse must not use the overwrite-capable Save picker: {} / {} / {:?}",
                self.title, self.filter_label, self.result
            )
        }

        fn pick_folder(&mut self) -> Option<PathBuf> {
            panic!("ZIP Browse must keep the filename picker")
        }

        fn pick_fonts_zip_destination(
            &mut self,
            title: &str,
            suggested_name: &str,
            filter_label: &str,
        ) -> Result<Option<PathBuf>, String> {
            assert_eq!(title, self.title);
            assert_eq!(suggested_name, "fonts.zip");
            assert_eq!(filter_label, self.filter_label);
            self.result.take().expect("one picker call per Browse")
        }
    }

    #[test]
    fn ass05_zip_browse_keeps_a_filename_without_using_the_replace_picker() {
        let dir = tempdir().expect("create fake ZIP folder");
        let selected = dir.path().join("Phông chữ.zip");
        fs::write(&selected, b"existing ZIP fixture").expect("seed old bytes");
        let ctx = egui::Context::default();
        for locale in [Locale::En, Locale::Vi] {
            let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
            app.shell.catalog = Catalog::for_locale(locale);
            app.shell.fonts_check.mode = FontsCollectorMode::CopyToZip;
            let title = app
                .shell
                .catalog
                .get("dlg-pick-save-fonts-zip")
                .expect("localized picker title");
            let filter_label = app
                .shell
                .catalog
                .get("dlg-fmt-zip")
                .expect("localized ZIP filter");
            let original = dir
                .path()
                .join("previous.zip")
                .to_string_lossy()
                .into_owned();
            let selected_display = selected.to_string_lossy();
            for (answer, expected, error) in [
                (Ok(Some(selected.clone())), selected_display.as_ref(), None),
                (Ok(None), original.as_str(), None),
                (
                    Err("picker setup failed".to_owned()),
                    original.as_str(),
                    Some("picker setup failed"),
                ),
            ] {
                app.shell.fonts_check.destination.clone_from(&original);
                app.file_dialogs = Some(Box::new(FontsZipPicker {
                    title,
                    filter_label,
                    result: Some(answer),
                }));
                let actual =
                    run_file_menu_host_command(&mut app, "file/fonts_collector/browse", &ctx);
                if let Some(expected_error) = error {
                    assert!(
                        matches!(actual, Err(AppError::Document(message)) if message == expected_error)
                    );
                } else {
                    actual.expect("ZIP Browse succeeded or was cancelled");
                }
                assert_eq!(app.shell.fonts_check.destination, expected);
                assert_eq!(
                    fs::read(&selected).expect("read original ZIP bytes after browsing"),
                    b"existing ZIP fixture"
                );
            }
        }
    }

    #[test]
    fn ass05_g7_missing_font_is_localized_in_notice_and_collector_log() {
        struct MissingFontFile(PathBuf);

        impl fonts::FontProvider for MissingFontFile {
            fn has_font(&self, _spec: &fonts::FontSpec) -> bool {
                true
            }

            fn missing_glyphs(
                &self,
                _spec: &fonts::FontSpec,
                _glyphs: &BTreeSet<char>,
            ) -> Vec<char> {
                Vec::new()
            }
        }

        impl FontFileProvider for MissingFontFile {
            fn font_files(&self, _spec: &fonts::FontSpec) -> Vec<PathBuf> {
                vec![self.0.clone()]
            }
        }

        let fixture = tempdir().expect("isolated fake collector paths");
        let missing = fixture.path().join("Phông không có.ttf");
        let detail = fs::read(&missing).expect_err("fake font is missing");
        let provider = MissingFontFile(missing.clone());
        let mut script = ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .set_entries(vec![ass_core::EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(100),
                "Fake collector fixture".to_owned(),
            ))]);
        let path = missing.display();
        let zip = fixture.path().join("fonts.zip");
        for vi in [true, false] {
            let expected = if vi {
                format!("Không đọc được '{path}': không tìm thấy tệp hoặc thư mục. ({detail})")
            } else {
                format!("Cannot read '{path}': the file or folder was not found. ({detail})")
            };
            for (mode, dest) in [
                (FontsCollectorMode::CopyToFolder, Some(fixture.path())),
                (FontsCollectorMode::CopyToZip, Some(zip.as_path())),
                (FontsCollectorMode::AttachToSubtitles, None),
            ] {
                let Err(message) =
                    run_standard_fonts_collect(mode, &script, &provider, dest, None, vi, None)
                else {
                    panic!("missing font must fail for {mode:?}");
                };
                let mut app = EditorApp::new_without_demo_media(script.clone());
                let (_progress, progress_rx) = mpsc::channel();
                let (done, done_rx) = mpsc::channel();
                app.transport.fonts_collect_job = Some(FontsCollectJob {
                    doc_instance_id: app.shell.doc.instance_id(),
                    cancel: Arc::new(AtomicBool::new(false)),
                    progress_rx,
                    done_rx,
                });
                done.send(Err(message)).expect("forward worker result");
                poll_fonts_collector(&mut app);
                assert_eq!(app.notice.as_deref(), Some(expected.as_str()), "{mode:?}");
                let log = &app.shell.fonts_check.log_lines;
                assert_eq!(log.len(), 1);
                assert_eq!(log[0].text, expected);
                assert!(log[0].is_error);
                assert!(!zip.exists(), "missing input cannot publish the ZIP");
            }
        }
        assert_eq!(
            fs::read_dir(fixture.path())
                .expect("list fake output")
                .count(),
            0,
            "failed collection leaves no staged file"
        );
    }
    #[test]
    fn f12_fonts_collector_defers_duplicate_before_document_write() {
        let mut script = ass_core::ScriptFile::new_default();
        ui_dialogs_extra::attach_bytes(
            &mut script,
            AttachmentKind::Font,
            "myfont.ttf",
            b"old font",
        );
        let mut app = EditorApp::new_without_demo_media(script);
        app.shell.dialogs.open = Some(ActiveDialog::FontsCheck);
        let before = ass_core::serialize_ass(app.shell.doc.script());
        let (_progress, progress_rx) = mpsc::channel();
        let (done, done_rx) = mpsc::channel();
        app.transport.fonts_collect_job = Some(FontsCollectJob {
            doc_instance_id: app.shell.doc.instance_id(),
            cancel: Arc::new(AtomicBool::new(false)),
            progress_rx,
            done_rx,
        });
        done.send(Ok(FontsCollectOutcome {
            report: fonts::FontCheckReport::default(),
            log_lines: Vec::new(),
            attached_fonts: vec![("myfont.ttf".to_owned(), b"replacement font".to_vec())],
            output_dir: None,
            cancelled: false,
        }))
        .unwrap();

        poll_fonts_collector(&mut app);
        assert!(
            !app.shell.doc.is_dirty(),
            "collector must ask before commit"
        );
        assert_eq!(ass_core::serialize_ass(app.shell.doc.script()), before);
        assert_ne!(
            app.shell.dialogs.open,
            Some(ActiveDialog::FontsCheck),
            "collector must open the conflict prompt"
        );
    }

    struct MicroDvdSavePath(PathBuf);
    impl crate::media::FileDialogs for MicroDvdSavePath {
        fn pick_file(&mut self, _kind: crate::media::PickKind) -> Option<PathBuf> {
            None
        }
        fn pick_save(&mut self, _name: &str) -> Option<PathBuf> {
            Some(self.0.clone())
        }
    }

    fn microdvd_app(tc: Option<keyframes::Timecodes>) -> EditorApp {
        let raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 640\nPlayResY: 360\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,1:00:00.00,1:00:01.00,Default,,0,0,0,,hour\n";
        let mut app = EditorApp::new_without_demo_media(ass_core::parse_ass(raw).value);
        app.shell.file_menu.suppress_non_ass_save_notice = true;
        if let Some(tc) = tc {
            app.attach_video_provider(
                Box::new(crate::media::DummyVideoProvider::with_timecodes(
                    16,
                    16,
                    tc,
                    vec![],
                )),
                None,
            );
        }
        app
    }

    fn confirm_microdvd(app: &mut EditorApp, fps: Option<f64>) {
        let Some(FileModal::MicroDvdFps {
            path,
            encoding,
            is_save,
            is_second,
        }) = app.shell.file_menu.modal.take()
        else {
            panic!("expected FPS dialog")
        };
        app.shell.file_menu.confirmed_microdvd = Some((path, encoding, fps, is_save, is_second));
        run_file_menu_host_command(
            app,
            "file/microdvd_fps_confirmed",
            &egui::Context::default(),
        )
        .unwrap();
    }

    #[test]
    fn w23_microdvd_hour_uses_exact_rational_not_rounded_first_timestamp() {
        let tmp = tempdir().unwrap();
        for (n, d, start) in [
            (24, 1, 86400),
            (24000, 1001, 86314),
            (25, 1, 90000),
            (30_000, 1001, 107_893),
            (12345, 512, 86801),
        ] {
            let path = tmp.path().join(format!("hour-{n}.sub"));
            let mut app = microdvd_app(Some(keyframes::Timecodes::from_cfr(n, d).unwrap()));
            app.file_dialogs = Some(Box::new(MicroDvdSavePath(path.clone())));
            assert!(!save_as_interactive(&mut app, false).unwrap());
            confirm_microdvd(&mut app, None);
            let out = std::fs::read_to_string(&path).unwrap();
            let mut rows = out.trim_start_matches('\u{feff}').lines();
            assert_eq!(
                rows.next().unwrap(),
                format!("{{1}}{{1}}{:.6}", n as f64 / d as f64)
            );
            assert!(
                rows.next().unwrap().starts_with(&format!("{{{start}}}")),
                "{out}"
            );
            assert!(app.current_path.is_none());
        }
    }

    #[test]
    fn w23_microdvd_no_video_or_vfr_keeps_prompt_until_explicit_fps() {
        let tmp = tempdir().unwrap();
        for tc in [
            None,
            Some(keyframes::Timecodes::from_vfr_ms(vec![0, 42, 83, 153, 195]).unwrap()),
            Some(keyframes::Timecodes::from_vfr_ms(vec![1000, 1042, 1083]).unwrap()),
        ] {
            let path = tmp.path().join("choice.sub");
            std::fs::write(&path, "original").unwrap();
            let mut app = microdvd_app(tc);
            app.file_dialogs = Some(Box::new(MicroDvdSavePath(path.clone())));
            assert!(!save_as_interactive(&mut app, false).unwrap());
            confirm_microdvd(&mut app, None);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "original");
            confirm_microdvd(&mut app, Some(29.97));
            let out = std::fs::read_to_string(&path).unwrap();
            assert!(
                out.contains("{1}{1}29.970000") && out.contains("{107892}"),
                "{out}"
            );
        }
    }

    #[test]
    fn w23_microdvd_header_and_manual_precede_video() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("rate.sub");
        for (header, manual) in [
            ("{1}{1}25\n", None),
            ("{0}{0}25\n", None),
            ("", Some(25.0)),
            ("", None),
        ] {
            let mut app = microdvd_app(Some(keyframes::Timecodes::from_cfr(24, 1).unwrap()));
            std::fs::write(&path, format!("{header}{{86400}}{{86424}}hour\n")).unwrap();
            open_subtitle_interactive(&mut app, &path, None).unwrap();
            if header.is_empty() {
                confirm_microdvd(&mut app, manual);
            } else {
                assert!(app.shell.file_menu.modal.is_none());
            }
            let start = app
                .shell
                .doc
                .script()
                .events()
                .next()
                .unwrap()
                .start()
                .as_ms();
            assert_eq!(
                start,
                if header.is_empty() && manual.is_none() {
                    3_599_980
                } else {
                    3_455_980
                }
            );
        }
    }

    #[test]
    fn w23_microdvd_revalidates_pending_rate_and_new_header() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("pending.sub");
        let mut app = microdvd_app(Some(keyframes::Timecodes::from_cfr(24, 1).unwrap()));
        app.file_dialogs = Some(Box::new(MicroDvdSavePath(path.clone())));
        assert!(!save_as_interactive(&mut app, false).unwrap());
        assert_eq!(app.shell.file_menu.microdvd_video_rate, Some((24, 1)));
        app.shell.timecodes_path = Some(tmp.path().join("external.txt"));
        app.shell.loaded_timecodes =
            Some(keyframes::Timecodes::from_vfr_ms(vec![0, 42, 83, 155]).unwrap());
        confirm_microdvd(&mut app, None);
        assert_eq!(app.shell.file_menu.microdvd_video_rate, None);
        assert!(!path.exists());
        app.shell.loaded_timecodes = Some(keyframes::Timecodes::from_cfr(25, 1).unwrap());
        confirm_microdvd(&mut app, None);
        assert!(!path.exists());
        assert_eq!(app.shell.file_menu.microdvd_video_rate, Some((25, 1)));
        confirm_microdvd(&mut app, Some(0.0));
        assert!(!path.exists());
        confirm_microdvd(&mut app, None);
        assert!(std::fs::read_to_string(&path).unwrap().contains("{90000}"));

        std::fs::write(&path, "{86400}{86424}hour\n").unwrap();
        open_subtitle_interactive(&mut app, &path, None).unwrap();
        std::fs::write(&path, "{1}{1}24\n{86400}{86424}hour\n").unwrap();
        confirm_microdvd(&mut app, None);
        assert_eq!(
            app.shell
                .doc
                .script()
                .events()
                .next()
                .unwrap()
                .start()
                .as_ms(),
            3_599_980
        );
    }

    #[test]
    fn w23_microdvd_secondary_save_uses_the_same_verified_rate_and_own_text() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("second.sub");
        let mut app = microdvd_app(Some(keyframes::Timecodes::from_cfr(24000, 1001).unwrap()));
        let raw = b"[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,1:00:00.00,1:00:01.00,Default,,0,0,0,,second\n";
        app.recover_from_path_bytes(&tmp.path().join("recovered.ass"), raw, true);
        app.file_dialogs = Some(Box::new(MicroDvdSavePath(path.clone())));
        assert!(!save_as_interactive(&mut app, true).unwrap());
        confirm_microdvd(&mut app, None);
        let out = std::fs::read_to_string(path).unwrap();
        assert!(
            out.contains("{1}{1}23.976024") && out.contains("{86314}"),
            "{out}"
        );
        assert!(out.contains("second") && !out.contains("hour"), "{out}");
    }

    #[test]
    fn w23_core01_save_as_notice_cannot_overwrite_a_changed_destination() {
        struct SaveFixture(std::path::PathBuf);
        impl crate::media::FileDialogs for SaveFixture {
            fn pick_file(&mut self, _kind: crate::media::PickKind) -> Option<std::path::PathBuf> {
                None
            }
            fn pick_save(&mut self, _name: &str) -> Option<std::path::PathBuf> {
                Some(self.0.clone())
            }
        }
        let fixture = tempfile::tempdir().expect("QA fixture");
        let dest = fixture.path().join("notice.srt");
        fs::write(&dest, b"version A").expect("original destination");
        let modified = fs::metadata(&dest)
            .expect("metadata")
            .modified()
            .expect("mtime");
        let mut app = microdvd_app(None);
        app.shell.settings.paths.autosave_dir = fixture
            .path()
            .join("autosave")
            .to_string_lossy()
            .into_owned();
        app.apply_settings_to_shell();
        app.shell
            .doc
            .amend_text(0, "dirty", "keep this draft")
            .expect("edit");
        app.shell.file_menu.suppress_non_ass_save_notice = false;
        app.file_dialogs = Some(Box::new(SaveFixture(dest.clone())));
        assert!(!save_as_interactive(&mut app, false).expect("Save As prompt"));
        let Some(ui_shell::file_menu_state::FileModal::NonAssSaveNotice(request)) =
            app.shell.file_menu.modal.take()
        else {
            panic!("expected existing non-ASS format confirmation");
        };

        fs::write(&dest, b"version B").expect("another window publishes before confirmation");
        fs::OpenOptions::new()
            .write(true)
            .open(&dest)
            .expect("target")
            .set_modified(modified)
            .expect("restore identical mtime");
        app.shell.file_menu.confirmed_non_ass_save = Some(request);
        let failure = run_file_menu_host_command(
            &mut app,
            "file/non_ass_save_confirmed",
            &egui::Context::default(),
        )
        .expect_err("confirmation belongs to the version observed at picker return");
        let changed = app
            .shell
            .catalog
            .get("save-document-changed")
            .expect("localized conflict");
        assert!(failure.to_string().contains(changed), "{failure}");
        assert_eq!(
            fs::read(&dest).expect("preserved destination"),
            b"version B"
        );
        assert!(app.shell.doc.is_dirty());
    }

    #[test]
    fn w23_microdvd_save_rejects_missing_rate_and_preserves_pending_choice() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("pending.sub");
        let mut app = microdvd_app(None);
        app.current_path = Some(path.clone());
        assert!(app.save().is_err());
        assert!(!path.exists());
        let mut app = microdvd_app(Some(keyframes::Timecodes::from_cfr(30000, 1001).unwrap()));
        app.shell.file_menu.suppress_non_ass_save_notice = false;
        app.file_dialogs = Some(Box::new(MicroDvdSavePath(path.clone())));
        assert!(!save_as_interactive(&mut app, false).unwrap());
        confirm_microdvd(&mut app, None);
        let Some(FileModal::NonAssSaveNotice(request)) = app.shell.file_menu.modal.take() else {
            panic!("expected save notice")
        };
        assert!(!path.exists());
        assert_eq!(request.microdvd_fps, Some(30000.0 / 1001.0));
        app.shell.file_menu.confirmed_non_ass_save = Some(request);
        run_file_menu_host_command(
            &mut app,
            "file/non_ass_save_confirmed",
            &egui::Context::default(),
        )
        .unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().contains("{107893}"));
    }

    fn w23_video_case(
        source: (u32, u32),
        coded: (u32, u32),
        sar: (u32, u32),
        rotation: i32,
    ) -> EditorApp {
        let raw = format!(
            "[Script Info]\nScriptType: v4.00+\nPlayResX: {0}\nPlayResY: {1}\nLayoutResX: {0}\nLayoutResY: {1}\nYCbCr Matrix: TV.601\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{{\\pos(240,120)}}Probe\n",
            source.0, source.1
        );
        let mut app = EditorApp::new_without_demo_media(ass_core::parse_ass(&raw).value);
        app.shell.settings.video.check_script_res = 0;
        app.attach_video_provider(
            Box::new(crate::media::DummyVideoProvider::new(
                coded.0, coded.1, 24, 1,
            )),
            Some(PathBuf::from("probe.mp4")),
        );
        app.shell.set_video_sar(sar.0, sar.1);
        app.apply_auto_display_rotation(rotation);
        crate::dialogs_extra_bridge::sync_video_details_from_provider(&mut app);
        app.shell.settings.video.check_script_res = 2;
        apply_video_attachment_script_props(&mut app);
        app
    }

    #[test]
    fn w23_sar_upright_targets_and_square_controls() {
        for (coded, sar, angle, target) in [
            ((1920, 1080), (1, 1), 0, (1920, 1080)),
            ((720, 576), (0, 45), 90, (576, 720)),
            ((720, 576), (64, 0), 180, (720, 576)),
            ((720, 576), (64, 45), 0, (1024, 576)),
            ((720, 576), (64, 45), 90, (576, 1024)),
            ((720, 576), (64, 45), 270, (576, 1024)),
            ((720, 480), (8, 9), 180, (640, 480)),
            ((720, 480), (32, 27), 0, (853, 480)),
            ((1440, 1080), (4, 3), 0, (1920, 1080)),
        ] {
            let mut app = w23_video_case((3840, 2160), coded, sar, angle);
            assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::MismatchPrompt));
            assert_eq!(
                app.shell.ycbcr_mismatch.video_res,
                format!("{}x{}", target.0, target.1),
                "{coded:?} {sar:?} {angle}"
            );
            app.shell.sync_resample_extra_from_doc();
            let re = &app.shell.dialogs.resample_extra;
            assert_eq!((re.video_width, re.video_height), target);
            assert_eq!((re.script_width, re.script_height), (3840, 2160));
            assert_eq!(
                (
                    app.shell.video_details.width,
                    app.shell.video_details.height
                ),
                coded
            );
            assert_eq!(app.shell.doc.undo_len(), 0);
        }
    }

    #[test]
    fn w23_sar_header_and_resample_do_not_double_pixel_aspect() {
        for (command, marker) in [
            ("dialog/mismatch/resample", r"\pos(128,64)"),
            ("dialog/mismatch/header_only", r"\pos(240,120)"),
        ] {
            let mut app = w23_video_case((1920, 1080), (720, 576), (64, 45), 0);
            app.execute_command(command).unwrap();
            let props = ScriptProperties::from_script(app.shell.doc.script());
            assert_eq!((props.play_res_x, props.play_res_y), (1024, 576));
            let text = app.shell.doc.script().events().next().unwrap().text();
            assert!(text.contains(marker), "{text}");
            assert_eq!(app.shell.doc.undo_len(), 1);
        }
    }

    #[test]
    fn w23_sar_quarter_turn_uses_logical_height_once_and_resets_on_switch() {
        for angle in [90, 270] {
            let mut app = w23_video_case((1080, 1920), (720, 576), (64, 45), angle);
            app.shell.video.display.aspect_mode = video_geometry::AspectRatioMode::Fullscreen4x3;
            app.shell.video.display.zoom = 2.0;
            app.shell.video.display.pan.x = 20.0;
            app.execute_command("dialog/mismatch/resample").unwrap();
            let props = ScriptProperties::from_script(app.shell.doc.script());
            assert_eq!((props.play_res_x, props.play_res_y), (576, 1024));
            assert!(
                app.shell
                    .doc
                    .script()
                    .events()
                    .next()
                    .unwrap()
                    .text()
                    .contains(r"\pos(128,64)")
            );
            assert_eq!(app.upright_video_dimensions(), (576, 720));
            app.attach_video_provider(
                Box::new(crate::media::DummyVideoProvider::new(1280, 720, 24, 1)),
                Some(PathBuf::from("next.mp4")),
            );
            assert_eq!(app.shell.ycbcr_mismatch.video_res, "1280x720");
            assert_eq!(app.shell.video_details.display_size, Some((1280, 720)));
            app.shell.sync_resample_extra_from_doc();
            let re = &app.shell.dialogs.resample_extra;
            assert_eq!((re.video_width, re.video_height), (1280, 720));
        }
    }

    #[test]
    fn opus5_h00_08_h01_09_h08_01_video_attachment_res_and_ycbcr_rules() {
        // 1. Default check_script_res == 2 (AutoBlankAskOtherwise) on scripted lines must prompt,
        // NOT silently overwrite PlayRes or pre-clobber YCbCr Matrix before MismatchPrompt.
        let raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\nYCbCr Matrix: TV.601\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line 1\n";
        let mut app = EditorApp::new_without_demo_media(ass_core::parse_ass(raw).value);
        app.shell.settings.video.check_script_res = 2;
        app.attach_video_provider(
            Box::new(crate::media::DummyVideoProvider::new(1920, 1080, 24, 1)),
            Some(PathBuf::from("hd.mkv")),
        );
        assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::MismatchPrompt));
        let props = ScriptProperties::from_script(app.shell.doc.script());
        assert_eq!(props.play_res_x, 1280);
        assert_eq!(props.play_res_y, 720);
        assert_eq!(
            props.ycbcr_matrix,
            Some(YCbCrMatrix::Tv601),
            "H00-08: YCbCr must not be overwritten before MismatchPrompt"
        );
        assert_eq!(app.shell.ycbcr_mismatch.script_matrix, YCbCrMatrix::Tv601);
        assert_eq!(app.shell.ycbcr_mismatch.video_matrix, YCbCrMatrix::Tv709);

        // 2. Intentional `YCbCr Matrix: None` is preserved on video open.
        let raw_none = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\nYCbCr Matrix: None\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line 1\n";
        let mut app_none = EditorApp::new_without_demo_media(ass_core::parse_ass(raw_none).value);
        app_none.attach_video_provider(
            Box::new(crate::media::DummyVideoProvider::new(1920, 1080, 24, 1)),
            Some(PathBuf::from("hd2.mkv")),
        );
        assert_eq!(
            ScriptProperties::from_script(app_none.shell.doc.script()).ycbcr_matrix,
            Some(YCbCrMatrix::None)
        );

        // 3. H01-09: `use_first_video_res = false` keeps configured default resolution on blank untitled script.
        let mut app_fixed = EditorApp::new_without_demo_media(ScriptFile::new_default());
        app_fixed.shell.settings.video.use_first_video_res = false;
        app_fixed.shell.settings.video.default_res_x = 1280;
        app_fixed.shell.settings.video.default_res_y = 720;
        app_fixed.new_script();
        app_fixed.attach_video_provider(
            Box::new(crate::media::DummyVideoProvider::new(1920, 1080, 24, 1)),
            Some(PathBuf::from("hd3.mkv")),
        );
        let fixed_props = ScriptProperties::from_script(app_fixed.shell.doc.script());
        assert_eq!(fixed_props.play_res_x, 1280);
        assert_eq!(fixed_props.play_res_y, 720);
    }

    #[test]
    fn h02_05_v01_new_02_h02_06_bom_unicode_label_and_save_and_continue() {
        let dir = tempdir().expect("tempdir");
        let ass_path = dir.path().join("bom_test.ass");
        let mut content = vec![0xEF, 0xBB, 0xBF];
        content.extend_from_slice(
            b"[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line\n",
        );
        std::fs::write(&ass_path, &content).expect("write bom ass");

        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        open_subtitle_any_format(&mut app, &ass_path, None).expect("open bom");
        assert!(app.shell.doc.has_bom());
        assert_eq!(app.shell.doc.encoding(), "UTF-8");

        // Save via normalized `"Unicode (UTF-8)"` preserves UTF-8 BOM cleanly without InvalidEncoding.
        let out_path = dir.path().join("out_bom.ass");
        save_subtitle_any_format_for(&mut app, &out_path, "Unicode (UTF-8)", false, None)
            .expect("save with Unicode (UTF-8)");
        let saved = std::fs::read(&out_path).expect("read out_bom");
        assert!(saved.starts_with(&[0xEF, 0xBB, 0xBF]));
        assert!(app.shell.doc.has_bom());
    }

    #[test]
    fn opus6_second_sub_autosave_filename_check_ignores_main_with_dot_second_in_name() {
        assert!(!autosave::is_second_sub_autosave_filename(
            "episode.second.edition.2026-01-01-01-01-01.AUTOSAVE.ass"
        ));
        assert!(autosave::is_second_sub_autosave_filename(
            "episode.0123456789abcdef.second.2026-01-01-01-01-01.AUTOSAVE.ass"
        ));
        let mut s = ScriptFile::new_default();
        s.ensure_events_section_mut().push_event(AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(100),
            "x".to_owned(),
        ));
        assert_eq!(s.events().count(), 1);
    }
}
