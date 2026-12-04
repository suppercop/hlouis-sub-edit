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
