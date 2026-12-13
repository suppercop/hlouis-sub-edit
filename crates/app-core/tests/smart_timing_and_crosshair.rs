//! Integration tests for P4 owner-trial-1:
//! - Smart timing (VAD snapping on `subtitle/insert/after/smart` and `audio/commit/next` onto
//!   untimed lines, respecting `settings.audio.smart_timing` and lead-in/lead-out padding, while
//!   plain `subtitle/insert/after` stays standard `H05-15`).
//! - Video Standard mode (`ActiveVisualTool::Cross`) hover-only crosshair with coordinates.

#![forbid(unsafe_code)]

use app_core::EditorApp;
use ass_core::parse_ass;
use egui::{Event, Pos2, RawInput, Rect, Vec2};
use playback::Clock;
use timing_controller::SpeechSegment;
use ui_video::ActiveVisualTool;

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

fn make_script(lines: &str) -> ass_core::ScriptFile {
    let raw = format!(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n{lines}"
    );
    parse_ass(&raw).value
}

#[test]
fn insert_at_video_rounds_default_duration_like_regular_insert() {
    let script = make_script(
        "Dialogue: 0,0:00:10.00,0:00:11.00,Default,,0,0,0,,First\n\
         Dialogue: 0,0:00:11.20,0:00:11.95,Default,,0,0,0,,Last\n",
    );
    let mut app = EditorApp::new(script);
    app.shell.settings.audio.smart_timing = false;
    app.shell.loaded_timecodes = Some(keyframes::Timecodes::from_cfr(25, 1).expect("25 fps"));
    app.shell.playback.as_mut().expect("video").seek_frame(280);
    for (ms, cs) in [(100, 10), (1244, 124), (1245, 125), (60_000, 6000)] {
        app.shell.settings.timing.default_duration_ms = ms;
        // At video time, use the full duration even when neighbours are only 20 cs apart.
        for (cmd, active, row, start) in [
            ("subtitle/insert/after", 1, 2, 1195),
            ("subtitle/insert/after/videotime", 0, 1, 1118),
            ("subtitle/insert/before/videotime", 1, 1, 1118),
        ] {
            app.select_line(active);
            app.execute_command(cmd).expect("insert");
            let ev = app.shell.doc.script().events().nth(row).expect("inserted");
            assert_eq!(ev.start().as_cs(), start, "{cmd} at {ms} ms");
            assert_eq!(ev.end().as_cs(), start + cs, "{cmd} at {ms} ms");
            app.execute_command("edit/undo").expect("undo");
        }
    }
}

#[test]
fn smart_timing_snaps_insert_after_and_respects_off_switch() {
    let script = make_script("Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line 1\n");
    let mut app = EditorApp::new(script);
    assert!(
        app.shell.settings.audio.smart_timing,
        "smart timing must default ON"
    );
    app.shell.settings.audio.lead_in_ms = 200;
    app.shell.settings.audio.lead_out_ms = 300;
    app.vad_cache.set_ready(
        "test.wav".to_owned(),
        vec![
            SpeechSegment {
                start_ms: 1000,
                end_ms: 1900,
            },
            SpeechSegment {
                start_ms: 3500,
                end_ms: 4800,
            },
        ],
    );

    // Plain insert after line 0 (`H05-15`) keeps standard timing even when smart_timing is ON.
    app.execute_command("subtitle/insert/after")
        .expect("standard insert after");
    let ev_std = app
        .shell
        .doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(1))
        .expect("standard inserted line 1");
    assert_eq!(ev_std.start().as_ms(), 2000);
    assert_eq!(ev_std.end().as_ms(), 5000);
    assert!(!app.shell.editbox.request_focus);
    app.execute_command("edit/undo")
        .expect("undo standard insert");

    // Smart insert after line 0 (end = 2000 ms) -> snaps to [3500 - 200, 4800 + 300] = [3300, 5100].
    app.shell.doc.set_selection(Some(0), &[0]);
    app.execute_command("subtitle/insert/after/smart")
        .expect("smart insert after");
    let ev1 = app
        .shell
        .doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(1))
        .expect("inserted line 1");
    assert_eq!(ev1.start().as_ms(), 3300);
    assert_eq!(ev1.end().as_ms(), 5100);
    assert!(!app.shell.editbox.request_focus);

    // Turn smart timing OFF -> smart insert after line 0 falls back to standard Aegisub timing
    // (between line 0 end = 2000 ms and line 1 start = 3300 ms).
    app.shell.settings.audio.smart_timing = false;
    app.shell.doc.set_selection(Some(0), &[0]);
    app.execute_command("subtitle/insert/after/smart")
        .expect("smart insert after with smart timing off");
    let ev_mid = app
        .shell
        .doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(1))
        .expect("inserted mid line");
    assert_eq!(ev_mid.start().as_ms(), 2000);
    assert_eq!(ev_mid.end().as_ms(), 3300);
}

#[test]
fn smart_timing_commit_and_next_snaps_untimed_line_only() {
    let script = make_script(
        "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Timed line 1\n\
         Dialogue: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,,Untimed line 2\n\
         Dialogue: 0,0:00:07.00,0:00:08.50,Default,,0,0,0,,Already timed line 3\n",
    );
    let mut app = EditorApp::new(script);
    app.shell.settings.audio.lead_in_ms = 100;
    app.shell.settings.audio.lead_out_ms = 200;
    app.vad_cache.set_ready(
        "test.wav".to_owned(),
        vec![
            SpeechSegment {
                start_ms: 3000,
                end_ms: 4200,
            },
            SpeechSegment {
                start_ms: 5500,
                end_ms: 6200,
            },
        ],
    );
    app.shell.doc.set_selection(Some(0), &[0]);
    app.shell.audio.active_selection = timing_controller::TimeRangeMs {
        start_ms: 1000,
        end_ms: 2000,
    };

    // Commit and go to next (untimed line 1) -> snaps to [2900, 4400].
    app.execute_command("audio/commit/next")
        .expect("commit/next");
    assert_eq!(app.shell.doc.active_line(), Some(1));
    let ev1 = app
        .shell
        .doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(1))
        .expect("line 1");
    assert_eq!(ev1.start().as_ms(), 2900);
    assert_eq!(ev1.end().as_ms(), 4400);

    // Commit and go to next (already timed line 2) -> keeps [7000, 8500] untouched.
    app.execute_command("audio/commit/next")
        .expect("commit/next 2");
    assert_eq!(app.shell.doc.active_line(), Some(2));
    let ev2 = app
        .shell
        .doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(2))
        .expect("line 2");
    assert_eq!(ev2.start().as_ms(), 7000);
    assert_eq!(ev2.end().as_ms(), 8500);
}

#[test]
fn video_standard_mode_crosshair_only_shows_while_hovering() {
    let script = make_script("Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Test\n");
    let mut app = EditorApp::new(script);
    app.shell.video.active_tool = ActiveVisualTool::Cross;
    let clock = ZeroClock;
    let ctx = egui::Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));

    // Frame 1: pointer outside / not hovering -> hover_script_pos must be None.
    let mut out = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: vec![Event::PointerGone],
            ..Default::default()
        },
        |ui| app.show(ui, &clock),
    );
    out.textures_delta.clear();
    assert!(
        app.shell.video.overlay.hover_script_pos.is_none(),
        "crosshair hover_script_pos should be None when pointer is gone"
    );

    // Frame 2: move pointer over the video display rect -> hover_script_pos becomes Some.
    let vrect = app.shell.video.last_video_rect;
    assert!(vrect.width() > 10.0 && vrect.height() > 10.0);
    let hover_pt = vrect.center();
    let mut out2 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: vec![Event::PointerMoved(hover_pt)],
            ..Default::default()
        },
        |ui| app.show(ui, &clock),
    );
    out2.textures_delta.clear();
    assert!(
        app.shell.video.overlay.hover_script_pos.is_some(),
        "crosshair hover_script_pos should be Some when hovering over video"
    );

    // Frame 3: pointer leaves -> hover_script_pos clears back to None.
    let mut out3 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: vec![Event::PointerGone],
            ..Default::default()
        },
        |ui| app.show(ui, &clock),
    );
    out3.textures_delta.clear();
    assert!(
        app.shell.video.overlay.hover_script_pos.is_none(),
        "crosshair hover_script_pos should clear when pointer leaves video"
    );
}

#[test]
fn audio_commit_shortcuts_follow_auto_next_but_automatic_commits_stay() {
    use commands::{HotkeyContext, KeyChord};
    use ui_audio::AudioPanelAction;

    let ctx = egui::Context::default();
    let setup = |auto_next, auto_commit| {
        let mut app = EditorApp::new_without_demo_media(make_script(
            "Dialogue: 0,0:00:03.25,0:00:03.80,Default,,0,0,0,,First\n\
             Dialogue: 0,0:00:05.00,0:00:06.00,Default,,0,0,0,,Next\n",
        ));
        app.select_line(0);
        app.media_post_show(&ctx, &ZeroClock);
        app.shell.audio.auto_commit = auto_commit;
        app.shell.dialogue_timing.set_audio_duration_ms(12_000);
        app.shell.settings.audio.lead_in_ms = 120;
        if auto_next {
            app.execute_command("audio/opt/next_line_commit")
                .expect("toggle");
        }
        app.execute_command("audio/lead_in/add").expect("lead in");
        app
    };
    let start = |app: &EditorApp| {
        app.shell
            .doc
            .script()
            .events()
            .next()
            .expect("first")
            .start()
            .as_cs()
    };
    for (key, auto_next, expected) in [
        ("G", false, 0),
        ("Return", false, 0),
        ("G", true, 1),
        ("Return", true, 1),
        ("KP_Enter", true, 1),
        ("audio/commit/default", true, 1),
        ("audio/commit/stay", true, 0),
        ("audio/commit/prev", true, 0),
        ("audio/commit/next", false, 1),
    ] {
        let mut app = setup(auto_next, false);
        assert_eq!(start(&app), 325);
        let cmd = if key.starts_with("audio/") {
            key
        } else {
            let chord = KeyChord::from_parts(0, key).expect("key");
            app.shell
                .commands
                .lookup(HotkeyContext::Audio, chord)
                .expect("binding")
        }
        .to_owned();
        app.shell.execute_command(&cmd);
        app.media_post_show(&ctx, &ZeroClock);
        assert_eq!(start(&app), 313, "{key}");
        assert_eq!(app.shell.doc.active_line(), Some(expected), "{key}");
        assert_eq!(app.shell.grid.model.active_row(), Some(expected), "{key}");
    }

    let mut app = setup(true, true);
    assert_eq!(app.shell.doc.active_line(), Some(0));
    assert_eq!(start(&app), 313);
    app.shell.audio.active_selection.start_ms = 3000;
    app.shell.last_audio_action = Some(AudioPanelAction::SelectionChanged(
        app.shell.audio.active_selection,
    ));
    app.media_post_show(&ctx, &ZeroClock);
    assert_eq!(app.shell.doc.active_line(), Some(0));
    assert_eq!(start(&app), 300);
}
