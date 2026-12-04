//! W4 cross-review regression tests for `app-core`.

use app_core::dialogs_extra_bridge::{apply_paste_over, commit_type_for_paste_over_mask};
use app_core::scene_detection::{SceneDetectController, try_load_cached_keyframes};
use app_core::{EditorApp, build_demo_script};
use ass_core::{AssEvent, AssTime, ScriptFile, parse_ass};
use document::CommitType;
use edit_ops::PasteOverMask;
use playback::Clock;
use second_sub::{SecondSubFormat, SecondSubMode};
use std::path::PathBuf;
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
fn has_any_modal_open_tracks_all_modal_sources_and_apply_preloaded_settings_syncs_state() {
    use tempfile::tempdir;

    let mut app = EditorApp::new_without_demo_media(build_demo_script(1));
    assert!(!app.has_any_modal_open());

    app.notice = Some("err".to_owned());
    assert!(app.has_any_modal_open());
    app.notice = None;

    app.first_run_import.prompt_open = true;
    assert!(app.has_any_modal_open());
    app.first_run_import.prompt_open = false;

    app.pending_remembered_video = Some(PathBuf::from("video.mp4"));
    assert!(app.has_any_modal_open());
    app.pending_remembered_video = None;

    app.second_sub_close_prompt_open = true;
    assert!(app.has_any_modal_open());
    app.second_sub_close_prompt_open = false;

    app.close_prompt_open = true;
    assert!(app.has_any_modal_open());
    app.close_prompt_open = false;

    app.shell.dialogs.open = Some(ui_dialogs::ActiveDialog::Properties);
    assert!(app.has_any_modal_open());
    app.shell.dialogs.open = None;

    app.shell.file_menu.modal = Some(ui_shell::file_menu_state::FileModal::ErrorLoading {
        title: "Err".to_owned(),
        message: "msg".to_owned(),
    });
    assert!(app.has_any_modal_open());
    app.shell.file_menu.modal = None;

    app.shell.command_palette_open = true;
    assert!(app.has_any_modal_open());
    app.shell.command_palette_open = false;
    assert!(!app.has_any_modal_open());

    let dir = tempdir().expect("tempdir");
    let cfg_path = dir.path().join("settings.json");
    let mut loaded = settings::AppSettings::default();
    loaded.general.language = "vi_VN".to_owned();
    app.apply_preloaded_settings(&cfg_path, loaded);
    assert_eq!(app.settings_path.as_deref(), Some(cfg_path.as_path()));
    assert_eq!(app.shell.catalog.locale(), i18n_catalog::Locale::Vi);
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

struct BenchSilentAudioProvider(i64);
impl ui_audio::AudioColumnProvider for BenchSilentAudioProvider {
    fn duration_ms(&self) -> i64 {
        self.0
    }
    fn query_columns_into(
        &self,
        _start_ms: i64,
        _end_ms: i64,
        width_px: usize,
        out: &mut Vec<audio_peaks::PeakBucket>,
    ) {
        out.clear();
        out.resize(
            width_px,
            audio_peaks::PeakBucket {
                min: 0,
                max: 0,
                rms: 0,
            },
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn w7h_fix1_row9_click_1_to_8px_right_of_end_never_collapses_and_standalone_end_drop_exact() {
    let script = parse_ass(
        "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Dialogue: 0,0:01:24.50,0:01:26.00,Default,,0,0,0,,Row 9\n",
    )
    .value;
    let ev = script.events().next().expect("ev").clone();
    let snap_index = timing_controller::SnapIndex::build(&script, &[]);
    let mut tc = timing_controller::DialogueTimingController::new(
        timing_controller::TimingControllerConfig {
            auto_commit: false,
            snap_to_keyframes: false,
            snap_to_lines: false,
            snap_to_video: false,
            ..Default::default()
        },
        120_000,
    );
    tc.select_line(0, &ev);

    let mut state = ui_audio::AudioPanelState::new(120_000);
    state.spectrum_mode = false;
    state.auto_snap_keyframes = false;
    state.snap_to_lines = false;
    state.viewport.ms_per_px = 10.0;
    state.viewport.scroll_ms = 80_000.0;
    state.viewport.target_scroll_ms = 80_000.0;
    state.active_selection = tc.selection_ms();

    let pal = theme::palette(theme::ThemeSpec::Dark);
    let cat = i18n_catalog::Catalog::for_locale(i18n_catalog::Locale::En);
    let markers = audio_view::TimelineMarkerIndex::default();
    let provider = BenchSilentAudioProvider(120_000);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(800.0, 220.0));

    let run_panel = |raw: egui::RawInput,
                     st: &mut ui_audio::AudioPanelState,
                     ctrl: &mut timing_controller::DialogueTimingController| {
        let mut act = None;
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| {
                    act = ui_audio::show_audio_panel_with_snap(
                        ui,
                        st,
                        &provider,
                        &markers,
                        Some(&snap_index),
                        Some(ctrl),
                        None,
                        &pal,
                        1,
                        &cat,
                    );
                });
        });
        out.textures_delta.clear();
        act
    };

    let _ = run_panel(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        &mut state,
        &mut tc,
    );
    // Canvas starts at rect.left() = 0.0, top after toolbar (~26 px). Use y=110.0 inside waveform.
    let ex = state.viewport.ms_to_x(86_000);
    let y = 110.0;

    // 1. Plain left-clicks +1..+8 px right of EndMarker must NEVER collapse start onto end.
    for offset in 1..=8 {
        tc.set_uncommitted_selection(84_500, 86_000);
        state.active_selection = tc.selection_ms();
        let click_pos = egui::Pos2::new(ex + offset as f32, y);
        let mut down = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        down.events.push(egui::Event::PointerMoved(click_pos));
        down.events.push(egui::Event::PointerButton {
            pos: click_pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = run_panel(down, &mut state, &mut tc);
        let mut up = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        up.events.push(egui::Event::PointerButton {
            pos: click_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = run_panel(up, &mut state, &mut tc);
        assert!(
            state.active_selection.end_ms > state.active_selection.start_ms,
            "offset +{offset} px collapsed pending range to {:?}",
            state.active_selection
        );
        if offset <= 6 {
            assert_eq!(
                state.active_selection,
                timing_controller::TimeRangeMs {
                    start_ms: 84_500,
                    end_ms: 86_000
                },
                "within 6 px grab radius (+{offset} px) must preserve existing range"
            );
        } else {
            assert_eq!(
                state.active_selection.start_ms, 86_000,
                "beyond grab radius (+{offset} px) left-click sets start past prev_end and swaps to [prev_end, click_ms]"
            );
            assert_eq!(
                state.active_selection.end_ms,
                86_000 + i64::from(offset) * 10
            );
        }
    }

    // 2. Short drag on EndMarker crossing egui drag threshold must NOT trigger clicked_by collapse.
    tc.set_uncommitted_selection(84_500, 86_000);
    state.active_selection = tc.selection_ms();
    let p0 = egui::Pos2::new(ex, y);
    let mut d_down = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    d_down.events.push(egui::Event::PointerMoved(p0));
    d_down.events.push(egui::Event::PointerButton {
        pos: p0,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    let _ = run_panel(d_down, &mut state, &mut tc);
    let p1 = egui::Pos2::new(ex + 7.0, y);
    let mut d_mv = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    d_mv.events.push(egui::Event::PointerMoved(p1));
    let _ = run_panel(d_mv, &mut state, &mut tc);
    let mut d_up = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    d_up.events.push(egui::Event::PointerButton {
        pos: p1,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    let act_rel = run_panel(d_up, &mut state, &mut tc);
    assert_eq!(state.active_selection.start_ms, 84_500);
    assert_eq!(state.active_selection.end_ms, 86_070);
    assert!(state.dragging.is_none());
    assert!(matches!(
        act_rel,
        Some(AudioPanelAction::SelectionChanged(r)) if r.end_ms == 86_070
    ));

    // 3. Standalone EndMarker drag grabbed +3 px off marker and with final move+release on same
    // frame lands at exact +300 ms drop displacement (0 ms error).
    tc.set_uncommitted_selection(84_500, 86_000);
    state.active_selection = tc.selection_ms();
    let grab_pos = egui::Pos2::new(ex + 3.0, y);
    let mut s_down = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    s_down.events.push(egui::Event::PointerMoved(grab_pos));
    s_down.events.push(egui::Event::PointerButton {
        pos: grab_pos,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    let _ = run_panel(s_down, &mut state, &mut tc);
    let mid_pos = egui::Pos2::new(ex + 13.0, y);
    let mut s_mv = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    s_mv.events.push(egui::Event::PointerMoved(mid_pos));
    let _ = run_panel(s_mv, &mut state, &mut tc);
    let drop_pos = egui::Pos2::new(ex + 33.0, y);
    let mut s_drop = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    s_drop.events.push(egui::Event::PointerMoved(drop_pos));
    s_drop.events.push(egui::Event::PointerButton {
        pos: drop_pos,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    let act_drop = run_panel(s_drop, &mut state, &mut tc);
    assert_eq!(state.active_selection.start_ms, 84_500);
    assert_eq!(
        state.active_selection.end_ms, 86_300,
        "standalone EndMarker drag must land at exact displacement (+30 px * 10 ms/px = +300 ms)"
    );
    assert!(state.dragging.is_none());
    assert!(matches!(
        act_drop,
        Some(AudioPanelAction::SelectionChanged(r)) if r.end_ms == 86_300
    ));
}

#[test]
fn w7h_fix1_auto_commit_on_release_prefs_sync_and_undo_restores_selection() {
    let mut app = EditorApp::new_without_demo_media(build_demo_script(2));
    app.select_line(0);
    // Startup wiring mirrors settings.audio.auto_commit (default true).
    assert!(app.shell.audio.auto_commit);
    assert!(app.shell.dialogue_timing.config.auto_commit);

    // Preferences sync updates auto_commit = false and then true back into audio & timing controller.
    app.shell.settings.audio.auto_commit = false;
    app.shell.sync_audio_from_prefs();
    assert!(!app.shell.audio.auto_commit);
    assert!(!app.shell.dialogue_timing.config.auto_commit);

    app.shell.settings.audio.auto_commit = true;
    app.shell.sync_audio_from_prefs();
    assert!(app.shell.audio.auto_commit);
    assert!(app.shell.dialogue_timing.config.auto_commit);

    let orig_end_ms = app
        .shell
        .doc
        .script()
        .events()
        .next()
        .expect("ev0")
        .end()
        .as_ms();

    let ctx = egui::Context::default();
    let clock = ManualClock(AtomicU64::new(0));
    app.media_post_show(&ctx, &clock);

    // Mid-drag SelectionChanged while dragging must NOT commit undo steps prematurely.
    app.shell.audio.dragging = Some(timing_controller::DragTarget::End);
    app.shell.audio.active_selection = timing_controller::TimeRangeMs {
        start_ms: 0,
        end_ms: i64::try_from(orig_end_ms).unwrap_or(1_800) + 200,
    };
    app.shell.last_audio_action = Some(AudioPanelAction::SelectionChanged(
        app.shell.audio.active_selection,
    ));
    app.media_post_show(&ctx, &clock);
    assert_eq!(app.shell.doc.undo_len(), 0);

    // Release clears dragging and emits SelectionChanged -> commits immediately in 1 undo step.
    app.shell.audio.dragging = None;
    app.shell.audio.active_selection = timing_controller::TimeRangeMs {
        start_ms: 0,
        end_ms: 2_300,
    };
    app.shell.last_audio_action = Some(AudioPanelAction::SelectionChanged(
        app.shell.audio.active_selection,
    ));
    app.media_post_show(&ctx, &clock);
    assert_eq!(app.shell.doc.undo_len(), 1);
    assert_eq!(
        app.shell
            .doc
            .script()
            .events()
            .next()
            .expect("ev0")
            .end()
            .as_ms(),
        2_300
    );

    // Undo restores both document timings AND shell.audio.active_selection.
    app.execute_command("edit/undo").expect("undo");
    let ev0 = app.shell.doc.script().events().next().expect("ev0");
    assert_eq!(ev0.end().as_ms(), orig_end_ms);
    assert_eq!(
        app.shell.audio.active_selection.end_ms,
        i64::try_from(orig_end_ms).unwrap_or(0)
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn shell_execute_command_undo_redo_through_app_core_syncs_audio_markers_and_sub_cs() {
    let raw = concat!(
        "[Script Info]\n",
        "ScriptType: v4.00+\n\n",
        "[Events]\n",
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
        "Dialogue: 0,0:00:40.00,0:00:42.00,Default,,0,0,0,,Line 1\n",
        "Dialogue: 0,0:00:45.50,0:00:46.20,Default,,0,0,0,,Line 2\n",
    );
    let mut app = EditorApp::new_without_demo_media(parse_ass(raw).value);
    assert!(app.shell.hosted_by_app_core);
    app.select_line(1);

    let ctx = egui::Context::default();
    let clock = ManualClock(AtomicU64::new(0));
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(1000.0, 600.0));
    let step_gui = |app: &mut EditorApp| {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                app.show(ui, &clock);
            },
        );
        out.textures_delta.clear();
        out.viewport_output
            .values()
            .any(|v| v.repaint_delay.is_zero())
    };

    // Frame 1: syncs row 1 (45.50..46.20) to audio markers & dialogue_timing.
    let _ = step_gui(&mut app);
    assert_eq!(
        app.shell.audio.active_selection,
        timing_controller::TimeRangeMs {
            start_ms: 45_500,
            end_ms: 46_200,
        }
    );

    // Drag start -300 ms (45.20..46.20) and commit through auto_commit on release.
    app.shell.audio.dragging = None;
    app.shell.audio.active_selection = timing_controller::TimeRangeMs {
        start_ms: 45_200,
        end_ms: 46_200,
    };
    app.shell.last_audio_action = Some(AudioPanelAction::SelectionChanged(
        app.shell.audio.active_selection,
    ));
    let _ = step_gui(&mut app);
    assert_eq!(app.shell.doc.undo_len(), 1);
    let ev1_committed = app
        .shell
        .doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(1))
        .expect("ev1");
    assert_eq!(ev1_committed.start(), AssTime::from_cs(4_520));

    // Simulate an uncommitted sub-centisecond nudge (+3 ms) and snap hint before Undo.
    app.shell.audio.active_selection.start_ms = 45_203;
    app.shell.audio.start_snapped_keyframe_ms = Some(45_200);
    app.shell.audio.active_snap_hint = Some(ui_audio::SnapHint {
        time_ms: 45_200,
        is_keyframe: true,
    });

    // Real GUI path: menu/toolbar/Ctrl+Z calls `app.shell.execute_command("edit/undo")`, which
    // forwards through `pending_commands` into `EditorApp::execute_command` on the same frame!
    app.shell.execute_command("edit/undo");
    let repaint_requested = step_gui(&mut app);
    assert!(
        repaint_requested,
        "pending_commands undo must request immediate repaint for widgets"
    );

    let ev1_undone = app
        .shell
        .doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(1))
        .expect("ev1 undone");
    assert_eq!(ev1_undone.start(), AssTime::from_cs(4_550));
    assert_eq!(ev1_undone.end(), AssTime::from_cs(4_620));
    assert_eq!(
        app.shell.audio.active_selection,
        timing_controller::TimeRangeMs {
            start_ms: 45_500,
            end_ms: 46_200,
        },
        "audio waveform markers must revert to 45.50..46.20 (no stale 45.20 or sub-cs residue)"
    );
    assert_eq!(
        app.shell.dialogue_timing.selection_ms(),
        timing_controller::TimeRangeMs {
            start_ms: 45_500,
            end_ms: 46_200,
        }
    );
    assert!(app.shell.audio.start_snapped_keyframe_ms.is_none());
    assert!(app.shell.audio.end_snapped_keyframe_ms.is_none());
    assert!(app.shell.audio.active_snap_hint.is_none());

    // Uncommitted sub-cs offset (-4 ms) before Redo must also be cleared cleanly on Redo.
    app.shell.audio.active_selection.start_ms = 45_496;
    app.shell.execute_command("edit/redo");
    let _ = step_gui(&mut app);

    let ev1_redone = app
        .shell
        .doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(1))
        .expect("ev1 redone");
    assert_eq!(ev1_redone.start(), AssTime::from_cs(4_520));
    assert_eq!(
        app.shell.audio.active_selection,
        timing_controller::TimeRangeMs {
            start_ms: 45_200,
            end_ms: 46_200,
        }
    );
    assert_eq!(
        app.shell.dialogue_timing.selection_ms(),
        timing_controller::TimeRangeMs {
            start_ms: 45_200,
            end_ms: 46_200,
        }
    );
}
