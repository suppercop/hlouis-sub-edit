//! Extra Aegisub 3.5.1 tool dialogs (`egui 0.37`) for Patch 68b:
//! - Attachments Manager (embedded `[Fonts]` and `[Graphics]`: attach, extract, delete)
//! - Fonts Collector (availability check, copy to folder/script folder/zip, attach)
//! - Export Subtitles (filter pipeline, encodings, multi-format)
//! - Charset Detection + Choose Encoding dialog
//! - Paste-Over dialog (`edit_ops::PasteOverMask`)
//! - Sort Lines dialog (`edit_ops::SortKey`)

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

pub mod attachments;
pub mod dummy_video;
pub mod encoding;
pub mod export;
pub mod fonts_check;
pub(crate) mod hud;
pub mod paste_over;
pub mod sort;
pub mod split_cursor;
pub mod video_details;
pub mod ycbcr_mismatch;

/// Host-supplied native file dialog hook (implemented by `app-native` with owner `HWND` parenting
/// so file pickers stay modal to the main window and support multi-file selection).
pub trait NativeFileDialogHook: Send + Sync {
    /// Opens an OS file-open dialog supporting multiple file selection.
    fn pick_files(&self, title: &str, filters: &[(&str, &[&str])]) -> Vec<PathBuf>;

    /// Opens an OS file-save dialog optionally seeded with `suggested_name`.
    fn save_file(
        &self,
        title: &str,
        suggested_name: Option<&str>,
        filters: &[(&str, &[&str])],
    ) -> Option<PathBuf>;

    /// Chooses a Windows Export path without granting overwrite permission.
    ///
    /// # Errors
    /// Returns an error if the host cannot present a path-only picker.
    #[cfg(windows)]
    fn pick_export_destination(
        &self,
        _title: &str,
        _suggested_name: Option<&str>,
        _filters: &[(&str, &[&str])],
    ) -> Result<Option<PathBuf>, String> {
        Err("The host does not support the path-only Export picker.".to_owned())
    }
}

static NATIVE_FILE_DIALOG_HOOK: RwLock<Option<Arc<dyn NativeFileDialogHook>>> = RwLock::new(None);

thread_local! {
    static THREAD_NATIVE_FILE_DIALOG_HOOK: RefCell<Option<Arc<dyn NativeFileDialogHook>>> =
        const { RefCell::new(None) };
}

/// Registers (or clears with `None`) the process-wide owner-parented native file dialog hook.
pub fn set_native_file_dialog_hook(hook: Option<Arc<dyn NativeFileDialogHook>>) {
    if let Ok(mut guard) = NATIVE_FILE_DIALOG_HOOK.write() {
        *guard = hook;
    }
}

/// Returns the active thread-local override (if scoped) or global [`NativeFileDialogHook`].
#[must_use]
pub fn native_file_dialog_hook() -> Option<Arc<dyn NativeFileDialogHook>> {
    if let Some(local) = THREAD_NATIVE_FILE_DIALOG_HOOK.with(|c| c.borrow().clone()) {
        return Some(local);
    }
    NATIVE_FILE_DIALOG_HOOK
        .read()
        .ok()
        .and_then(|guard| guard.clone())
}

/// Runs `f` with a thread-local [`NativeFileDialogHook`] override restored cleanly on exit.
pub fn with_thread_native_file_dialog_hook<R>(
    hook: Arc<dyn NativeFileDialogHook>,
    f: impl FnOnce() -> R,
) -> R {
    let prev = THREAD_NATIVE_FILE_DIALOG_HOOK.with(|c| c.replace(Some(hook)));
    let res = f();
    let _ = THREAD_NATIVE_FILE_DIALOG_HOOK.with(|c| c.replace(prev));
    res
}

pub use attachments::{
    AttachmentConflictChoice, AttachmentEntry, AttachmentKind, AttachmentsAction,
    AttachmentsDialogState, FONT_EXTENSIONS, GRAPHIC_EXTENSIONS, ass_uudecode, ass_uuencode,
    attach_bytes, build_attach_command, build_attach_many_command, build_delete_attachment_command,
    build_delete_attachment_occurrence_command, build_reviewed_attachment_command,
    conflicting_attachment_names, delete_attachment, delete_attachment_occurrence,
    extract_attachment_bytes, extract_attachment_bytes_occurrence, list_attachments,
    show_attachments_manager,
};
pub use dummy_video::{
    DummyVideoAction, DummyVideoConfig, DummyVideoDialogState, show_dummy_video_dialog,
};
pub use encoding::{
    CharsetInspection, ChooseEncodingAction, ChooseEncodingState, ENCODING_CHOICES, decode_viscii,
    decode_with_encoding, inspect_charset, show_choose_encoding,
};
pub use export::{
    CleanScriptInfoConfig, EXPORT_ENCODINGS, ExportAutomationFilterEntry, ExportDialogAction,
    ExportDialogState, ExportFilterItem, ExportFilterKind, ExportFilterRunners, ExportFormat,
    ExportOptions, ExportSummary, FramerateTransformConfig, FramerateTransformMode,
    apply_export_filters, apply_export_filters_with_runners, build_exported_script,
    build_exported_script_with_timecodes, clean_tags_in_place, clean_tags_text,
    complete_export_to_path, encode_ass_for_save, encode_export_text, export_script_to_path,
    export_script_to_path_with_timecodes, export_script_to_string,
    export_script_to_string_with_timecodes, fix_styles_in_place, localized_export_file_filters,
    pick_export_path, show_export_dialog, show_export_dialog_with_runners, try_encode_export_text,
    try_export_script_to_string_with_timecodes,
};
pub use fonts_check::{
    FontAvailability, FontsCheckAction, FontsCheckState, FontsCollectorMode, FontsLogLine,
    show_fonts_check,
};
pub use paste_over::{PasteOverAction, PasteOverState, show_paste_over};
pub use sort::{SortDialogAction, SortDialogState, show_sort_dialog};
pub use split_cursor::resolve_split_byte_offset;
pub use video_details::{VideoDetailsInfo, show_video_details};
pub use ycbcr_mismatch::{
    MismatchPromptAction, YCbCrMismatchAction, YCbCrMismatchInfo, build_set_ycbcr_command,
    detect_ycbcr_mismatch, show_mismatch_prompt, show_ycbcr_mismatch,
};

/// Writes `bytes` to `dest` via a sibling temp file, durability sync, and atomic rename with
/// transient Windows lock retry (`ERROR_ACCESS_DENIED` / `ERROR_SHARING_VIOLATION` /
/// `ERROR_LOCK_VIOLATION`) and `ReplaceFileW` fallback (`H02-08`).
pub(crate) fn write_bytes_atomic(dest: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    autosave::write_atomic_with_durability(dest, bytes, true)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::ScriptFile;
    use egui::Vec2;
    use egui_kittest::Harness;
    use i18n_catalog::{Catalog, Locale};
    use std::path::PathBuf;
    use theme::{BaseTheme, ThemeSpec};
    use ui_theme::{FontConfig, ThemeController};

    struct TestFontProvider;
    impl FontAvailability for TestFontProvider {
        fn has_font(&self, family: &str) -> bool {
            family.eq_ignore_ascii_case("Arial")
        }
    }

    fn sample_script() -> ScriptFile {
        ass_core::parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n\
             [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
             Style: Fancy,MissingFontPro,42,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,-1,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1\n\n\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Hello Tiếng Việt\n\
             Dialogue: 0,0:00:04.00,0:00:06.00,Fancy,,0,0,0,,Sign text\n",
        )
        .value
    }

    #[test]
    fn attachments_uuencode_attach_extract_delete_roundtrip() {
        for len in [0usize, 1, 2, 3, 4, 61, 128, 255] {
            let payload: Vec<u8> = (0..len)
                .map(|i| u8::try_from((i * 37) % 256).expect("byte"))
                .collect();
            let lines = ass_uuencode(&payload);
            let decoded = ass_uudecode(&lines).expect("uudecode");
            assert_eq!(decoded, payload);
        }

        // Regression: truncated 1-char trailing group must return an error.
        assert!(ass_uudecode(&["!".to_owned()]).is_err());

        // Regression: mixed-case `Fontname:` headers must be parsed and extracted.
        let mixed_script = ass_core::parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n[Fonts]\nFontname: MixedCase.ttf\n!!!!\n",
        )
        .value;
        let mixed_entries = list_attachments(&mixed_script);
        assert_eq!(mixed_entries.len(), 1);
        assert_eq!(mixed_entries[0].filename, "MixedCase.ttf");
        assert_eq!(
            extract_attachment_bytes(&mixed_script, AttachmentKind::Font, "MixedCase.ttf")
                .expect("extract mixed"),
            vec![0, 0, 0]
        );

        let mut script = sample_script();
        let font_bytes = b"OTTO\x00\x01font-data-payload-1234567890";
        let gfx_bytes = b"\x89PNG\r\n\x1a\ngraphic-bytes";
        attach_bytes(
            &mut script,
            AttachmentKind::Font,
            "MyFont_0.ttf",
            font_bytes,
        );
        attach_bytes(&mut script, AttachmentKind::Graphic, "logo.png", gfx_bytes);

        let entries = list_attachments(&script);
        assert_eq!(entries.len(), 2);
        assert_eq!(
            extract_attachment_bytes(&script, AttachmentKind::Font, "MyFont_0.ttf")
                .expect("extract font"),
            font_bytes
        );
        assert_eq!(
            extract_attachment_bytes(&script, AttachmentKind::Graphic, "logo.png")
                .expect("extract graphic"),
            gfx_bytes
        );

        assert!(delete_attachment(
            &mut script,
            AttachmentKind::Font,
            "MyFont_0.ttf"
        ));
        assert_eq!(list_attachments(&script).len(), 1);
        assert!(delete_attachment(
            &mut script,
            AttachmentKind::Graphic,
            "logo.png"
        ));
        assert_eq!(list_attachments(&script).len(), 0);

        // Regression (F-15): re-attaching the same filename replaces instead of creating duplicates.
        attach_bytes(
            &mut script,
            AttachmentKind::Font,
            "Dup.ttf",
            b"first-payload",
        );
        attach_bytes(
            &mut script,
            AttachmentKind::Font,
            "Dup.ttf",
            b"second-payload",
        );
        let dup_entries = list_attachments(&script);
        assert_eq!(dup_entries.len(), 1);
        assert_eq!(
            extract_attachment_bytes(&script, AttachmentKind::Font, "Dup.ttf")
                .expect("extract deduped"),
            b"second-payload"
        );
        assert_eq!(
            crate::attachments::sanitize_attachment_filename(r"..\..\evil\sub:name?.ttf"),
            "sub_name_.ttf"
        );
    }

    #[test]
    fn charset_inspection_detects_utf8_certain_and_non_utf8_unsure() {
        let utf8 = inspect_charset(
            "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Tiếng Việt".as_bytes(),
        );
        assert!(utf8.is_certain);
        assert_eq!(utf8.detected.name, "UTF-8");

        // Clean multi-byte Shift-JIS -> confident auto-open without prompting
        let sjis_bytes: &[u8] = &[0x82, 0xB1, 0x82, 0xF1, 0x82, 0xC9, 0x82, 0xBF, 0x82, 0xCD];
        let sjis = inspect_charset(sjis_bytes);
        assert!(sjis.is_certain);
        assert_eq!(sjis.detected.name, "Shift_JIS");

        // Single-byte ambiguous Latin without BOM -> unsure -> prompt user
        let latin = inspect_charset(b"Caf\xe9");
        assert!(!latin.is_certain);

        // VISCII decoding (RFC 1456): 0xF0 = 'đ', 0xAA = 'ế', 0xB5 = 'ộ', 0xBE = 'ớ', 0xFF = 'Ữ'
        let (viscii_text, viscii_err) =
            decode_with_encoding(&[0xF0, 0xAA, 0xB5, 0xBE, 0xFF], "VISCII");
        assert!(!viscii_err);
        assert_eq!(viscii_text, "đếộớỮ");

        // Regression: preview of >4096-byte multi-byte UTF-8 file must not split a character.
        let mut big_utf8 = String::new();
        for _ in 0..300 {
            big_utf8.push_str("Dialogue: Tiếng Việt rất đẹp\n");
        }
        assert!(big_utf8.len() > 4096);
        let st_big = ChooseEncodingState::from_bytes(
            PathBuf::from("big.ass"),
            big_utf8.into_bytes(),
            "UTF-8",
        );
        assert!(!st_big.preview_had_errors);

        let mut st = ChooseEncodingState::from_bytes(
            PathBuf::from("episode.ass"),
            sjis_bytes.to_vec(),
            sjis.detected.name,
        );
        "Shift_JIS".clone_into(&mut st.selected_encoding);
        st.refresh_preview();
        assert_eq!(
            st.preview_lines.first().map(String::as_str),
            Some("こんにちは")
        );
    }

    #[test]
    fn fonts_check_reports_missing_fonts_only() {
        let script = sample_script();
        let mut st = FontsCheckState::default();
        st.run_check(&script, &TestFontProvider);
        let rep = st.report.as_ref().expect("report");
        assert_eq!(rep.used_fonts.len(), 2);
        assert_eq!(rep.missing_fonts.len(), 1);
        assert_eq!(rep.missing_fonts[0].spec.family, "MissingFontPro");
        assert_eq!(rep.missing_glyphs.len(), 0);
    }

    #[test]
    fn kittest_all_68b_dialogs_render_100_and_200_dpi_in_all_themes() {
        let mut script = sample_script();
        attach_bytes(&mut script, AttachmentKind::Font, "Sample.ttf", b"fontdata");
        let catalog = Catalog::for_locale(Locale::En);
        let configs: &[(Vec2, f32)] = &[
            (Vec2::new(560.0, 420.0), 1.0),
            (Vec2::new(560.0, 420.0), 2.0),
        ];
        let themes = [
            ThemeSpec::Light,
            ThemeSpec::Dark,
            ThemeSpec::AquaSplash,
            ThemeSpec::EyeComfort {
                base: BaseTheme::Dark,
                strength: 65,
            },
        ];

        for &(size, ppp) in configs {
            for spec in themes {
                let script_c = script.clone();
                let cat_c = catalog.clone();
                let mut att = AttachmentsDialogState {
                    headless_no_rfd: true,
                    ..AttachmentsDialogState::default()
                };
                let mut fchk = FontsCheckState::default();
                let mut enc = ChooseEncodingState::from_bytes(
                    PathBuf::from("legacy.ass"),
                    b"Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Test\n".to_vec(),
                    "windows-1252",
                );
                let mut po = PasteOverState::default();
                let mut srt = SortDialogState::default();
                let theme_ctrl = ThemeController::new(spec, FontConfig::default());
                let mut installed = false;

                let mut harness = Harness::builder()
                    .with_size(size)
                    .with_pixels_per_point(ppp)
                    .with_accessibility_check(false)
                    .build_ui(move |ui| {
                        if !installed {
                            theme_ctrl.install_fonts(ui.ctx());
                            theme_ctrl.apply_style(ui.ctx());
                            installed = true;
                        }
                        let _ = show_attachments_manager(ui, &mut att, &script_c, &cat_c);
                        let _ = show_fonts_check(
                            ui,
                            &mut fchk,
                            &script_c,
                            Some(&TestFontProvider),
                            &cat_c,
                        );
                        let _ = show_choose_encoding(ui, &mut enc, &cat_c);
                        let _ = show_paste_over(ui, &mut po, 3, 2, &cat_c);
                        let _ = show_sort_dialog(ui, &mut srt, 2, &cat_c);
                    });
                harness.run();
            }
        }
    }

    #[test]
    fn video_details_ycbcr_mismatch_and_export_filters_work() {
        let info = VideoDetailsInfo::default();
        assert_eq!(info.aspect_ratio_label(), "16:9 (1.778)");
        assert_eq!(info.duration_label(), "00:16:41.000");

        let mut script = ass_core::parse_ass(
            "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\nYCbCr Matrix: TV.601\nCustomHeader: dropme\n\n[Aegisub Project Garbage]\nLast Style Storage: Default\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\nStyle: Unused,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:10.00,0:00:20.00,Default,,0,0,0,,{\\fad(200,400)}Hello\nComment: 0,0:00:20.00,0:00:25.00,Default,,0,0,0,,Note\n",
        )
        .value;

        let mismatch = detect_ycbcr_mismatch(&script, script_props::YCbCrMatrix::Tv709, 1920, 1080)
            .expect("mismatch");
        assert_eq!(mismatch.script_matrix, script_props::YCbCrMatrix::Tv601);
        let cmd = build_set_ycbcr_command(&script, script_props::YCbCrMatrix::Tv709);
        cmd.apply(&mut script).expect("apply ycbcr");
        assert!(
            detect_ycbcr_mismatch(&script, script_props::YCbCrMatrix::Tv709, 1920, 1080).is_none()
        );
        let cmd_none = build_set_ycbcr_command(&script, script_props::YCbCrMatrix::None);
        cmd_none.apply(&mut script).expect("apply ycbcr none");
        assert!(
            detect_ycbcr_mismatch(&script, script_props::YCbCrMatrix::Tv709, 1920, 1080).is_none()
        );

        let opts = ExportOptions {
            format: ExportFormat::Ass,
            framerate: FramerateTransformConfig {
                enabled: true,
                mode: FramerateTransformMode::CfrToCfr,
                input_fps: 25.0,
                output_fps: 50.0,
                reverse: false,
            },
            clean_info: CleanScriptInfoConfig {
                enabled: true,
                strip_project_garbage: true,
                strip_unused_styles: true,
                strip_comments: true,
                strip_extra_info_keys: true,
            },
        };
        let (exported, summary) = build_exported_script(&script, &opts);
        assert!(summary.stripped_garbage);
        assert_eq!(summary.removed_unused_styles, 1);
        assert_eq!(summary.removed_comments, 1);
        assert_eq!(summary.output_events, 1);
        assert_eq!(summary.output_styles, 1);
        let ev = exported.events().next().expect("ev");
        assert_eq!(ev.start().as_cs(), 2000);
        assert_eq!(ev.end().as_cs(), 4000);
        assert_eq!(ev.text(), r"{\fad(400,800)}Hello");
        assert!(
            exported
                .script_info()
                .expect("info")
                .get("CustomHeader")
                .is_none()
        );
    }

    #[test]
    fn kittest_68c_dialogs_render_100_and_200_dpi_in_all_themes() {
        let script = sample_script();
        let catalog = Catalog::for_locale(Locale::En);
        let info = VideoDetailsInfo::default();
        let mismatch = YCbCrMismatchInfo::default();
        for &(size, ppp) in &[
            (Vec2::new(540.0, 420.0), 1.0),
            (Vec2::new(540.0, 420.0), 2.0),
        ] {
            for spec in [
                ThemeSpec::Light,
                ThemeSpec::Dark,
                ThemeSpec::AquaSplash,
                ThemeSpec::EyeComfort {
                    base: BaseTheme::Dark,
                    strength: 65,
                },
            ] {
                let script_c = script.clone();
                let cat_c = catalog.clone();
                let info_c = info.clone();
                let mis_c = mismatch.clone();
                let mut exp = ExportDialogState {
                    headless_no_rfd: true,
                    ..ExportDialogState::default()
                };
                let theme_ctrl = ThemeController::new(spec, FontConfig::default());
                let mut installed = false;
                let mut harness = Harness::builder()
                    .with_size(size)
                    .with_pixels_per_point(ppp)
                    .with_accessibility_check(false)
                    .build_ui(move |ui| {
                        if !installed {
                            theme_ctrl.install_fonts(ui.ctx());
                            theme_ctrl.apply_style(ui.ctx());
                            installed = true;
                        }
                        let _ = show_video_details(ui, &info_c, &cat_c);
                        let _ = show_ycbcr_mismatch(ui, &mis_c, &cat_c);
                        let _ = show_export_dialog(ui, &mut exp, &script_c, None, &cat_c);
                    });
                harness.run();
            }
        }
    }

    #[test]
    fn split_cursor_handles_vietnamese_diacritics_tag_blocks_and_no_cursor_word_boundary() {
        let vi = "Tiếng Việt";
        let pos_vi = resolve_split_byte_offset(vi, Some(3));
        assert!(vi.is_char_boundary(pos_vi));
        assert_eq!(&vi[..pos_vi], "Tiế");
        assert_eq!(&vi[pos_vi..], "ng Việt");

        let tagged = r"{\b1\i1}Xin chào bạn";
        let after_tag_chars = r"{\b1\i1}".chars().count();
        let pos_after = resolve_split_byte_offset(tagged, Some(after_tag_chars));
        assert_eq!(&tagged[..pos_after], r"{\b1\i1}");
        assert_eq!(&tagged[pos_after..], "Xin chào bạn");

        let pos_inside = resolve_split_byte_offset(tagged, Some(3));
        assert_eq!(&tagged[..pos_inside], r"{\b1\i1}");

        let grid_line = r"{\an8\pos(960,80)}Một hai ba bốn năm";
        let pos_none = resolve_split_byte_offset(grid_line, None);
        assert!(grid_line.is_char_boundary(pos_none));
        assert!(pos_none >= r"{\an8\pos(960,80)}".len());
        assert!(grid_line[pos_none..].starts_with(' '));

        let long_tag =
            r"{\an8\pos(960,80)\fad(200,200)\c&H00FFFFFF&\3c&H000000&}one two three four";
        let pos_long = resolve_split_byte_offset(long_tag, None);
        assert_eq!(&long_tag[pos_long..], " three four");
    }

    #[test]
    fn clean_script_info_defaults_keep_unused_styles_and_comments_and_vfr_export_works() {
        let script = ass_core::parse_ass(
            "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\nExtraKey: bye\n\n[Aegisub Project Garbage]\nLast Style Storage: Default\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\nStyle: Unused,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hello\nComment: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Keep comment by default\n",
        )
        .value;

        let default_opts = ExportOptions::default();
        assert!(!default_opts.clean_info.strip_unused_styles);
        assert!(!default_opts.clean_info.strip_comments);
        let (cleaned, summary) = build_exported_script(&script, &default_opts);
        assert!(summary.stripped_garbage);
        assert_eq!(summary.removed_unused_styles, 0);
        assert_eq!(summary.removed_comments, 0);
        assert_eq!(summary.output_events, 2);
        assert_eq!(summary.output_styles, 2);
        assert!(
            cleaned
                .script_info()
                .expect("info")
                .get("ExtraKey")
                .is_none()
        );

        let tc = keyframes::Timecodes::from_cfr(24, 1).expect("cfr 24");
        let vfr_opts = ExportOptions {
            format: ExportFormat::Ass,
            framerate: FramerateTransformConfig {
                enabled: true,
                mode: FramerateTransformMode::VfrToCfr,
                input_fps: 24.0,
                output_fps: 25.0,
                reverse: false,
            },
            clean_info: CleanScriptInfoConfig::default(),
        };
        let (vfr_out, _) = build_exported_script_with_timecodes(&script, &vfr_opts, Some(&tc));
        let ev0 = vfr_out.events().next().expect("ev0");
        assert_eq!(ev0.start().as_cs(), 104);
    }

    #[test]
    fn dummy_video_dialog_presets_checkerboard_and_vi_locale() {
        use egui_kittest::kittest::Queryable as _;

        let mut state = DummyVideoDialogState::default();
        assert_eq!(state.config.width, 1920);
        assert_eq!(state.config.height, 1080);
        assert!(state.config.checkerboard);
        assert_eq!(state.config.resulting_hms(), "0:02:46.83");

        for locale in [i18n_catalog::Locale::En, i18n_catalog::Locale::Vi] {
            let mut st = DummyVideoDialogState::default();
            let mut fonts_installed = false;
            let tc = ui_theme::ThemeController::new(
                theme::ThemeSpec::Dark,
                ui_theme::FontConfig::default(),
            );
            let mut h = Harness::builder()
                .with_size(Vec2::new(440.0, 300.0))
                .build_ui(move |ui| {
                    if !fonts_installed {
                        tc.install_fonts(ui.ctx());
                        fonts_installed = true;
                    }
                    let c = i18n_catalog::Catalog::for_locale(locale);
                    let _ = show_dummy_video_dialog(ui, &mut st, &c);
                });
            h.run();
            let title_key = if locale == i18n_catalog::Locale::Vi {
                "Màu nền:"
            } else {
                "Color:"
            };
            assert!(
                h.query_by_label_contains(title_key).is_some(),
                "missing localized dummy video label `{title_key}`"
            );
        }

        let ok_clicked = std::sync::Arc::new(std::sync::Mutex::new(DummyVideoAction::None));
        let ok_ref = std::sync::Arc::clone(&ok_clicked);
        state.config.width = 1920;
        state.config.height = 1080;
        state.config.fps = 60.0;
        state.config.frame_count = 600;
        let mut h = Harness::builder()
            .with_size(Vec2::new(440.0, 300.0))
            .build_ui(move |ui| {
                let c = i18n_catalog::Catalog::for_locale(i18n_catalog::Locale::En);
                let act = show_dummy_video_dialog(ui, &mut state, &c);
                if act != DummyVideoAction::None {
                    *ok_ref.lock().expect("lock") = act;
                }
            });
        h.run();
        h.get_by_label("OK").click();
        h.run();
        let captured = *ok_clicked.lock().expect("lock");
        match captured {
            DummyVideoAction::Apply(cfg) => {
                assert_eq!(cfg.width, 1920);
                assert_eq!(cfg.height, 1080);
                assert_eq!(cfg.frame_count, 600);
                assert!((cfg.fps - 60.0).abs() < 1e-6);
            }
            other => panic!("expected Apply action, got {other:?}"),
        }
    }

    #[test]
    fn write_bytes_atomic_replaces_existing_file_and_retries_windows_sharing_lock() {
        let dir =
            std::env::temp_dir().join(format!("hlouis_w17_atomic_retry_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let dest = dir.join("export_retry.ass");
        std::fs::write(&dest, b"initial").expect("seed file");

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            // Hold shared handle (`FILE_SHARE_READ`) blocking rename for ~25 ms so the retry path
            // (`ERROR_ACCESS_DENIED` / `ERROR_SHARING_VIOLATION`) must wait and succeed.
            let locked = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&dest)
                .expect("open shared lock handle");
            let dropper = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(25));
                drop(locked);
            });
            write_bytes_atomic(&dest, b"updated_after_lock")
                .expect("write_bytes_atomic must succeed once transient sharing lock releases");
            dropper.join().expect("lock release thread");
            assert_eq!(std::fs::read(&dest).expect("read"), b"updated_after_lock");
        }

        #[cfg(not(windows))]
        {
            write_bytes_atomic(&dest, b"updated_non_win").expect("write_bytes_atomic");
            assert_eq!(std::fs::read(&dest).expect("read"), b"updated_non_win");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
