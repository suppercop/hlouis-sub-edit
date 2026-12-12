//! Spell-check underlines (grid + edit box) and the Vietnamese tone-mark style commands.

#![forbid(unsafe_code)]

use app_core::EditorApp;
use ass_core::parse_ass;
use egui::Vec2;
use egui_kittest::Harness;
use playback::Clock;
use std::fmt::Write as _;

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

fn script(info_extra: &str, lines: &[&str]) -> String {
    let mut s = String::from("[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n");
    s.push_str(info_extra);
    s.push_str(
        "\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    for (i, l) in lines.iter().enumerate() {
        let _ = writeln!(
            s,
            "Dialogue: 0,0:00:{:02}.00,0:00:{:02}.50,Default,,0,0,0,,{l}",
            i * 3,
            i * 3 + 2
        );
    }
    s
}

fn texts(app: &EditorApp) -> Vec<String> {
    app.shell
        .doc
        .script()
        .events()
        .map(|e| e.text().to_owned())
        .collect()
}

fn run_frames(app: &mut EditorApp, n: usize) {
    let clock = ZeroClock;
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1120.0, 560.0))
        .with_accessibility_check(false)
        .build_ui(|ui| {
            app.show(ui, &clock);
        });
    for _ in 0..n {
        harness.run();
    }
}

#[test]
fn active_row_is_underlined_in_grid_too() {
    let src = script(
        "",
        &["This subtitl is wrong.", "Nothing wrong here at all."],
    );
    let mut app = EditorApp::new(parse_ass(&src).value);
    app.shell.doc.set_selection(Some(0), &[0]);
    app.shell.grid.model.click(0);
    run_frames(&mut app, 3);
    app.flush_spellcheck_visible();
    run_frames(&mut app, 2);
    assert_eq!(app.shell.grid.spell.row_spans(0).len(), 1, "active row 0");
    assert_eq!(app.shell.grid.spell.row_spans(1), []);
    assert!(!app.shell.grid.spell.row_spans(0)[0].soft);
}

#[test]
fn async_path_underlines_active_and_inactive_rows() {
    let src = script("", &["Tớ đi đầux cho nhé.", "This subtitl is wrong."]);
    let mut app = EditorApp::new(parse_ass(&src).value);
    app.shell.doc.set_selection(Some(0), &[0]);
    app.shell.grid.model.click(0);
    let mut ok = false;
    for _ in 0..200 {
        run_frames(&mut app, 2);
        if !app.shell.grid.spell.row_spans(0).is_empty()
            && !app.shell.grid.spell.row_spans(1).is_empty()
        {
            ok = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(ok, "async results never reached the grid");
}

#[test]
fn modern_style_words_get_soft_spans_and_converted_suggestion_first() {
    let src = script("", &["Hoà bình, khoẻ không?", "Hòa bình, thủy thủ."]);
    let mut app = EditorApp::new(parse_ass(&src).value);
    app.shell.doc.set_selection(Some(0), &[0]);
    app.shell.grid.model.click(0);
    "Hoà bình, khoẻ không?".clone_into(&mut app.shell.editbox.text_buf);
    run_frames(&mut app, 2);
    app.flush_spellcheck_visible();
    let errs = &app.shell.editbox.spell_errors;
    assert_eq!(errs.len(), 2);
    assert!(errs.iter().all(|e| e.soft));
    assert_eq!(errs[0].suggestions.first().map(String::as_str), Some("Hòa"));
    assert_eq!(
        errs[1].suggestions.first().map(String::as_str),
        Some("khỏe")
    );
    assert_eq!(app.shell.grid.spell.row_spans(0).len(), 2);
    assert!(app.shell.grid.spell.row_spans(0).iter().all(|s| s.soft));
    assert_eq!(app.shell.grid.spell.row_spans(1), []);
}

#[test]
fn script_info_override_and_settings_choose_the_style() {
    let src = script("Spellcheck Tone Style: modern\n", &["Hòa bình, thuỷ thủ."]);
    let mut app = EditorApp::new(parse_ass(&src).value);
    assert_eq!(app.active_tone_style(), spellcheck::ToneStyle::Modern);
    app.flush_spellcheck_visible();
    // Modern is wanted: "Hòa" (traditional) is the soft-flagged one in the grid row.
    let spans = app.shell.grid.spell.row_spans(0);
    assert_eq!(spans.len(), 1);
    assert!(spans[0].soft);

    let src = script("", &["Hòa bình"]);
    let mut app = EditorApp::new(parse_ass(&src).value);
    assert_eq!(app.active_tone_style(), spellcheck::ToneStyle::Traditional);
    app.shell.settings.spellcheck.tone_style = "both".to_owned();
    assert_eq!(app.active_tone_style(), spellcheck::ToneStyle::Both);
    app.flush_spellcheck_visible();
    assert_eq!(app.shell.grid.spell.row_spans(0), []);
}

#[test]
fn normalize_whole_script_is_one_undo_step() {
    let lines = [
        "Hoà bình, thuỷ thủ.",
        r"{\an8\fnhoà}Toà án\Nluỹ tre",
        "Hoàng hôn, quý giá.",
        "Tuỳ ý khoẻ không",
    ];
    let src = script("", &lines);
    let mut app = EditorApp::new(parse_ass(&src).value);
    let before = texts(&app);
    app.shell.execute_command("edit/normalize_tone_marks");
    let after = texts(&app);
    assert_eq!(after[0], "Hòa bình, thủy thủ.");
    assert_eq!(after[1], r"{\an8\fnhoà}Tòa án\Nlũy tre");
    assert_eq!(after[2], "Hoàng hôn, quý giá.");
    assert_eq!(after[3], "Tùy ý khỏe không");
    app.execute_command("edit/undo").expect("undo");
    assert_eq!(texts(&app), before, "one undo restores every line");
    app.execute_command("edit/redo").expect("redo");
    assert_eq!(texts(&app), after);
    app.shell.execute_command("edit/normalize_tone_marks");
    assert_eq!(texts(&app), after, "already normalized: nothing changes");
    app.execute_command("edit/undo").expect("undo no-op");
    assert_eq!(texts(&app), before, "the no-op added no undo step");
}

#[test]
fn normalize_selection_only_touches_selected_lines_and_nfd() {
    let lines = ["Hoà bình", "thuy\u{0309} thủ", "Toà án"];
    let src = script("", &lines);
    let mut app = EditorApp::new(parse_ass(&src).value);
    app.shell.doc.set_selection(Some(1), &[0, 1]);
    let before = texts(&app);
    app.shell
        .execute_command("edit/normalize_tone_marks_selection");
    let after = texts(&app);
    assert_eq!(after[0], "Hòa bình");
    assert_eq!(after[1], "thủy thủ", "NFD input becomes NFC");
    assert_eq!(after[2], "Toà án", "unselected line untouched");
    app.execute_command("edit/undo").expect("undo selection");
    assert_eq!(texts(&app), before);
}

#[test]
fn normalize_to_modern_when_configured() {
    let src = script("", &["Hòa bình, thủy thủ, hoàng, quý"]);
    let mut app = EditorApp::new(parse_ass(&src).value);
    app.shell.settings.spellcheck.tone_style = "modern".to_owned();
    app.shell.execute_command("edit/normalize_tone_marks");
    assert_eq!(texts(&app)[0], "Hoà bình, thuỷ thủ, hoàng, quý");
}

#[test]
fn identical_row_resync_keeps_underline_but_changed_text_drops_it() {
    let src = script("", &["This subtitl is wrong.", "Fine line."]);
    let mut app = EditorApp::new(parse_ass(&src).value);
    app.shell.doc.set_selection(Some(0), &[0]);
    run_frames(&mut app, 2);
    app.flush_spellcheck_visible();
    assert_eq!(app.shell.grid.spell.row_spans(0).len(), 1);
    let ev = app
        .shell
        .doc
        .script()
        .events()
        .next()
        .expect("event")
        .clone();
    app.shell.grid.sync_row(0, &ev);
    assert_eq!(
        app.shell.grid.spell.row_spans(0).len(),
        1,
        "the edit box re-syncing the active row must not hide its underline"
    );
    let mut edited = ev;
    edited.set_text("This subtitle is fine.".to_owned());
    app.shell.grid.sync_row(0, &edited);
    assert_eq!(app.shell.grid.spell.row_spans(0), []);
}

fn w19_g5_editing_second() -> EditorApp {
    use second_sub::{EditTarget, SecondSubFormat, SecondSubMode};

    let mut app = EditorApp::new(parse_ass(&script("", &["Hoà", "Toà"])).value);
    app.shell.doc.set_selection(Some(0), &[0]);
    let sub =
        script("Spellcheck Tone Style: modern", &["Hòa", "Tòa"]).replace("Default,", "Secondary,");
    app.open_second_subtitle_script(parse_ass(&sub).value, None, SecondSubFormat::Ass);
    app.set_second_subtitle_mode(SecondSubMode::Editable);
    app.set_second_subtitle_edit_target(EditTarget::Second);
    app.second_sub
        .as_mut()
        .expect("second")
        .doc
        .set_selection(Some(1), &[1]);
    app
}

#[test]
fn w19_g5_hosted_tones_use_second_selection_override_and_undo_stack() {
    let mut app = w19_g5_editing_second();
    let main_before = texts(&app);
    app.second_sub
        .as_mut()
        .expect("second")
        .doc
        .amend_text(1, "typing", "Tòa án")
        .expect("amend");
    let cmd = "edit/normalize_tone_marks_selection";
    app.shell.execute_command(cmd);
    assert_eq!(texts(&app), main_before);
    assert_eq!(app.shell.pending_commands.pop().as_deref(), Some(cmd));
    app.execute_command(cmd).expect("normalize selection");
    let doc = &app.second_sub.as_ref().expect("second").doc;
    assert_eq!(doc.effective_event_text(0), Some("Hòa"));
    assert_eq!(doc.effective_event_text(1), Some("Toà án"));
    assert_eq!(doc.selection(), &[1]);
    assert!(app.shell.file_menu.second_sub_dirty);
    app.execute_command("edit/undo")
        .expect("undo normalization");
    assert_eq!(
        app.second_sub
            .as_ref()
            .expect("second")
            .doc
            .effective_event_text(1),
        Some("Tòa án")
    );
    app.execute_command("edit/normalize_tone_marks")
        .expect("normalize all");
    let doc = &app.second_sub.as_ref().expect("second").doc;
    assert_eq!(doc.effective_event_text(0), Some("Hoà"));
    assert_eq!(doc.effective_event_text(1), Some("Toà án"));
    assert_eq!(texts(&app), main_before);
    assert!(!app.shell.doc.is_dirty());
    app.set_second_subtitle_edit_target(second_sub::EditTarget::Main);
    app.execute_command("edit/normalize_tone_marks_selection")
        .expect("normalize main");
    assert_eq!(texts(&app), ["Hòa", "Toà"]);
}

#[test]
fn w19_g5_style_shortcut_loads_the_active_document_not_the_video_target() {
    let mut app = w19_g5_editing_second();
    app.execute_command("tool/style_editor")
        .expect("edit second style");
    assert!(app.shell.second_sub_ui.style_editor_targets_second);
    assert_eq!(app.shell.style_editor.draft.name, "Secondary");
    assert!(!app.shell.style_editor.return_to_manager);
    app.shell.dialogs.open = None;
    app.set_second_subtitle_mode(second_sub::SecondSubMode::ReferenceOnly);
    app.execute_command("tool/style_editor")
        .expect("edit main style");
    assert!(!app.shell.second_sub_ui.style_editor_targets_second);
    assert_eq!(app.shell.style_editor.draft.name, "Default");
}
