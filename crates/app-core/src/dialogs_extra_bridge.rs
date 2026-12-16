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
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use subtitle_formats::{SubtitleFormat, SubtitleFormatError, open_subtitle_text};
use ui_dialogs::ActiveDialog;
use ui_dialogs_extra::{
    ChooseEncodingState, FontAvailability, VideoDetailsInfo, decode_with_encoding, inspect_charset,
};

const CHARSET_HEADER_PEEK_BYTES: usize = 64 * 1024;
const MAX_CHARSET_PREVIEW_BYTES: u64 = 64 * 1024 * 1024;

/// Returns `true` when the active UI shell catalog locale is Vietnamese (`vi`).
#[inline]
#[must_use]
pub fn is_shell_locale_vi(app: &EditorApp) -> bool {
    app.shell.catalog.locale() == i18n_catalog::Locale::Vi
}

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
    let mat_s = matrix.as_str();
    let msg = app.fmt_msg(
        "status-ycbcr-set",
        &[("matrix", mat_s)],
        &format!("Set YCbCr Matrix to {mat_s}"),
    );
    app.notify_status(msg);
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

/// Only a supported matrix AND a tagged range identify an ASS conversion.
/// In particular, an absent range is not permission to assume limited.
fn source_matrix(tags: Option<(i32, i32)>) -> YCbCrMatrix {
    match tags {
        Some((1, 1)) => YCbCrMatrix::Tv709,
        Some((1, 2)) => YCbCrMatrix::Pc709,
        Some((4, 1)) => YCbCrMatrix::TvFcc,
        Some((4, 2)) => YCbCrMatrix::PcFcc,
        Some((5 | 6, 1)) => YCbCrMatrix::Tv601,
        Some((5 | 6, 2)) => YCbCrMatrix::Pc601,
        Some((7, 1)) => YCbCrMatrix::Tv240m,
        Some((7, 2)) => YCbCrMatrix::Pc240m,
        _ => YCbCrMatrix::None,
    }
}

fn source_matrix_label(
    tags: Option<(i32, i32)>,
    label: String,
    unknown: &str,
    matrix: YCbCrMatrix,
) -> String {
    match tags {
        None | Some((2, _)) => unknown.to_owned(),
        _ => non_empty_owned(
            label,
            if matrix == YCbCrMatrix::None {
                unknown
            } else {
                matrix.as_str()
            },
        ),
    }
}

fn video_details_hdr_label(app: &EditorApp) -> String {
    let cat = &app.shell.catalog;
    let (hdr_key, hdr_fallback) = match app.shell.settings.video.hdr_mode {
        settings::HdrDisplayMode::Auto => ("dlg-vdetails-hdr-auto", "Auto"),
        settings::HdrDisplayMode::HdrPassthrough => {
            ("dlg-vdetails-hdr-passthrough", "HDR Passthrough")
        }
        settings::HdrDisplayMode::ToneMapSdr => ("dlg-vdetails-hdr-tonemap", "Tone-map to SDR"),
    };
    cat.get(hdr_key).unwrap_or(hdr_fallback).to_owned()
}

/// Populates `app.shell.video_details` from the currently attached `VideoProvider`.
pub fn sync_video_details_from_provider(app: &mut EditorApp) {
    let cat = &app.shell.catalog;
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
                let w_s = w.to_string();
                let h_s = h.to_string();
                let mut s = String::new();
                if !cat.format_into("dlg-vdetails-dummy", &[("w", &w_s), ("h", &h_s)], &mut s) {
                    s = format!("Dummy ({w}x{h})");
                }
                s
            } else {
                cat.get("dlg-vdetails-loaded-video")
                    .unwrap_or("Loaded Video")
                    .to_owned()
            }
        },
        |p| p.display().to_string(),
    );
    let tags = app.video.source_color_tags();
    let matrix = source_matrix(tags);
    let props = script_props::ScriptProperties::from_script(app.shell.doc.script());
    let tech = app.video.technical_details().unwrap_or_default();
    let codec_name = resolve_track_codec(app, tech.codec_name);
    let unknown = cat.get("dlg-video-color-unknown").unwrap_or("Unknown");
    let actual_color_matrix = source_matrix_label(tags, tech.actual_color_matrix, unknown, matrix);
    let forced_color_matrix = props
        .ycbcr_matrix
        .filter(|m| *m != YCbCrMatrix::None)
        .map_or_else(|| actual_color_matrix.clone(), |m| m.as_str().to_owned());
    let limited_label = cat.get("dlg-vdetails-range-limited").unwrap_or("Limited");
    let actual_color_range = match tags {
        Some((_, 1)) => limited_label.to_owned(),
        Some((_, 2)) => cat
            .get("dlg-vdetails-range-full")
            .unwrap_or("Full")
            .to_owned(),
        _ => unknown.to_owned(),
    };
    let forced_color_range = actual_color_range.clone();
    let default_decoder = if app.video.needs_host_subtitle_compositing() {
        cat.get("dlg-vdetails-decoder-dummy")
            .unwrap_or("Dummy Video")
    } else {
        "FFmpegSource"
    };
    let decoder_name = if tech.decoder_name.is_empty() {
        default_decoder.to_owned()
    } else {
        tech.decoder_name.to_owned()
    };
    let na_label = cat.get("dlg-vdetails-na").unwrap_or("N/A");
    let pixel_format = non_empty_owned(tech.pixel_format, na_label);
    let default_primaries = if matrix == YCbCrMatrix::None {
        unknown.to_owned()
    } else {
        format!("ITU-R ({})", matrix.as_str())
    };
    let color_primaries_transfer =
        non_empty_owned(tech.color_primaries_transfer, &default_primaries);
    let hdr_mode_label = video_details_hdr_label(app);
    app.shell.video_details = VideoDetailsInfo {
        source_name,
        width: w,
        height: h,
        display_size: Some(app.video_script_dimensions()),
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

    fn has_font_styled(&self, family: &str, weight: u16, italic: bool) -> bool {
        self.0.has_font_styled(family, weight, italic)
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

fn directory_as_subtitle_error(app: &EditorApp) -> String {
    app.shell
        .catalog
        .get("err-open-directory-as-subtitle")
        .unwrap_or("Selected path is a folder, not a subtitle file.")
        .to_owned()
}

fn charset_container_unsupported_error(app: &EditorApp) -> String {
    app.shell
        .catalog
        .get("err-charset-container-unsupported")
        .unwrap_or("Binary or container files cannot be opened with Choose Encoding.")
        .to_owned()
}

fn invalid_binary_subtitle_error(app: &EditorApp) -> String {
    app.shell
        .catalog
        .get("err-invalid-binary-subtitle")
        .unwrap_or("Binary data cannot be loaded as text subtitles.")
        .to_owned()
}

fn is_text_subtitle_extension(ext: &str) -> bool {
    SubtitleFormat::from_extension(ext).is_some_and(|fmt| fmt != SubtitleFormat::EbuStl)
}

fn is_unsupported_charset_container_ext(ext: &str) -> bool {
    SubtitleFormat::is_matroska_extension(ext)
        || matches!(
            ext.to_ascii_lowercase().as_str(),
            "stl"
                | "mp4"
                | "m4v"
                | "mov"
                | "avi"
                | "webm"
                | "ts"
                | "m2ts"
                | "mts"
                | "flv"
                | "wmv"
                | "mpg"
                | "mpeg"
                | "mp3"
                | "wav"
                | "flac"
                | "aac"
                | "ogg"
                | "opus"
                | "png"
                | "jpg"
                | "jpeg"
                | "gif"
                | "bmp"
                | "webp"
                | "zip"
                | "7z"
                | "rar"
                | "gz"
                | "tar"
                | "exe"
                | "dll"
                | "pdf"
                | "bin"
                | "ttf"
                | "otf"
                | "ttc"
                | "woff"
                | "woff2"
        )
}

fn has_utf_bom(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xEF, 0xBB, 0xBF])
        || bytes.starts_with(&[0xFF, 0xFE])
        || bytes.starts_with(&[0xFE, 0xFF])
        || bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF])
}

fn trim_truncated_peek(peek: &[u8], total_len: u64) -> &[u8] {
    if total_len <= peek.len() as u64 {
        return peek;
    }
    if has_utf_bom(peek) || ass_core::charset::decode_bomless_wide(peek).is_some() {
        return &peek[..(peek.len() & !3)];
    }
    // Strip at most 3 trailing bytes of a UTF-8 sequence split at the 64 KiB boundary.
    let min_pos = peek.len().saturating_sub(4);
    let mut pos = peek.len();
    while pos > min_pos && (peek[pos - 1] & 0xC0) == 0x80 {
        pos -= 1;
    }
    if pos > 0 && pos > min_pos {
        let lead_idx = pos - 1;
        let expected_len = match peek[lead_idx] {
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => 1,
        };
        if peek.len() - lead_idx < expected_len {
            return &peek[..lead_idx];
        }
    }
    peek
}

fn is_binary_header_peek(peek: &[u8], total_len: u64) -> bool {
    subtitle_formats::is_invalid_binary_subtitle(trim_truncated_peek(peek, total_len))
}

fn has_disallowed_control_chars(text: &str) -> bool {
    text.chars()
        .any(|ch| ch.is_control() && !matches!(ch, '\t' | '\r' | '\n' | '\x1b'))
}

fn wide_text_matches_format(ext: &str, text: &str) -> bool {
    match ext {
        "ass" | "ssa" => looks_like_ass_or_ssa(text),
        "srt" => text.trim().is_empty() || text.contains("-->"),
        "vtt" => text
            .trim_start_matches('\u{FEFF}')
            .trim_start()
            .starts_with("WEBVTT"),
        "ttxt" => text.contains("<TextStream"),
        "sub" => {
            text.trim().is_empty()
                || (text.contains('{') && text.contains('}'))
                || (text.contains('[') && text.contains(']'))
        }
        "txt" => !text.is_empty(),
        _ => false,
    }
}

fn read_bounded_subtitle_with_binary_guard(
    app: &EditorApp,
    path: &Path,
) -> Result<(Arc<Vec<u8>>, DiskStamp), AppError> {
    let meta = fs::metadata(path)?;
    if meta.is_dir() {
        return Err(AppError::Document(directory_as_subtitle_error(app)));
    }
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(is_unsupported_charset_container_ext)
    {
        return Err(AppError::Document(charset_container_unsupported_error(app)));
    }
    let mut file = fs::File::open(path)?;
    let file_meta = file.metadata()?;
    if file_meta.is_dir() {
        return Err(AppError::Document(directory_as_subtitle_error(app)));
    }
    let mut peek = Vec::with_capacity(
        usize::try_from(file_meta.len())
            .unwrap_or(0)
            .min(CHARSET_HEADER_PEEK_BYTES),
    );
    file.by_ref()
        .take(CHARSET_HEADER_PEEK_BYTES as u64)
        .read_to_end(&mut peek)?;
    if is_binary_header_peek(&peek, file_meta.len()) {
        return Err(AppError::Document(invalid_binary_subtitle_error(app)));
    }
    if file_meta.len() > MAX_CHARSET_PREVIEW_BYTES {
        return Err(AppError::Document(charset_container_unsupported_error(app)));
    }
    let mut bytes = peek;
    if file_meta.len() > bytes.len() as u64 {
        if let Ok(total) = usize::try_from(file_meta.len()) {
            bytes.reserve(total.saturating_sub(bytes.len()));
        }
        file.read_to_end(&mut bytes)?;
    }
    if subtitle_formats::is_invalid_binary_subtitle(&bytes) {
        return Err(AppError::Document(invalid_binary_subtitle_error(app)));
    }
    let stamp = DiskStamp::from_bytes(&file_meta, bytes.as_slice());
    Ok((Arc::new(bytes), stamp))
}

fn show_charset_preview(
    app: &mut EditorApp,
    path: &Path,
    bytes: Arc<Vec<u8>>,
    stamp: DiskStamp,
    detected: &str,
) {
    app.pending_encoding_stamp = Some((path.to_path_buf(), stamp));
    app.shell.choose_encoding =
        ChooseEncodingState::from_bytes(path.to_path_buf(), bytes, detected);
    app.shell.dialogs.open = Some(ActiveDialog::ChooseEncoding);
}

pub(crate) fn choose_subtitle_encoding(app: &mut EditorApp, path: &Path) -> Result<(), AppError> {
    let (bytes, stamp) = read_bounded_subtitle_with_binary_guard(app, path)?;
    let inspection = inspect_charset(&bytes);
    show_charset_preview(app, path, bytes, stamp, inspection.detected.name);
    Ok(())
}

fn checked_preview_stamp(app: &mut EditorApp, path: &Path) -> Result<DiskStamp, AppError> {
    if let Some((preview_path, stamp)) = app.pending_encoding_stamp.take()
        && preview_path == path
        && stamp.matches_path_bytes(path, &app.shell.choose_encoding.raw_bytes)?
    {
        return Ok(stamp);
    }
    let key = "err-encoding-preview-changed";
    Err(AppError::Document(
        app.shell.catalog.get(key).unwrap_or(key).to_owned(),
    ))
}

fn try_open_bomless_wide_subtitle(
    app: &mut EditorApp,
    path: &Path,
    ext: &str,
    bytes: &[u8],
    stamp: &DiskStamp,
) -> Result<bool, AppError> {
    if has_utf_bom(bytes) {
        return Ok(false);
    }
    let Some((decoded, wide_det)) = ass_core::charset::decode_bomless_wide(bytes) else {
        return Ok(false);
    };
    if wide_det.had_errors || has_disallowed_control_chars(&decoded) {
        let err_msg = if matches!(ext, "ass" | "ssa") {
            app.shell
                .catalog
                .get("err-invalid-ass-ssa")
                .unwrap_or("Not a valid ASS/SSA subtitle file.")
                .to_owned()
        } else {
            invalid_binary_subtitle_error(app)
        };
        return Err(AppError::Document(err_msg));
    }
    if wide_text_matches_format(ext, &decoded) {
        let norm_enc = normalize_encoding_label(wide_det.name);
        load_with_stamp_meta(app, path, &decoded, stamp.clone(), norm_enc, false)?;
        let msg = app.fmt_msg(
            "status-opened-charset",
            &[("name", &app.shell.script_name), ("encoding", norm_enc)],
            &format!("Opened '{}' ({norm_enc})", app.shell.script_name),
        );
        app.shell.status_message = msg;
        return Ok(true);
    }
    if matches!(ext, "ass" | "ssa") {
        return Err(AppError::Document(
            app.shell
                .catalog
                .get("err-invalid-ass-ssa")
                .unwrap_or("Not a valid ASS/SSA subtitle file.")
                .to_owned(),
        ));
    }
    if !is_text_subtitle_extension(ext) {
        return Err(AppError::Document(invalid_binary_subtitle_error(app)));
    }
    Ok(false)
}

fn open_with_charset_inspection(
    app: &mut EditorApp,
    path: &Path,
    bytes: Arc<Vec<u8>>,
    stamp: DiskStamp,
) -> Result<bool, AppError> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if is_unsupported_charset_container_ext(&ext) {
        return Err(AppError::Document(charset_container_unsupported_error(app)));
    }
    if try_open_bomless_wide_subtitle(app, path, &ext, &bytes, &stamp)? {
        return Ok(true);
    }
    if subtitle_formats::is_invalid_binary_subtitle(&bytes) {
        let err_msg = if matches!(ext.as_str(), "ass" | "ssa") {
            app.shell
                .catalog
                .get("err-invalid-ass-ssa")
                .unwrap_or("Not a valid ASS/SSA subtitle file.")
                .to_owned()
        } else {
            invalid_binary_subtitle_error(app)
        };
        return Err(AppError::Document(err_msg));
    }
    let inspection = inspect_charset(&bytes);
    let wide_bom_text = inspection.detected.has_bom
        && matches!(
            inspection.detected.name,
            "UTF-16LE" | "UTF-16BE" | "UTF-32LE" | "UTF-32BE"
        )
        && !inspection.detected.had_errors
        && !has_disallowed_control_chars(&inspection.decoded_text)
        && wide_text_matches_format(&ext, &inspection.decoded_text);
    if !wide_bom_text
        && matches!(ext.as_str(), "ass" | "ssa")
        && !bytes.iter().all(u8::is_ascii_whitespace)
    {
        let (latin1_text, _) = decode_with_encoding(&bytes, "windows-1252");
        if !looks_like_ass_or_ssa(&latin1_text) && !looks_like_ass_or_ssa(&inspection.decoded_text)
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
    if !is_text_subtitle_extension(&ext) && !inspection.is_certain {
        return Err(AppError::Document(invalid_binary_subtitle_error(app)));
    }
    if !inspection.is_certain && !wide_bom_text {
        show_charset_preview(app, path, bytes, stamp, inspection.detected.name);
        let msg = app.fmt_msg(
            "status-uncertain-encoding",
            &[("encoding", inspection.detected.name)],
            &format!(
                "Uncertain encoding ({}); please confirm encoding.",
                inspection.detected.name
            ),
        );
        app.shell.status_message = msg;
        return Ok(false);
    }
    let norm_enc = normalize_encoding_label(inspection.detected.name);
    load_with_stamp_meta(
        app,
        path,
        &inspection.decoded_text,
        stamp,
        norm_enc,
        inspection.detected.has_bom,
    )?;
    let msg = app.fmt_msg(
        "status-opened-charset",
        &[("name", &app.shell.script_name), ("encoding", norm_enc)],
        &format!("Opened '{}' ({norm_enc})", app.shell.script_name),
    );
    app.shell.status_message = msg;
    Ok(true)
}

/// Opens a subtitle file with charset detection:
/// - If detection is confident (BOM, UTF-8, wide UTF-16/UTF-32, clear Windows-1258, or clean
///   multi-byte Shift-JIS/GBK), opens directly, shows the chosen encoding in the status bar, and
///   returns `Ok(true)`.
/// - Otherwise opens the "Choose Encoding" dialog with a live preview and returns `Ok(false)`.
pub fn open_subtitle_with_charset_check(
    app: &mut EditorApp,
    path: &Path,
) -> Result<bool, AppError> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default();
    let (bytes, stamp) = if is_text_subtitle_extension(ext) {
        match DiskStamp::read(path) {
            Ok(pair) => pair,
            Err(err) => {
                if fs::metadata(path).is_ok_and(|m| m.is_dir()) {
                    return Err(AppError::Document(directory_as_subtitle_error(app)));
                }
                return Err(err.into());
            }
        }
    } else {
        read_bounded_subtitle_with_binary_guard(app, path)?
    };
    app.pending_encoding_stamp = None;
    // Fast zero-copy path for valid UTF-8 (with or without UTF-8 BOM): reject NUL-containing
    // BOM-less wide streams (`D-12`) and PDF magic so they never skip validation.
    if !bytes.starts_with(&[0xFF, 0xFE])
        && !bytes.starts_with(&[0xFE, 0xFF])
        && !bytes.starts_with(b"%PDF-1.")
        && !bytes.starts_with(b"%PDF-2.")
        && !bytes.contains(&0)
        && let Ok(text) = std::str::from_utf8(&bytes)
    {
        let has_utf8_bom = bytes.starts_with(&[0xEF, 0xBB, 0xBF]);
        load_with_stamp_meta(app, path, text, stamp, "UTF-8", has_utf8_bom)?;
        let msg = app.fmt_msg(
            "status-opened-charset",
            &[("name", &app.shell.script_name), ("encoding", "UTF-8")],
            &format!("Opened '{}' (UTF-8)", app.shell.script_name),
        );
        app.shell.status_message = msg;
        return Ok(true);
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
        DiskStamp::from_bytes(&fs::metadata(path)?, decoded_text.as_bytes()),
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

#[inline]
pub(crate) fn normalize_encoding_label(enc: &str) -> &str {
    if enc.eq_ignore_ascii_case("Unicode (UTF-8)") || enc.eq_ignore_ascii_case("utf8") {
        "UTF-8"
    } else {
        enc
    }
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
        "UTF-8",
        decoded_text.starts_with('\u{FEFF}'),
    )
}

#[allow(clippy::too_many_lines)]
fn load_with_stamp_meta(
    app: &mut EditorApp,
    path: &Path,
    decoded_text: &str,
    stamp: DiskStamp,
    encoding: &str,
    has_bom: bool,
) -> Result<(), AppError> {
    if let Some(ext) = path.extension().and_then(|e| e.to_str())
        && let Some(format) = SubtitleFormat::from_extension(ext)
        && format != SubtitleFormat::Ass
    {
        if format == SubtitleFormat::EbuStl {
            return Err(AppError::Document(charset_container_unsupported_error(app)));
        }
        if has_disallowed_control_chars(decoded_text) {
            return Err(AppError::Document(invalid_binary_subtitle_error(app)));
        }
        let (mut script, warnings) = match format {
            SubtitleFormat::Srt if decoded_text.trim().is_empty() => {
                (ScriptFile::new_default(), Vec::new())
            }
            SubtitleFormat::Srt => {
                let (parsed, warns) = subtitle_formats::srt::open_srt(decoded_text)
                    .map_err(|e| AppError::Document(e.to_string()))?;
                if parsed.events().count() == 0 {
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
                (parsed, warns)
            }
            _ => {
                let res = open_subtitle_text(
                    decoded_text,
                    format,
                    &subtitle_formats::OpenOptions::default(),
                )
                .map_err(|e| AppError::Document(e.to_string()))?;
                (res.script, res.warnings)
            }
        };
        script.has_bom = has_bom;
        crate::file_menu::apply_opened_subtitle_script(
            app, path, stamp, script, format, encoding, warnings,
        );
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
    let normalized_enc = normalize_encoding_label(encoding);
    let mut document = DocumentController::new(script);
    document.associate_open_file_with_metadata(
        path,
        stamp,
        normalized_enc,
        has_bom,
        parsed.warnings,
    );
    app.shell
        .editbox
        .rollback_color_dialog_on(&mut app.shell.doc);
    app.shell
        .editbox
        .rollback_font_dialog_on(&mut app.shell.doc);
    app.clear_second_subtitle_state();
    app.shell.install_doc(document);
    if warn_count > 0 {
        let count_s = warn_count.to_string();
        let path_s = path.display().to_string();
        let warn_msg = app.fmt_msg(
            "log-ass-parse-warnings",
            &[("count", &count_s), ("path", &path_s)],
            &format!("ASS parse warnings ({count_s}) loading {path_s}"),
        );
        app.push_log_line(format!("WARN  {warn_msg}"));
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
    restore_ui_state_links_on_open(app, event_count, path);
    Ok(())
}

/// Applies a saved project video view (`Video Position` frame, `Video Zoom Percent`) to the video that
/// is open now. `total_frames` bounds the frame; the caller has already checked that the view was
/// saved for this video (see `EditorApp::take_pending_project_video_view`).
pub(crate) fn apply_project_video_view(
    app: &mut EditorApp,
    pos: Option<u32>,
    zoom: Option<f64>,
    total_frames: u32,
) {
    if let Some(frame) = pos
        && let Some(pb) = app.shell.playback.as_mut()
    {
        pb.seek_frame(frame.min(total_frames.saturating_sub(1)));
        let ms = pb.current_time_ms();
        app.shell.set_video_marker_for_current_frame(ms);
        app.arm_keep_restored_video_pos(frame);
    }
    if let Some(pct) = zoom
        && pct.is_finite()
        && pct > 0.0
    {
        let raw_tenths = (pct * 1000.0).round();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let tenths = (raw_tenths as u16).clamp(
            video_geometry::MIN_ZOOM_TENTHS,
            video_geometry::MAX_ZOOM_TENTHS,
        );
        app.shell.video.zoom_mode = ui_video::ZoomMode::Fixed;
        app.shell.video.zoom_tenths = tenths;
    }
}

/// Delivers the pending project video view once the subtitle's linked-video hooks have run
/// (`finish_subtitle_open_hooks`): applies it now when the video it was saved for is already open,
/// and leaves it for that video's attach when the video is queued, being opened, or not open yet.
/// A view saved for a different video than the open one is dropped.
pub(crate) fn apply_pending_project_video_view(app: &mut EditorApp) {
    if app.transport.pending_project_video_pos.is_none()
        && app.transport.pending_project_video_zoom.is_none()
    {
        return;
    }
    if !app.shell.settings.general.save_ui_state_in_script {
        app.transport.pending_project_video_pos = None;
        app.transport.pending_project_video_zoom = None;
        app.transport.pending_project_video_target = None;
        return;
    }
    // No video declared by the file and one is already open (or opening): it is not that video's view.
    if app.transport.pending_project_video_target.is_none() && app.video_path.is_some() {
        app.transport.pending_project_video_pos = None;
        app.transport.pending_project_video_zoom = None;
        return;
    }
    // The "Open the linked video?" prompt is up: its Yes opens the target video, which takes the view.
    if app.pending_remembered_video.is_some() {
        return;
    }
    if app.shell.playback.is_none() {
        // Linked video still opening (its attach takes the view), or no video open yet.
        return;
    }
    let total = app.video.frame_count().max(app.shell.loaded_video_frames());
    let (pos, zoom) = app.take_pending_project_video_view();
    apply_project_video_view(app, pos, zoom, total);
}

/// Restores the saved UI state of a freshly opened subtitle `sub_path`: the active line now, and the
/// video view as pending for the video linked to `sub_path` (applied by `finish_subtitle_open_hooks`
/// or by that video's attach, never to another video).
pub(crate) fn restore_ui_state_links_on_open(
    app: &mut EditorApp,
    event_count: usize,
    sub_path: &Path,
) {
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
    if links.video_position.is_some() || links.video_zoom_percent.is_some() {
        app.transport.pending_project_video_pos = links.video_position;
        app.transport.pending_project_video_zoom = links.video_zoom_percent;
        app.transport.pending_project_video_target =
            app.linked_video_for_view_restore(sub_path, &links);
    }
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

fn handle_pending_encoding_open(app: &mut EditorApp, path: PathBuf, decoded_text: String) {
    let chosen_enc = if app.shell.choose_encoding.selected_encoding.is_empty() {
        "UTF-8".to_owned()
    } else {
        normalize_encoding_label(&app.shell.choose_encoding.selected_encoding).to_owned()
    };
    let has_bom = decoded_text.starts_with('\u{FEFF}')
        || has_utf_bom(&app.shell.choose_encoding.raw_bytes);
    let is_non_ass = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            !ext.eq_ignore_ascii_case("ass")
                && (SubtitleFormat::from_extension(ext).is_some()
                    || SubtitleFormat::is_matroska_extension(ext))
        });
    if is_non_ass && app.pending_encoding_stamp.is_none() {
        let enc = (!app.shell.choose_encoding.selected_encoding.is_empty())
            .then(|| app.shell.choose_encoding.selected_encoding.clone());
        if let Err(err) =
            crate::file_menu::open_subtitle_interactive(app, &path, enc.as_deref())
        {
            crate::file_menu::show_error_loading_modal(app, &err.to_string());
        }
        return;
    }
    let result = checked_preview_stamp(app, &path).and_then(|stamp| {
        if is_non_ass
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("sub"))
            && matches!(
                open_subtitle_text(
                    &decoded_text,
                    SubtitleFormat::MicroDvd,
                    &subtitle_formats::OpenOptions::default(),
                ),
                Err(SubtitleFormatError::MicroDvdFpsRequired)
            )
        {
            return crate::file_menu::open_subtitle_interactive(
                app,
                &path,
                Some(&chosen_enc),
            );
        }
        load_with_stamp_meta(app, &path, &decoded_text, stamp, &chosen_enc, has_bom)
    });
    if let Err(err) = result {
        crate::file_menu::show_error_loading_modal(app, &err.to_string());
    } else if app.shell.file_menu.modal.is_none() {
        if app.pending_post_open.is_none() {
            app.finish_subtitle_open_hooks(&path);
        }
        let shown_enc = normalize_encoding_label(&chosen_enc);
        let msg = app.fmt_msg(
            "status-opened-charset",
            &[("name", &app.shell.script_name), ("encoding", shown_enc)],
            &format!("Opened '{}' ({shown_enc})", app.shell.script_name),
        );
        app.shell.status_message = msg;
    }
}

/// Drains pending dialog confirmations from `app.shell` that require `EditorApp` state
/// (Paste-Over clipboard apply, Choose Encoding file load).
pub fn process_pending_extra_actions(app: &mut EditorApp) {
    if let Some(mask) = app.shell.pending_paste_over.take() {
        if let Err(err) = apply_paste_over(app, mask) {
            let err_s = err.to_string();
            let msg = app.fmt_msg(
                "err-paste-over-failed",
                &[("error", &err_s)],
                &format!("Paste Over failed: {err_s}"),
            );
            app.shell.status_message = msg;
        } else {
            let msg = app
                .shell
                .catalog
                .get("status-paste-over-done")
                .unwrap_or("Pasted selected fields over lines.")
                .to_owned();
            app.shell.status_message = msg;
        }
    }

    if app.shell.take_pending_style_import_browse() {
        let picked = app
            .file_dialogs
            .as_mut()
            .and_then(|d| d.pick_file(crate::media::PickKind::Subtitles));
        if let Some(path) = picked {
            app.shell.style_manager.import_panel.open = true;
            if let Err(err) = app
                .shell
                .style_manager
                .load_import_script_file_with_catalog(&path, Some(&app.shell.catalog))
            {
                app.shell.style_manager.import_panel.status = Some(err);
            }
        }
    }

    if let Some((path, decoded_text)) = app.shell.pending_encoding_open.take() {
        handle_pending_encoding_open(app, path, decoded_text);
    }
    if app.shell.dialogs.open != Some(ActiveDialog::ChooseEncoding) {
        // Release the preview after confirm, cancel or close. Only the active document
        // should retain a snapshot; large scripts should no longer be held at all.
        app.pending_encoding_stamp = None;
        if !app.shell.choose_encoding.raw_bytes.is_empty() {
            app.shell.choose_encoding.raw_bytes = Arc::default();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::tempdir;

    #[test]
    fn w23_sar_source_matrix_tags_override_size_and_preserve_unknowns() {
        for (tags, expected) in [
            (Some((1, 1)), YCbCrMatrix::Tv709),
            (Some((1, 2)), YCbCrMatrix::Pc709),
            (Some((5, 2)), YCbCrMatrix::Pc601),
            (Some((6, 1)), YCbCrMatrix::Tv601),
            (Some((4, 1)), YCbCrMatrix::TvFcc),
            (Some((7, 2)), YCbCrMatrix::Pc240m),
            (Some((9, 1)), YCbCrMatrix::None),
            (Some((0, 2)), YCbCrMatrix::None),
            (Some((2, 2)), YCbCrMatrix::None),
            (Some((2, 0)), YCbCrMatrix::None),
            (Some((1, 0)), YCbCrMatrix::None),
            (Some((5, 3)), YCbCrMatrix::None),
            (None, YCbCrMatrix::None),
        ] {
            assert_eq!(source_matrix(tags), expected);
        }
    }

    #[test]
    fn w23_encoding_bomless_wide_open_uses_validated_subtitle_text() {
        let dir = tempdir().expect("tempdir");
        for (ext, source) in [
            (
                "ass",
                "[Script Info]\nScriptType: v4.00+\n[Events]\nDialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,QA source text 01\n",
            ),
            (
                "srt",
                "1\n00:00:01,000 --> 00:00:03,000\nQA source text 01\n",
            ),
        ] {
            for label in ["UTF-32LE", "UTF-32BE", "UTF-16LE", "UTF-16BE"] {
                let path = dir.path().join(format!("{label}.{ext}"));
                let bytes =
                    subtitle_formats::encode_text_strict(source, label, false).expect("encode");
                fs::write(&path, bytes).expect("write");
                let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
                app.autosave_cfg.autosave_dir = dir.path().join("autosave");
                app.autosave_cfg.backup_dir = dir.path().join("backup");
                assert!(
                    matches!(open_subtitle_with_charset_check(&mut app, &path), Ok(true)),
                    "{label}/{ext}: expected direct open"
                );
                assert_eq!(app.shell.doc.encoding(), label);
                assert_eq!(
                    app.shell.doc.script().events().next().expect("cue").text(),
                    "QA source text 01"
                );
            }
        }
    }

    #[test]
    fn w23_encoding_bomless_wide_open_still_rejects_fake_binary_ass() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("payload.ass");
        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        app.autosave_cfg.autosave_dir = dir.path().join("autosave");
        app.autosave_cfg.backup_dir = dir.path().join("backup");
        let before = app.shell.doc.instance_id();
        let mut padded = subtitle_formats::encode_text_strict(
            &format!("[Script Info]\nTitle: {}\n", "A".repeat(1100)),
            "UTF-32LE",
            false,
        )
        .expect("encode");
        padded.extend_from_slice(&[0, 0, 0, 0]);
        for bytes in [
            padded,
            b"[Script Info]\n\0\0\x07\0".to_vec(),
            b"\0\0\xfa\0\0\0\xf0\0".to_vec(),
        ] {
            fs::write(&path, bytes).expect("write fake binary");
            assert!(open_subtitle_with_charset_check(&mut app, &path).is_err());
            assert_eq!(app.shell.doc.instance_id(), before);
        }
        fs::write(&path, b"[Script Info]\nTitle: Caf\xe9\n").expect("write CP1252");
        let _opened = open_subtitle_with_charset_check(&mut app, &path).expect("CP1252");
        assert!(!app.shell.doc.encoding().starts_with("UTF-32"));
        assert!(
            !app.shell
                .choose_encoding
                .detected_name
                .starts_with("UTF-32")
        );
    }

    struct StyledMockFontProvider;
    impl crate::media::FontProvider for StyledMockFontProvider {
        fn has_font(&self, family: &str) -> bool {
            family.eq_ignore_ascii_case("Arial")
        }
        fn has_font_styled(&self, family: &str, weight: u16, italic: bool) -> bool {
            family.eq_ignore_ascii_case("Arial") && weight >= 700 && italic
        }
        fn available_fonts(&self) -> Vec<String> {
            vec!["Arial".to_owned()]
        }
    }

    struct FixedSubDialogProvider(Option<PathBuf>);
    impl crate::media::FileDialogs for FixedSubDialogProvider {
        fn pick_file(&mut self, _kind: crate::media::PickKind) -> Option<PathBuf> {
            self.0.take()
        }
        fn pick_save(&mut self, _suggested_name: &str) -> Option<PathBuf> {
            None
        }
    }

    fn open_manual_charset(app: &mut EditorApp, path: &Path) {
        app.file_dialogs = Some(Box::new(FixedSubDialogProvider(Some(path.to_path_buf()))));
        crate::file_menu::run_file_menu_host_command(
            app,
            "subtitle/open/charset",
            &egui::Context::default(),
        )
        .expect("open charset dialog");
        assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::ChooseEncoding));
    }

    #[test]
    fn w23_encoding_manual_utf32_host_confirm_opens_the_previewed_ass() {
        let dir = tempdir().expect("tempdir");
        let source = "[Script Info]\nScriptType: v4.00+\n[Events]\n\
                      Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Vi\u{1ec7}t \u{1f642}\n";
        for label in ["UTF-32LE", "UTF-32BE"] {
            for bom in [false, true] {
                let path = dir.path().join(format!("explicit-{label}-{bom}.ass"));
                let bytes =
                    subtitle_formats::encode_text_strict(source, label, bom).expect("encode");
                fs::write(&path, bytes).expect("write");
                let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
                app.autosave_cfg.autosave_dir = dir.path().join("autosave");
                app.autosave_cfg.backup_dir = dir.path().join("backup");
                open_manual_charset(&mut app, &path);
                label.clone_into(&mut app.shell.choose_encoding.selected_encoding);
                app.shell.choose_encoding.refresh_preview();
                assert!(!app.shell.choose_encoding.preview_had_errors);
                assert_eq!(app.shell.choose_encoding.preview_lines[0], "[Script Info]");
                let (
                    ui_dialogs_extra::ChooseEncodingAction::Confirm {
                        path, decoded_text, ..
                    },
                    false,
                ) = app.shell.choose_encoding.confirm_checked()
                else {
                    panic!("manual {label}, BOM={bom}: cannot confirm");
                };
                app.shell.pending_encoding_open = Some((path.clone(), decoded_text));
                app.shell.dialogs.open = None;
                process_pending_extra_actions(&mut app);
                assert_eq!(app.current_path.as_deref(), Some(path.as_path()));
                assert_eq!(app.shell.doc.encoding(), label);
                let cue = app.shell.doc.script().events().next().expect("decoded cue");
                assert_eq!(cue.text(), "Vi\u{1ec7}t \u{1f642}");
                assert_eq!(cue.start(), ass_core::AssTime::from_cs(100));
                assert_eq!(cue.end(), ass_core::AssTime::from_cs(300));
            }
        }
    }

    fn confirm_utf8(app: &mut EditorApp) {
        "UTF-8".clone_into(&mut app.shell.choose_encoding.selected_encoding);
        let ui_dialogs_extra::ChooseEncodingAction::Confirm {
            path, decoded_text, ..
        } = app.shell.choose_encoding.confirm()
        else {
            panic!("expected encoding confirmation");
        };
        app.shell.pending_encoding_open = Some((path, decoded_text));
        app.shell.dialogs.open = None;
        process_pending_extra_actions(app);
    }

    #[test]
    fn w19_manual_charset_rejects_external_replacement_during_preview() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("preview.ass");
        let original = "[Script Info]\nTitle: A\nScriptType: v4.00+\n";
        let replacement = "[Script Info]\nTitle: B saved elsewhere\nScriptType: v4.00+\n";
        fs::write(&path, original).expect("write A");
        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        app.autosave_cfg.autosave_dir = dir.path().join("autosave");
        app.autosave_cfg.backup_dir = dir.path().join("backup");
        let previous_doc = app.shell.doc.instance_id();
        open_manual_charset(&mut app, &path);
        autosave::write_atomic(&path, replacement.as_bytes()).expect("replace with B");
        confirm_utf8(&mut app);
        assert!(matches!(
            app.shell.file_menu.modal,
            Some(ui_shell::file_menu_state::FileModal::ErrorLoading { .. })
        ));
        assert_eq!(app.shell.doc.instance_id(), previous_doc);
        assert!(app.current_path.is_none());
        assert!(app.pending_encoding_stamp.is_none());
        assert_eq!(fs::read(&path).expect("read B"), replacement.as_bytes());

        // Reopening after the conflict must use B, then guard against later external saves.
        app.shell.file_menu.modal = None;
        open_manual_charset(&mut app, &path);
        confirm_utf8(&mut app);
        assert_eq!(app.current_path.as_deref(), Some(path.as_path()));
        assert!(app.shell.choose_encoding.raw_bytes.is_empty());
        assert!(!app.shell.doc.needs_reload_from_disk());
        fs::write(&path, original).expect("external save after confirmation");
        assert!(app.save().is_err());
        assert_eq!(fs::read(&path).expect("read latest"), original.as_bytes());
    }

    #[test]
    fn w19_manual_charset_rejects_same_size_and_mtime_with_changed_tail() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("synced.ass");
        let original = format!("[Script Info]\n;{}\nTitle: A\n", "x".repeat(10_000));
        let replacement = original.replace("Title: A", "Title: B");
        fs::write(&path, original).expect("write A");
        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        open_manual_charset(&mut app, &path);
        let stamp = &app.pending_encoding_stamp.as_ref().expect("preview").1;
        fs::write(&path, &replacement).expect("sync B");
        fs::File::options()
            .write(true)
            .open(&path)
            .expect("open B")
            .set_modified(stamp.modified.expect("mtime"))
            .expect("preserve mtime");
        let meta = fs::metadata(&path).expect("B");
        assert!(stamp.matches_metadata(&meta));
        assert_ne!(stamp, &DiskStamp::from_bytes(&meta, replacement.as_bytes()));

        confirm_utf8(&mut app);
        assert!(matches!(
            app.shell.file_menu.modal,
            Some(ui_shell::file_menu_state::FileModal::ErrorLoading { .. })
        ));
        assert!(app.current_path.is_none());
        assert_eq!(fs::read(&path).expect("read B"), replacement.as_bytes());
    }

    #[test]
    fn w19_manual_charset_cancel_discards_preview_stamp() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("cancel.ass");
        fs::write(&path, "[Script Info]\nTitle: Cancel\n").expect("write sample");
        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        open_manual_charset(&mut app, &path);
        process_pending_extra_actions(&mut app);
        assert!(app.pending_encoding_stamp.is_some());
        assert!(!app.shell.choose_encoding.raw_bytes.is_empty());
        app.shell.dialogs.open = None;
        process_pending_extra_actions(&mut app);
        assert!(app.pending_encoding_stamp.is_none());
        assert!(app.shell.choose_encoding.raw_bytes.is_empty());
        assert!(app.current_path.is_none());
    }

    #[test]
    fn h10b_04_h03_02_v01_new_02_and_v02_new_02_extra_bridge_regressions() {
        let provider = StyledMockFontProvider;
        let bridge = FontProviderBridge(&provider);
        assert!(bridge.has_font("Arial"));
        assert!(!bridge.has_font_styled("Arial", 400, false));
        assert!(bridge.has_font_styled("Arial", 700, true));

        assert_eq!(normalize_encoding_label("Unicode (UTF-8)"), "UTF-8");
        assert_eq!(normalize_encoding_label("Shift_JIS"), "Shift_JIS");

        let dir = tempdir().expect("tempdir");
        let ass_path = dir.path().join("main.ass");
        let srt_path = dir.path().join("other.srt");
        std::fs::write(&ass_path, "[Script Info]\nScriptType: v4.00+\n").expect("write ass");
        std::fs::write(&srt_path, "1\n00:00:01,000 --> 00:00:02,000\nHi\n").expect("write srt");

        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        assert!(
            open_subtitle_with_charset_check(&mut app, &ass_path).expect("open ass"),
            "clean utf-8 opens immediately"
        );
        assert_eq!(app.shell.doc.encoding(), "UTF-8");

        // Attach a stale second sub, pending_post_open, and open color dialog before loading .srt.
        app.open_second_subtitle_script(
            ScriptFile::new_default(),
            None,
            second_sub::SecondSubFormat::Ass,
        );
        app.pending_post_open = Some(crate::PendingPostOpen {
            path: ass_path.clone(),
            needs_line_class: true,
            frame_rendered: false,
        });
        assert!(app.second_sub.is_some());
        assert!(open_subtitle_with_charset_check(&mut app, &srt_path).expect("open srt"));
        assert!(app.second_sub.is_none());
        assert!(app.pending_post_open.is_none());

        // V02-NEW-02: take_pending_style_import_browse loads style panel via host FileDialogProvider.
        let import_src = dir.path().join("styles.ass");
        std::fs::write(
            &import_src,
            "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: ExtraStyle,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n",
        )
        .expect("write styles");
        app.file_dialogs = Some(Box::new(FixedSubDialogProvider(Some(import_src))));
        app.shell.style_manager.pending_import_browse = true;
        process_pending_extra_actions(&mut app);
        assert!(app.shell.style_manager.import_panel.open);
        assert_eq!(app.shell.style_manager.import_panel.loaded_styles.len(), 1);
        assert_eq!(
            app.shell.style_manager.import_panel.loaded_styles[0].name(),
            "ExtraStyle"
        );

        // Opus #11: Open Subtitles with Charset converts `.ssa` (align 7 -> \an9, AlphaLevel) and keeps current_path == None.
        let ssa_path = dir.path().join("legacy.ssa");
        let ssa_content = "[Script Info]\nScriptType: v4.00\n\n[V4 Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, TertiaryColour, BackColour, Bold, Italic, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, AlphaLevel, Encoding\nStyle: Default,Arial,20,16777215,65535,0,0,0,0,1,2,2,7,10,10,10,0,1\n\n[Events]\nFormat: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: Marked=0,0:00:01.00,0:00:03.00,Default,,0000,0000,0000,,TopRightSSA\n";
        std::fs::write(&ssa_path, ssa_content).expect("write ssa");
        app.shell.choose_encoding.selected_encoding = "UTF-8".to_owned();
        app.shell.pending_encoding_open = Some((ssa_path, ssa_content.to_owned()));
        process_pending_extra_actions(&mut app);
        assert_eq!(
            app.current_path, None,
            "Opus #11: opening .ssa with charset must clear current_path so Ctrl+S prompts Save As .ass"
        );
        assert_eq!(app.shell.script_name, "legacy.ass");
        let st = app
            .shell
            .doc
            .script()
            .styles()
            .next()
            .expect("converted ASS style");
        assert_eq!(st.alignment(), 9);
    }
}
