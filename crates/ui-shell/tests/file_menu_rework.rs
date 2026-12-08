//! Comprehensive File menu rework tests:
//! - Menu item enabled/disabled states (no video / video without subs / video with subs;
//!   Untitled clean / dirty; saved clean / dirty)
//! - New / Exit unsaved-changes prompt vs autosave on / off
//! - Recent submenu keeps 10 entries newest-first and handles missing files
//! - Dialogs open with right values and close via X, Cancel/Close, and Esc
//! - Help dialogs open from Properties, Attachments, and Fonts Collector
//! - Modern File menu icon set renders at 1x, 1.5x, and 2x DPI across Light / Dark / Eye Comfort

#![forbid(unsafe_code)]

use ass_core::{AssEvent, AssTime, EditCommand, ScriptFile};
use document::CommitType;
use egui::{Key, Modifiers, RawInput, Rect, Vec2};
use keyframes::Timecodes;
use playback::Clock;
use std::fs;
use tempfile::tempdir;
use theme::{BaseTheme, ThemeSpec, palette};
use ui_dialogs::{ActiveDialog, HelpTopic};
use ui_shell::AppShell;
use ui_shell::file_menu_state::{MAX_RECENT_FILES, UnsavedPendingAction};
use ui_theme::{FILE_MENU_ICON_COUNT, build_file_menu_icon_atlas};

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

fn mark_dirty(shell: &mut AppShell) {
    let ev = AssEvent::dialogue(
        AssTime::from_cs(0),
        AssTime::from_cs(200),
        "Edited line".to_owned(),
    );
    shell
        .doc
        .commit(
            "edit",
            EditCommand::InsertEvent {
                index: 0,
                event: ev,
            },
            CommitType::TEXT,
        )
        .expect("commit");
}

#[test]
fn save_and_open_from_video_enabled_disabled_states() {
    let mut shell = AppShell::new(ScriptFile::new_default());

    // Untitled clean: Save disabled; no video: Open from Video disabled.
    assert!(!shell.can_save_subtitles());
    assert!(!shell.can_open_subtitles_from_video());

    // Untitled dirty: Save enabled immediately.
    mark_dirty(&mut shell);
    assert!(shell.can_save_subtitles());

    // Saved clean: Save disabled again.
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("saved.ass");
    shell.doc.save_as(&path).expect("save_as");
    assert!(!shell.can_save_subtitles());

    // Saved dirty: Save enabled again.
    mark_dirty(&mut shell);
    assert!(shell.can_save_subtitles());

    // Video loaded WITHOUT subtitle streams: Open from Video stays disabled.
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    shell.attach_video(tc, 1000, vec![0], 1920, 1080);
    shell.file_menu.video_has_subtitles = false;
    assert!(!shell.can_open_subtitles_from_video());

    // Video loaded WITH at least one subtitle stream: Open from Video enabled.
    shell.file_menu.video_has_subtitles = true;
    assert!(shell.can_open_subtitles_from_video());

    // Video closed: Open from Video disabled again even if flag was true.
    shell.detach_video();
    assert!(!shell.can_open_subtitles_from_video());
}

#[test]
fn new_and_exit_prompt_respects_autosave_on_off() {
    // Clean document: neither New nor Exit prompts even with autosave off.
    let mut shell = AppShell::new(ScriptFile::new_default());
    shell.settings.autosave.enabled = false;
    shell.execute_command("subtitle/new");
    assert_eq!(shell.dialogs.open, None);
    assert_eq!(shell.pending_commands, vec!["subtitle/new".to_owned()]);
    shell.pending_commands.clear();

    shell.execute_command("app/exit");
    assert_eq!(shell.dialogs.open, None);
    assert_eq!(shell.pending_commands, vec!["app/exit".to_owned()]);
    shell.pending_commands.clear();

    // Dirty document with autosave OFF: both New and Exit open UnsavedChangesPrompt.
    mark_dirty(&mut shell);
    shell.execute_command("subtitle/new");
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::UnsavedChangesPrompt));
    assert_eq!(
        shell.file_menu.pending_unsaved_action,
        Some(UnsavedPendingAction::NewSubtitles)
    );
    assert_eq!(shell.pending_commands, Vec::<String>::new());

    shell.dialogs.open = None;
    shell.execute_command("app/exit");
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::UnsavedChangesPrompt));
    assert_eq!(
        shell.file_menu.pending_unsaved_action,
        Some(UnsavedPendingAction::Exit)
    );
    assert_eq!(shell.pending_commands, Vec::<String>::new());

    // W7 Item 1: Dirty document with autosave ON MUST still prompt on New and untitled Exit!
    shell.dialogs.open = None;
    shell.settings.autosave.enabled = true;
    shell.execute_command("subtitle/new");
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::UnsavedChangesPrompt));
    assert_eq!(
        shell.file_menu.pending_unsaved_action,
        Some(UnsavedPendingAction::NewSubtitles)
    );
    assert_eq!(shell.pending_commands, Vec::<String>::new());

    shell.dialogs.open = None;
    shell.execute_command("app/exit");
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::UnsavedChangesPrompt));
    assert_eq!(
        shell.file_menu.pending_unsaved_action,
        Some(UnsavedPendingAction::Exit)
    );
    assert_eq!(shell.pending_commands, Vec::<String>::new());
}

#[test]
fn recent_keeps_10_newest_first_and_flags_missing_files() {
    let dir = tempdir().expect("tempdir");
    let mut shell = AppShell::new(ScriptFile::new_default());

    let mut created = Vec::new();
    for i in 0..14usize {
        let p = dir.path().join(format!("ep_{i:02}.ass"));
        fs::write(&p, b"[Script Info]\n").expect("write");
        shell.record_recent_file(p.clone());
        created.push(p);
    }

    assert_eq!(shell.file_menu.recent_files.len(), MAX_RECENT_FILES);
    assert_eq!(MAX_RECENT_FILES, 10);
    assert_eq!(shell.file_menu.recent_files[0], created[13]);
    assert_eq!(shell.file_menu.recent_files[9], created[4]);

    // Re-opening ep_07 moves it to top without duplicating.
    shell.record_recent_file(created[7].clone());
    assert_eq!(shell.file_menu.recent_files.len(), 10);
    assert_eq!(shell.file_menu.recent_files[0], created[7]);

    // Deleting ep_07 marks it as missing in build_recent_entries.
    fs::remove_file(&created[7]).expect("remove");
    let entries = shell.file_menu.build_recent_entries();
    assert_eq!(entries.len(), 10);
    assert!(!entries[0].exists);
    assert!(entries[1].exists);

    // Removing missing entry drops it cleanly.
    shell.file_menu.remove_recent(&created[7]);
    assert_eq!(shell.file_menu.recent_files.len(), 9);
    assert_ne!(shell.file_menu.recent_files[0], created[7]);
}

#[test]
fn file_menu_dialogs_open_and_close_with_esc() {
    let mut shell = AppShell::new(ScriptFile::new_default());
    let ctx = egui::Context::default();
    let base_raw = RawInput {
        screen_rect: Some(Rect::from_min_size(
            egui::Pos2::ZERO,
            Vec2::new(1280.0, 800.0),
        )),
        ..Default::default()
    };

    let dialogs = [
        ActiveDialog::Properties,
        ActiveDialog::Attachments,
        ActiveDialog::FontsCheck,
        ActiveDialog::Export,
        ActiveDialog::OpenAutosave,
        ActiveDialog::Help(HelpTopic::Properties),
        ActiveDialog::Help(HelpTopic::Attachments),
        ActiveDialog::Help(HelpTopic::FontsCollector),
        ActiveDialog::Help(HelpTopic::Export),
        ActiveDialog::UnsavedChangesPrompt,
    ];

    for dlg in dialogs {
        shell.dialogs.open = Some(dlg);
        let mut out = ctx.run_ui(base_raw.clone(), |ui| {
            shell.show(ui, None, None, &ZeroClock);
        });
        out.textures_delta.clear();
        assert_eq!(
            shell.dialogs.open,
            Some(dlg),
            "dialog {dlg:?} stayed open on render"
        );

        let mut esc_raw = base_raw.clone();
        esc_raw.events.push(egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        });
        let mut out2 = ctx.run_ui(esc_raw, |ui| {
            shell.show(ui, None, None, &ZeroClock);
        });
        out2.textures_delta.clear();
        assert_eq!(shell.dialogs.open, None, "dialog {dlg:?} closed on Esc");
    }
}

#[test]
fn modern_file_menu_icons_render_at_1x_1_5x_2x_for_all_themes() {
    let specs = [
        ThemeSpec::Light,
        ThemeSpec::Dark,
        ThemeSpec::EyeComfort {
            base: BaseTheme::Light,
            strength: 50,
        },
        ThemeSpec::EyeComfort {
            base: BaseTheme::Dark,
            strength: 50,
        },
    ];
    for spec in specs {
        let pal = palette(spec);
        for slot_px in [16usize, 24, 32] {
            let img = build_file_menu_icon_atlas(slot_px, &pal);
            assert_eq!(img.size, [slot_px * FILE_MENU_ICON_COUNT, slot_px]);
            let non_transparent = img.pixels.iter().filter(|p| p.a() > 0).count();
            assert!(
                non_transparent > slot_px * FILE_MENU_ICON_COUNT,
                "atlas empty for {spec:?} at {slot_px}px"
            );
        }
    }
}

#[test]
fn open_properties_loads_video_state_and_fonts_collector_detects_untitled() {
    let mut shell = AppShell::new(ScriptFile::new_default());
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    shell.attach_video(tc, 1000, vec![0], 1920, 1080);
    shell.execute_command("subtitle/properties");
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::Properties));
    assert!(shell.dialogs.properties_extra.video_loaded);
    assert_eq!(shell.dialogs.properties_extra.video_width, 1920);
    assert_eq!(shell.dialogs.properties_extra.video_height, 1080);

    shell.execute_command("tool/fonts_collector");
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::FontsCheck));
    assert!(shell.fonts_check.is_untitled);
}

#[test]
fn recent_file_open_routes_through_unsaved_guard_and_cancel_keeps_edits() {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;
    use std::cell::RefCell;
    use std::rc::Rc;

    let dir = tempdir().expect("tempdir");
    let target = dir.path().join("recent_target.ass");
    fs::write(
        &target,
        "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Target line\n",
    )
    .expect("write recent target");

    // 1. Direct command guard on dirty main doc and dirty second sub.
    let mut shell = AppShell::new(ScriptFile::new_default());
    shell.record_recent_file(target.clone());
    mark_dirty(&mut shell);
    shell.file_menu.pending_recent_open = Some(target.clone());
    shell.execute_command("subtitle/open/recent");
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::UnsavedChangesPrompt));
    assert_eq!(
        shell.file_menu.pending_unsaved_action,
        Some(UnsavedPendingAction::OpenRecent(target.clone()))
    );
    assert_eq!(shell.pending_commands, [] as [String; 0]);

    let mut shell_sec = AppShell::new(ScriptFile::new_default());
    shell_sec.file_menu.second_sub_dirty = true;
    shell_sec.file_menu.pending_recent_open = Some(target.clone());
    shell_sec.execute_command("subtitle/open/recent");
    assert_eq!(
        shell_sec.dialogs.open,
        Some(ActiveDialog::UnsavedChangesPrompt)
    );
    assert_eq!(
        shell_sec.file_menu.pending_unsaved_action,
        Some(UnsavedPendingAction::OpenRecent(target.clone()))
    );

    // 2. UI menu click: File -> Recent -> entry opens UnsavedChangesPrompt, Cancel preserves edit.
    let ui_shell = Rc::new(RefCell::new(AppShell::new(ScriptFile::new_default())));
    {
        let mut s = ui_shell.borrow_mut();
        s.record_recent_file(target.clone());
        mark_dirty(&mut s);
    }
    let s_ui = Rc::clone(&ui_shell);
    let mut inited = false;
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut s = s_ui.borrow_mut();
            if !inited {
                s.theme.install_fonts(ui.ctx());
                inited = true;
            }
            s.show(ui, None, None, &ZeroClock);
        });
    harness.run_steps(2);

    harness.get_by_label("File").click();
    harness.run();
    harness.get_by_label("Recent").hover();
    harness.run();
    harness.get_by_label_contains("recent_target.ass").click();
    harness.run_steps(2);

    assert_eq!(
        ui_shell.borrow().dialogs.open,
        Some(ActiveDialog::UnsavedChangesPrompt)
    );
    assert_eq!(
        ui_shell.borrow().file_menu.pending_unsaved_action,
        Some(UnsavedPendingAction::OpenRecent(target))
    );
    assert_eq!(ui_shell.borrow().pending_commands, [] as [String; 0]);

    // Cancel keeps dirty edits intact.
    harness.get_by_label("Cancel").click();
    harness.run();
    assert_eq!(ui_shell.borrow().dialogs.open, None);
    assert!(ui_shell.borrow().doc.is_dirty());
}

#[test]
fn set_locale_vi_updates_settings_language_and_modal_close_button_has_no_english_leak() {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;
    use i18n_catalog::Locale;
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(ass_core::AssEvent::dialogue(
            ass_core::AssTime::ZERO,
            ass_core::AssTime::from_cs(200),
            "Xin chào".to_owned(),
        ));
    let shell = Rc::new(RefCell::new(AppShell::new(script)));
    {
        let mut s = shell.borrow_mut();
        s.set_locale(Locale::Vi);
        assert_eq!(s.settings.general.language, "vi_VN");
        s.doc.set_selection(Some(0), &[0]);
        s.dialogs.open = Some(ActiveDialog::Properties);
    }

    let s_ui = Rc::clone(&shell);
    let mut inited = false;
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            ui.ctx()
                .set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
            let mut s = s_ui.borrow_mut();
            if !inited {
                s.theme.install_fonts(ui.ctx());
                inited = true;
            }
            s.show(ui, None, None, &ZeroClock);
        });
    harness.run_steps(2);

    // No English leaks on toolbar, editbox, or modal [X] close button in Vietnamese locale.
    assert!(harness.query_by_label("Close window").is_none());
    assert!(harness.query_by_label("Đóng cửa sổ").is_some());
    assert!(harness.query_by_label("Preferences").is_none());
    assert!(harness.query_all_by_label("Tùy chọn").next().is_some());
    assert!(harness.query_by_label("Time").is_none());
    assert!(harness.query_all_by_label("Thời gian").next().is_some());
    assert!(harness.query_by_label("Auto Save").is_none());
    assert!(harness.query_by_label("Tự động lưu").is_none());

    // Clicking custom [X] closes modal on first click.
    harness.get_by_label("Đóng cửa sổ").click();
    harness.run();
    assert_eq!(shell.borrow().dialogs.open, None);

    // Auto-Save toggle moved cleanly into Edit ("Chỉnh sửa") menu (and NOT in File "Tệp" menu) with Vietnamese label.
    harness.get_by_label("Tệp").click();
    harness.run();
    assert!(harness.query_by_label("Tự động lưu").is_none());
    harness.key_press(Key::Escape);
    harness.run();

    harness
        .query_all_by_label("Chỉnh sửa")
        .next()
        .expect("Chỉnh sửa menu")
        .click();
    harness.run();
    assert!(harness.query_by_label("Auto-Save on Close").is_none());
    assert!(harness.query_by_label("Tự động lưu khi đóng").is_some());
}

#[test]
fn modal_footer_buttons_are_right_aligned_and_min_sized_at_1x_and_2x_dpi() {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;
    use std::cell::RefCell;
    use std::rc::Rc;

    for ppp in [1.0_f32, 2.0_f32] {
        let shell = Rc::new(RefCell::new(AppShell::new(ScriptFile::new_default())));
        shell.borrow_mut().dialogs.open = Some(ActiveDialog::Properties);
        let s_ui = Rc::clone(&shell);
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(1280.0, 800.0))
            .with_pixels_per_point(ppp)
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut s = s_ui.borrow_mut();
                if !inited {
                    s.theme.install_fonts(ui.ctx());
                    inited = true;
                }
                s.show(ui, None, None, &ZeroClock);
            });
        harness.run_steps(2);

        let ok_r = harness.get_by_label("OK").rect();
        let cancel_r = harness.get_by_label("Cancel").rect();
        let help_r = harness
            .get_all_by_label("Help")
            .max_by(|a, b| a.rect().center().y.total_cmp(&b.rect().center().y))
            .expect("footer Help button")
            .rect();
        assert!(
            ok_r.width() >= 77.5 && ok_r.height() >= 24.5,
            "ok_r={ok_r:?} ppp={ppp}"
        );
        assert!(
            cancel_r.width() >= 77.5 && cancel_r.height() >= 24.5,
            "cancel_r={cancel_r:?} ppp={ppp}"
        );
        assert!(
            ok_r.min.x < cancel_r.min.x && cancel_r.min.x < help_r.min.x,
            "order mismatch at ppp={ppp}: ok={ok_r:?}, cancel={cancel_r:?}, help={help_r:?}"
        );
        assert!(
            ok_r.center().x >= 640.0,
            "footer must sit on right half of centered modal at ppp={ppp}: ok={ok_r:?}"
        );
    }
}

#[test]
fn unsaved_changes_prompt_footer_is_right_aligned_and_handles_enter_and_dont_save() {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;
    use std::cell::RefCell;
    use std::rc::Rc;

    let shell = Rc::new(RefCell::new(AppShell::new(ScriptFile::new_default())));
    {
        let mut s = shell.borrow_mut();
        s.dialogs.open = Some(ActiveDialog::UnsavedChangesPrompt);
        s.file_menu.pending_unsaved_action = Some(UnsavedPendingAction::NewSubtitles);
    }
    let s_ui = Rc::clone(&shell);
    let mut inited = false;
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut s = s_ui.borrow_mut();
            if !inited {
                s.theme.install_fonts(ui.ctx());
                inited = true;
            }
            s.show(ui, None, None, &ZeroClock);
        });
    harness.run_steps(2);

    let save_r = harness.get_by_label("Save").rect();
    let dont_save_r = harness.get_by_label("Don't Save").rect();
    let cancel_r = harness.get_by_label("Cancel").rect();
    assert!(save_r.width() >= 77.5 && save_r.height() >= 24.5);
    assert!(
        save_r.min.x < dont_save_r.min.x && dont_save_r.min.x < cancel_r.min.x,
        "footer order broken: save={save_r:?}, dont_save={dont_save_r:?}, cancel={cancel_r:?}"
    );
    assert!(
        save_r.center().x >= 600.0,
        "Unsaved Changes footer must be right-aligned: save={save_r:?}"
    );

    // Don't Save advances the pending File action cleanly.
    harness.get_by_label("Don't Save").click();
    harness.run();
    assert_eq!(shell.borrow().dialogs.open, None);
    assert!(
        shell
            .borrow()
            .pending_commands
            .iter()
            .any(|c| c == "subtitle/new")
    );

    // Re-open and press Enter -> emits save_and_continue.
    {
        let mut s = shell.borrow_mut();
        s.pending_commands.clear();
        s.dialogs.open = Some(ActiveDialog::UnsavedChangesPrompt);
        s.file_menu.pending_unsaved_action = Some(UnsavedPendingAction::Exit);
    }
    harness.run();
    harness.key_press(Key::Enter);
    harness.run();
    assert_eq!(shell.borrow().dialogs.open, None);
    assert!(
        shell
            .borrow()
            .pending_commands
            .iter()
            .any(|c| c == "file/unsaved/save_and_continue")
    );
}

#[test]
fn file_menu_auto_save_checkbox_syncs_editbox_and_save_on_close_setting() {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;
    use std::cell::RefCell;
    use std::rc::Rc;

    let shell = Rc::new(RefCell::new(AppShell::new(ScriptFile::new_default())));
    assert!(shell.borrow().editbox.auto_save);
    assert!(shell.borrow().settings.general.save_on_close);

    let s_ui = Rc::clone(&shell);
    let mut inited = false;
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut s = s_ui.borrow_mut();
            if !inited {
                s.theme.install_fonts(ui.ctx());
                inited = true;
            }
            s.show(ui, None, None, &ZeroClock);
        });
    harness.run_steps(2);

    // Auto-Save on Close must not appear directly on the main screen.
    assert!(harness.query_by_label("Auto Save").is_none());
    assert!(harness.query_by_label("Auto-Save on Close").is_none());

    harness.get_by_label("Edit").click();
    harness.run();
    harness.get_by_label("Auto-Save on Close").click();
    harness.run();
    assert!(!shell.borrow().editbox.auto_save);
    assert!(!shell.borrow().settings.general.save_on_close);

    harness.get_by_label("Edit").click();
    harness.run();
    harness.get_by_label("Auto-Save on Close").click();
    harness.run();
    assert!(shell.borrow().editbox.auto_save);
    assert!(shell.borrow().settings.general.save_on_close);
}

#[test]
fn command_palette_uses_modal_chrome_and_fast_startup_fonts_install_without_blocking() {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;
    use std::cell::RefCell;
    use std::rc::Rc;

    let shell = Rc::new(RefCell::new(AppShell::new(ScriptFile::new_default())));
    {
        let mut s = shell.borrow_mut();
        s.enable_fast_startup_fonts();
        s.command_palette_open = true;
    }

    let s_ui = Rc::clone(&shell);
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            s_ui.borrow_mut().show(ui, None, None, &ZeroClock);
        });
    harness.run_steps(3);

    // Command Palette now uses unified modal [X] close chrome + right-aligned [Close] footer.
    let close_r = harness.get_by_label("Close").rect();
    assert!(close_r.width() >= 77.5 && close_r.center().x >= 640.0);
    harness.get_by_label("Close window").click();
    harness.run();
    assert!(!shell.borrow().command_palette_open);
}
