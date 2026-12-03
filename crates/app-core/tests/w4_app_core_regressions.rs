//! W4 cross-review regression tests for `app-core`.

use app_core::dialogs_extra_bridge::{apply_paste_over, commit_type_for_paste_over_mask};
use app_core::scene_detection::{SceneDetectController, try_load_cached_keyframes};
use app_core::{EditorApp, build_demo_script};
use ass_core::{AssEvent, AssTime, ScriptFile, parse_ass};
use document::CommitType;
use edit_ops::PasteOverMask;
use playback::Clock;
use second_sub::{SecondSubFormat, SecondSubMode};
use std::sync::atomic::{AtomicU64, Ordering};
use tempfile::TempDir;
use ui_audio::AudioPanelAction;

struct ManualClock(AtomicU64);
impl Clock for ManualClock {
    fn now_ns(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

#[test]
fn paste_over_mask_derives_exact_commit_type() {
    let text_only = PasteOverMask {
        text: true,
        ..PasteOverMask::default()
    };
    assert_eq!(commit_type_for_paste_over_mask(text_only), CommitType::TEXT);

    let time_only = PasteOverMask {
        start: true,
        ..PasteOverMask::default()
    };
    assert_eq!(
        commit_type_for_paste_over_mask(time_only),
        CommitType::TIMES
    );

    let style_and_layer = PasteOverMask {
        style: true,
        layer: true,
        ..PasteOverMask::default()
    };
    assert_eq!(
        commit_type_for_paste_over_mask(style_and_layer),
        CommitType::STYLES.union(CommitType::ORDER)
    );

    let mut app = EditorApp::new_without_demo_media(build_demo_script(2));
    app.clipboard = "Dialogue: 0,0:00:05.00,0:00:06.00,Sign,,0,0,0,,Pasted text".to_owned();
    app.select_line(0);
    apply_paste_over(&mut app, time_only).expect("paste over times");
    let ev = app.shell.doc.script().events().next().expect("ev0");
    assert_eq!(ev.start(), AssTime::from_cs(500));
}

#[test]
fn visual_drag_session_invalidates_play_res_on_new_script() {
    let src_4k = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 3840
PlayResY: 2160

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,{\\pos(1920,1080)}FourK
";
    let mut app = EditorApp::new_without_demo_media(parse_ass(src_4k).value);
    app_core::visual_tools_bridge::sync_video_overlay_from_doc(&mut app);
    assert!((app.shell.video.overlay.play_res_x - 3840.0).abs() < 1e-3);

    // new_script resets revision & non_text_revision to 0; invalidate() must clear cached PlayRes.
    app.new_script();
    app_core::visual_tools_bridge::sync_video_overlay_from_doc(&mut app);
    assert!(
        (app.shell.video.overlay.play_res_x - 3840.0).abs() > 1.0,
        "stale 4K PlayResX leaked across new_script()"
    );
}

#[test]
fn audio_commit_next_and_nav_skip_filtered_rows_and_sync_grid() {
    let raw = "\
[Script Info]
ScriptType: v4.00+

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,keep alpha
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,hide beta
Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,keep gamma
";
    let mut app = EditorApp::new_without_demo_media(parse_ass(raw).value);
    app.shell.grid.filter.text = "keep".to_owned();
    app.shell.grid.apply_quick_filter(app.shell.doc.script());
    app.select_line(0);

    // audio/commit/next must jump from row 0 directly to row 2 (skipping filtered row 1).
    app.shell.audio.active_selection = timing_controller::TimeRangeMs {
        start_ms: 0,
        end_ms: 1_200,
    };
    app.execute_command("audio/commit/next")
        .expect("commit next");
    assert_eq!(app.shell.doc.active_line(), Some(2));
    assert_eq!(app.shell.grid.model.active_row(), Some(2));

    // At the last visible row (2), audio/commit/next must stay on row 2 (never jump to hidden rows).
    app.execute_command("audio/commit/next")
        .expect("commit next at end");
    assert_eq!(app.shell.doc.active_line(), Some(2));
    assert_eq!(app.shell.grid.model.active_row(), Some(2));
}

#[test]
fn flush_spellcheck_visible_skips_karaoke_template_code_and_fx_lines() {
    let src = concat!(
        "[Script Info]\nScriptType: v4.00+\nSpellcheck Language: en\n\n",
        "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
        "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\k23}xyzq {\\k16}zzqx\n",
        "Comment: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,template line,xyzq\n",
        "Comment: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,code once,local xyzq = 1\n",
        "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,fx,xyzq\n",
        "Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,category categ\n",
    );
    let mut app = EditorApp::new_without_demo_media(parse_ass(src).value);
    app.shell.settings.spellcheck.enabled = true;
    app.shell.grid.spell.last_visible_range = 0..5;

    for row in 0..4 {
        app.select_line(row);
        app.flush_spellcheck_visible();
        assert!(
            app.shell.editbox.spell_errors.is_empty(),
            "row {row} must be skipped by flush_spellcheck_visible"
        );
        assert_eq!(app.shell.grid.spell.row_spans(row), []);
    }

    // Row 4 ("category categ"): only standalone "categ" (bytes 9..14) must be underlined, not
    // the "categ" prefix inside "category".
    app.select_line(4);
    app.flush_spellcheck_visible();
    let spans = app.shell.grid.spell.row_spans(4);
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].range, 9..14);
}

#[test]
fn scene_detection_cache_surfaces_parse_error_instead_of_swallowing() {
    let dir = TempDir::new().expect("tempdir");
    let bad_path = dir.path().join("badkey.scenekf");
    std::fs::write(&bad_path, "not a valid keyframe header\n???\n").expect("write bad cache");

    let res = try_load_cached_keyframes(dir.path(), "badkey");
    assert!(res.is_err(), "corrupt scene cache must return Err");

    let mut ctrl = SceneDetectController::new(Some(dir.path().to_path_buf()));
    assert!(!ctrl.try_load_cache("badkey"));
    let (_, err) = ctrl.poll();
    assert!(err.is_some(), "poll() must surface cached KeyframeError");
}

#[test]
fn spellcheck_bad_user_dict_dir_surfaces_error_notice() {
    let dir = TempDir::new().expect("tempdir");
    let missing = dir.path().join("does_not_exist_dict_dir");
    let mut app = EditorApp::new_without_demo_media(build_demo_script(1));
    app.shell.settings.spellcheck.dict_dir = Some(missing.to_string_lossy().into_owned());
    app.apply_settings_to_shell();
    assert!(
        app.notice.is_some(),
        "missing spellcheck dict_dir must surface an error notice"
    );
}

#[test]
fn empty_style_list_clears_stale_script_styles() {
    let mut app = EditorApp::new_without_demo_media(build_demo_script(1));
    assert_ne!(
        app.shell.dialogs.script_styles.len(),
        0,
        "script styles must be repopulated"
    );

    let no_styles = "\
[Script Info]
ScriptType: v4.00+

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Line
";
    app.shell.doc = document::DocumentController::new(parse_ass(no_styles).value);
    app.sync_ui_from_doc();
    assert!(
        app.shell.dialogs.script_styles.is_empty(),
        "stale script_styles were retained when script has 0 styles"
    );
}

#[test]
fn dirty_second_subtitle_is_never_silently_dropped_on_close_with_save_on_close() {
    let mut main_script = ScriptFile::new_default();
    main_script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(200),
            "Main",
        ));
    let mut sec_script = ScriptFile::new_default();
    sec_script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(200),
            "Second",
        ));

    let mut app = EditorApp::new_without_demo_media(main_script);
    app.open_second_subtitle_script(sec_script, None, SecondSubFormat::Ass);
    app.set_second_subtitle_mode(SecondSubMode::Editable);
    // Dirty ONLY the second subtitle (no path -> cannot auto-save without dialog).
    app.second_sub
        .as_mut()
        .expect("sec")
        .commit_row_timing_ms(0, 100, 300)
        .expect("edit sec");

    app.shell.settings.general.save_on_close = true;
    assert!(
        !app.request_close(),
        "request_close must not confirm close while untitled second subtitle is dirty"
    );
    assert!(app.close_prompt_open);
}

#[test]
fn audio_timing_revert_uses_shell_dialogue_timing_controller() {
    let mut app = EditorApp::new_without_demo_media(build_demo_script(2));
    app.select_line(0);
    app.begin_audio_timing_drag(timing_controller::DragTarget::Start);
    let _ = app.update_audio_timing_drag(500, 0, true);
    assert_eq!(app.shell.audio.active_selection.start_ms, 500);
    app.execute_command("audio/timing/revert")
        .expect("revert command");
    assert_eq!(app.shell.audio.active_selection.start_ms, 0);

    // Ensure AudioPanelAction::AddLeadOut uses settings.audio.lead_out_ms.
    let clock = ManualClock(AtomicU64::new(0));
    app.shell.settings.audio.lead_out_ms = 450;
    app.shell.dialogue_timing.set_audio_duration_ms(30_000);
    // Settle one frame first: the first frame after select_line mirrors the active line into
    // the audio selection, which would overwrite the selection set below.
    let ctx = egui::Context::default();
    app.media_post_show(&ctx, &clock);
    app.shell.audio.active_selection = timing_controller::TimeRangeMs {
        start_ms: 1_000,
        end_ms: 2_000,
    };
    app.shell.last_audio_action = Some(AudioPanelAction::AddLeadOut);
    app.media_post_show(&ctx, &clock);
    assert_eq!(app.shell.audio.active_selection.end_ms, 2_450);
}

#[test]
fn w7_lead_in_out_not_doubled_and_auto_commit_and_snap_scene() {
    // 3a: When ui-audio already updated dialogue_timing & audio.active_selection, media_post_show
    // must NOT apply AddLeadIn / AddLeadOut a second time.
    let mut app = EditorApp::new_without_demo_media(build_demo_script(2));
    app.select_line(0);
    app.shell.settings.audio.lead_in_ms = 200;
    app.shell.settings.audio.lead_out_ms = 300;
    app.shell.dialogue_timing.set_audio_duration_ms(30_000);
    app.shell.dialogue_timing.config.lead_in_ms = 200;
    app.shell.dialogue_timing.config.lead_out_ms = 300;
    let ctx = egui::Context::default();
    let clock = ManualClock(AtomicU64::new(0));
    app.media_post_show(&ctx, &clock);

    app.shell
        .dialogue_timing
        .set_uncommitted_selection(1_000, 2_000);
    app.shell.dialogue_timing.add_lead_in();
    app.shell.audio.active_selection = app.shell.dialogue_timing.selection_ms();
    app.shell.last_audio_action = Some(AudioPanelAction::AddLeadIn);
    app.media_post_show(&ctx, &clock);
    assert_eq!(app.shell.audio.active_selection.start_ms, 800);

    app.shell.dialogue_timing.add_lead_out();
    app.shell.audio.active_selection = app.shell.dialogue_timing.selection_ms();
    app.shell.last_audio_action = Some(AudioPanelAction::AddLeadOut);
    app.media_post_show(&ctx, &clock);
    assert_eq!(app.shell.audio.active_selection.end_ms, 2_300);

    // 3e: Preferences > Audio "Auto-commit timing changes" ON syncs into shell.audio.auto_commit
    // on apply_settings and commits immediately on AudioPanelAction::SelectionChanged.
    app.shell.settings.audio.auto_commit = true;
    app.apply_settings_to_shell();
    assert!(app.shell.audio.auto_commit);
    app.shell.audio.active_selection = timing_controller::TimeRangeMs {
        start_ms: 850,
        end_ms: 2_350,
    };
    app.shell.last_audio_action = Some(AudioPanelAction::SelectionChanged(
        app.shell.audio.active_selection,
    ));
    app.media_post_show(&ctx, &clock);
    let ev0 = app.shell.doc.script().events().next().expect("ev0");
    assert_eq!(ev0.start().as_ms(), 850);
    assert_eq!(ev0.end().as_ms(), 2_350);

    // 3b: time/snap/scene snaps start/end to surrounding keyframes (1:02.30-1:06.67 -> 1:02.04-1:04.04).
    let tc = keyframes::Timecodes::from_cfr(24_000, 1_001).expect("23.976");
    let mut script = ass_core::parse_ass(
        "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:01:02.30,0:01:06.67,Default,,0,0,0,,Line 7\n",
    )
    .value;
    let _ = script.styles_section_mut();
    let mut app_scene = EditorApp::new_without_demo_media(script);
    app_scene.shell.loaded_timecodes = Some(tc);
    app_scene.shell.loaded_keyframes = vec![0, 1488, 1536, 1632, 1680];
    let mut pb = playback::PlaybackController::new(
        keyframes::Timecodes::from_cfr(24_000, 1_001).expect("23.976"),
        2000,
        vec![0, 1488, 1536, 1632, 1680],
        playback::PlaybackConfig::default(),
    );
    pb.seek_frame(1495);
    app_scene.shell.playback = Some(pb);
    app_scene.select_line(0);
    app_scene
        .execute_command("time/snap/scene")
        .expect("time/snap/scene");
    let ev7 = app_scene.shell.doc.script().events().next().expect("ev7");
    assert_eq!(ev7.start().as_cs(), 6204, "1:02.04");
    assert_eq!(ev7.end().as_cs(), 6404, "1:04.04");
}
