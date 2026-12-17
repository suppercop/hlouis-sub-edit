//! W24-HOST RED->GREEN regression tests for `ui-dialogs`:
//! `#N6`, `#N8`, `[M1]`, `#4`, `#10`, `#11`, `#12`, `#13`, `#L7`.

use commands::CommandRegistry;
use egui::{Event, Key, Modifiers, Vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable as _;
use i18n_catalog::{Catalog, Locale};
use settings::AppSettings;
use std::cell::RefCell;
use std::rc::Rc;
use theme::ThemeSpec;
use ui_dialogs::{
    ActiveDialog, DialogAction, DialogHostState, apply_ass_time_overwrite_edit, show_active_dialog,
};

fn build_dialog_harness(
    state: Rc<RefCell<(DialogHostState, AppSettings, Option<DialogAction>)>>,
    locale: Locale,
    size: Vec2,
) -> Harness<'static> {
    let pal = theme::palette(ThemeSpec::Dark);
    let cmds = CommandRegistry::new_default();
    let cat = Catalog::for_locale(locale);
    let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
    let mut inited = false;
    Harness::builder()
        .with_size(size)
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            if !inited {
                ui.ctx().set_fonts(fonts.clone());
                inited = true;
            }
            let mut g = state.borrow_mut();
            let (ref mut h, ref mut s, ref mut act) = *g;
            if let Some(a) = show_active_dialog(ui, h, s, &cmds, None, &pal, &cat) {
                *act = Some(a);
            }
        })
}

#[test]
fn w24_n6_n8_properties_shows_collisions_dropdown_and_warning_prefix_space() {
    for (locale, coll_lbl, warn_prefix) in [
        (Locale::En, "Collisions:", "Warning: "),
        (Locale::Vi, "Xử lý chồng chéo:", "Cảnh báo: "),
    ] {
        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::Properties);
        host.models.properties.play_res_x = 1280;
        host.models.properties.play_res_y = 720;
        host.properties_extra.video_loaded = true;
        host.properties_extra.video_width = 1920;
        host.properties_extra.video_height = 1080;

        let state = Rc::new(RefCell::new((host, AppSettings::default(), None)));
        let mut h = build_dialog_harness(Rc::clone(&state), locale, Vec2::new(600.0, 620.0));
        h.run();

        assert!(
            h.query_by_label(coll_lbl).is_some(),
            "missing Collisions label `{coll_lbl}` in {locale:?}"
        );
        assert!(
            h.query_by_label_contains(warn_prefix).is_some(),
            "missing trailing space after warning prefix `{warn_prefix}` in {locale:?}"
        );
    }
}

#[test]
fn w24_m1_assistants_allow_ctrl_home_end_and_f9_playback_while_text_focused() {
    // 1. Styling Assistant: text input is focused on open; Ctrl+Home (PlayVideo) & Ctrl+End / F9 (PlayAudio) must work.
    {
        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::StylingAssistant);
        let state = Rc::new(RefCell::new((host, AppSettings::default(), None)));
        let mut h = build_dialog_harness(Rc::clone(&state), Locale::En, Vec2::new(620.0, 500.0));
        h.run();
        h.run();

        h.key_press_modifiers(Modifiers::CTRL, Key::Home);
        h.run();
        assert_eq!(
            state.borrow().2,
            Some(DialogAction::StylingPlayVideo),
            "Ctrl+Home must emit StylingPlayVideo even while Set style TextEdit has focus"
        );

        state.borrow_mut().2 = None;
        h.key_press_modifiers(Modifiers::CTRL, Key::End);
        h.run();
        assert_eq!(
            state.borrow().2,
            Some(DialogAction::StylingPlayAudio),
            "Ctrl+End must emit StylingPlayAudio even while Set style TextEdit has focus"
        );

        state.borrow_mut().2 = None;
        h.key_press(Key::F9);
        h.run();
        assert_eq!(
            state.borrow().2,
            Some(DialogAction::StylingPlayAudio),
            "F9 must emit StylingPlayAudio even while Set style TextEdit has focus"
        );
    }

    // 2. Translation Assistant: multiline input is focused on open; Ctrl+Home & Ctrl+End / F9 must work.
    {
        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::TranslationAssistant);
        host.translation_assistant
            .load_line_text(0, 1, "Hello world");
        let state = Rc::new(RefCell::new((host, AppSettings::default(), None)));
        let mut h = build_dialog_harness(Rc::clone(&state), Locale::En, Vec2::new(620.0, 520.0));
        h.run();
        h.run();

        h.key_press_modifiers(Modifiers::CTRL, Key::Home);
        h.run();
        assert_eq!(
            state.borrow().2,
            Some(DialogAction::TranslationPlayVideo),
            "Ctrl+Home must emit TranslationPlayVideo even while Translation TextEdit has focus"
        );

        state.borrow_mut().2 = None;
        h.key_press_modifiers(Modifiers::CTRL, Key::End);
        h.run();
        assert_eq!(
            state.borrow().2,
            Some(DialogAction::TranslationPlayAudio),
            "Ctrl+End must emit TranslationPlayAudio even while Translation TextEdit has focus"
        );

        state.borrow_mut().2 = None;
        h.key_press(Key::F9);
        h.run();
        assert_eq!(
            state.borrow().2,
            Some(DialogAction::TranslationPlayAudio),
            "F9 must emit TranslationPlayAudio even while Translation TextEdit has focus"
        );
    }
}

#[test]
fn w24_live4_jump_to_time_ctrl_a_and_typing_full_timestamp_updates_frame() {
    // Unit-level: same-frame Ctrl+A + first digit or multi-char burst must NOT restore & stall at caret 10.
    let mut buf = "0".to_owned();
    let c1 = apply_ass_time_overwrite_edit("0:00:00.00", &mut buf, Some((10, 10)));
    assert_eq!(buf, "0:00:00.00");
    assert_eq!(
        c1, 2,
        "same-frame Ctrl+A + '0' must advance caret to slot 2, not stall at end"
    );

    let mut burst = "0:00:05".to_owned();
    let c2 = apply_ass_time_overwrite_edit("0:00:00.00", &mut burst, Some((10, 10)));
    assert_eq!(burst, "0:00:05.00");
    assert_eq!(c2, 8);

    // Full UI test: open JumpTo at 24fps, click Time:, send same-frame Ctrl+A + full "0:00:05.00" stream.
    let mut host = DialogHostState::new();
    host.open = Some(ActiveDialog::JumpTo);
    host.jump_to_fps = 24.0;
    host.models.jump_to.total_frames = 1000;
    let state = Rc::new(RefCell::new((host, AppSettings::default(), None)));
    let mut h = build_dialog_harness(Rc::clone(&state), Locale::En, Vec2::new(420.0, 260.0));
    h.run();

    let time_input = h.get_by_role_and_label(egui::accesskit::Role::TextInput, "Time:");
    time_input.click();
    h.run();

    // Send Ctrl+A (Modifiers::COMMAND on Windows/Linux in egui) and first char '0' in the SAME frame.
    {
        let input = h.input_mut();
        input.events.push(Event::Key {
            key: Key::A,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::COMMAND,
        });
        input.events.push(Event::Text("0".to_owned()));
    }
    h.run();
    for ch in [":", "0", "0", ":", "0", "5", ".", "0", "0"] {
        h.input_mut().events.push(Event::Text(ch.to_owned()));
        h.run();
    }

    let g = state.borrow();
    assert_eq!(g.0.models.jump_to.time_ms, 5_000);
    assert_eq!(g.0.models.jump_to.frame, 120);
    drop(g);
    assert!(
        h.query_all_by_value("0:00:05.00").next().is_some(),
        "Time field must hold 0:00:05.00"
    );
    assert!(
        h.query_all_by_value("120").next().is_some(),
        "Frame field must hold 120"
    );
}

#[test]
fn w24_live10_svg_import_long_path_does_not_overflow_modal_width() {
    let mut host = DialogHostState::new();
    host.open = Some(ActiveDialog::SvgImport);
    host.svg_import.source_path = Some(
        r"C:\projects\demo\very_deeply_nested_folder_name\another_long_sub_directory\vector_sign_artwork_final_v2.svg"
            .to_owned(),
    );
    let state = Rc::new(RefCell::new((host, AppSettings::default(), None)));
    let mut h = build_dialog_harness(Rc::clone(&state), Locale::En, Vec2::new(720.0, 560.0));
    h.run();

    let apply_rect = h.get_by_label("Apply").rect();
    let cancel_rect = h.get_by_label("Cancel").rect();
    // Modal INNER_W is 480 + frame padding (~520 max); overflowing path stretched modal > 640px.
    let browse_rect = h.get_by_label("Browse .svg...").rect();
    let modal_span = cancel_rect.right().max(apply_rect.right()) - browse_rect.left();
    assert!(
        modal_span <= 520.0,
        "SVG Import modal stretched to {modal_span}px by long source_path"
    );
}

#[test]
fn w24_live11_clip_shape_enter_inside_drag_value_commits_number_without_submitting() {
    let mut host = DialogHostState::new();
    host.open = Some(ActiveDialog::ClipShape);
    host.clip_shape.scale = 1;
    let state = Rc::new(RefCell::new((host, AppSettings::default(), None)));
    let mut h = build_dialog_harness(Rc::clone(&state), Locale::En, Vec2::new(560.0, 440.0));
    h.run();

    // Click the scale DragValue to enter keyboard-edit mode, type '4', press Enter.
    let scale_drag =
        h.get_by_role_and_label(egui::accesskit::Role::SpinButton, "Subpixel scale (\\p):");
    scale_drag.click();
    h.run();
    h.input_mut().events.push(Event::Text("4".to_owned()));
    h.key_press(Key::Enter);
    h.run();

    {
        let g = state.borrow();
        assert_eq!(g.0.clip_shape.scale, 4, "DragValue must commit typed value");
        assert_eq!(
            g.2, None,
            "Enter inside DragValue must NOT immediately submit ApplyClipShape"
        );
        assert_eq!(g.0.open, Some(ActiveDialog::ClipShape));
    }

    // Pressing Enter again when DragValue is no longer editing MUST submit ApplyClipShape.
    h.key_press(Key::Enter);
    h.run();
    assert_eq!(state.borrow().2, Some(DialogAction::ApplyClipShape));
}

#[test]
fn w24_live12_karaoke_templater_ready_log_is_localized_in_vi() {
    let mut host = DialogHostState::new();
    host.open = Some(ActiveDialog::KaraokeTemplater);
    let state = Rc::new(RefCell::new((host, AppSettings::default(), None)));
    let mut h = build_dialog_harness(Rc::clone(&state), Locale::Vi, Vec2::new(560.0, 420.0));
    h.run();

    assert!(
        h.query_by_label("Ready to execute karaoke templates.")
            .is_none(),
        "VI Karaoke Templater must not show hardcoded English ready text"
    );
    assert!(
        h.query_by_label("Sẵn sàng áp dụng các mẫu karaoke.")
            .is_some(),
        "VI Karaoke Templater must render localized dlg-kara-ready"
    );
}

#[test]
fn w24_live13_template_doctor_wraps_long_lua_syntax_without_stretching_modal() {
    let mut host = DialogHostState::new();
    host.open = Some(ActiveDialog::TemplateDoctor);
    host.template_diags.push(template_doctor::Diagnostic {
        line_index: 0,
        column: 1,
        code: "E_LUA_SYNTAX",
        severity: template_doctor::Severity::Error,
        target: template_doctor::DiagnosticTarget::Text,
        message_en: "Lua syntax error: [string \"return 1 +\"]:1: unexpected symbol near '<eof>' while evaluating very long template expression that must wrap cleanly inside the modal width".to_owned(),
        message_vi: "Lỗi cú pháp Lua rất dài cần tự động xuống dòng trong khung hộp thoại Bác sĩ mẫu karaoke mà không kéo giãn chiều rộng cửa sổ vượt quá khung chuẩn".to_owned(),
        fix: None,
    });
    let state = Rc::new(RefCell::new((host, AppSettings::default(), None)));
    let mut h = build_dialog_harness(Rc::clone(&state), Locale::En, Vec2::new(900.0, 500.0));
    h.run();

    let header_rect = h.get_by_label("L1:C1 [E_LUA_SYNTAX]").rect();
    let close_rect = h.get_by_label("Close").rect();
    let modal_span = close_rect.right() - header_rect.left();
    assert!(
        modal_span <= 620.0,
        "Template Doctor modal stretched to {modal_span}px by long diagnostic"
    );
}

#[test]
fn w24_n6_properties_collisions_preserves_none_and_roundtrips_reverse() {
    let mut script = ass_core::ScriptFile::new_default();
    let mut props = dialogs_model::PropertiesDialog::default();
    let mut extra = ui_dialogs::properties_help::PropertiesExtraState::default();
    extra.load_from_script(&mut props, &script);
    assert_eq!(
        extra.collisions, None,
        "untouched script without Collisions key must remain None"
    );
    let sp = extra.to_script_properties(&props).expect("valid props");
    assert_eq!(sp.collisions, None);

    extra.collisions = Some(script_props::Collisions::Reverse);
    let sp_rev = extra.to_script_properties(&props).expect("valid props");
    let edit = sp_rev.build_edit(&script).expect("build edit");
    edit.apply(&mut script).expect("apply collisions edit");
    assert_eq!(
        script.script_info().and_then(|s| s.get("Collisions")),
        Some("Reverse")
    );

    let mut extra2 = ui_dialogs::properties_help::PropertiesExtraState::default();
    extra2.load_from_script(&mut props, &script);
    assert_eq!(extra2.collisions, Some(script_props::Collisions::Reverse));
}

#[test]
fn w24_s5_styling_assistant_renders_and_clears_inline_error() {
    let mut host = DialogHostState::new();
    host.open = Some(ActiveDialog::StylingAssistant);
    host.styling_assistant.error_message =
        Some("Style 'NoSuchStyle' does not exist in this script.".to_owned());
    let state = Rc::new(RefCell::new((host, AppSettings::default(), None)));
    let mut h = build_dialog_harness(Rc::clone(&state), Locale::En, Vec2::new(620.0, 500.0));
    h.run();
    assert!(
        h.query_by_label("Style 'NoSuchStyle' does not exist in this script.")
            .is_some(),
        "Styling Assistant must display inline error_message"
    );

    // Clicking an available style clears the error message.
    h.get_by_label("Default").click();
    h.run();
    assert_eq!(state.borrow().0.styling_assistant.error_message, None);
}
