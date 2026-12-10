//! Round 2 W5 audit tests:
//! - Bug 4a (Equalizer close + no command requeue loop on audio/equalizer & playback/speed_*)
//! - Full dialog/window close audit across all 28 `ActiveDialog` variants + Command Palette
//!   (Window X button, Close/Cancel button, and `Esc` key)
//! - Aegisub pre-population on open (Karaoke Templater counts, Script Properties, Jump To)
//! - Zero-cost AccessKit toolbar button exposure (all 29 buttons)

use ass_core::ScriptFile;
use egui::{Key, Vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use keyframes::Timecodes;
use playback::{Clock, PlaybackConfig, PlaybackController};
use std::cell::RefCell;
use std::rc::Rc;
use ui_dialogs::ActiveDialog;
use ui_shell::AppShell;

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

fn make_rich_script() -> ScriptFile {
    ass_core::parse_ass(
        "[Script Info]\n\
         Title: W5 Audit Episode\n\
         ScriptType: v4.00+\n\
         PlayResX: 1920\n\
         PlayResY: 1080\n\
         WrapStyle: 2\n\
         ScaledBorderAndShadow: no\n\
         YCbCr Matrix: TV.709\n\n\
         [V4+ Styles]\n\
         Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
         [Events]\n\
         Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,x = 1\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,{\\pos($center,$middle)}\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line,{\\fad(100,100)}\n\
         Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,karaoke,{\\k50}La {\\k50}la\n",
    )
    .value
}

fn make_harness(shell: &Rc<RefCell<AppShell>>) -> Harness<'static> {
    let shell_ui = Rc::clone(shell);
    let mut ctx_fonts_installed = false;
    Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        // Hovering/clicking spring-animated toolbar buttons under AccessKit settles in ~11 steps.
        .with_max_steps(16)
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut s = shell_ui.borrow_mut();
            if !ctx_fonts_installed {
                s.theme.install_fonts(ui.ctx());
                ctx_fonts_installed = true;
            }
            s.show(ui, None, None, &ZeroClock);
        })
}

/// All 31 `ActiveDialog` variants paired with their non-destructive Close/Cancel button label.
const ALL_DIALOGS: &[(ActiveDialog, &str)] = &[
    (ActiveDialog::ShiftTimes, "Cancel"),
    (ActiveDialog::TimingPostProcessor, "Cancel"),
    (ActiveDialog::Find, "Cancel"),
    (ActiveDialog::FindReplace, "Cancel"),
    (ActiveDialog::SelectLines, "Cancel"),
    (ActiveDialog::Resample, "Cancel"),
    (ActiveDialog::StylingAssistant, "Cancel"),
    (ActiveDialog::TranslationAssistant, "Cancel"),
    (ActiveDialog::StyleManager, "Close"),
    (ActiveDialog::StyleEditor, "Cancel"),
    (ActiveDialog::Properties, "Cancel"),
    (ActiveDialog::FontsCheck, "Cancel"),
    (ActiveDialog::JumpTo, "Cancel"),
    (ActiveDialog::Preferences, "Cancel"),
    (ActiveDialog::Hotkeys, "Cancel"),
    (ActiveDialog::MkvImport, "Cancel"),
    (ActiveDialog::CrashRecovery, "Cancel"),
    (ActiveDialog::MismatchPrompt, "Keep As Is"),
    (ActiveDialog::About, "Close"),
    (ActiveDialog::LogWindow, "Close"),
    (ActiveDialog::HlouisSelectByStyle, "Cancel"),
    (ActiveDialog::HlouisCleanWhitespace, "Cancel"),
    (ActiveDialog::KaraokeTemplater, "Close"),
    (ActiveDialog::TemplateDoctor, "Close"),
    (ActiveDialog::Attachments, "Close"),
    (ActiveDialog::ChooseEncoding, "Cancel"),
    (ActiveDialog::PasteOver, "Cancel"),
    (ActiveDialog::SortLines, "Cancel"),
    (ActiveDialog::VideoDetails, "OK"),
    (ActiveDialog::DummyVideo, "Cancel"),
    (ActiveDialog::Export, "Cancel"),
    (ActiveDialog::AudioEqualizer, "Close"),
    (ActiveDialog::FadeWorks, "Cancel"),
    (ActiveDialog::BlurGlow, "Cancel"),
    (ActiveDialog::MotionTracker, "Close"),
    (ActiveDialog::ClipShape, "Cancel"),
    (ActiveDialog::SvgImport, "Cancel"),
    (ActiveDialog::AutomationManager, "Close"),
    (
        ActiveDialog::Help(ui_dialogs::HelpTopic::Automation),
        "Close",
    ),
    (ActiveDialog::ChooseAudioTrack, "Cancel"),
    (ActiveDialog::CustomAspectRatio, "Cancel"),
];

#[test]
fn bug_4a_audio_equalizer_and_speed_commands_do_not_requeue_and_eq_closes_all_ways() {
    let shell = Rc::new(RefCell::new(AppShell::new(make_rich_script())));
    {
        let mut s = shell.borrow_mut();
        s.execute_command("playback/speed_up");
        s.execute_command("playback/speed_down");
        s.execute_command("playback/speed_reset");
        assert!(
            s.pending_commands.is_empty(),
            "playback speed commands must not requeue into pending_commands: {:?}",
            s.pending_commands
        );

        s.execute_command("audio/equalizer");
        assert_eq!(s.dialogs.open, Some(ActiveDialog::AudioEqualizer));
        assert!(
            s.pending_commands.is_empty(),
            "audio/equalizer must not push itself to pending_commands (caused infinite reopen loop)"
        );
    }

    // 1. Close via Close button and confirm it stays closed on subsequent frames.
    {
        let mut harness = make_harness(&shell);
        harness.run();
        harness
            .get_by_role_and_label(egui::accesskit::Role::Button, "Close")
            .click();
        harness.run();
        harness.run();
        assert_eq!(shell.borrow().dialogs.open, None);
    }

    // 2. Reopen and close via window X button.
    {
        shell.borrow_mut().execute_command("audio/equalizer");
        assert_eq!(
            shell.borrow().dialogs.open,
            Some(ActiveDialog::AudioEqualizer)
        );
        let mut harness = make_harness(&shell);
        harness.run();
        harness
            .get_by_role_and_label(egui::accesskit::Role::Button, "Close window")
            .click();
        harness.run();
        harness.run();
        assert_eq!(shell.borrow().dialogs.open, None);
    }

    // 3. Reopen and close via Escape key.
    {
        shell.borrow_mut().execute_command("audio/equalizer");
        assert_eq!(
            shell.borrow().dialogs.open,
            Some(ActiveDialog::AudioEqualizer)
        );
        let mut harness = make_harness(&shell);
        harness.run();
        harness.key_press(Key::Escape);
        harness.run();
        harness.run();
        assert_eq!(shell.borrow().dialogs.open, None);
    }
}

#[test]
fn all_28_dialogs_close_via_window_x_close_button_and_escape() {
    let mut failures = Vec::new();
    for &(dlg, close_btn_label) in ALL_DIALOGS {
        // 1. Window X button
        {
            let shell = Rc::new(RefCell::new(AppShell::new(make_rich_script())));
            {
                let mut s = shell.borrow_mut();
                s.style_editor.return_to_manager = false;
                s.dialogs.open = Some(dlg);
            }
            let mut harness = make_harness(&shell);
            harness.run();
            let close_node =
                harness.get_by_role_and_label(egui::accesskit::Role::Button, "Close window");
            let rect_before = close_node.rect();
            close_node.click();
            harness.run();
            if shell.borrow().dialogs.open.is_some() {
                let rect_after = harness
                    .query_by_role_and_label(egui::accesskit::Role::Button, "Close window")
                    .map(|n| n.rect());
                failures.push(format!(
                    "{dlg:?} X button failed (before={rect_before:?}, after={rect_after:?})"
                ));
            }
        }

        // 2. Close / Cancel button
        {
            let shell = Rc::new(RefCell::new(AppShell::new(make_rich_script())));
            {
                let mut s = shell.borrow_mut();
                s.style_editor.return_to_manager = false;
                s.dialogs.open = Some(dlg);
            }
            let mut harness = make_harness(&shell);
            harness.run();
            if let Some(btn) =
                harness.query_by_role_and_label(egui::accesskit::Role::Button, close_btn_label)
            {
                btn.click();
                harness.run();
                if shell.borrow().dialogs.open.is_some() {
                    failures.push(format!("{dlg:?} '{close_btn_label}' click did not close"));
                }
            } else {
                failures.push(format!("{dlg:?} missing '{close_btn_label}' button"));
            }
        }

        // 3. Escape key
        {
            let shell = Rc::new(RefCell::new(AppShell::new(make_rich_script())));
            {
                let mut s = shell.borrow_mut();
                s.style_editor.return_to_manager = false;
                s.dialogs.open = Some(dlg);
            }
            let mut harness = make_harness(&shell);
            harness.run();
            harness.key_press(Key::Escape);
            harness.run();
            if shell.borrow().dialogs.open.is_some() {
                failures.push(format!("{dlg:?} Escape key did not close"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "Dialog close audit failures:\n{}",
        failures.join("\n")
    );
}

#[test]
fn escape_respects_style_editor_return_to_manager_and_hotkey_capture() {
    // StyleEditor with return_to_manager = true returns to StyleManager on Esc.
    {
        let shell = Rc::new(RefCell::new(AppShell::new(make_rich_script())));
        {
            let mut s = shell.borrow_mut();
            s.style_editor.return_to_manager = true;
            s.dialogs.open = Some(ActiveDialog::StyleEditor);
        }
        let mut harness = make_harness(&shell);
        harness.run();
        harness.key_press(Key::Escape);
        harness.run();
        assert_eq!(
            shell.borrow().dialogs.open,
            Some(ActiveDialog::StyleManager),
            "Esc in StyleEditor should return to StyleManager when return_to_manager is true"
        );
    }

    // Preferences while capturing a hotkey must NOT close on Esc.
    {
        let shell = Rc::new(RefCell::new(AppShell::new(make_rich_script())));
        {
            let mut s = shell.borrow_mut();
            s.dialogs.open = Some(ActiveDialog::Preferences);
            s.prefs_dialog.hotkey_editor.capturing = true;
        }
        let mut harness = make_harness(&shell);
        harness.run();
        harness.key_press(Key::Escape);
        harness.run();
        assert_eq!(
            shell.borrow().dialogs.open,
            Some(ActiveDialog::Preferences),
            "Esc must cancel hotkey capture, not close Preferences"
        );
    }
}

#[test]
fn command_palette_closes_via_window_x_and_escape() {
    // 1. Window X button
    {
        let shell = Rc::new(RefCell::new(AppShell::new(make_rich_script())));
        shell.borrow_mut().command_palette_open = true;
        let mut harness = make_harness(&shell);
        harness.run();
        let close_node =
            harness.get_by_role_and_label(egui::accesskit::Role::Button, "Close window");
        let rect = close_node.rect();
        close_node.click();
        harness.run();
        assert!(
            !shell.borrow().command_palette_open,
            "Command Palette should close via Window X button (rect={rect:?})"
        );
    }

    // 2. Escape key
    {
        let shell = Rc::new(RefCell::new(AppShell::new(make_rich_script())));
        shell.borrow_mut().command_palette_open = true;
        let mut harness = make_harness(&shell);
        harness.run();
        harness.key_press(Key::Escape);
        harness.run();
        assert!(
            !shell.borrow().command_palette_open,
            "Command Palette should close via Escape key"
        );
    }
}

#[test]
fn aegisub_dialogs_prepopulate_real_counts_properties_and_jump_to() {
    // Empty script -> karaoke counts must be 0, 0.
    let mut empty_shell = AppShell::new(ScriptFile::new_default());
    empty_shell.execute_command("automation/kara_templater");
    assert_eq!(
        empty_shell.dialogs.open,
        Some(ActiveDialog::KaraokeTemplater)
    );
    assert_eq!(empty_shell.dialogs.kara_template_count, 0);
    assert_eq!(empty_shell.dialogs.kara_code_count, 0);

    // Rich script -> real karaoke counts (2 templates, 1 code line), real Script Properties, real Jump To.
    let mut shell = AppShell::new(make_rich_script());
    shell.execute_command("automation/kara_templater");
    assert_eq!(shell.dialogs.kara_template_count, 2);
    assert_eq!(shell.dialogs.kara_code_count, 1);

    shell.execute_command("subtitle/properties");
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::Properties));
    assert_eq!(shell.dialogs.models.properties.title, "W5 Audit Episode");
    assert_eq!(shell.dialogs.models.properties.play_res_x, 1920);
    assert_eq!(shell.dialogs.models.properties.play_res_y, 1080);
    assert_eq!(shell.dialogs.models.properties.wrap_style, 2);
    assert!(!shell.dialogs.models.properties.scaled_border_and_shadow);
    assert_eq!(shell.dialogs.models.properties.ycbcr_matrix, "TV.709");

    // Attach playback controller and verify video/jump pre-populates frame, time, total_frames.
    let mut pb = PlaybackController::new(
        Timecodes::from_cfr(24, 1).expect("cfr"),
        60_000,
        Vec::new(),
        PlaybackConfig::default(),
    );
    pb.seek_time_ms(4_000);
    shell.playback = Some(pb);
    shell.video_details.frame_count = 1440;
    shell.execute_command("video/jump");
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::JumpTo));
    assert_eq!(shell.dialogs.models.jump_to.total_frames, 1440);
    assert_eq!(shell.dialogs.models.jump_to.time_ms, 4_000);
    assert!(shell.dialogs.models.jump_to.frame > 0);
}

#[test]
fn toolbar_buttons_expose_accesskit_labels_and_invoke_commands() {
    let shell = Rc::new(RefCell::new(AppShell::new(make_rich_script())));
    let mut harness = make_harness(&shell);
    harness.run();

    // Spot-check buttons across the 27-icon, 7-cluster main toolbar (W18-UI-12).
    for label in [
        "New subtitles (Ctrl+N)",
        "Open subtitles (Ctrl+O)",
        "Save subtitles (Ctrl+S)",
        "Jump to... (Ctrl+G)",
        "Jump Video to Start (Ctrl+1)",
        "Snap Start to Video (Ctrl+3)",
        "Shift to Current Frame (Ctrl+6)",
        "Shift Times (Ctrl+I)",
        "Timing Post-Processor",
        "Save Video Screenshot (with Subtitles)",
        "Save Raw Video Frame (without Subtitles)",
        "Undo (Ctrl+Z)",
        "Find & Replace (Ctrl+H)",
        "Styles Manager",
        "Script Properties",
        "Fonts Collector",
        "Spell Checker",
        "Resample Resolution",
        "Automation Manager",
        "Apply Karaoke Template",
        "Sign & Motion Tracker",
        "Cycle Tag Hiding Mode: Simplify Tags",
        "Preferences (Alt+O)",
    ] {
        let _ = harness.get_by_role_and_label(egui::accesskit::Role::Button, label);
    }

    // Clicking button #24 via AccessKit cycles Simplify Tags -> Hide Tags -> Show Tags -> Simplify Tags.
    harness
        .get_by_role_and_label(
            egui::accesskit::Role::Button,
            "Cycle Tag Hiding Mode: Simplify Tags",
        )
        .click();
    harness.run();
    let _ = harness.get_by_role_and_label(
        egui::accesskit::Role::Button,
        "Cycle Tag Hiding Mode: Hide Tags",
    );
    harness
        .get_by_role_and_label(
            egui::accesskit::Role::Button,
            "Cycle Tag Hiding Mode: Hide Tags",
        )
        .click();
    harness.run();
    let _ = harness.get_by_role_and_label(
        egui::accesskit::Role::Button,
        "Cycle Tag Hiding Mode: Show Tags",
    );
    harness
        .get_by_role_and_label(
            egui::accesskit::Role::Button,
            "Cycle Tag Hiding Mode: Show Tags",
        )
        .click();
    harness.run();
    let _ = harness.get_by_role_and_label(
        egui::accesskit::Role::Button,
        "Cycle Tag Hiding Mode: Simplify Tags",
    );

    // Clicking the Preferences toolbar button via AccessKit opens the Preferences dialog.
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Preferences (Alt+O)")
        .click();
    harness.run();
    assert_eq!(shell.borrow().dialogs.open, Some(ActiveDialog::Preferences));
}

#[test]
// One end-to-end walk of the whole AccessKit tree (grid, edit box, toolbar, dialog); splitting it would rebuild the app per part.
#[allow(clippy::too_many_lines)]
fn accesskit_tree_200_lines_exposes_grid_editbox_toolbar_and_dialog() {
    use std::fmt::Write as _;

    let mut ass = String::from(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
         [V4+ Styles]\n\
         Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, \
         Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, \
         Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
         [Events]\n\
         Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    for i in 0..200usize {
        let s_sec = i * 2;
        let e_sec = s_sec + 2;
        let _ = writeln!(
            ass,
            "Dialogue: 0,0:{:02}:{:02}.00,0:{:02}:{:02}.00,Default,Actor{i},0,0,0,,Line text {i}",
            s_sec / 60,
            s_sec % 60,
            e_sec / 60,
            e_sec % 60,
        );
    }

    let mut sh = AppShell::new(ass_core::parse_ass(&ass).value);
    sh.doc.set_selection(Some(0), &[0]);
    sh.grid.model.click(0);
    sh.dialogs.open = Some(ActiveDialog::ShiftTimes);
    let shell = Rc::new(RefCell::new(sh));

    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let raw_input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::Vec2::new(1280.0, 800.0),
        )),
        ..Default::default()
    };

    // Run two frames so edit box syncs active line and AccessKit tree is populated.
    let mut tree_update = None;
    for _ in 0..2 {
        let mut out = ctx.run_ui(raw_input.clone(), |ui| {
            shell.borrow_mut().show(ui, None, None, &ZeroClock);
        });
        out.textures_delta.clear();
        tree_update = out.platform_output.accesskit_update;
    }

    let update = tree_update.expect("AccessKit tree update must be emitted when enabled");
    let nodes = &update.nodes;

    // 1. Subtitle Grid table + visible rows (start, end, style, text, selected state).
    let table_node = nodes
        .iter()
        .find(|(_, n)| {
            n.role() == egui::accesskit::Role::Table && n.label() == Some("Subtitle Grid")
        })
        .expect("Subtitle Grid Role::Table node missing");
    assert_eq!(table_node.1.row_count(), Some(200));

    let rows: Vec<_> = nodes
        .iter()
        .filter(|(_, n)| n.role() == egui::accesskit::Role::Row)
        .collect();
    assert!(!rows.is_empty(), "expected visible grid Role::Row nodes");
    let first_row = rows
        .iter()
        .find(|(_, n)| n.label().is_some_and(|l| l.contains("Line text 0")))
        .expect("first visible row missing from AccessKit tree");
    let first_row_label = first_row.1.label().unwrap_or("");
    assert!(
        first_row_label.contains("0:00:00.00"),
        "missing start: {first_row_label}"
    );
    assert!(
        first_row_label.contains("0:00:02.00"),
        "missing end: {first_row_label}"
    );
    assert!(
        first_row_label.contains("Default"),
        "missing style: {first_row_label}"
    );
    assert_eq!(first_row.1.is_selected(), Some(true));

    // 2. Edit box editable text with current active line value.
    let edit_node = nodes
        .iter()
        .find(|(_, n)| {
            n.role() == egui::accesskit::Role::MultilineTextInput
                && n.label() == Some("Subtitle Text")
        })
        .expect("Subtitle Text edit box node missing");
    assert_eq!(edit_node.1.value(), Some("Line text 0"));

    // 3. Toolbar button exposed with accessible label.
    assert!(
        nodes.iter().any(|(_, n)| {
            n.role() == egui::accesskit::Role::Button && n.label() == Some("Shift Times (Ctrl+I)")
        }),
        "Toolbar Shift Times button missing from AccessKit tree"
    );

    // 4. Open Shift Times dialog controls exposed (OK / Cancel buttons + radio/input fields).
    assert!(
        nodes
            .iter()
            .any(|(_, n)| n.role() == egui::accesskit::Role::Button && n.label() == Some("OK")),
        "Shift Times OK button missing from AccessKit tree"
    );
    assert!(
        nodes
            .iter()
            .any(|(_, n)| n.role() == egui::accesskit::Role::Button && n.label() == Some("Cancel")),
        "Shift Times Cancel button missing from AccessKit tree"
    );
}
