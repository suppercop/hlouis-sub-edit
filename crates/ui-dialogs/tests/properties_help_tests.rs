//! Headless egui tests for Script Properties, Help dialog, and `UnsavedChangesPrompt`.

use commands::CommandRegistry;
use egui::{Key, Vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use i18n_catalog::{Catalog, Locale};
use settings::AppSettings;
use std::cell::RefCell;
use std::rc::Rc;
use theme::ThemeSpec;
use ui_dialogs::{
    ActiveDialog, DialogAction, DialogHostState, HelpTopic, PropertiesExtraState,
    show_active_dialog,
};

#[test]
fn properties_extra_roundtrips_all_8_script_fields_and_layout_res() {
    let script = ass_core::parse_ass(
        "[Script Info]\n\
         Title: Episode 01\n\
         Original Script: OrigAuthor\n\
         Original Translation: TransTeam\n\
         Original Editing: EditorOne\n\
         Original Timing: TimerTwo\n\
         Synch Point: 00:01:23\n\
         Script Updated By: UpdaterThree\n\
         Update Details: Fixed karaoke\n\
         PlayResX: 1920\n\
         PlayResY: 1080\n\
         LayoutResX: 1280\n\
         LayoutResY: 720\n\
         WrapStyle: 2\n\
         ScaledBorderAndShadow: no\n\
         YCbCr Matrix: TV.709\n",
    )
    .value;

    let mut props = dialogs_model::PropertiesDialog::default();
    let mut extra = PropertiesExtraState::default();
    extra.load_from_script(&mut props, &script);

    assert_eq!(props.title, "Episode 01");
    assert_eq!(extra.original_script, "OrigAuthor");
    assert_eq!(extra.translation, "TransTeam");
    assert_eq!(extra.editing, "EditorOne");
    assert_eq!(extra.timing, "TimerTwo");
    assert_eq!(extra.synch_point, "00:01:23");
    assert_eq!(extra.updated_by, "UpdaterThree");
    assert_eq!(extra.update_details, "Fixed karaoke");
    assert_eq!(props.play_res_x, 1920);
    assert_eq!(props.play_res_y, 1080);
    assert_eq!(extra.layout_res_x, 1280);
    assert_eq!(extra.layout_res_y, 720);
    assert_eq!(props.wrap_style, 2);
    assert!(!props.scaled_border_and_shadow);
    assert_eq!(props.ycbcr_matrix, "TV.709");

    let combined = extra.to_script_properties(&props).expect("valid props");
    assert_eq!(combined.title.as_deref(), Some("Episode 01"));
    assert_eq!(combined.original_script, "OrigAuthor");
    assert_eq!(combined.original_translation, "TransTeam");
    assert_eq!(combined.original_editing, "EditorOne");
    assert_eq!(combined.original_timing, "TimerTwo");
    assert_eq!(combined.synch_point, "00:01:23");
    assert_eq!(combined.updated_by, "UpdaterThree");
    assert_eq!(combined.update_details, "Fixed karaoke");
    assert_eq!(combined.play_res_x, 1920);
    assert_eq!(combined.play_res_y, 1080);
    assert_eq!(combined.layout_res_x, Some(1280));
    assert_eq!(combined.layout_res_y, Some(720));
    assert_eq!(combined.wrap_style, Some(script_props::WrapStyle::NoWrap));
    assert_eq!(combined.scaled_border_and_shadow, Some(false));
    assert_eq!(
        combined.ycbcr_matrix,
        Some(script_props::YCbCrMatrix::Tv709)
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn properties_dialog_fields_from_video_mismatch_help_and_close_paths() {
    let cat = Catalog::for_locale(Locale::En);
    let pal = theme::palette(ThemeSpec::Dark);
    let cmds = CommandRegistry::new_default();

    // 1. Without video loaded: "From video" buttons are disabled, no mismatch warning
    let state = Rc::new(RefCell::new((
        DialogHostState::new(),
        AppSettings::default(),
        None::<DialogAction>,
    )));
    {
        let mut g = state.borrow_mut();
        g.0.open = Some(ActiveDialog::Properties);
        g.0.models.properties.play_res_x = 1280;
        g.0.models.properties.play_res_y = 720;
        g.0.properties_extra.video_loaded = false;
        g.0.properties_extra.video_width = 1920;
        g.0.properties_extra.video_height = 1080;
        g.0.properties_extra.video_ycbcr_matrix = "TV.709".to_owned();
    }
    let state_ui = Rc::clone(&state);
    let cat_c = cat.clone();
    let pal_c = pal.clone();
    let cmds_c = cmds.clone();
    let mut harness = Harness::builder()
        .with_size(Vec2::new(620.0, 620.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = state_ui.borrow_mut();
            let (ref mut h, ref mut s, ref mut last) = *g;
            let act = show_active_dialog(ui, h, s, &cmds_c, None, &pal_c, &cat_c);
            if act.is_some() {
                *last = act;
            }
        });
    harness.run();

    // All 8 script labels exist
    for label in [
        "Title:",
        "Original script:",
        "Translation:",
        "Editing:",
        "Timing:",
        "Synch point:",
        "Updated by:",
        "Update details:",
    ] {
        assert!(
            harness.query_by_label(label).is_some(),
            "missing Script field label: {label}"
        );
    }

    // Click disabled "From video" buttons: PlayRes must remain 1280x720
    let from_video_btns: Vec<_> = harness.query_all_by_label("From video").collect();
    assert_eq!(from_video_btns.len(), 3);
    from_video_btns[0].click();
    harness.run();
    assert_eq!(state.borrow().0.models.properties.play_res_x, 1280);
    assert_eq!(state.borrow().0.models.properties.play_res_y, 720);

    // 2. Enable video loaded with mismatched resolution & YCbCr -> mismatch warning shown,
    //    and clicking "From video" updates PlayRes, LayoutRes, and YCbCr Matrix!
    {
        let mut g = state.borrow_mut();
        g.0.properties_extra.video_loaded = true;
        g.0.models.properties.ycbcr_matrix = "TV.601".to_owned();
    }
    harness.run();
    assert!(
        state
            .borrow()
            .0
            .properties_extra
            .has_resolution_mismatch(&state.borrow().0.models.properties)
    );
    assert!(
        state
            .borrow()
            .0
            .properties_extra
            .has_ycbcr_mismatch(&state.borrow().0.models.properties)
    );
    assert!(
        harness.query_by_label_contains("Warning:").is_some(),
        "mismatch warning must be rendered"
    );

    // Click each enabled "From video" button
    for idx in 0..3 {
        let btns: Vec<_> = harness.query_all_by_label("From video").collect();
        btns[idx].click();
        harness.run();
    }
    {
        let g = state.borrow();
        assert_eq!(g.0.models.properties.play_res_x, 1920);
        assert_eq!(g.0.models.properties.play_res_y, 1080);
        assert_eq!(g.0.properties_extra.layout_res_x, 1920);
        assert_eq!(g.0.properties_extra.layout_res_y, 1080);
        assert_eq!(g.0.models.properties.ycbcr_matrix, "TV.709");
    }
    assert!(
        harness.query_by_label_contains("Warning:").is_none(),
        "warning should clear once PlayRes and YCbCr match video"
    );

    // 3. Help button emits OpenHelp(HelpTopic::Properties) and opens stacked Help without closing Properties
    harness.get_by_label("Help").click();
    harness.run();
    assert_eq!(
        state.borrow().2,
        Some(DialogAction::OpenHelp(HelpTopic::Properties))
    );
    assert_eq!(state.borrow().0.open_help, Some(HelpTopic::Properties));
    assert_eq!(state.borrow().0.open, Some(ActiveDialog::Properties));
    harness.get_by_label("Close").click();
    harness.run();
    assert_eq!(state.borrow().0.open_help, None);
    assert_eq!(state.borrow().0.open, Some(ActiveDialog::Properties));

    // 4. Cancel closes dialog
    harness.get_by_label("Cancel").click();
    harness.run();
    assert_eq!(state.borrow().2, Some(DialogAction::Close));
    assert_eq!(state.borrow().0.open, None);

    // 5. Reopen and close with Esc
    {
        let mut g = state.borrow_mut();
        g.0.open = Some(ActiveDialog::Properties);
        g.2 = None;
    }
    harness.run();
    harness.key_press(Key::Escape);
    harness.run();
    assert_eq!(state.borrow().2, Some(DialogAction::Close));
    assert_eq!(state.borrow().0.open, None);
}

#[test]
fn properties_and_help_close_with_window_x_close_button_and_esc() {
    let cat = Catalog::for_locale(Locale::En);
    let pal = theme::palette(ThemeSpec::Dark);
    let cmds = CommandRegistry::new_default();

    for dlg in [
        ActiveDialog::Properties,
        ActiveDialog::Help(HelpTopic::Properties),
        ActiveDialog::Help(HelpTopic::Attachments),
        ActiveDialog::Help(HelpTopic::FontsCollector),
        ActiveDialog::Help(HelpTopic::Export),
    ] {
        // Test closing via Window X button
        let state = Rc::new(RefCell::new((
            DialogHostState::new(),
            AppSettings::default(),
        )));
        state.borrow_mut().0.open = Some(dlg);
        let state_ui = Rc::clone(&state);
        let cat_c = cat.clone();
        let pal_c = pal.clone();
        let cmds_c = cmds.clone();
        let mut harness = Harness::builder()
            .with_size(Vec2::new(680.0, 640.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = state_ui.borrow_mut();
                let (ref mut h, ref mut s) = *g;
                if let Some(active) = h.open {
                    let mut is_open = true;
                    egui::Window::new(active.title(&cat_c))
                        .open(&mut is_open)
                        .show(ui.ctx(), |ui| {
                            let _ = show_active_dialog(ui, h, s, &cmds_c, None, &pal_c, &cat_c);
                        });
                    if !is_open {
                        h.open = None;
                    }
                }
            });
        harness.run();
        harness.get_by_label("Close window").click();
        harness.run();
        assert_eq!(state.borrow().0.open, None, "{dlg:?} should close via X");

        // Test closing via Close button (for Help) and Esc
        if matches!(dlg, ActiveDialog::Help(_)) {
            state.borrow_mut().0.open = Some(dlg);
            harness.run();
            harness.get_by_label("Close").click();
            harness.run();
            assert_eq!(
                state.borrow().0.open,
                None,
                "{dlg:?} should close via Close button"
            );

            state.borrow_mut().0.open = Some(dlg);
            harness.run();
            harness.key_press(Key::Escape);
            harness.run();
            assert_eq!(state.borrow().0.open, None, "{dlg:?} should close via Esc");
        }
    }
}

#[test]
fn unsaved_changes_prompt_emits_save_dont_save_and_cancel() {
    let cat = Catalog::for_locale(Locale::En);
    let pal = theme::palette(ThemeSpec::Dark);
    let cmds = CommandRegistry::new_default();

    let save_lbl = cat.get("btn-save").unwrap_or("Save").to_owned();
    let dont_save_lbl = cat.get("btn-dont-save").unwrap_or("Don't save").to_owned();
    let cancel_lbl = cat.get("btn-cancel").unwrap_or("Cancel").to_owned();

    for (btn_label, expected) in [
        (save_lbl.as_str(), DialogAction::UnsavedSave),
        (dont_save_lbl.as_str(), DialogAction::UnsavedDontSave),
        (cancel_lbl.as_str(), DialogAction::UnsavedCancel),
    ] {
        let state = Rc::new(RefCell::new((
            DialogHostState::new(),
            AppSettings::default(),
            None::<DialogAction>,
        )));
        state.borrow_mut().0.open = Some(ActiveDialog::UnsavedChangesPrompt);
        let state_ui = Rc::clone(&state);
        let cat_c = cat.clone();
        let pal_c = pal.clone();
        let cmds_c = cmds.clone();
        let mut harness = Harness::builder()
            .with_size(Vec2::new(500.0, 240.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = state_ui.borrow_mut();
                let (ref mut h, ref mut s, ref mut last) = *g;
                let act = show_active_dialog(ui, h, s, &cmds_c, None, &pal_c, &cat_c);
                if act.is_some() {
                    *last = act;
                }
            });
        harness.run();
        harness.get_by_label(btn_label).click();
        harness.run();
        assert_eq!(state.borrow().2, Some(expected));
    }

    // Esc also emits UnsavedCancel and closes
    let state = Rc::new(RefCell::new((
        DialogHostState::new(),
        AppSettings::default(),
        None::<DialogAction>,
    )));
    state.borrow_mut().0.open = Some(ActiveDialog::UnsavedChangesPrompt);
    let state_ui = Rc::clone(&state);
    let mut harness = Harness::builder()
        .with_size(Vec2::new(500.0, 240.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = state_ui.borrow_mut();
            let (ref mut h, ref mut s, ref mut last) = *g;
            let act = show_active_dialog(ui, h, s, &cmds, None, &pal, &cat);
            if act.is_some() {
                *last = act;
            }
        });
    harness.run();
    harness.key_press(Key::Escape);
    harness.run();
    assert_eq!(state.borrow().2, Some(DialogAction::UnsavedCancel));
    assert_eq!(state.borrow().0.open, None);
}

#[test]
fn properties_ycbcr_order_matches_aegisub_and_warning_slot_reserves_height() {
    let cat = Catalog::for_locale(Locale::En);
    let pal = theme::palette(ThemeSpec::Dark);
    let cmds = CommandRegistry::new_default();

    let state = Rc::new(RefCell::new((
        DialogHostState::new(),
        AppSettings::default(),
        None::<egui::Rect>,
    )));
    {
        let mut g = state.borrow_mut();
        g.0.open = Some(ActiveDialog::Properties);
        g.0.models.properties.play_res_x = 1280;
        g.0.models.properties.play_res_y = 720;
        g.0.properties_extra.video_loaded = true;
        g.0.properties_extra.video_width = 1280;
        g.0.properties_extra.video_height = 720;
        g.0.properties_extra.video_ycbcr_matrix = "TV.709".to_owned();
        g.0.models.properties.ycbcr_matrix = "TV.709".to_owned();
    }
    let state_ui = Rc::clone(&state);
    let cat_c = cat.clone();
    let pal_c = pal.clone();
    let cmds_c = cmds.clone();
    let mut harness = Harness::builder()
        .with_size(Vec2::new(620.0, 620.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = state_ui.borrow_mut();
            let (ref mut h, ref mut s, ref mut rect_out) = *g;
            let resp = ui.scope(|ui| {
                let _ = show_active_dialog(ui, h, s, &cmds_c, None, &pal_c, &cat_c);
            });
            *rect_out = Some(resp.response.rect);
        });
    harness.run();
    let rect_no_warn = state.borrow().2.expect("rect_no_warn");

    // Trigger mismatch warning -> height must remain identical
    {
        let mut g = state.borrow_mut();
        g.0.properties_extra.video_width = 1920;
        g.0.properties_extra.video_height = 1080;
        g.0.models.properties.ycbcr_matrix = "TV.601".to_owned();
    }
    harness.run();
    let rect_with_warn = state.borrow().2.expect("rect_with_warn");
    assert!(
        (rect_with_warn.height() - rect_no_warn.height()).abs() < 1.0,
        "Properties height must not shift when inline warning appears: {rect_no_warn:?} vs {rect_with_warn:?}"
    );

    // Open YCbCr Matrix combo and verify Aegisub order (...TV.709, PC.709, TV.FCC, PC.FCC, TV.240M, PC.240M)
    harness.get_by_label("YCbCr Matrix:").click();
    harness.run();
    let expected = [
        "None", "TV.601", "PC.601", "TV.709", "PC.709", "TV.FCC", "PC.FCC", "TV.240M", "PC.240M",
    ];
    let mut last_y = f32::NEG_INFINITY;
    for item in expected {
        let node = harness.get_by_label(item);
        let y = node.rect().min.y;
        assert!(
            y > last_y,
            "{item} should appear below previous matrix item"
        );
        last_y = y;
    }

    // Esc with combo open closes only the popup, not the dialog
    harness.key_press(Key::Escape);
    harness.run();
    assert_eq!(state.borrow().0.open, Some(ActiveDialog::Properties));
}

#[test]
fn jump_to_links_frame_and_hms_time_live_focuses_frame_and_enter_jumps() {
    let cat = Catalog::for_locale(Locale::En);
    let pal = theme::palette(ThemeSpec::Dark);
    let cmds = CommandRegistry::new_default();

    let state = Rc::new(RefCell::new((
        DialogHostState::new(),
        AppSettings::default(),
        None::<DialogAction>,
    )));
    {
        let mut g = state.borrow_mut();
        g.0.open = Some(ActiveDialog::JumpTo);
        g.0.models.jump_to.frame = 0;
        g.0.models.jump_to.time_ms = 0;
    }
    let state_ui = Rc::clone(&state);
    let cat_c = cat.clone();
    let pal_c = pal.clone();
    let cmds_c = cmds.clone();
    let mut harness = Harness::builder()
        .with_size(Vec2::new(480.0, 240.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = state_ui.borrow_mut();
            let (ref mut h, ref mut s, ref mut last) = *g;
            let act = show_active_dialog(ui, h, s, &cmds_c, None, &pal_c, &cat_c);
            if act.is_some() {
                *last = act;
            }
        });
    harness.run();

    // Frame field is focused on open
    assert!(harness.get_by_label("Frame:").is_focused());

    // Type 1389 into Frame -> Time updates live to h:mm:ss.cc (0:00:57.93 at 23.976 fps)
    harness.get_by_label("Frame:").type_text("1389");
    harness.run();
    {
        let g = state.borrow();
        assert_eq!(g.0.models.jump_to.frame, 1389);
        assert!(
            harness.query_all_by_value("0:00:57.93").next().is_some(),
            "Time must update live to 0:00:57.93"
        );
    }

    // Tab moves focus to Time field
    harness.key_press(Key::Tab);
    harness.run();
    assert!(harness.get_by_label("Time:").is_focused());

    // Enter jumps immediately
    harness.key_press(Key::Enter);
    harness.run();
    assert_eq!(state.borrow().2, Some(DialogAction::ApplyJumpTo));
}

#[test]
fn vietnamese_locale_localizes_properties_warning_jump_to_and_export_help() {
    let cat = Catalog::for_locale(Locale::Vi);
    let pal = theme::palette(ThemeSpec::Dark);
    let cmds = CommandRegistry::new_default();

    // 1. Properties mismatch warning in Vietnamese
    let state = Rc::new(RefCell::new((
        DialogHostState::new(),
        AppSettings::default(),
    )));
    {
        let mut g = state.borrow_mut();
        g.0.open = Some(ActiveDialog::Properties);
        g.0.models.properties.play_res_x = 1280;
        g.0.models.properties.play_res_y = 720;
        g.0.properties_extra.video_loaded = true;
        g.0.properties_extra.video_width = 1920;
        g.0.properties_extra.video_height = 1080;
        g.0.properties_extra.video_ycbcr_matrix = "TV.709".to_owned();
        g.0.models.properties.ycbcr_matrix = "TV.601".to_owned();
    }
    let state_ui = Rc::clone(&state);
    let cat_c = cat.clone();
    let pal_c = pal.clone();
    let cmds_c = cmds.clone();
    let mut harness = Harness::builder()
        .with_size(Vec2::new(620.0, 620.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            ui.ctx()
                .set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
            let mut g = state_ui.borrow_mut();
            let (ref mut h, ref mut s) = *g;
            let _ = show_active_dialog(ui, h, s, &cmds_c, None, &pal_c, &cat_c);
        });
    harness.run();
    assert!(harness.query_by_label("Tiêu đề:").is_some());
    assert!(harness.query_by_label_contains("Cảnh báo:").is_some());
    assert!(harness.query_by_label_contains("Warning:").is_none());

    // 2. JumpTo invalid frame message in Vietnamese
    state.borrow_mut().0.open = Some(ActiveDialog::JumpTo);
    harness.run();
    assert!(harness.query_by_label("Khung hình:").is_some());
    harness.get_by_label("Khung hình:").type_text("abc");
    harness.run();
    assert!(
        harness
            .query_by_label_contains("Nhập số khung hình")
            .is_some()
    );

    // 3. HelpTopic::Export in Vietnamese
    state.borrow_mut().0.open = Some(ActiveDialog::Help(HelpTopic::Export));
    harness.run();
    assert!(
        harness
            .query_by_label_contains("Trợ giúp Xuất phụ đề")
            .is_some()
    );
}

#[test]
fn w14_6b_ui_160_zero_layout_res_passes_some_zero_to_clear_stale_header() {
    let mut script = ass_core::parse_ass(
        "[Script Info]\nPlayResX: 1920\nPlayResY: 1080\nLayoutResX: 1280\nLayoutResY: 720\n",
    )
    .value;
    let mut props = dialogs_model::PropertiesDialog::default();
    let mut extra = PropertiesExtraState::default();
    extra.load_from_script(&mut props, &script);
    extra.layout_res_x = 0;
    extra.layout_res_y = 0;
    let sp = extra.to_script_properties(&props).expect("valid props");
    assert_eq!(sp.layout_res_x, Some(0));
    assert_eq!(sp.layout_res_y, Some(0));

    let edit = sp.build_edit(&script).expect("build script info edit");
    edit.apply(&mut script).expect("apply edit");
    let reloaded = script_props::ScriptProperties::from_script(&script);
    assert_eq!(reloaded.layout_res_x, None);
    assert_eq!(reloaded.layout_res_y, None);
}

#[test]
fn w14_6b_ui_64_resample_dest_ycbcr_none_stores_some_none() {
    let cat = Catalog::for_locale(Locale::En);
    let pal = theme::palette(ThemeSpec::Dark);
    let cmds = CommandRegistry::new_default();
    let state = Rc::new(RefCell::new((
        DialogHostState::new(),
        AppSettings::default(),
    )));
    {
        let mut g = state.borrow_mut();
        g.0.open = Some(ActiveDialog::Resample);
        g.0.models.resample.ycbcr_matrix = Some("TV.709".to_owned());
    }
    let state_ui = Rc::clone(&state);
    let cat_c = cat.clone();
    let pal_c = pal.clone();
    let cmds_c = cmds.clone();
    let mut harness = Harness::builder()
        .with_size(Vec2::new(620.0, 520.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = state_ui.borrow_mut();
            let (ref mut h, ref mut s) = *g;
            let _ = show_active_dialog(ui, h, s, &cmds_c, None, &pal_c, &cat_c);
        });
    harness.run();
    harness
        .query_all_by_value("TV.709")
        .last()
        .expect("Dest YCbCr combo")
        .click();
    harness.run();
    harness
        .query_all_by_label("None")
        .last()
        .expect("Dest YCbCr None option")
        .click();
    harness.run();

    assert_eq!(
        state.borrow().0.models.resample.ycbcr_matrix.as_deref(),
        Some("None"),
        "selecting Dest YCbCr Matrix 'None' must keep Some(\"None\") rather than None"
    );
}

#[test]
fn w14_6b_ui_184_svg_import_renders_inline_status_msg() {
    let cat = Catalog::for_locale(Locale::En);
    let pal = theme::palette(ThemeSpec::Dark);
    let cmds = CommandRegistry::new_default();
    let state = Rc::new(RefCell::new((
        DialogHostState::new(),
        AppSettings::default(),
    )));
    {
        let mut g = state.borrow_mut();
        g.0.open = Some(ActiveDialog::SvgImport);
        g.0.svg_import.status_msg = Some("SVG parse error: invalid path".to_owned());
    }
    let state_ui = Rc::clone(&state);
    let mut harness = Harness::builder()
        .with_size(Vec2::new(560.0, 480.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = state_ui.borrow_mut();
            let (ref mut h, ref mut s) = *g;
            let _ = show_active_dialog(ui, h, s, &cmds, None, &pal, &cat);
        });
    harness.run();
    assert!(
        harness
            .query_by_label_contains("SVG parse error: invalid path")
            .is_some(),
        "SvgImport dialog must render inline st.status_msg"
    );
}

#[test]
fn w14_6b_ui_31_auto_macro_progress_modal_emits_cancel_on_button() {
    let cat = Catalog::for_locale(Locale::En);
    let prog = Rc::new(RefCell::new((
        ui_dialogs::AutoMacroProgress {
            title: "Running macro".to_owned(),
            task: "Step 1/4".to_owned(),
            progress: Some(0.25),
            cancel_requested: false,
        },
        false,
    )));
    let prog_ui = Rc::clone(&prog);
    let mut harness = Harness::builder()
        .with_size(Vec2::new(480.0, 320.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = prog_ui.borrow_mut();
            if ui_dialogs::show_auto_macro_progress_modal(ui.ctx(), &mut g.0, &cat) {
                g.1 = true;
            }
        });
    harness.run();
    assert!(harness.query_by_label("Step 1/4").is_some());
    harness.get_by_label("Cancel").click();
    harness.run();
    let g = prog.borrow();
    assert!(g.1, "Cancel button must trigger cancel return value");
    assert!(g.0.cancel_requested);
}

/// W22 D17: the YCbCr "None" entry is shown in the UI language ("Không dùng"); the value
/// written to the script stays the ASS keyword "None".
#[test]
fn w22_d17_properties_ycbcr_none_is_localised_but_stored_as_none() {
    let cat = Catalog::for_locale(Locale::Vi);
    let pal = theme::palette(ThemeSpec::Dark);
    let cmds = CommandRegistry::new_default();
    let state = Rc::new(RefCell::new((
        DialogHostState::new(),
        AppSettings::default(),
    )));
    {
        let mut g = state.borrow_mut();
        g.0.open = Some(ActiveDialog::Properties);
        g.0.models.properties.play_res_x = 1280;
        g.0.models.properties.play_res_y = 720;
        g.0.models.properties.ycbcr_matrix = "TV.709".to_owned();
    }
    let state_ui = Rc::clone(&state);
    let mut harness = Harness::builder()
        .with_size(Vec2::new(620.0, 620.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            ui.ctx()
                .set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
            let mut g = state_ui.borrow_mut();
            let (ref mut h, ref mut s) = *g;
            let _ = show_active_dialog(ui, h, s, &cmds, None, &pal, &cat);
        });
    harness.run();
    let ycbcr_lbl = Catalog::for_locale(Locale::Vi)
        .get("dlg-props-ycbcr")
        .expect("vi ycbcr label")
        .to_owned();
    harness.get_by_label(&ycbcr_lbl).click();
    harness.run();
    assert!(
        harness.query_by_label("None").is_none(),
        "the untranslated ASS keyword must not be shown in Vietnamese"
    );
    harness.get_by_label("Không dùng").click();
    harness.run();
    assert_eq!(state.borrow().0.models.properties.ycbcr_matrix, "None");
}
