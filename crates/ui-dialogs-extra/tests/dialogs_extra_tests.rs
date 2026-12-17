//! Headless egui tests for Export, Attachment List, and Fonts Collector dialogs.

use ass_core::ScriptFile;
use egui::Vec2;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use fonts::FontSpec;
use i18n_catalog::{Catalog, Locale};
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;
use ui_dialogs_extra::{
    AttachmentKind, AttachmentsAction, AttachmentsDialogState, ExportDialogAction,
    ExportDialogState, ExportFilterKind, ExportFormat, ExportOptions, FONT_EXTENSIONS,
    FontAvailability, FontsCheckAction, FontsCheckState, FontsCollectorMode, GRAPHIC_EXTENSIONS,
    attach_bytes, export_script_to_string, show_attachments_manager, show_export_dialog,
    show_fonts_check,
};

fn sample_script() -> ScriptFile {
    ass_core::parse_ass(
        "[Script Info]\nScriptType: v4.00+\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
         Style: Sign,MissingFontPro,42,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Tiếng Việt\n\
         Dialogue: 0,0:00:04.00,0:00:06.00,Sign,,0,0,0,,Sign text\n",
    )
    .value
}

struct MissingGlyphProvider;
impl FontAvailability for MissingGlyphProvider {
    fn has_font(&self, family: &str) -> bool {
        family.eq_ignore_ascii_case("Arial")
    }

    fn missing_glyphs(&self, spec: &FontSpec, glyphs: &BTreeSet<char>) -> Vec<char> {
        if spec.family.eq_ignore_ascii_case("Arial") {
            glyphs.iter().copied().filter(|c| !c.is_ascii()).collect()
        } else {
            Vec::new()
        }
    }
}

#[test]
fn export_dialog_move_up_down_select_all_none_descriptions_help_and_cancel() {
    let script = sample_script();
    let cat = Catalog::for_locale(Locale::En);
    let state = Rc::new(RefCell::new((
        ExportDialogState {
            headless_no_rfd: true,
            ..ExportDialogState::default()
        },
        ExportDialogAction::None,
    )));
    let state_ui = Rc::clone(&state);
    let script_c = script.clone();
    let cat_c = cat.clone();

    let mut harness = Harness::builder()
        .with_size(Vec2::new(560.0, 480.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = state_ui.borrow_mut();
            let (ref mut st, ref mut last) = *g;
            let act = show_export_dialog(ui, st, &script_c, None, &cat_c);
            if act != ExportDialogAction::None {
                *last = act;
            }
        });
    harness.run();

    // Verify default order & encoding
    {
        let g = state.borrow();
        assert_eq!(g.0.filters.len(), 4);
        assert_eq!(g.0.filters[0].kind, ExportFilterKind::KaraokeTemplate);
        assert_eq!(g.0.filters[1].kind, ExportFilterKind::TransformFramerate);
        assert_eq!(g.0.filters[2].kind, ExportFilterKind::CleanTags);
        assert_eq!(g.0.filters[3].kind, ExportFilterKind::FixStyles);
        assert_eq!(g.0.text_encoding, "Unicode (UTF-8)");
    }

    // Move Down moves KaraokeTemplate from 0 -> 1
    harness.get_by_label("Move Down").click();
    harness.run();
    {
        let g = state.borrow();
        assert_eq!(g.0.selected_filter, 1);
        assert_eq!(g.0.filters[0].kind, ExportFilterKind::TransformFramerate);
        assert_eq!(g.0.filters[1].kind, ExportFilterKind::KaraokeTemplate);
    }

    // Move Up restores KaraokeTemplate to 0
    harness.get_by_label("Move Up").click();
    harness.run();
    {
        let g = state.borrow();
        assert_eq!(g.0.selected_filter, 0);
        assert_eq!(g.0.filters[0].kind, ExportFilterKind::KaraokeTemplate);
    }

    // Select All enables all 4 filters
    harness.get_by_label("Select All").click();
    harness.run();
    assert!(state.borrow().0.filters.iter().all(|f| f.enabled));

    // Select None disables all 4 filters
    harness.get_by_label("Select None").click();
    harness.run();
    assert!(state.borrow().0.filters.iter().all(|f| !f.enabled));

    // Clicking "Clean Tags" updates description box
    harness.get_by_label("Clean Tags").click();
    harness.run();
    assert_eq!(state.borrow().0.selected_filter, 2);
    assert!(
        harness
            .query_by_label_contains("Removes empty override blocks")
            .is_some()
    );

    // Help emits ExportDialogAction::Help
    harness.get_by_label("Help").click();
    harness.run();
    assert_eq!(state.borrow().1, ExportDialogAction::Help);

    // Cancel emits ExportDialogAction::Close
    harness.get_by_label("Cancel").click();
    harness.run();
    assert_eq!(state.borrow().1, ExportDialogAction::Close);

    // Also verify all 10 ExportFormat variants serialize cleanly (ISO-6937 script for EBU STL).
    let mut iso_script = ass_core::ScriptFile::new_default();
    iso_script.ensure_events_section_mut().insert_event(
        0,
        ass_core::AssEvent::dialogue(
            ass_core::AssTime::from_cs(100),
            ass_core::AssTime::from_cs(300),
            "Hello world",
        ),
    );
    for fmt in ExportFormat::ALL {
        let opts = ExportOptions {
            format: fmt,
            ..ExportOptions::default()
        };
        let target_script = if fmt == ExportFormat::EbuStl {
            &iso_script
        } else {
            &script
        };
        let (txt, _) = export_script_to_string(target_script, &opts);
        assert!(!txt.is_empty(), "{fmt:?} produced empty output");
    }
}

#[test]
fn attachments_dialog_selection_gates_extract_delete_and_emits_help_close() {
    assert_eq!(FONT_EXTENSIONS, &["ttf", "otf", "ttc"]);
    assert_eq!(
        GRAPHIC_EXTENSIONS,
        &["bmp", "jpg", "jpeg", "gif", "png", "ico"]
    );

    let mut script = sample_script();
    attach_bytes(&mut script, AttachmentKind::Font, "MyFont.ttf", b"fontdata");
    attach_bytes(&mut script, AttachmentKind::Graphic, "logo.png", b"pngdata");

    let cat = Catalog::for_locale(Locale::En);
    let state = Rc::new(RefCell::new((
        AttachmentsDialogState {
            headless_no_rfd: true,
            ..AttachmentsDialogState::default()
        },
        AttachmentsAction::None,
    )));
    let state_ui = Rc::clone(&state);
    let script_c = script.clone();
    let cat_c = cat.clone();

    let mut harness = Harness::builder()
        .with_size(Vec2::new(620.0, 380.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = state_ui.borrow_mut();
            let (ref mut st, ref mut last) = *g;
            let act = show_attachments_manager(ui, st, &script_c, &cat_c);
            if act != AttachmentsAction::None {
                *last = act;
            }
        });
    harness.run();

    // Without selection: clicking Delete does nothing
    harness.get_by_label("Delete").click();
    harness.run();
    assert_eq!(state.borrow().1, AttachmentsAction::None);

    // Select MyFont.ttf row -> Delete now emits AttachmentsAction::Delete
    harness.get_by_label("MyFont.ttf").click();
    harness.run();
    assert_eq!(state.borrow().0.selected, Some(0));

    harness.get_by_label("Delete").click();
    harness.run();
    assert_eq!(
        state.borrow().1,
        AttachmentsAction::Delete {
            kind: AttachmentKind::Font,
            filename: "MyFont.ttf".to_owned(),
            occurrence: 0,
        }
    );

    // Help and Close emit their actions
    harness.get_by_label("Help").click();
    harness.run();
    assert_eq!(state.borrow().1, AttachmentsAction::Help);

    harness.get_by_label("Close").click();
    harness.run();
    assert_eq!(state.borrow().1, AttachmentsAction::Close);
}

#[test]
fn fonts_collector_radios_untitled_disable_missing_glyph_log_help_cancel() {
    let script = sample_script();
    let cat = Catalog::for_locale(Locale::En);

    let state = Rc::new(RefCell::new((
        FontsCheckState {
            is_untitled: true,
            ..FontsCheckState::default()
        },
        FontsCheckAction::None,
    )));
    let state_ui = Rc::clone(&state);
    let script_c = script.clone();
    let cat_c = cat.clone();

    let mut harness = Harness::builder()
        .with_size(Vec2::new(560.0, 520.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            ui.ctx()
                .set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
            let mut g = state_ui.borrow_mut();
            let (ref mut st, ref mut last) = *g;
            let act = show_fonts_check(ui, st, &script_c, Some(&MissingGlyphProvider), &cat_c);
            if act != FontsCheckAction::None {
                *last = act;
            }
        });
    harness.run();

    // All 5 radio buttons are present
    for label in [
        "Check fonts for availability",
        "Copy fonts to folder",
        "Copy fonts to subtitle file's folder",
        "Copy fonts to zipped archive",
        "Attach fonts to current subtitles",
    ] {
        assert!(
            harness.query_by_label(label).is_some(),
            "missing Fonts Collector radio: {label}"
        );
    }

    // Clicking disabled "Copy fonts to subtitle file's folder" on untitled keeps CheckOnly
    harness
        .get_by_label("Copy fonts to subtitle file's folder")
        .click();
    harness.run();
    assert_eq!(state.borrow().0.mode, FontsCollectorMode::CheckOnly);

    // Selecting "Copy fonts to folder" enables Browse...
    harness.get_by_label("Copy fonts to folder").click();
    harness.run();
    assert_eq!(state.borrow().0.mode, FontsCollectorMode::CopyToFolder);
    harness.get_by_label("Browse...").click();
    harness.run();
    assert_eq!(state.borrow().1, FontsCheckAction::BrowseDestination);

    // Clicking Start! runs check and logs missing font + missing Vietnamese glyphs as errors
    harness.get_by_label("Start!").click();
    harness.run();
    assert_eq!(state.borrow().1, FontsCheckAction::Start);
    {
        let g = state.borrow();
        assert!(
            g.0.log_lines
                .iter()
                .any(|l| l.is_error && l.text.contains("Missing font: MissingFontPro")),
            "expected missing font error log line"
        );
        assert!(
            g.0.log_lines
                .iter()
                .any(|l| l.is_error && l.text.contains("Missing glyphs in 'Arial'")),
            "expected missing Vietnamese glyph error log line"
        );
    }

    // Help and Cancel emit expected actions
    harness.get_by_label("Help").click();
    harness.run();
    assert_eq!(state.borrow().1, FontsCheckAction::Help);

    harness.get_by_label("Cancel").click();
    harness.run();
    assert_eq!(state.borrow().1, FontsCheckAction::Close);
}

#[test]
fn export_transform_framerate_panel_shows_when_ticked_and_grows_right_with_fixed_top_left() {
    let script = sample_script();
    let cat = Catalog::for_locale(Locale::En);
    let tc = keyframes::Timecodes::from_cfr(24_000, 1_001).expect("23.976");
    let state = Rc::new(RefCell::new((
        ExportDialogState {
            headless_no_rfd: true,
            ..ExportDialogState::default()
        },
        None::<egui::Rect>,
    )));
    let state_ui = Rc::clone(&state);
    let script_c = script.clone();
    let cat_c = cat.clone();
    let tc_c = tc.clone();

    let mut harness = Harness::builder()
        .with_size(Vec2::new(720.0, 420.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = state_ui.borrow_mut();
            let (ref mut st, ref mut rect_out) = *g;
            let resp = ui.scope(|ui| {
                let _ = show_export_dialog(ui, st, &script_c, Some(&tc_c), &cat_c);
            });
            *rect_out = Some(resp.response.rect);
        });
    harness.run();

    // Initially unticked: Transform Framerate panel is hidden
    assert!(harness.query_by_label("Input framerate:").is_none());
    let rect_before = state.borrow().1.expect("rect before");

    // Tick Transform Framerate
    {
        let mut g = state.borrow_mut();
        g.0.filters[1].enabled = true;
        g.0.options.framerate.enabled = true;
    }
    harness.run();

    // Panel appears with Aegisub controls
    assert!(harness.query_by_label("Input framerate:").is_some());
    assert!(harness.query_by_label("From video").is_some());
    assert!(harness.query_by_label("Variable").is_some());
    assert!(harness.query_by_label("Constant:").is_some());
    assert!(harness.query_by_label("Reverse transformation").is_some());

    let rect_after = state.borrow().1.expect("rect after");
    assert!(
        (rect_after.min.x - rect_before.min.x).abs() < 1.0
            && (rect_after.min.y - rect_before.min.y).abs() < 1.0,
        "top-left must stay fixed: before={rect_before:?}, after={rect_after:?}"
    );
    assert!(
        rect_after.width() > rect_before.width() + 100.0,
        "dialog must grow to the right: before={rect_before:?}, after={rect_after:?}"
    );
    assert!(
        (rect_after.height() - rect_before.height()).abs() < 2.0,
        "dialog height must not shift: before={rect_before:?}, after={rect_after:?}"
    );
}

#[test]
fn vietnamese_locale_localizes_export_and_encoding_without_english_leaks() {
    use std::path::PathBuf;
    use ui_dialogs_extra::{ChooseEncodingState, show_choose_encoding};

    let script = sample_script();
    let cat_vi = Catalog::for_locale(Locale::Vi);

    // 1. Export dialog (with Transform Framerate active)
    let mut exp_state = ExportDialogState {
        headless_no_rfd: true,
        ..ExportDialogState::default()
    };
    exp_state.filters[1].enabled = true;
    exp_state.options.framerate.enabled = true;
    let tc = keyframes::Timecodes::from_cfr(24_000, 1_001).expect("23.976");
    let script_c = script.clone();
    let cat_c = cat_vi.clone();
    let mut exp_harness = Harness::builder()
        .with_size(Vec2::new(720.0, 440.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            ui.ctx()
                .set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
            let _ = show_export_dialog(ui, &mut exp_state, &script_c, Some(&tc), &cat_c);
        });
    exp_harness.run();
    for expected in [
        "Bộ lọc",
        "Chuyển đổi tốc độ khung hình",
        "Tốc độ khung hình đầu vào:",
        "Đảo chiều chuyển đổi",
        "Bảng mã văn bản:",
    ] {
        assert!(
            exp_harness
                .query_all_by_label_contains(expected)
                .next()
                .is_some(),
            "missing Vietnamese export label: {expected}"
        );
    }
    for leaked in [
        "Input framerate:",
        "Reverse transformation",
        "Text encoding:",
    ] {
        assert!(
            exp_harness.query_by_label(leaked).is_none(),
            "leaked English export label in Locale::Vi: {leaked}"
        );
    }

    // 2. Choose Encoding dialog
    let mut enc_state = ChooseEncodingState::from_bytes(
        PathBuf::from("test.srt"),
        b"1\n00:00:01,000 --> 00:00:02,000\nXin chao\n".to_vec(),
        "windows-1252",
    );
    enc_state.preview_had_errors = true;
    let mut enc_harness = Harness::builder()
        .with_size(Vec2::new(520.0, 360.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            ui.ctx()
                .set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
            let _ = show_choose_encoding(ui, &mut enc_state, &cat_vi);
        });
    enc_harness.run();
    assert!(
        enc_harness
            .query_by_label_contains("Bảng mã ký tự:")
            .is_some()
    );
    assert!(enc_harness.query_by_label("Character encoding:").is_none());
}

#[test]
fn vietnamese_locale_localizes_attachments_and_fonts_collector_without_english_leaks() {
    let script = sample_script();
    let cat_vi = Catalog::for_locale(Locale::Vi);

    // 1. Attachments dialog
    let mut att_state = AttachmentsDialogState {
        headless_no_rfd: true,
        ..AttachmentsDialogState::default()
    };
    let script_c = script.clone();
    let cat_c = cat_vi.clone();
    let mut att_harness = Harness::builder()
        .with_size(Vec2::new(620.0, 380.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            ui.ctx()
                .set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
            let _ = show_attachments_manager(ui, &mut att_state, &script_c, &cat_c);
        });
    att_harness.run();
    assert!(att_harness.query_by_label("Đính kèm phông").is_some());
    assert!(att_harness.query_by_label("Attach Font").is_none());

    // 2. Fonts Collector dialog
    let mut fonts_state = FontsCheckState::default();
    fonts_state.run_check_localized(&script, &MissingGlyphProvider, &cat_vi);
    assert!(
        fonts_state
            .log_lines
            .iter()
            .any(|l| l.is_error && l.text.contains("Thiếu phông: MissingFontPro"))
    );
    let cat_c = cat_vi.clone();
    let mut fonts_harness = Harness::builder()
        .with_size(Vec2::new(560.0, 520.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            ui.ctx()
                .set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
            let _ = show_fonts_check(
                ui,
                &mut fonts_state,
                &script,
                Some(&MissingGlyphProvider),
                &cat_c,
            );
        });
    fonts_harness.run();
    assert!(
        fonts_harness
            .query_by_label("Kiểm tra tình trạng phông chữ")
            .is_some()
    );
    assert!(
        fonts_harness
            .query_by_label("Check fonts for availability")
            .is_none()
    );
}

#[test]
fn opus_20_ui_dialogs_extra_has_no_unparented_rfd_calls_and_routes_export_through_hook() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    for entry in [
        "attachments.rs",
        "export.rs",
        "fonts_check.rs",
        "encoding.rs",
    ] {
        let src = std::fs::read_to_string(manifest_dir.join("src").join(entry))
            .expect("read ui-dialogs-extra source");
        assert!(
            !src.contains("rfd::FileDialog"),
            "ui-dialogs-extra/src/{entry} must not construct unparented rfd::FileDialog (Opus #20)"
        );
    }

    // Without hook & headless_no_rfd == false, clicking Export emits RequestSavePath.
    let script = sample_script();
    let cat = Catalog::for_locale(Locale::En);
    let state = Rc::new(RefCell::new((
        ExportDialogState::default(),
        Vec::<ExportDialogAction>::new(),
    )));
    let state_ui = Rc::clone(&state);
    let script_c = script.clone();
    let cat_c = cat.clone();
    let mut h = Harness::builder()
        .with_size(Vec2::new(560.0, 480.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = state_ui.borrow_mut();
            let (ref mut st, ref mut acts) = *g;
            let act = show_export_dialog(ui, st, &script_c, None, &cat_c);
            if act != ExportDialogAction::None {
                acts.push(act);
            }
        });
    h.run();
    h.get_by_label("Export...").click();
    h.run();
    assert_eq!(
        state.borrow().1.last(),
        Some(&ExportDialogAction::RequestSavePath)
    );
}

/// W22 D17: the Export "Local" encoding is shown in the UI language ("Mặc định hệ thống");
/// the stored choice stays "Local" so the export path resolves it as before.
#[test]
fn w22_d17_export_local_encoding_is_localised_but_stored_as_local() {
    let script = sample_script();
    let cat = Catalog::for_locale(Locale::Vi);
    let state = Rc::new(RefCell::new(ExportDialogState {
        headless_no_rfd: true,
        ..ExportDialogState::default()
    }));
    let state_ui = Rc::clone(&state);
    let cat_c = cat.clone();
    let mut harness = Harness::builder()
        .with_size(Vec2::new(620.0, 560.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            ui.ctx()
                .set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
            let _ = show_export_dialog(ui, &mut state_ui.borrow_mut(), &script, None, &cat_c);
        });
    harness.run();
    let enc_lbl = cat.get("dlg-export-encoding").expect("vi label").to_owned();
    harness.get_by_label(&enc_lbl).click();
    harness.run();
    assert!(
        harness.query_by_label("Local").is_none(),
        "the untranslated stored value must not be shown in Vietnamese"
    );
    harness.get_by_label("Mặc định hệ thống").click();
    harness.run();
    assert_eq!(state.borrow().text_encoding, "Local");
}

#[test]
fn export_and_mkv_dialogs_use_obsidian_submodal_instead_of_stock_egui_modal() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    for entry in std::fs::read_dir(manifest_dir.join("src")).expect("read ui-dialogs-extra src") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let src = std::fs::read_to_string(&path).expect("read ui-dialogs-extra source");
        assert!(
            !src.contains("Modal::new") && !src.contains("Id::unique"),
            "{} must use Obsidian Studio submodal (`ui_theme::show_submodal_dialog_window`)",
            path.display()
        );
    }
    let mkv_src = std::fs::read_to_string(manifest_dir.join("../ui-mkv-import/src/lib.rs"))
        .expect("read ui-mkv-import source");
    assert!(
        !mkv_src.contains("Modal::new"),
        "ui-mkv-import must not use stock egui::Modal::new"
    );
}
