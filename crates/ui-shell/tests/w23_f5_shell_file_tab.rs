//! RED/GREEN regression suite for W23 Subagent F5 `ui-shell` File-tab closeout items:
//! `FILE-NEW-01`, `FILE-NEW-07` (MRU path normalization/dedup + live File menu shortcuts),
//! `Item C` (frame + modal-picker deduplication), `FILE-NEW-08` (Fonts Collector / Attachments
//! modal resets), and `FILE-NEW-09` (localized combined unsaved prompt conjunction).

use ass_core::{AssEvent, AssTime, ScriptFile};
use commands::{HotkeyContext, KeyChord};
use egui::{Key, Modifiers, Pos2, RawInput, Rect, Shape, Vec2};
use i18n_catalog::Locale;
use playback::Clock;
use std::fs;
use tempfile::tempdir;
use ui_audio::KaraokeTimingController;
use ui_dialogs::ActiveDialog;
use ui_dialogs_extra::FontsLogLine;
use ui_shell::AppShell;

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

fn base_raw() -> RawInput {
    RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
        ..Default::default()
    }
}

fn collect_text_shapes_and_positions(
    clipped: &[egui::epaint::ClippedShape],
) -> Vec<(String, Rect)> {
    fn visit(shape: &Shape, out: &mut Vec<(String, Rect)>) {
        match shape {
            Shape::Text(ts) => {
                out.push((
                    ts.galley.text().to_owned(),
                    Rect::from_min_size(ts.pos, ts.galley.size()),
                ));
            }
            Shape::Vec(items) => {
                for s in items {
                    visit(s, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for cs in clipped {
        visit(&cs.shape, &mut out);
    }
    out
}

fn make_single_line_script(text: &str) -> (ScriptFile, AssEvent) {
    let mut script = ScriptFile::new_default();
    let ev = AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(200), text.to_owned());
    script.ensure_events_section_mut().push_event(ev.clone());
    (script, ev)
}

#[test]
fn file_new_01_properties_attachments_fonts_and_export_flush_editbox_and_karaoke() {
    // 1. `subtitle/properties`, `tool/fonts_collector`, and `subtitle/attachment` must flush
    // uncommitted EditBox text before reading `self.doc.script()`.
    for (cmd_id, label) in [
        ("subtitle/properties", "FlushedPropertiesText"),
        ("tool/fonts_collector", "{\\fnUncommittedFont}Hello"),
        ("subtitle/attachment", "FlushedAttachmentsText"),
    ] {
        let (script, _) = make_single_line_script("Initial");
        let mut shell = AppShell::new(script);
        shell.doc.amend_text(0, "typing", label).expect("amend");
        assert!(shell.doc.amended_text_line().is_some());

        shell.execute_command(cmd_id);

        assert!(
            shell.doc.amended_text_line().is_none(),
            "{cmd_id} must flush EditBox amend before opening dialog"
        );
        let committed = shell.doc.script().events().next().expect("ev").text();
        assert_eq!(committed, label, "{cmd_id} failed to commit text");
    }

    // 2. `subtitle/export` must commit/guard dirty karaoke split instead of exporting stale `\k`.
    let (script, ev) = make_single_line_script("Hello world");
    let mut shell = AppShell::new(script);
    let mut kara = KaraokeTimingController::from_event(0, &ev);
    kara.split_at(0, 5).expect("split karaoke syllable");
    assert!(kara.is_dirty());
    shell.karaoke = Some(kara);

    shell.execute_command("subtitle/export");

    let exported_text = shell.doc.script().events().next().expect("ev").text();
    assert!(
        exported_text.contains(r"{\k") && exported_text.contains("world"),
        "subtitle/export must commit dirty karaoke split before reading doc, got {exported_text:?}"
    );
}

#[test]
fn file_new_07_recent_dedups_alias_case_and_uses_live_menu_shortcuts() {
    // 1. MRU deduplication handles relative `..`, slash, and case variants on Windows.
    let dir = tempdir().expect("tempdir");
    let sub_dir = dir.path().join("Sub");
    fs::create_dir(&sub_dir).expect("mkdir");
    let canonical_target = sub_dir.join("Ep01.ass");
    fs::write(&canonical_target, "[Script Info]\nScriptType: v4.00+\n").expect("write");

    let dotdot_alias = dir
        .path()
        .join("Sub")
        .join("..")
        .join("sub")
        .join("ep01.ASS");
    let mut shell = AppShell::new(ScriptFile::new_default());
    shell.record_recent_file(canonical_target);
    shell.record_recent_file(dotdot_alias.clone());

    assert_eq!(
        shell.file_menu.recent_files.len(),
        1,
        "case / `..` / path aliases must deduplicate in MRU: {:?}",
        shell.file_menu.recent_files
    );

    // Removing via another variant removes the canonical entry cleanly too.
    let remove_variant = sub_dir.join("EP01.ass");
    shell.file_menu.remove_recent(&remove_variant);
    assert!(
        shell.file_menu.recent_files.is_empty(),
        "remove_recent must match path variants: {:?}",
        shell.file_menu.recent_files
    );

    // 2. File menu renders dynamic shortcut from `shell.commands` instead of hardcoded `Ctrl+S`.
    let ctrl_s = KeyChord::from_parts(KeyChord::CTRL, "S").expect("ctrl+s");
    let f2 = KeyChord::from_parts(0, "F2").expect("f2");
    for ctx_kind in HotkeyContext::ALL {
        let _ = shell.commands.unbind(ctx_kind, ctrl_s);
        let _ = shell.commands.unbind(ctx_kind, f2);
    }
    shell.commands.rebind(
        HotkeyContext::Always,
        KeyChord::from_parts(0, "F9").expect("f9"),
        "subtitle/save",
    );
    assert_eq!(
        shell
            .commands
            .primary_shortcut_label("subtitle/save", false)
            .as_deref(),
        Some("F9")
    );

    let ctx = egui::Context::default();
    let mut out1 = ctx.run_ui(base_raw(), |ui| shell.show(ui, None, None, &ZeroClock));
    let texts1 = collect_text_shapes_and_positions(&out1.shapes);
    out1.textures_delta.clear();
    let file_pos = texts1
        .iter()
        .find(|(t, _)| t == "File")
        .map(|(_, r)| r.center())
        .expect("File menu button rect");

    let mut click_raw = base_raw();
    click_raw.events.push(egui::Event::PointerMoved(file_pos));
    click_raw.events.push(egui::Event::PointerButton {
        pos: file_pos,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::NONE,
    });
    click_raw.events.push(egui::Event::PointerButton {
        pos: file_pos,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::NONE,
    });
    let mut out_click = ctx.run_ui(click_raw, |ui| shell.show(ui, None, None, &ZeroClock));
    out_click.textures_delta.clear();
    let mut out_menu = ctx.run_ui(base_raw(), |ui| shell.show(ui, None, None, &ZeroClock));
    let menu_texts: Vec<String> = collect_text_shapes_and_positions(&out_menu.shapes)
        .into_iter()
        .map(|(t, _)| t)
        .collect();
    out_menu.textures_delta.clear();

    assert!(
        menu_texts.iter().any(|t| t == "Save Subtitles"),
        "File menu popup did not render: {menu_texts:?}"
    );
    assert!(
        menu_texts.iter().any(|t| t == "F9"),
        "File menu must display live rebound shortcut `F9`, got: {menu_texts:?}"
    );
    assert!(
        !menu_texts.iter().any(|t| t == "Ctrl+S"),
        "File menu must NOT still render hardcoded `Ctrl+S`: {menu_texts:?}"
    );
}

#[test]
fn item_c_double_modal_picker_hotkeys_queue_at_most_one_command() {
    // 1. Double Ctrl+Shift+S in one frame must queue at most ONE `subtitle/save/as`.
    let mut shell = AppShell::new(ScriptFile::new_default());
    let ctx = egui::Context::default();
    let mut out0 = ctx.run_ui(base_raw(), |ui| shell.show(ui, None, None, &ZeroClock));
    out0.textures_delta.clear();

    let mut raw_save_as = base_raw();
    let ctrl_shift = Modifiers {
        ctrl: true,
        shift: true,
        command: true,
        ..Default::default()
    };
    for _ in 0..2 {
        raw_save_as.events.push(egui::Event::Key {
            key: Key::S,
            physical_key: Some(Key::S),
            pressed: true,
            repeat: false,
            modifiers: ctrl_shift,
        });
    }
    let mut out1 = ctx.run_ui(raw_save_as, |ui| shell.show(ui, None, None, &ZeroClock));
    out1.textures_delta.clear();
    let save_as_count = shell
        .pending_commands
        .iter()
        .filter(|c| *c == "subtitle/save/as")
        .count();
    assert_eq!(
        save_as_count, 1,
        "double Ctrl+Shift+S in one frame must queue strictly 1 Save As command, got {:?}",
        shell.pending_commands
    );

    // 2. Double Ctrl+O on clean doc must queue at most ONE `subtitle/open`.
    let mut shell_open = AppShell::new(ScriptFile::new_default());
    let ctx_open = egui::Context::default();
    let mut out2 = ctx_open.run_ui(base_raw(), |ui| shell_open.show(ui, None, None, &ZeroClock));
    out2.textures_delta.clear();
    let mut raw_open = base_raw();
    let ctrl = Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    for _ in 0..2 {
        raw_open.events.push(egui::Event::Key {
            key: Key::O,
            physical_key: Some(Key::O),
            pressed: true,
            repeat: false,
            modifiers: ctrl,
        });
    }
    let mut out3 = ctx_open.run_ui(raw_open, |ui| shell_open.show(ui, None, None, &ZeroClock));
    out3.textures_delta.clear();
    let open_count = shell_open
        .pending_commands
        .iter()
        .filter(|c| *c == "subtitle/open")
        .count();
    assert_eq!(
        open_count, 1,
        "double Ctrl+O in one frame must queue strictly 1 Open command, got {:?}",
        shell_open.pending_commands
    );
}

#[test]
fn file_new_08_and_09_fonts_reset_attachments_status_clear_and_localized_unsaved_conjunction() {
    let (script, _) = make_single_line_script("initial");
    let mut shell = AppShell::new(script);

    // 1. Opening Fonts Collector calls `prepare_new_run()`, clearing stale `log_lines`.
    shell.fonts_check.log_lines.push(FontsLogLine {
        text: "stale previous run".to_owned(),
        is_error: true,
    });
    shell.execute_command("tool/fonts_collector");
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::FontsCheck));
    assert!(
        shell.fonts_check.log_lines.is_empty(),
        "open_fonts_collector_dialog must clear stale log_lines via prepare_new_run()"
    );

    // 2. Opening Attachments clears stale previous `status_message`.
    shell.attachments_dialog.status_message = Some("Old stale status".to_owned());
    shell.execute_command("subtitle/attachment");
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::Attachments));
    assert!(
        shell.attachments_dialog.status_message.is_none(),
        "opening Attachments must clear stale status_message"
    );

    // 3. UnsavedChangesPrompt uses localized conjunction instead of hardcoded `" & "` in VI.
    shell.set_locale(Locale::Vi);
    shell
        .doc
        .amend_text(0, "edit", "dirty main")
        .expect("amend");
    shell.doc.flush_amend().expect("flush");
    shell.file_menu.second_sub_dirty = true;
    shell.file_menu.second_sub_dirty_label = Some("second_vi.ass".to_owned());
    shell.dialogs.open = Some(ActiveDialog::UnsavedChangesPrompt);

    let ctx = egui::Context::default();
    let mut texts = Vec::new();
    for _ in 0..3 {
        let mut out = ctx.run_ui(base_raw(), |ui| shell.show(ui, None, None, &ZeroClock));
        texts = collect_text_shapes_and_positions(&out.shapes)
            .into_iter()
            .map(|(t, _)| t)
            .collect();
        out.textures_delta.clear();
    }
    let combined = texts.join(" ");
    assert!(
        combined.contains(" và ") && !combined.contains(" & "),
        "VI prompt must localize conjunction without ` & `: {combined:?}"
    );
}

#[test]
fn w23_live_qa_d23_closing_export_via_x_clears_stale_status_message() {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let (script, _) = make_single_line_script("Line");
    let mut shell = AppShell::new(script);
    shell.dialogs.open = Some(ActiveDialog::Export);
    shell.export_dialog.status_message = Some("Stale error before X close".to_owned());

    let shared = Rc::new(RefCell::new(shell));
    let s_ui = Rc::clone(&shared);
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            s_ui.borrow_mut().show(ui, None, None, &ZeroClock);
        });
    harness.run_steps(3);
    harness.get_by_label("Close window").click();
    harness.run();

    let s = shared.borrow();
    assert_eq!(s.dialogs.open, None, "[X] click must close Export dialog");
    assert!(
        s.export_dialog.status_message.is_none(),
        "closing Export via outer [X] must clear ExportDialogState.status_message, got {:?}",
        s.export_dialog.status_message
    );
}
