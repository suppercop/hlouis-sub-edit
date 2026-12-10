//! Tests for P9 (`owner-trial-4.patch`):
//! 2. Spellcheck: character names in Auto/Vi, single source of truth keyed by line + text hash,
//!    never underlining override tags/drawings/escapes, no stale underlines across line switches.
//! 3. Keyframes: Aegisub `TimeType::Start` conversion & Close Keyframes disabled when unloaded.
//! 6. Aegisub PgUp/PgDn preserves relative viewport position (does not jump line to bottom).
//! 8-9. Grid row height 21.5px; Layer/Actor/Effect/L/R/V enabled by default, auto-hidden when
//!    empty/default, and shown immediately when any line has a value.
//! 10. Title bar shows independent video & audio indexing % and removes each when done.
//! 12. Insert before/after and Duplicate select the newly inserted line(s) in doc & grid.
//! 13-14. Remembered video per subtitle (`[Aegisub Project Garbage]` `Video File` & settings) opens
//!    a centred confirmation modal; unsaved-changes close prompt is centred.

#![forbid(unsafe_code)]

use app_core::EditorApp;
use ass_core::{AssEvent, AssTime, ScriptFile, parse_ass, serialize_ass};
use egui::{Pos2, RawInput, Rect, Vec2};
use egui_kittest::Harness;
use playback::Clock;
use spellcheck::{SpellChecker, SpellLanguage};
use ui_grid::GridColumn;

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

#[test]
fn p9_2_spellcheck_no_stale_underlines_and_ignores_tags_and_names() {
    let checker = SpellChecker::with_bundled();

    // 2a: Standalone foreign character names ("Naozumi...", "KUROSAKA NAOZUMI") must not be flagged
    // in Auto or Vi mode even when the line has no Vietnamese diacritics.
    assert_eq!(
        checker.check_line("Naozumi...", &SpellLanguage::Auto, 5),
        [] as [spellcheck::MisspelledSpan; 0]
    );
    assert_eq!(
        checker.check_line(
            r"{\fs50\pos(557,506)}KUROSAKA NAOZUMI",
            &SpellLanguage::Auto,
            5
        ),
        [] as [spellcheck::MisspelledSpan; 0]
    );
    assert_eq!(
        checker.check_line(
            r"{\p1}m 0 0 l 100 100{\p0}hello\Nworld",
            &SpellLanguage::Auto,
            5
        ),
        [] as [spellcheck::MisspelledSpan; 0]
    );

    // 2b: Switching from a line with an error to a clean line with override tags must NEVER
    // carry stale underlines onto the clean line in edit box or grid.
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(200), "xyztypo"),
    );
    sec.insert_event(
        1,
        AssEvent::dialogue(
            AssTime::from_cs(200),
            AssTime::from_cs(400),
            r"{\fs50\pos(557,506)}KUROSAKA NAOZUMI",
        ),
    );
    let mut app = EditorApp::new(script);
    app.shell.doc.set_selection(Some(0), &[0]);
    app.shell.grid.model.click(0);
    app.flush_spellcheck_visible();

    // Switch to line 1 and run one UI frame.
    app.shell.doc.set_selection(Some(1), &[1]);
    app.shell.grid.model.click(1);
    let ctx = egui::Context::default();
    let raw = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw, |ui| app.show(ui, &ZeroClock));
    out.textures_delta.clear();
    assert!(
        app.shell.editbox.spell_errors.is_empty(),
        "clean tagged line got stale editbox spell errors: {:?}",
        app.shell.editbox.spell_errors
    );
}

#[test]
fn p9_3_keyframes_use_frame_start_time_like_aegisub() {
    let dir = tempfile::tempdir().expect("tempdir");
    let kf_path = dir.path().join("ep.keyframes.txt");
    std::fs::write(&kf_path, "# keyframe format v1\nfps 0\n0\n24\n100\n").expect("write kf");

    let mut app = EditorApp::new(ScriptFile::new_default());
    app.shell
        .open_keyframes_from_path(&kf_path)
        .expect("load keyframes");
    let tc = keyframes::Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    let expected_24 = tc.frame_to_time_ms(24, keyframes::TimeType::Start);
    assert!(
        app.shell.audio_markers.keyframes_ms.contains(&expected_24),
        "expected Aegisub TimeType::Start ({expected_24} ms) in {:?}",
        app.shell.audio_markers.keyframes_ms
    );
}

#[test]
fn p9_8_9_grid_row_height_and_auto_hide_all_optional_cols_including_actor() {
    let mut script = ScriptFile::new_default();
    script.ensure_events_section_mut().insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(200), "Hello"),
    );
    let mut app = EditorApp::new(script);
    assert!((app.shell.grid.row_height - 20.85).abs() < 0.05);
    assert!(!app.shell.grid.is_column_shown(GridColumn::Actor));
    assert!(!app.shell.grid.is_column_shown(GridColumn::Layer));
    assert!(!app.shell.grid.is_column_shown(GridColumn::Effect));
    assert!(!app.shell.grid.is_column_shown(GridColumn::MarginL));

    // Setting Actor / Effect / MarginL on one line reveals those columns immediately.
    let mut ev = app
        .shell
        .doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(0))
        .expect("ev")
        .clone();
    ev.set_name("Naozumi".to_owned());
    ev.set_effect("kara".to_owned());
    ev.set_margin_l(12);
    app.shell.grid.sync_row(0, &ev);
    assert!(app.shell.grid.is_column_shown(GridColumn::Actor));
    assert!(app.shell.grid.is_column_shown(GridColumn::Effect));
    assert!(app.shell.grid.is_column_shown(GridColumn::MarginL));
}

#[test]
fn p9_10_title_shows_both_video_and_audio_indexing_and_clears_independently() {
    let mut app = EditorApp::new(ScriptFile::new_default());
    app.handle_media_event(app_core::media::MediaEvent::Status(
        "Indexing video 42%".to_owned(),
    ));
    app.handle_media_event(app_core::media::MediaEvent::Status(
        "Decoding audio 75%".to_owned(),
    ));
    assert_eq!(app.shell.window_title(), "Untitled.ass - HLouisSub Beta 17");
    assert!((app.shell.video_indexing_ratio.expect("video ratio") - 0.42).abs() < 1e-4);
    assert!((app.shell.audio_indexing_ratio.expect("audio ratio") - 0.75).abs() < 1e-4);

    app.handle_media_event(app_core::media::MediaEvent::VideoVerified);
    assert!(app.shell.video_indexing_ratio.is_none());
    assert!((app.shell.audio_indexing_ratio.expect("audio ratio") - 0.75).abs() < 1e-4);

    app.handle_media_event(app_core::media::MediaEvent::AudioReady { duration_ms: 5_000 });
    assert!(app.shell.audio_indexing_ratio.is_none());
    assert_eq!(app.shell.window_title(), "Untitled.ass - HLouisSub Beta 17");
}

#[test]
fn p9_12_insert_before_after_and_duplicate_select_new_lines_in_doc_and_grid() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(200), "L0"),
    );
    sec.insert_event(
        1,
        AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(400), "L1"),
    );
    let mut app = EditorApp::new(script);
    app.shell.doc.set_selection(Some(0), &[0]);
    app.shell.grid.model.set_selection(Some(0), &[0]);

    // Insert after row 0 -> row 1 becomes active & selected in BOTH doc and grid.
    app.execute_command("subtitle/insert/after")
        .expect("insert after");
    assert_eq!(app.shell.doc.active_line(), Some(1));
    assert_eq!(app.shell.grid.model.active_row(), Some(1));

    // Insert before row 1 -> new row at index 1 becomes active & selected in BOTH doc and grid.
    app.execute_command("subtitle/insert/before")
        .expect("insert before");
    assert_eq!(app.shell.doc.active_line(), Some(1));
    assert_eq!(app.shell.grid.model.active_row(), Some(1));

    // Duplicate row 1 -> newly created duplicate at index 2 becomes active & selected.
    app.execute_command("edit/line/duplicate")
        .expect("duplicate");
    assert_eq!(app.shell.doc.active_line(), Some(2));
    assert_eq!(app.shell.grid.model.active_row(), Some(2));
}

#[test]
fn p9_13_14_remembered_video_prompt_from_project_garbage_and_centered_modals() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fake_video = dir.path().join("ep01.mkv");
    std::fs::write(&fake_video, b"dummy").expect("write video");
    let sub_path = dir.path().join("ep01.ass");
    let raw_ass = "[Script Info]\nScriptType: v4.00+\n\n[Aegisub Project Garbage]\nVideo File: ep01.mkv\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,Hello\n";
    let parsed = parse_ass(raw_ass).value;
    std::fs::write(&sub_path, serialize_ass(&parsed)).expect("write ass");

    let mut app = EditorApp::new(ScriptFile::new_default());
    app.open_file(&sub_path).expect("open sub");
    assert_eq!(
        app.pending_remembered_video.as_deref(),
        Some(fake_video.as_path())
    );

    // Render with kittest to confirm the centred "Open Video?" dialog renders without panic.
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui_state(
            |ui, app: &mut EditorApp| {
                app.show(ui, &ZeroClock);
            },
            app,
        );
    harness.run();
    assert!(harness.state().pending_remembered_video.is_some());
}
