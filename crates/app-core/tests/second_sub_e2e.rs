//! End-to-end user-driving tests for `[OWN] Second subtitle` (Mode A & Mode B).

use app_core::EditorApp;
use ass_core::{AssEvent, AssStyle, AssTime, EditCommand, ScriptFile, parse_ass};
use document::CommitType;
use playback::Clock;
use second_sub::{EditTarget, MatchGroup, SecondSubFormat, SecondSubMode, VideoSubTarget};
use std::fs;

struct TestClock(u64);
impl Clock for TestClock {
    fn now_ns(&self) -> u64 {
        self.0
    }
}

fn make_main_script() -> ScriptFile {
    parse_ass(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Dialogue: 0,0:00:01.00,0:00:04.00,Default,,0,0,0,,Main line 1\n\
         Dialogue: 0,0:00:05.00,0:00:07.00,Default,,0,0,0,,{\\k50}Ka{\\kf100}ra{\\ko50}oke\n",
    )
    .value
}

fn make_second_ass_text() -> &'static str {
    "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\n\n\
     [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
     Style: SecondStyle,Tahoma,36,&H0000FFFF,&H000000FF,&H00000000,&H00000000,-1,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1\n\n\
     [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
     Dialogue: 0,0:00:00.80,0:00:01.50,SecondStyle,,0,0,0,,Split A\n\
     Dialogue: 0,0:00:01.50,0:00:03.60,SecondStyle,,0,0,0,,Split B best match\n\
     Dialogue: 0,0:00:03.60,0:00:04.20,SecondStyle,,0,0,0,,Split C\n\
     Dialogue: 0,0:00:05.10,0:00:06.47,SecondStyle,,0,0,0,,{\\k40}Sec{\\k60}Kara\n"
}

#[test]
#[allow(clippy::too_many_lines)]
fn mode_a_reference_only_buttons_split_merge_and_read_only_guards() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sec_path = dir.path().join("ref.ass");
    fs::write(&sec_path, make_second_ass_text()).expect("write second");

    let mut app = EditorApp::new(make_main_script());
    app.shell.doc.set_selection(Some(0), &[0]);
    app.open_second_subtitle(&sec_path).expect("open second");

    // Default is Mode A (Reference only).
    let sec = app.second_sub.as_ref().expect("second open");
    assert_eq!(sec.mode, SecondSubMode::ReferenceOnly);
    assert!(!app.shell.grid.is_column_shown(ui_grid::GridColumn::Second));

    // Split/merge matching: main line [100, 400] matches 3 second lines, best overlap first (row 1).
    let main_ev0 = app
        .shell
        .doc
        .script()
        .events_section()
        .expect("ev")
        .get_event(0)
        .expect("ev0")
        .clone();
    let hits = app
        .second_sub
        .as_mut()
        .expect("sec")
        .match_for_main_event(0, &main_ev0);
    assert_eq!(hits.len(), 3);
    assert_eq!(hits[0].second_row, 1);

    // Button 1: Copy text -> copies best match into main line (one undo step in MAIN).
    assert!(app.second_sub_copy_text().expect("copy text"));
    assert_eq!(
        app.shell
            .doc
            .script()
            .events_section()
            .expect("ev")
            .get_event(0)
            .expect("ev0")
            .text(),
        "Split B best match"
    );
    app.execute_command("edit/undo").expect("undo copy");
    assert_eq!(
        app.shell
            .doc
            .script()
            .events_section()
            .expect("ev")
            .get_event(0)
            .expect("ev0")
            .text(),
        "Main line 1"
    );

    // Button 2 on plain line: Use second timing -> plain start/end copy (one undo step in MAIN).
    assert!(app.second_sub_use_second_timing().expect("use 2nd timing"));
    {
        let ev0 = app
            .shell
            .doc
            .script()
            .events_section()
            .expect("ev")
            .get_event(0)
            .expect("ev0");
        assert_eq!(ev0.start().as_cs(), 150);
        assert_eq!(ev0.end().as_cs(), 360);
    }
    app.execute_command("edit/undo").expect("undo timing");
    assert_eq!(
        app.shell
            .doc
            .script()
            .events_section()
            .expect("ev")
            .get_event(0)
            .expect("ev0")
            .start()
            .as_cs(),
        100
    );

    // Button 2 on \k line (row 1): scales syllable durations proportionally to exact centiseconds (137 cs) in 1 undo step.
    app.shell.doc.set_selection(Some(1), &[1]);
    assert!(
        app.second_sub_use_second_timing()
            .expect("use 2nd timing on karaoke")
    );
    {
        let ev1 = app
            .shell
            .doc
            .script()
            .events_section()
            .expect("ev")
            .get_event(1)
            .expect("ev1");
        assert_eq!(ev1.start().as_cs(), 510);
        assert_eq!(ev1.end().as_cs(), 647);
        let syls = ass_tools::parse_karaoke_syllables(ev1.text());
        let sum: u32 = syls
            .iter()
            .filter(|s| s.kind.is_some())
            .map(|s| s.duration_cs)
            .sum();
        assert_eq!(sum, 137);
    }
    app.execute_command("edit/undo").expect("undo k-scale");
    assert_eq!(
        app.shell
            .doc
            .script()
            .events_section()
            .expect("ev")
            .get_event(1)
            .expect("ev1")
            .text(),
        r"{\k50}Ka{\kf100}ra{\ko50}oke"
    );

    // Mode A blocks button 3 and save.
    assert!(app.second_sub_use_main_timing().is_err());
    assert!(app.save_second_subtitle().is_err());
}

#[test]
#[allow(clippy::too_many_lines)]
fn mode_b_separate_undo_save_prompt_video_switch_karaoke_guards_and_style_copy() {
    let dir = tempfile::tempdir().expect("tempdir");
    let main_path = dir.path().join("main.ass");
    let sec_path = dir.path().join("second.ass");
    fs::write(&main_path, ass_core::serialize_ass(&make_main_script())).expect("write main");
    fs::write(&sec_path, make_second_ass_text()).expect("write second");

    let mut app = EditorApp::new(make_main_script());
    app.autosave_cfg = autosave::AutosaveConfig::from_base_dir(dir.path());
    app.open_file(&main_path).expect("open main");
    app.open_second_subtitle(&sec_path).expect("open second");
    app.set_second_subtitle_mode(SecondSubMode::Editable);
    app.set_second_subtitle_column_visible(true);

    // Edit main line 0 (push onto MAIN undo stack).
    app.shell.doc.set_selection(Some(0), &[0]);
    assert!(app.second_sub_copy_text().expect("copy to main"));
    assert_eq!(app.shell.doc.undo_len(), 1);

    // Button 3 on row 1 (karaoke): applies main [500, 700] (200 cs) to second row 3 (\k40 + \k60 = 100 cs -> 80 + 120 = 200 cs).
    app.shell.doc.set_selection(Some(1), &[1]);
    assert!(app.second_sub_use_main_timing().expect("use main timing"));
    {
        let sec = app.second_sub.as_ref().expect("sec");
        assert_eq!(sec.doc.undo_len(), 1);
        let ev3 = sec
            .doc
            .script()
            .events_section()
            .expect("ev")
            .get_event(3)
            .expect("ev3");
        assert_eq!(ev3.start().as_cs(), 500);
        assert_eq!(ev3.end().as_cs(), 700);
        let syls = ass_tools::parse_karaoke_syllables(ev3.text());
        let sum: u32 = syls
            .iter()
            .filter(|s| s.kind.is_some())
            .map(|s| s.duration_cs)
            .sum();
        assert_eq!(sum, 200);
    }

    // Separate undo stacks: switch edit target to Second and undo -> ONLY second undoes; main keeps its edit!
    app.set_second_subtitle_edit_target(EditTarget::Second);
    app.execute_command("edit/undo").expect("undo second");
    assert_eq!(
        app.second_sub
            .as_ref()
            .expect("sec")
            .doc
            .script()
            .events_section()
            .expect("ev")
            .get_event(3)
            .expect("ev3")
            .start()
            .as_cs(),
        510
    );
    assert_eq!(
        app.shell
            .doc
            .script()
            .events_section()
            .expect("ev")
            .get_event(0)
            .expect("ev0")
            .text(),
        "Split B best match"
    );

    // Karaoke Templater Apply is DISABLED when targeting the second subtitle!
    let kara_err = app.execute_command("automation/kara_templater/apply");
    assert!(
        kara_err.is_err(),
        "KaraTemplater Apply must fail on second subtitle"
    );

    // Redo second so it is dirty again -> close prompts on second close AND app exit!
    app.execute_command("edit/redo").expect("redo second");
    assert!(!app.request_close_second_subtitle());
    assert!(app.second_sub_close_prompt_open);
    app.shell.settings.general.save_on_close = false;
    assert!(!app.request_close());
    assert!(app.close_prompt_open);

    // Autosave + recovery covers second subtitle.
    let autosaved = app.poll_autosave(120_000_000_000).expect("poll autosave");
    assert!(autosaved.is_some());
    assert!(app.check_crash_recovery() >= 1);

    // Video switch Main <-> Second renders second subtitle with its own [V4+ Styles] and PlayResX/Y (1280x720).
    let main_ass = app.render_ass_text();
    assert!(main_ass.contains("PlayResX: 1920"));
    assert!(!main_ass.contains("SecondStyle"));

    app.set_second_subtitle_video_target(VideoSubTarget::Second);
    let second_ass = app.render_ass_text();
    assert!(second_ass.contains("PlayResX: 1280"));
    assert!(second_ass.contains("SecondStyle"));
    assert!(!second_ass.contains("Main line 1"));

    // Waveform markers visible in Mode B, hidden when karaoke mode is on.
    app.shell.dialogs.open = None;
    app.close_prompt_open = false;
    app.second_sub_close_prompt_open = false;
    let clock = TestClock(0);
    let ctx = egui::Context::default();
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::Vec2::new(1280.0, 800.0),
        )),
        ..Default::default()
    };
    let mut out1 = ctx.run_ui(raw.clone(), |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            app.show(ui, &clock);
        });
    });
    out1.textures_delta.clear();
    assert!(app.shell.audio.second_sub_range_ms.is_some());

    app.shell.audio.karaoke_mode = true;
    let mut out2 = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            app.show(ui, &clock);
        });
    });
    out2.textures_delta.clear();
    assert_eq!(app.shell.audio.second_sub_range_ms, None);
    assert_eq!(
        app.second_sub.as_ref().expect("sec").edit_target,
        EditTarget::Main
    );
    app.shell.audio.karaoke_mode = false;

    // Style Manager copy style from Second -> Main (one undo step in Main).
    let sec_style: AssStyle = app
        .second_sub
        .as_ref()
        .expect("sec")
        .doc
        .script()
        .styles()
        .next()
        .expect("sec style")
        .clone();
    app.copy_style_between_subtitles(sec_style, false)
        .expect("copy style to main");
    assert!(
        app.shell
            .doc
            .script()
            .styles()
            .any(|s| s.name() == "SecondStyle")
    );

    // Save second subtitle clears dirty flag, then close succeeds without prompt.
    app.save_second_subtitle().expect("save second");
    assert!(!app.second_sub.as_ref().expect("sec").has_unsaved_changes());

    // Per-main-file settings remembered: reopen main.ass in fresh session with same settings!
    let saved_settings = app.shell.settings.clone();
    let mut app2 = EditorApp::new(ScriptFile::new_default());
    app2.shell.settings = saved_settings;
    app2.open_file(&main_path).expect("reopen main");
    let restored = app2.second_sub.as_ref().expect("restored second sub");
    assert_eq!(restored.mode, SecondSubMode::Editable);
    assert!(app2.shell.grid.is_column_shown(ui_grid::GridColumn::Second));

    // Close second subtitle cleanly.
    assert!(app2.request_close_second_subtitle());
    assert!(app2.second_sub.is_none());
}

#[test]
fn vtt_and_group_filter_integration() {
    let dir = tempfile::tempdir().expect("tempdir");
    let vtt_path = dir.path().join("subs.vtt");
    fs::write(
        &vtt_path,
        "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nVTT Dialogue\n\n00:00:01.000 --> 00:00:03.000\nVTT Template\n",
    )
    .expect("write vtt");

    let mut app = EditorApp::new(make_main_script());
    app.open_second_subtitle(&vtt_path).expect("open vtt");
    let sec = app.second_sub.as_mut().expect("sec");
    assert_eq!(sec.format, SecondSubFormat::WebVtt);
    // Plug in group filter: row 0 Dialogue, row 1 Excluded (Template/Generated).
    sec.set_group_filter(
        &[MatchGroup::Dialogue],
        &[MatchGroup::Dialogue, MatchGroup::Excluded],
    );
    let main_ev = AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(300), "Hi");
    let hits = sec.match_for_main_event(0, &main_ev);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].second_row, 0);

    // Ensure non-editable edit via commit_edit is rejected in Mode A.
    let err = sec.commit_edit(
        EditCommand::ModifyEventText {
            index: 0,
            before: "VTT Dialogue".to_owned(),
            after: "Nope".to_owned(),
        },
        CommitType::TEXT,
        "try edit",
    );
    assert!(err.is_err());
}
