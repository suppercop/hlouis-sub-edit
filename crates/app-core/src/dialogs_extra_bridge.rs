//! Bridge connecting `app-core` (`FontProvider`, clipboard, file open) to `ui-dialogs-extra`
//! for Patch 68b (Attachments Manager, Missing Fonts Check, Charset Detection + Choose Encoding,
//! Paste-Over dialog, Sort dialog).

use crate::{AppError, EditorApp};
use ass_core::{EditCommand, ScriptFile, parse_ass};
use document::{CommitType, DiskStamp, DocumentController};
use edit_ops::{PasteOverMask, paste_over};
use script_props::{ScriptProperties, YCbCrMatrix, YCbCrMismatchDecision, check_ycbcr_mismatch};
use std::collections::BTreeSet;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use ui_dialogs::ActiveDialog;
use ui_dialogs_extra::{
    ChooseEncodingState, FontAvailability, VideoDetailsInfo, decode_with_encoding, inspect_charset,
};

/// Evaluates `YCbCr` Matrix mismatch for the currently open script and video using the single
/// authoritative implementation in [`script_props::check_ycbcr_mismatch`].
#[must_use]
pub fn check_ycbcr_mismatch_for_current_video(app: &EditorApp) -> YCbCrMismatchDecision {
    let props = ScriptProperties::from_script(app.shell.doc.script());
    check_ycbcr_mismatch(&props, app.shell.video_details.ycbcr_matrix)
}

/// Applies a new `YCbCr Matrix` value to `[Script Info]` via [`script_props::ScriptProperties`]
/// as an atomic undoable commit.
pub fn apply_ycbcr_matrix(app: &mut EditorApp, matrix: YCbCrMatrix) -> Result<(), AppError> {
    let mut props = ScriptProperties::from_script(app.shell.doc.script());
    props.ycbcr_matrix = Some(matrix);
    let edit = props
        .build_edit(app.shell.doc.script())
        .map_err(|e| AppError::Edit(e.to_string()))?;
    if let Some(cmd) = edit.to_command() {
        app.commit_and_sync("update YCbCr Matrix", cmd, CommitType::SCRIPT_INFO)?;
    }
    app.shell.status_message = format!("Set YCbCr Matrix to {}", matrix.as_str());
    Ok(())
}

fn resolve_track_codec(app: &EditorApp, tech_codec: String) -> String {
    if !tech_codec.is_empty() {
        return tech_codec;
    }
    let track_codec = app.shell.active_video_track.and_then(|active_idx| {
        app.shell
            .video_tracks
            .iter()
            .find(|(idx, _)| *idx == active_idx)
            .map(|(_, lbl)| lbl.as_str())
    });
    if let Some(lbl) = track_codec {
        lbl.rsplit_once('(')
            .and_then(|(_, rest)| rest.strip_suffix(')'))
            .unwrap_or("N/A")
            .to_owned()
    } else {
        "N/A".to_owned()
    }
}

fn non_empty_owned(primary: String, fallback: &str) -> String {
    if primary.is_empty() {
        fallback.to_owned()
    } else {
        primary
    }
}

/// Populates `app.shell.video_details` from the currently attached `VideoProvider`.
pub fn sync_video_details_from_provider(app: &mut EditorApp) {
    let w = app.video.width();
    let h = app.video.height();
    let frames = app.video.frame_count();
    let tc = app.video.timecodes();
    let duration_ms = if frames == 0 {
        0
    } else {
        i64::from(tc.frame_to_time_cs(frames - 1, keyframes::TimeType::End)) * 10
    };
    let fps = if duration_ms > 0 && frames > 1 {
        (f64::from(frames) * 1000.0) / (duration_ms as f64)
    } else {
        24_000.0 / 1_001.0
    };
    let source_name = app.video_path.as_deref().map_or_else(
        || {
            if app.video.needs_host_subtitle_compositing() {
                format!("Dummy ({w}x{h})")
            } else {
                "Loaded Video".to_owned()
            }
        },
        |p| p.display().to_string(),
    );
    let matrix = VideoDetailsInfo::infer_matrix_from_dimensions(w, h);
    let props = script_props::ScriptProperties::from_script(app.shell.doc.script());
    let tech = app.video.technical_details().unwrap_or_default();
    let codec_name = resolve_track_codec(app, tech.codec_name);
    let actual_color_matrix = non_empty_owned(tech.actual_color_matrix, matrix.as_str());
    let forced_color_matrix = props
        .ycbcr_matrix
        .filter(|m| *m != YCbCrMatrix::None)
        .map_or_else(|| actual_color_matrix.clone(), |m| m.as_str().to_owned());
    let actual_color_range = non_empty_owned(tech.actual_color_range, "Limited");
    let forced_color_range = actual_color_range.clone();
    let default_decoder = if app.video.needs_host_subtitle_compositing() {
        "Dummy Video"
    } else {
        "FFmpegSource"
    };
    let decoder_name = if tech.decoder_name.is_empty() {
        default_decoder.to_owned()
    } else {
        tech.decoder_name.to_owned()
    };
    let pixel_format = non_empty_owned(tech.pixel_format, "N/A");
    let default_primaries = format!("ITU-R ({})", matrix.as_str());
    let color_primaries_transfer =
        non_empty_owned(tech.color_primaries_transfer, &default_primaries);
    let hdr_mode_label = match app.shell.settings.video.hdr_mode {
        settings::HdrDisplayMode::Auto => "Auto",
        settings::HdrDisplayMode::HdrPassthrough => "HDR Passthrough",
        settings::HdrDisplayMode::ToneMapSdr => "Tone-map to SDR",
    }
    .to_owned();
    app.shell.video_details = VideoDetailsInfo {
        source_name,
        width: w,
        height: h,
        frame_count: frames,
        duration_ms,
        fps_label: format!("{fps:.3}"),
        keyframe_count: app.video.keyframes().len(),
        color_space: default_primaries,
        ycbcr_matrix: matrix,
        actual_color_matrix,
        forced_color_matrix,
        actual_color_range,
        forced_color_range,
        decoder_name,
        codec_name,
        pixel_format,
        color_primaries_transfer,
        hdr_mode_label,
    };
}

/// Adapter exposing `app_core::media::FontProvider` as [`FontAvailability`].
pub struct FontProviderBridge<'a>(pub &'a dyn crate::media::FontProvider);

impl FontAvailability for FontProviderBridge<'_> {
    fn has_font(&self, family: &str) -> bool {
        self.0.has_font(family)
    }

    fn missing_glyphs(&self, spec: &fonts::FontSpec, glyphs: &BTreeSet<char>) -> Vec<char> {
        self.0
            .missing_glyphs(&spec.family, spec.weight, spec.italic, glyphs)
    }

    fn refresh_available_fonts(&self) -> Option<Vec<String>> {
        self.0.refresh_fonts();
        Some(self.0.available_fonts())
    }
}

/// Adapter exposing `app_core::media::FontProvider` as [`fonts::collector::FontFileProvider`].
pub struct FontFileProviderBridge<'a>(pub &'a dyn crate::media::FontProvider);

impl fonts::FontProvider for FontFileProviderBridge<'_> {
    fn has_font(&self, spec: &fonts::FontSpec) -> bool {
        self.0
            .has_font_styled(&spec.family, spec.weight, spec.italic)
    }

    fn missing_glyphs(&self, spec: &fonts::FontSpec, glyphs: &BTreeSet<char>) -> Vec<char> {
        self.0
            .missing_glyphs(&spec.family, spec.weight, spec.italic, glyphs)
    }
}

impl fonts::FontFileProvider for FontFileProviderBridge<'_> {
    fn font_files(&self, spec: &fonts::FontSpec) -> Vec<PathBuf> {
        self.0
            .font_file(&spec.family, spec.weight, spec.italic)
            .into_iter()
            .collect()
    }
}

pub(crate) fn decode_with_encoding_fallback(bytes: &[u8], enc: &str) -> String {
    decode_with_encoding(bytes, enc).0
}

/// Detects BOM-less UTF-16 LE/BE payloads (`D-12`) so ASCII-range UTF-16 `.ass` files never
/// bypass UTF-16 transcoding through `String::from_utf8`.
pub(crate) fn detect_bomless_utf16(bytes: &[u8]) -> Option<(&'static str, String)> {
    if bytes.len() < 4
        || !bytes.len().is_multiple_of(2)
        || bytes.starts_with(&[0xFF, 0xFE])
        || bytes.starts_with(&[0xFE, 0xFF])
        || bytes.starts_with(&[0xEF, 0xBB, 0xBF])
        || bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF])
    {
        return None;
    }
    let is_ascii_text = |b: u8| matches!(b, b'\t' | b'\n' | b'\r' | 0x20..=0x7E);
    let sample = &bytes[..bytes.len().min(2048)];
    let mut even_zero = 0usize;
    let mut odd_zero = 0usize;
    let mut even_bad_zero = false;
    let mut odd_bad_zero = false;
    let mut pairs = 0usize;
    for &pair in sample.as_chunks::<2>().0 {
        pairs += 1;
        if pair[0] == 0 {
            if is_ascii_text(pair[1]) {
                even_zero += 1;
            } else {
                even_bad_zero = true;
            }
        }
        if pair[1] == 0 {
            if is_ascii_text(pair[0]) {
                odd_zero += 1;
            } else {
                odd_bad_zero = true;
            }
        }
    }
    if pairs < 2 {
        return None;
    }
    let enc = if !odd_bad_zero
        && odd_zero >= 2
        && even_zero == 0
        && !even_bad_zero
        && odd_zero.saturating_mul(4) >= pairs
    {
        "UTF-16LE"
    } else if !even_bad_zero
        && even_zero >= 2
        && odd_zero == 0
        && !odd_bad_zero
        && even_zero.saturating_mul(4) >= pairs
    {
        "UTF-16BE"
    } else {
        return None;
    };
    let (decoded, had_errors) = decode_with_encoding(bytes, enc);
    if had_errors
        || decoded
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
    {
        return None;
    }
    Some((enc, decoded))
}

fn is_invalid_binary_subtitle(bytes: &[u8]) -> bool {
    if bytes.starts_with(&[0xFF, 0xFE])
        || bytes.starts_with(&[0xFE, 0xFF])
        || bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF])
        || detect_bomless_utf16(bytes).is_some()
    {
        return false;
    }
    bytes
        .iter()
        .any(|&b| b == 0 || (b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r' | 0x1B)))
}

fn open_with_charset_inspection(
    app: &mut EditorApp,
    path: &Path,
    bytes: Vec<u8>,
    stamp: DiskStamp,
) -> Result<bool, AppError> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if let Some((enc_name, decoded)) = detect_bomless_utf16(&bytes) {
        if matches!(ext.as_str(), "ass" | "ssa")
            && !decoded.trim().is_empty()
            && !looks_like_ass_or_ssa(&decoded)
        {
            return Err(AppError::Document(
                app.shell
                    .catalog
                    .get("err-invalid-ass-ssa")
                    .unwrap_or("Not a valid ASS/SSA subtitle file.")
                    .to_owned(),
            ));
        }
        load_with_stamp_meta(app, path, &decoded, stamp, enc_name, false)?;
        app.shell.status_message = format!("Opened '{}' ({enc_name})", app.shell.script_name);
        return Ok(true);
    }
    let inspection = inspect_charset(&bytes);
    if matches!(ext.as_str(), "ass" | "ssa") && !bytes.iter().all(u8::is_ascii_whitespace) {
        let (latin1_text, _) = decode_with_encoding(&bytes, "windows-1252");
        if is_invalid_binary_subtitle(&bytes)
            || (!looks_like_ass_or_ssa(&latin1_text)
                && !looks_like_ass_or_ssa(&inspection.decoded_text))
        {
            return Err(AppError::Document(
                app.shell
                    .catalog
                    .get("err-invalid-ass-ssa")
                    .unwrap_or("Not a valid ASS/SSA subtitle file.")
                    .to_owned(),
            ));
        }
    }
    if !inspection.is_certain {
        app.pending_encoding_stamp = Some((path.to_path_buf(), stamp));
        app.shell.choose_encoding =
            ChooseEncodingState::from_bytes(path.to_path_buf(), bytes, inspection.detected.name);
        app.shell.dialogs.open = Some(ActiveDialog::ChooseEncoding);
        app.shell.status_message = format!(
            "Uncertain encoding ({}); please confirm encoding.",
            inspection.detected.name
        );
        return Ok(false);
    }
    load_with_stamp_meta(
        app,
        path,
        &inspection.decoded_text,
        stamp,
        inspection.detected.name,
        inspection.detected.has_bom,
    )?;
    app.shell.status_message = format!(
        "Opened '{}' ({})",
        app.shell.script_name, inspection.detected.name
    );
    Ok(true)
}

/// Opens an `.ass`, `.ssa`, or `.srt` file with charset detection:
/// - If detection is confident (BOM, UTF-8, clear Windows-1258, or clean multi-byte Shift-JIS/GBK),
///   opens directly, shows the chosen encoding in the status bar, and returns `Ok(true)`.
/// - Otherwise opens the "Choose Encoding" dialog with a live preview and returns `Ok(false)`.
pub fn open_subtitle_with_charset_check(
    app: &mut EditorApp,
    path: &Path,
) -> Result<bool, AppError> {
    let mut file = fs::File::open(path)?;
    let meta = file.metadata()?;
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.read_to_end(&mut bytes)?;
    let stamp = DiskStamp::from_metadata(&meta);
    app.pending_encoding_stamp = None;
    // Fast zero-copy path for valid UTF-8 (with or without UTF-8 BOM): reject NUL-containing
    // BOM-less UTF-16 files (`D-12`) so they flow cleanly into UTF-16 detection.
    if !bytes.starts_with(&[0xFF, 0xFE]) && !bytes.starts_with(&[0xFE, 0xFF]) && !bytes.contains(&0)
    {
        let has_utf8_bom = bytes.starts_with(&[0xEF, 0xBB, 0xBF]);
        match String::from_utf8(bytes) {
            Ok(text) => {
                load_with_stamp_meta(app, path, &text, stamp, "Unicode (UTF-8)", has_utf8_bom)?;
                app.shell.status_message = format!("Opened '{}' (UTF-8)", app.shell.script_name);
                return Ok(true);
            }
            Err(err) => {
                return open_with_charset_inspection(app, path, err.into_bytes(), stamp);
            }
        }
    }
    open_with_charset_inspection(app, path, bytes, stamp)
}

/// Parses already-decoded subtitle text (`.ass`/`.ssa`/`.srt`) into `app`.
pub fn load_decoded_subtitle(
    app: &mut EditorApp,
    path: &Path,
    decoded_text: &str,
) -> Result<(), AppError> {
    load_with_stamp(
        app,
        path,
        decoded_text,
        DiskStamp::from_metadata(&fs::metadata(path)?),
    )
}

pub(crate) fn looks_like_ass_or_ssa(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    trimmed.contains("[Script Info]")
        || trimmed.contains("[V4+ Styles]")
        || trimmed.contains("[V4 Styles]")
        || trimmed.contains("[Events]")
        || trimmed.contains("Dialogue:")
        || trimmed.contains("Comment:")
}

fn load_with_stamp(
    app: &mut EditorApp,
    path: &Path,
    decoded_text: &str,
    stamp: DiskStamp,
) -> Result<(), AppError> {
    load_with_stamp_meta(
        app,
        path,
        decoded_text,
        stamp,
        "Unicode (UTF-8)",
        decoded_text.starts_with('\u{FEFF}'),
    )
}

fn load_with_stamp_meta(
    app: &mut EditorApp,
    path: &Path,
    decoded_text: &str,
    stamp: DiskStamp,
    encoding: &str,
    has_bom: bool,
) -> Result<(), AppError> {
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("srt"))
    {
        let script = if decoded_text.trim().is_empty() {
            ScriptFile::new_default()
        } else {
            let (parsed, _) = subtitle_formats::srt::open_srt(decoded_text)
                .map_err(|e| AppError::Document(e.to_string()))?;
            if parsed.events().count() == 0 {
                return Err(AppError::Document(
                    app.shell
                        .catalog
                        .get("err-invalid-srt")
                        .unwrap_or("Not a valid SubRip (.srt) file: no subtitle timestamps found.")
                        .to_owned(),
                ));
            }
            parsed
        };
        app.shell.doc = DocumentController::new(script);
        app.on_new_subtitle_doc_loaded();
        app.transport.invalidate();
        app.visual_drag.invalidate();
        app.shell.video.overlay.pending_events.clear();
        app.spell_sync.reset_keys();
        app.close_confirmed = false;
        app.stage1_tracker.reset_lines();
        app.pending_reconcile = None;
        app.current_path = None;
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("imported");
        app.shell.script_name = format!("{stem}.ass");
        app.acquire_session_lock_inner(false);
        app.sync_ui_from_doc();
        return Ok(());
    }

    if !looks_like_ass_or_ssa(decoded_text) {
        return Err(AppError::Document(
            app.shell
                .catalog
                .get("err-invalid-ass-ssa")
                .unwrap_or("Not a valid ASS/SSA subtitle file.")
                .to_owned(),
        ));
    }

    let parsed = parse_ass(decoded_text);
    let warn_count = parsed.warnings.len();
    let script = parsed.value;
    let event_count = script
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);
    let mut document = DocumentController::new(script);
    document.associate_open_file_with_metadata(path, stamp, encoding, has_bom, parsed.warnings);
    app.shell.doc = document;
    if warn_count > 0 {
        app.shell.dialogs.log_lines.push(format!(
            "ASS parse warnings ({warn_count}) loading {}",
            path.display()
        ));
    }
    app.on_new_subtitle_doc_loaded();
    app.transport.invalidate();
    app.visual_drag.invalidate();
    app.shell.video.overlay.pending_events.clear();
    app.spell_sync.reset_keys();
    app.close_confirmed = false;
    app.stage1_tracker.reset_lines();
    app.pending_reconcile = None;
    app.pending_post_open = None;
    app.current_path = Some(path.to_path_buf());
    if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
        name.clone_into(&mut app.shell.script_name);
    }
    if event_count >= 2_000 && !app.shell.grid.filter.is_active() && app.second_sub.is_none() {
        let deferred_lc = app.sync_ui_from_doc_first_screen();
        app.pending_post_open = Some(crate::PendingPostOpen {
            path: path.to_path_buf(),
            needs_line_class: deferred_lc,
            frame_rendered: false,
        });
    } else {
        app.acquire_session_lock_for_current_doc();
        app.sync_ui_from_doc();
    }
    restore_ui_state_links_on_open(app, event_count);
    Ok(())
}

fn restore_ui_state_links_on_open(app: &mut EditorApp, event_count: usize) {
    if !app.shell.settings.general.save_ui_state_in_script {
        return;
    }
    let links = project::read_project_links(app.shell.doc.script());
    if let Some(active_idx) = links.active_line
        && active_idx < event_count
    {
        app.shell.doc.set_selection(Some(active_idx), &[active_idx]);
        app.shell.prune_and_sync_selection_to_visible();
        app.shell.grid.scroll_to_active();
        app.shell.editbox.invalidate_cache();
    }
    app.transport.pending_project_video_pos = links.video_position;
    app.transport.pending_project_video_zoom = links.video_zoom_percent;
}

/// Derives the [`CommitType`] flags affected by a [`PasteOverMask`].
#[must_use]
pub fn commit_type_for_paste_over_mask(mask: PasteOverMask) -> CommitType {
    let mut commit_type = CommitType::NONE;
    if mask.text {
        commit_type = commit_type.union(CommitType::TEXT);
    }
    if mask.start || mask.end {
        commit_type = commit_type.union(CommitType::TIMES);
    }
    if mask.style {
        commit_type = commit_type.union(CommitType::STYLES);
    }
    if mask.kind
        || mask.layer
        || mask.name
        || mask.margin_l
        || mask.margin_r
        || mask.margin_v
        || mask.effect
    {
        commit_type = commit_type.union(CommitType::ORDER);
    }
    if commit_type.is_empty() {
        CommitType::TEXT
    } else {
        commit_type
    }
}

/// Applies a [`PasteOverMask`] from `app.clipboard` over the active selection.
pub fn apply_paste_over(app: &mut EditorApp, mask: PasteOverMask) -> Result<(), AppError> {
    app.refresh_clipboard_from_host();
    let sel: Vec<usize> = app.shell.doc.selection().to_vec();
    let cmd = paste_over(app.shell.doc.script(), &sel, &app.clipboard, mask)
        .map_err(|e| AppError::Edit(e.to_string()))?;
    if matches!(&cmd, EditCommand::Batch(v) if v.is_empty()) {
        return Ok(());
    }
    let tracked = app.collect_time_edits_for_cmd(&cmd, |_, _, _| {
        crate::reconcile::TimingProvenance::AudioOrTyped
    });
    let commit_type = commit_type_for_paste_over_mask(mask);
    app.commit_and_sync_tracked("paste over", cmd, commit_type, &tracked)
}

/// Drains pending dialog confirmations from `app.shell` that require `EditorApp` state
/// (Paste-Over clipboard apply, Choose Encoding file load).
pub fn process_pending_extra_actions(app: &mut EditorApp) {
    if let Some(mask) = app.shell.pending_paste_over.take() {
        if let Err(err) = apply_paste_over(app, mask) {
            app.shell.status_message = format!("Paste Over failed: {err}");
        } else {
            "Pasted selected fields over lines.".clone_into(&mut app.shell.status_message);
        }
    }

    if let Some((path, decoded_text)) = app.shell.pending_encoding_open.take() {
        let is_non_ass = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| {
                !ext.eq_ignore_ascii_case("ass")
                    && (subtitle_formats::SubtitleFormat::from_extension(ext).is_some()
                        || subtitle_formats::SubtitleFormat::is_matroska_extension(ext))
            });
        if is_non_ass {
            let _ = app.pending_encoding_stamp.take();
            let enc = (!app.shell.choose_encoding.selected_encoding.is_empty())
                .then(|| app.shell.choose_encoding.selected_encoding.clone());
            if let Err(err) =
                crate::file_menu::open_subtitle_interactive(app, &path, enc.as_deref())
            {
                crate::file_menu::show_error_loading_modal(app, &err.to_string());
            }
        } else {
            let chosen_enc = if app.shell.choose_encoding.selected_encoding.is_empty() {
                "Unicode (UTF-8)".to_owned()
            } else {
                app.shell.choose_encoding.selected_encoding.clone()
            };
            let has_bom = decoded_text.starts_with('\u{FEFF}');
            let result = match app.pending_encoding_stamp.take() {
                Some((stamped_path, stamp)) if stamped_path == path => {
                    load_with_stamp_meta(app, &path, &decoded_text, stamp, &chosen_enc, has_bom)
                }
                _ => {
                    let stamp = fs::metadata(&path).map(|m| DiskStamp::from_metadata(&m));
                    match stamp {
                        Ok(st) => load_with_stamp_meta(
                            app,
                            &path,
                            &decoded_text,
                            st,
                            &chosen_enc,
                            has_bom,
                        ),
                        Err(e) => Err(AppError::from(e)),
                    }
                }
            };
            if let Err(err) = result {
                crate::file_menu::show_error_loading_modal(app, &err.to_string());
            } else {
                if app.pending_post_open.is_none() {
                    app.finish_subtitle_open_hooks(&path);
                }
                app.shell.status_message = format!(
                    "Opened '{}' ({})",
                    app.shell.script_name, app.shell.choose_encoding.selected_encoding
                );
            }
        }
    }
}
