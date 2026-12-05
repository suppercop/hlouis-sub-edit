//! End-to-end regression tests for W8 UI rework items across `app-core` + `ui-shell`:
//! - Separate Find (`Ctrl+F` / `F3`) vs Replace (`Ctrl+H`), Perl `\1..\9`, `Skip Comments`, `Skip Override Tags`
//! - `Sort Selected Lines`, `Sort All Lines` (Actor/Effect/Layer), multi-line `Split Lines (by karaoke)`
//! - `Resample Resolution` updating `LayoutResX`/`LayoutResY`, keeping `\blur`/`\be` untouched, `Manual` AR
//! - `Styling Assistant` & `Translation Assistant` apply/commit/skip-comments/delete/undo workflows
//! - Video bottom playback speed `0.25x..4x` control sync through `EditorApp`

#![forbid(unsafe_code)]

use app_core::EditorApp;
use ass_core::{AssEvent, AssStyle, AssTime, EventKind, ScriptFile, parse_ass};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use keyframes::Timecodes;
use playback::Clock;
use std::cell::RefCell;
use std::rc::Rc;
use ui_dialogs::ActiveDialog;

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

fn event_text(app: &EditorApp, row: usize) -> &str {
    app.shell
        .doc
        .script()
        .events_section()
        .expect("events")
        .get_event(row)
        .expect("row")
        .text()
}

fn click_dialog_button(app: &Rc<RefCell<EditorApp>>, label: &str) {
    let a_ui = Rc::clone(app);
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            a_ui.borrow_mut().show(ui, &ZeroClock);
        });
    harness.step();
    harness.get_by_label(label).click();
    harness.step();
    harness.step();
}

#[test]
fn e2e_find_vs_replace_ctrl_f_f3_ctrl_h_perl_backrefs_and_skip_comments() {
    let mut script = ScriptFile::new_default();
    {
        let sec = script.ensure_events_section_mut();
        let mut c = AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(100),
            "word-111 in comment".to_owned(),
        );
        c.set_kind(EventKind::Comment);
        sec.push_event(c);
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            r"{\b1}skip{\b0} word-222 end".to_owned(),
        ));
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(200),
            AssTime::from_cs(300),
            "another word-333".to_owned(),
        ));
    }

    let app = Rc::new(RefCell::new(EditorApp::new_without_demo_media(script)));
    {
        let mut a = app.borrow_mut();
        a.shell.doc.set_selection(Some(0), &[0]);
        a.shell.grid.model.set_selection(Some(0), &[0]);

        // Empty query F3 opens dedicated Find dialog (not FindReplace).
        a.execute_command("edit/find_next").expect("find_next");
        assert_eq!(a.shell.dialogs.open, Some(ActiveDialog::Find));

        // Configure regex + Perl \1 + Skip Comments + Skip Override Tags.
        a.shell.dialogs.models.find_replace.query = r"word-(\d+)".to_owned();
        a.shell.dialogs.models.find_replace.replacement = r"item[\1]".to_owned();
        a.shell.dialogs.models.find_replace.use_regex = true;
        a.shell.dialogs.models.find_replace.skip_tags = true;
        a.shell.dialogs.find_skip_comments = true;
    }

    // Find Next skips row 0 (Comment) and jumps directly to row 1.
    click_dialog_button(&app, "Find Next");
    {
        let mut a = app.borrow_mut();
        assert_eq!(a.shell.doc.active_line(), Some(1));
        assert_eq!(a.shell.dialogs.open, Some(ActiveDialog::Find));

        // Now close Find and trigger F3 directly -> jumps to row 2 without opening modal.
        a.shell.dialogs.open = None;
        a.execute_command("edit/find_next").expect("F3 find next");
        assert_eq!(a.shell.doc.active_line(), Some(2));
        assert_eq!(a.shell.dialogs.open, None);

        // Open Replace via edit/find_replace.
        a.execute_command("edit/find_replace")
            .expect("open replace");
        assert_eq!(a.shell.dialogs.open, Some(ActiveDialog::FindReplace));
    }

    click_dialog_button(&app, "Replace All");
    {
        let mut a = app.borrow_mut();
        // Comment row 0 untouched; dialogue rows 1 & 2 replaced with Perl \1 intact!
        assert_eq!(event_text(&a, 0), "word-111 in comment");
        assert_eq!(event_text(&a, 1), r"{\b1}skip{\b0} item[222] end");
        assert_eq!(event_text(&a, 2), "another item[333]");
        assert!(a.shell.status_message.contains("Replaced 2"));
        assert!(
            a.shell
                .dialogs
                .find_status_msg
                .as_deref()
                .is_some_and(|s| s.contains("Replaced 2"))
        );

        a.execute_command("edit/undo").expect("undo replace all");
        assert_eq!(event_text(&a, 1), r"{\b1}skip{\b0} word-222 end");
        assert_eq!(event_text(&a, 2), "another word-333");
    }
}

#[test]
fn e2e_sort_selected_sort_all_and_multi_line_karaoke_split() {
    let mut script = ScriptFile::new_default();
    {
        let sec = script.ensure_events_section_mut();
        let mut e0 = AssEvent::dialogue(AssTime::from_cs(300), AssTime::from_cs(400), "R0");
        e0.set_name("Zed");
        let mut e1 = AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(300), "R1");
        e1.set_name("Bob");
        let mut e2 = AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(200), "R2");
        e2.set_name("Amy");
        sec.push_event(e0);
        sec.push_event(e1);
        sec.push_event(e2);
    }

    let mut app = EditorApp::new_without_demo_media(script);
    // Select only rows 1 and 2, sort selected by Start -> row 0 ("R0" at 300) stays fixed!
    app.shell.doc.set_selection(Some(1), &[1, 2]);
    app.shell.grid.model.set_selection(Some(1), &[1, 2]);
    app.execute_command("subtitle/sort/selected/start")
        .expect("sort selected");
    assert_eq!(event_text(&app, 0), "R0");
    assert_eq!(event_text(&app, 1), "R2");
    assert_eq!(event_text(&app, 2), "R1");

    // Sort All Lines by Actor -> Amy (R2), Bob (R1), Zed (R0).
    app.execute_command("subtitle/sort/actor")
        .expect("sort actor");
    assert_eq!(event_text(&app, 0), "R2");
    assert_eq!(event_text(&app, 1), "R1");
    assert_eq!(event_text(&app, 2), "R0");

    // Multi-line karaoke split splits BOTH selected lines in 1 Undo step.
    let raw = "[Script Info]\nScriptType: v4.00+\n\n\
[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{\\k50}A{\\k50}B\n\
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\k50}C{\\k50}D\n";
    let mut kara_app = EditorApp::new_without_demo_media(parse_ass(raw).value);
    kara_app.shell.doc.set_selection(Some(0), &[0, 1]);
    kara_app.shell.grid.model.set_selection(Some(0), &[0, 1]);
    kara_app
        .execute_command("edit/line/split/by_karaoke")
        .expect("multi karaoke split");
    assert_eq!(kara_app.shell.doc.script().events().count(), 4);
    kara_app.execute_command("edit/undo").expect("undo split");
    assert_eq!(kara_app.shell.doc.script().events().count(), 2);
}

#[test]
fn e2e_resample_updates_layout_res_never_scales_blur_or_be_and_supports_manual_ar() {
    let raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\nLayoutResX: 1280\nLayoutResY: 720\n\n\
[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
Dialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,{\\blur2.5\\be1\\fs40\\pos(640,360)}Hi\n";
    let mut app = EditorApp::new_without_demo_media(parse_ass(raw).value);
    app.execute_command("tool/resample").expect("open resample");
    assert_eq!(app.shell.dialogs.resample_extra.script_width, 1280);
    assert_eq!(app.shell.dialogs.resample_extra.script_height, 720);
    app.shell.dialogs.models.resample.dest_x = 1920;
    app.shell.dialogs.models.resample.dest_y = 1080;
    app.shell.dialogs.resample_extra.manual_ar = true;

    let app_rc = Rc::new(RefCell::new(app));
    click_dialog_button(&app_rc, "OK");

    let app = app_rc.borrow();
    let info = app.shell.doc.script().script_info().expect("info");
    assert_eq!(info.get("PlayResX"), Some("1920"));
    assert_eq!(info.get("PlayResY"), Some("1080"));
    assert_eq!(info.get("LayoutResX"), Some("1920"));
    assert_eq!(info.get("LayoutResY"), Some("1080"));
    let txt = event_text(&app, 0);
    assert!(txt.contains(r"\blur2.5"), "blur must never scale: {txt}");
    assert!(txt.contains(r"\be1"), "be must never scale: {txt}");
    assert!(txt.contains(r"\fs60"), "fs should scale 40->60: {txt}");
    assert!(
        txt.contains(r"\pos(960,540)"),
        "pos should scale 1.5x: {txt}"
    );
}

#[test]
fn e2e_styling_assistant_and_translation_assistant_workflows_and_undo() {
    let mut script = ScriptFile::new_default();
    script.ensure_styles_section_mut().entries.push({
        let mut s = AssStyle::default();
        s.set_name("Sign".to_owned());
        ass_core::StyleEntry::Style(Box::new(s))
    });
    {
        let sec = script.ensure_events_section_mut();
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(200),
            r"{\pos(100,200)}Hello world",
        ));
        let mut c = AssEvent::dialogue(
            AssTime::from_cs(200),
            AssTime::from_cs(300),
            "Comment skipped",
        );
        c.set_kind(EventKind::Comment);
        sec.push_event(c);
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(300),
            AssTime::from_cs(500),
            "Second line",
        ));
    }

    let app = Rc::new(RefCell::new(EditorApp::new_without_demo_media(script)));
    {
        let mut a = app.borrow_mut();
        a.select_line(0);
        a.execute_command("tool/styling_assistant")
            .expect("open sa");
        assert_eq!(a.shell.dialogs.open, Some(ActiveDialog::StylingAssistant));
        assert!(
            a.shell
                .dialogs
                .styling_assistant
                .available_styles
                .iter()
                .any(|s| s == "Sign")
        );
        a.shell.dialogs.styling_assistant.set_style_buf = "Sign".to_owned();
        a.execute_command("dialog/styling/apply").expect("apply sa");
        assert_eq!(
            a.shell
                .doc
                .script()
                .events_section()
                .expect("events")
                .get_event(0)
                .expect("r0")
                .style(),
            "Sign"
        );
        assert_eq!(a.shell.doc.active_line(), Some(1));

        // Open Translation Assistant back on row 0: splits leading {\pos(100,200)} cleanly,
        // preserves tags on commit, and skips Comment row 1 to land on Dialogue row 2.
        a.select_line(0);
        a.execute_command("tool/translation_assistant")
            .expect("open ta");
        assert_eq!(
            a.shell.dialogs.translation_assistant.leading_tags,
            r"{\pos(100,200)}"
        );
        assert_eq!(
            a.shell.dialogs.translation_assistant.plain_original,
            "Hello world"
        );
        a.shell.dialogs.translation_assistant.translation_buf = "Xin chào".to_owned();
        a.execute_command("dialog/translation/commit")
            .expect("commit ta");
        assert_eq!(event_text(&a, 0), r"{\pos(100,200)}Xin chào");
        assert_eq!(a.shell.doc.active_line(), Some(2));
        assert_eq!(
            a.shell.dialogs.translation_assistant.plain_original,
            "Second line"
        );

        // Ctrl+Del deletes active row cleanly and is undoable.
        a.execute_command("dialog/translation/delete")
            .expect("delete ta");
        assert_eq!(a.shell.doc.script().events().count(), 2);
        a.execute_command("edit/undo").expect("undo delete");
        assert_eq!(a.shell.doc.script().events().count(), 3);
    }
}

#[test]
fn e2e_video_playback_speed_up_to_4x_and_down_to_025x_syncs_playback() {
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    app.shell.attach_video(tc, 1_000, vec![0], 1280, 720);

    app.shell.last_video_action = Some(ui_video::VideoPanelAction::SetPlaybackSpeed(4.0));
    app.media_post_show(&egui::Context::default(), &ZeroClock);

    assert!((app.shell.settings.playback_speed - 4.0).abs() < f64::EPSILON);
    assert!((app.shell.video.playback_speed - 4.0).abs() < f64::EPSILON);
    let pb = app.shell.playback.as_ref().expect("playback attached");
    assert!((pb.speed() - 4.0).abs() < f64::EPSILON);

    app.shell.last_video_action = Some(ui_video::VideoPanelAction::SetPlaybackSpeed(0.25));
    app.media_post_show(&egui::Context::default(), &ZeroClock);
    assert!((app.shell.settings.playback_speed - 0.25).abs() < f64::EPSILON);
    assert!((app.shell.playback.as_ref().expect("playback").speed() - 0.25).abs() < f64::EPSILON);
}

#[test]
fn e2e_karaoke_templater_runs_without_doctor_abort_by_default_and_respects_opt_in_doctor() {
    let raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
               [V4+ Styles]\n\
               Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
               Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
               [Events]\n\
               Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
               Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,{\\\\pos($center,$middle)}!syl.text!\n\
               Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{\\k50}A{\\k50}B\n";
    let mut app = EditorApp::new_without_demo_media(parse_ass(raw).value);
    assert!(
        !app.shell.dialogs.kara_run_doctor_first,
        "Apply Karaoke Template must default kara_run_doctor_first to false"
    );

    // Default 1st-click execution proceeds cleanly despite harmless `\\` lint error.
    app.execute_command("automation/kara_templater/apply")
        .expect("karaoke templater must not abort by default");
    let fx_count = app
        .shell
        .doc
        .script()
        .events()
        .filter(|e| e.kind() == EventKind::Dialogue && e.effect() == "fx")
        .count();
    assert!(fx_count > 0, "expected generated fx lines, got {fx_count}");

    // Opt-in Template Doctor pre-check still aborts cleanly when explicitly checked.
    app.execute_command("edit/undo").expect("undo fx");
    app.shell.dialogs.kara_run_doctor_first = true;
    let err = app.execute_command("automation/kara_templater/apply");
    assert!(
        err.is_err(),
        "opt-in kara_run_doctor_first = true must still abort on Template Doctor lint errors"
    );
}
