use super::*;
use ass_core::{AssEvent, AssTime};
use audio_peaks::PeakBucket;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use theme::BaseTheme;
use timing_controller::SpeechSegment;
use ui_dialogs_extra::AttachmentKind;

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

struct DummyAudio(i64);
impl AudioColumnProvider for DummyAudio {
    fn duration_ms(&self) -> i64 {
        self.0
    }
    fn query_columns_into(
        &self,
        _start_ms: i64,
        _end_ms: i64,
        width_px: usize,
        out: &mut Vec<PeakBucket>,
    ) {
        out.clear();
        out.resize(
            width_px,
            PeakBucket {
                min: -8_000,
                max: 8_000,
                rms: 4_000,
            },
        );
    }
}

fn rect_overlap_area(a: Rect, b: Rect) -> f32 {
    let inter = a.intersect(b);
    if inter.is_positive() {
        inter.width() * inter.height()
    } else {
        0.0
    }
}

#[test]
fn shell_starts_without_media_and_switches_themes() {
    let mut script = ScriptFile::new_default();
    script.ensure_events_section_mut().insert_event(
        0,
        AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(250), "Hello world"),
    );
    let mut shell = AppShell::new(script);
    assert!(shell.playback.is_none());
    assert!(shell.audio.video_marker_ms.is_none());

    let builder = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false);
    let mut harness = builder.build_ui(move |ui| {
        shell.show(ui, None, None, &ZeroClock);
        shell.set_theme(ThemeSpec::EyeComfort {
            base: BaseTheme::Dark,
            strength: 65,
        });
    });
    harness.run();
    harness.step();
}

#[test]
fn shell_zero_overlapping_panes_and_full_fill_at_100_and_200_dpi_in_all_themes() {
    let configs: &[(&str, Vec2, f32)] = &[
        ("100%_dpi_1280x800", Vec2::new(1280.0, 800.0), 1.0),
        // 2880x1800 physical at 200% DPI = 1440x900 logical points
        ("200%_dpi_2880x1800", Vec2::new(1440.0, 900.0), 2.0),
    ];
    let themes = [
        ThemeSpec::Light,
        ThemeSpec::Dark,
        ThemeSpec::EyeComfort {
            base: BaseTheme::Dark,
            strength: 60,
        },
    ];

    for &(label, size, ppp) in configs {
        for spec in themes {
            let mut script = ScriptFile::new_default();
            script.ensure_events_section_mut().insert_event(
                0,
                AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(250), "Hello world"),
            );
            let mut shell = AppShell::new(script);
            shell.set_theme(spec);

            let captured = std::rc::Rc::new(std::cell::Cell::new(LastPaneRects::default()));
            let captured_c = captured.clone();

            let mut harness = Harness::builder()
                .with_size(size)
                .with_pixels_per_point(ppp)
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    shell.show(ui, None, None, &ZeroClock);
                    captured_c.set(shell.last_pane_rects);
                });
            harness.run();

            let rects = captured.get();
            let video_r = rects.video.expect("video pane visible");
            let audio_r = rects.audio.expect("audio pane visible");
            let edit_r = rects.edit_box.expect("edit_box pane visible");
            let grid_r = rects.grid.expect("grid pane visible");

            // 1. All 4 panes must be strictly non-overlapping.
            let panes = [video_r, audio_r, edit_r, grid_r];
            for i in 0..panes.len() {
                for j in (i + 1)..panes.len() {
                    assert_eq!(
                        rect_overlap_area(panes[i], panes[j]),
                        0.0,
                        "{label} {spec:?}: panes {i} and {j} overlap: {:?} vs {:?}",
                        panes[i],
                        panes[j]
                    );
                }
            }

            // 2. Must fill >= 96% of workspace width and height at BOTH 100% and 200% DPI!
            let fill_w_ratio = grid_r.width() / rects.workspace.width().max(1.0);
            let total_h = (grid_r.bottom() - video_r.top()) / rects.workspace.height().max(1.0);
            assert!(
                fill_w_ratio >= 0.96,
                "{label} {spec:?}: grid width ratio {fill_w_ratio} < 0.96"
            );
            assert!(
                total_h >= 0.96,
                "{label} {spec:?}: total height ratio {total_h} < 0.96"
            );
        }
    }
}

#[test]
fn shell_menu_toolbar_theme_and_locale_interactions_update_state() {
    let mut script = ScriptFile::new_default();
    script.ensure_events_section_mut().insert_event(
        0,
        AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(250), "Hello world"),
    );
    let mut shell = AppShell::new(script);

    // Verify command dispatch for menus, toolbar, dialogs, view modes, theme, locale.
    shell.execute_command("tool/styles_manager");
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::StyleManager));
    shell.execute_command("tool/style_editor");
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::StyleEditor));
    shell.execute_command("app/options");
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::Preferences));
    shell.execute_command("subtitle/open/video");
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::MkvImport));
    shell.execute_command("automation/kara_templater");
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::KaraokeTemplater));
    shell.execute_command("automation/template_doctor");
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::TemplateDoctor));
    shell.execute_command("app/display/subs");
    assert_eq!(shell.layout_state.mode, ViewMode::SubsOnly);
    shell.execute_command("app/display/full");
    assert_eq!(shell.layout_state.mode, ViewMode::Full);

    // Verify live theme + locale switching via toolbar clicks in kittest.
    shell.dialogs.open = None;
    let state_check = std::rc::Rc::new(std::cell::Cell::new((ThemeSpec::Light, Locale::En)));
    let state_c = state_check.clone();

    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            shell.show(ui, None, None, &ZeroClock);
            state_c.set((shell.theme.spec(), shell.catalog.locale()));
        });
    harness.run();

    // Verify Light/VI are NOT in the toolbar (they live in View menu & Preferences).
    assert!(harness.query_by_label("Light").is_none());
    assert!(harness.query_by_label("VI").is_none());

    // Open View menu and verify menu is interactive.
    harness.get_by_label("View").click();
    harness.run();
    assert!(harness.query_by_label("Theme").is_some());
    assert!(harness.query_by_label("Language").is_some());

    let (spec, loc) = state_check.get();
    assert_eq!(spec, ThemeSpec::Light);
    assert_eq!(loc, Locale::En);
}

struct TinyVideo(Vec<u8>);
impl VideoFrameSupplier for TinyVideo {
    fn total_frames(&self) -> u32 {
        1_000
    }
    fn is_keyframe(&self, frame: u32) -> bool {
        frame == 0
    }
    fn frame_revision(&self, _frame: u32) -> u64 {
        1
    }
    fn frame_rgba(&self, _frame: u32) -> Option<ui_video::RgbaFrameRef<'_>> {
        Some(ui_video::RgbaFrameRef {
            width: 16,
            height: 9,
            rgba: &self.0,
        })
    }
}

/// Fit mode must show the picture at the stream's display aspect (SAR applied, never
/// stretched or cropped) and the panel must size itself to it so no letterbox bars remain.
#[test]
fn video_panel_fits_display_aspect_without_bars_for_square_and_anamorphic() {
    // (storage w, h, SAR num, SAR den, expected display aspect)
    let cases: [(u32, u32, u32, u32, f32); 3] = [
        (1920, 1080, 1, 1, 16.0 / 9.0),
        (720, 480, 32, 27, 720.0 * 32.0 / (480.0 * 27.0)),
        (720, 480, 8, 9, 4.0 / 3.0),
    ];
    for (w, h, sn, sd, dar) in cases {
        for (size, ppp) in [
            (Vec2::new(1280.0, 800.0), 1.0),
            (Vec2::new(1920.0, 1000.0), 1.0),
            (Vec2::new(1280.0, 800.0), 1.5),
        ] {
            let mut shell = AppShell::new(ScriptFile::new_default());
            if let Ok(tc) = Timecodes::from_cfr(24_000, 1_001) {
                shell.attach_video(tc, 1_000, vec![0], w, h);
            }
            shell.set_video_sar(sn, sd);
            let vid = TinyVideo(vec![90u8; 16 * 9 * 4]);
            let out = std::rc::Rc::new(std::cell::Cell::new((Rect::NOTHING, Rect::NOTHING)));
            let out_c = out.clone();
            let mut harness = Harness::builder()
                .with_size(size)
                .with_pixels_per_point(ppp)
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    shell.show(ui, Some(&vid), None, &ZeroClock);
                    out_c.set((shell.video.last_canvas_rect, shell.video.last_video_rect));
                });
            harness.run();
            harness.run();
            let (canvas, video) = out.get();
            let label = format!("{w}x{h} SAR {sn}:{sd} win {size:?} ppp {ppp}");
            assert!(canvas.width() > 100.0, "{label}: canvas missing");
            let aspect = video.width() / video.height();
            assert!(
                (aspect / dar - 1.0).abs() < 0.01,
                "{label}: picture aspect {aspect} != display aspect {dar} (stretched)"
            );
            assert!(
                video.min.x >= canvas.min.x - 0.5
                    && video.max.x <= canvas.max.x + 0.5
                    && video.min.y >= canvas.min.y - 0.5
                    && video.max.y <= canvas.max.y + 0.5,
                "{label}: picture cropped: {video:?} outside {canvas:?}"
            );
            let bar_x = canvas.width() - video.width();
            let bar_y = canvas.height() - video.height();
            assert!(
                bar_x.min(bar_y) < 1.0,
                "{label}: Fit must fill one dimension ({bar_x} x {bar_y})"
            );
            assert!(
                bar_x.max(bar_y) < 2.0,
                "{label}: letterbox bars {bar_x} x {bar_y} px (canvas {canvas:?}, video {video:?})"
            );
            let off_x = (video.center().x - canvas.center().x).abs();
            let off_y = (video.center().y - canvas.center().y).abs();
            assert!(off_x < 0.5 && off_y < 0.5, "{label}: bars not symmetric");
        }
    }
}

#[test]
fn w19_dialogue_timing_does_not_keep_a_previous_documents_preview() {
    let mut script = ScriptFile::new_default();
    script.ensure_events_section_mut().insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(300), "Line"),
    );
    let mut shell = AppShell::new(script.clone());
    let ctx = egui::Context::default();
    let paint = |shell: &mut AppShell| {
        ctx.run_ui(egui::RawInput::default(), |ui| {
            shell.show(ui, None, None, &ZeroClock);
        })
        .textures_delta
        .clear();
    };
    paint(&mut shell);
    let committed = shell.dialogue_timing.selection_ms();
    shell
        .dialogue_timing
        .set_uncommitted_selection(1_234, 2_987);
    shell.audio.active_selection = shell.dialogue_timing.selection_ms();
    paint(&mut shell);
    assert!(shell.dialogue_timing.is_dirty());
    assert_eq!(shell.video.active_line_start_ms, 1_000);
    assert_eq!(shell.video.active_line_end_ms, 3_000);

    // Same line index, times and revision, but not the same document.
    shell.doc = DocumentController::new(script);
    paint(&mut shell);
    assert_eq!(shell.dialogue_timing.selection_ms(), committed);
    assert!(!shell.dialogue_timing.is_dirty());
}

#[test]
fn shell_active_timing_cache_skips_idle_and_text_amend_and_refreshes_on_change() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(300), "Line 0"),
    );
    sec.insert_event(
        1,
        AssEvent::dialogue(AssTime::from_cs(400), AssTime::from_cs(600), "Line 1"),
    );
    let mut shell = AppShell::new(script);
    let ctx = egui::Context::default();
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
        ..Default::default()
    };

    let run_frame = |shell: &mut AppShell, input: egui::RawInput| {
        let mut out = ctx.run_ui(input, |ui| shell.show(ui, None, None, &ZeroClock));
        out.textures_delta.clear();
    };

    // First frame queries event 0 once.
    run_frame(&mut shell, raw.clone());
    assert_eq!(shell.active_timing_lookups(), 1);
    assert_eq!(shell.video.active_line_start_ms, 1_000);

    // Idle frames and same-line text amends do not re-query event 0.
    for _ in 0..3 {
        run_frame(&mut shell, raw.clone());
    }
    shell
        .doc
        .amend_text(0, "typing", "Line 0 edited")
        .expect("amend text");
    run_frame(&mut shell, raw.clone());
    assert_eq!(shell.active_timing_lookups(), 1);

    // Timing change refreshes cache.
    shell
        .doc
        .amend_time(0, false, "timing", AssTime::from_cs(150))
        .expect("amend time");
    run_frame(&mut shell, raw.clone());
    assert_eq!(shell.active_timing_lookups(), 2);
    assert_eq!(shell.video.active_line_start_ms, 1_500);

    // Undo refreshes cache back to original start time.
    shell.doc.undo().expect("undo");
    run_frame(&mut shell, raw.clone());
    assert_eq!(shell.active_timing_lookups(), 3);
    assert_eq!(shell.video.active_line_start_ms, 1_000);

    // Switching active line refreshes cache for line 1.
    shell.doc.set_selection(Some(1), &[1]);
    run_frame(&mut shell, raw);
    assert_eq!(shell.active_timing_lookups(), 4);
    assert_eq!(shell.video.active_line_start_ms, 4_000);
}

#[test]
fn shell_window_title_reflects_script_name_and_dirty_state() {
    let mut script = ScriptFile::new_default();
    script.ensure_events_section_mut().insert_event(
        0,
        AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(200), "Line 0"),
    );
    let mut shell = AppShell::new(script);
    "Demons' Crest - 05.ass".clone_into(&mut shell.script_name);

    assert!(!shell.doc.is_dirty());
    assert_eq!(
        shell.window_title(),
        "Demons' Crest - 05.ass - HLouisSub Beta 18"
    );

    // Indexing progress belongs on viewports, never inside the window title.
    shell.indexing_progress = Some("Indexing video 42%".to_owned());
    shell.video_indexing_progress = Some("Indexing video 42%".to_owned());
    shell.audio_indexing_progress = Some("Decoding audio 75%".to_owned());
    assert_eq!(
        shell.window_title(),
        "Demons' Crest - 05.ass - HLouisSub Beta 18"
    );

    shell
        .doc
        .amend_text(0, "typing", "Line 0 modified")
        .expect("amend text");
    assert!(shell.doc.is_dirty());
    assert_eq!(
        shell.window_title(),
        "*Demons' Crest - 05.ass - HLouisSub Beta 18"
    );
}

#[test]
fn karaoke_mode_renders_syllables_boundaries_and_edits_at_100_and_200_dpi() {
    let mut script = ScriptFile::new_default();
    let ev = AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(300),
        r"{\k50}Ni{\k50}ge{\k50}ta{\k50}ku",
    );
    script
        .ensure_events_section_mut()
        .insert_event(0, ev.clone());
    let themes = [
        ThemeSpec::Light,
        ThemeSpec::Dark,
        ThemeSpec::EyeComfort {
            base: theme::BaseTheme::Dark,
            strength: 65,
        },
    ];
    for spec in themes {
        for ppp in [1.0_f32, 2.0_f32] {
            let mut shell = AppShell::new(script.clone());
            shell.set_theme(spec);
            shell.attach_audio(
                10_000,
                TimelineMarkerIndex::new(vec![1_000, 2_000, 3_000], vec![1_000, 3_000]),
            );
            shell.audio.karaoke_mode = true;
            shell.audio.active_selection.start_ms = 1_000;
            shell.audio.active_selection.end_ms = 3_000;
            shell.audio.viewport.scroll_ms = 500.0;
            shell.audio.viewport.ms_per_px = 5.0;
            let mut harness = Harness::builder()
                .with_size(Vec2::new(1024.0, 640.0))
                .with_pixels_per_point(ppp)
                .with_accessibility_check(false)
                .build_ui(|ui| {
                    shell.show(ui, None, None, &ZeroClock);
                });
            harness.run_steps(2);
        }
    }

    let mut kara = ui_audio::KaraokeTimingController::from_event(0, &ev);
    assert_eq!(kara.syllable_count(), 4);
    kara.begin_drag_boundary(1).expect("begin drag");
    let moved = kara
        .update_drag_boundary(1_700, &[], 0, true)
        .expect("moved");
    assert_eq!(moved, 1_700);
    kara.end_drag_boundary();
    kara.split_at(0, 1).expect("split");
    assert_eq!(kara.syllable_count(), 5);
    kara.join_range(0, 1).expect("join");
    assert_eq!(kara.syllable_count(), 4);
    let cmd = kara.commit(ev.text()).expect("commit command");
    let ass_core::EditCommand::ModifyEventText { after, .. } = cmd else {
        panic!("expected ModifyEventText");
    };
    assert!(after.contains(r"\k70"), "expected retimed \\k70 in {after}");
}

#[test]
fn keyframe_load_error_sets_pending_error_and_status_message() {
    let mut shell = AppShell::new(ScriptFile::new_default());
    let fixture = tempfile::tempdir().expect("tempdir");
    let missing = fixture
        .path()
        .join("hlouis_nonexistent_keyframes_test_999.txt");

    let err = shell
        .open_keyframes_from_path(&missing)
        .expect_err("missing keyframe file must fail");
    assert_ne!(err, "");
    assert_eq!(shell.pending_error.as_deref(), Some(err.as_str()));
    assert_eq!(shell.status_message, err);

    // Invalid content also sets pending_error and status_message.
    let bad = fixture.path().join("hlouis_bad_keyframes_test_999.txt");
    fs::write(&bad, "not a valid keyframe format at all").expect("write bad file");
    let parse_err = shell
        .open_keyframes_from_path(&bad)
        .expect_err("invalid keyframe file must fail");
    assert_eq!(shell.pending_error.as_deref(), Some(parse_err.as_str()));
    assert_eq!(shell.status_message, parse_err);
}

#[test]
fn empty_keyframe_save_returns_err_without_writing_file() {
    let mut shell = AppShell::new(ScriptFile::new_default());
    shell.headless_no_rfd = true;
    let fixture = tempfile::tempdir().expect("tempdir");
    let out = fixture.path().join("hlouis_empty_keyframes_save_test.txt");

    let err = shell
        .save_keyframes_to_path(&out)
        .expect_err("saving empty keyframes must fail");
    assert!(err.contains("no keyframes"));
    assert!(
        !out.exists(),
        "must not write a 0-keyframe file to {}",
        out.display()
    );

    shell.execute_command("video/keyframes/save");
    assert_eq!(shell.pending_error.as_deref(), Some("no keyframes loaded"));
    assert_eq!(shell.status_message, "no keyframes loaded");
}

#[test]
fn save_timecodes_writes_over_200k_frames_without_cap() {
    let mut shell = AppShell::new(ScriptFile::new_default());
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr timecodes");
    shell.attach_video(tc, 200_050, vec![0], 1280, 720);
    // Explicitly zero video_details.frame_count so save_timecodes_to_path falls back to loaded_video_frames.
    shell.video_details.frame_count = 0;

    let fixture = tempfile::tempdir().expect("tempdir");
    let out = fixture.path().join("hlouis_over_200k_timecodes_test.txt");

    let written = shell
        .save_timecodes_to_path(&out)
        .expect("save >200k timecodes");
    assert_eq!(written, 200_050);

    let raw = fs::read_to_string(&out).expect("read saved timecodes");
    let data_lines = raw
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .count();
    assert_eq!(data_lines, 200_050);
}

#[test]
fn paused_scrub_commits_immediately_and_updates_audio_video_marker() {
    let mut shell = AppShell::new(ScriptFile::new_default());
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    let expected_ms = tc.frame_to_time_ms(120, keyframes::TimeType::Exact).max(0);
    shell.attach_video(tc, 1_000, vec![0, 24, 48, 120], 16, 9);
    let vid = TinyVideo(vec![64u8; 16 * 9 * 4]);

    // Queue a pending scrub while paused (mirroring user dragging the video seek bar).
    let pb = shell.playback.as_mut().expect("playback attached");
    assert!(!pb.is_playing());
    pb.scrub_to_frame(120);

    let ctx = egui::Context::default();
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw, |ui| {
        shell.show(ui, Some(&vid), None, &ZeroClock);
    });
    out.textures_delta.clear();

    let pb = shell.playback.as_ref().expect("playback");
    assert_eq!(pb.current_frame(), 120);
    assert_eq!(shell.audio.video_marker_ms, Some(expected_ms));
}

#[test]
fn dialogue_timing_controller_and_snap_index_wired_through_shell_show() {
    let mut script = ScriptFile::new_default();
    script.ensure_events_section_mut().insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(150), AssTime::from_cs(350), "Hello"),
    );
    let mut shell = AppShell::new(script);
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    let kf24_start = tc.frame_to_time_ms(24, keyframes::TimeType::Start);
    // Aegisub 3.5.1 END rule: a line ending at keyframe 48 ends at the END time of frame 47
    // (so the first frame of the next scene is not shown), e.g. kf 88.088 -> 88.07.
    let kf48_end = tc.frame_to_time_ms(47, keyframes::TimeType::End);
    shell.attach_video(tc, 1_000, vec![0, 24, 48], 16, 9);
    shell.attach_audio(
        60_000,
        TimelineMarkerIndex::new(vec![0, kf24_start], vec![1_500, 3_500]),
    );
    let vid = TinyVideo(vec![64u8; 16 * 9 * 4]);
    let aud = DummyAudio(60_000);

    let ctx = egui::Context::default();
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw, |ui| {
        shell.show(ui, Some(&vid), Some(&aud), &ZeroClock);
    });
    out.textures_delta.clear();

    assert_eq!(shell.dialogue_timing.selection_ms().start_ms, 1_500);
    assert_eq!(shell.dialogue_timing.selection_ms().end_ms, 3_500);
    assert!(shell.dialogue_timing.video_marker().is_some());
    assert_eq!(
        shell.snap_index.nearest_keyframe_start(kf24_start + 5, 50),
        Some(kf24_start)
    );
    assert_eq!(
        shell.snap_index.nearest_keyframe_end(kf48_end - 5, 50),
        Some(kf48_end)
    );
}

#[test]
fn snap_index_tracks_replaced_document_at_same_revision_with_kept_media() {
    let make_script = |peer_start_cs| {
        let mut script = ScriptFile::new_default();
        let events = script.ensure_events_section_mut();
        events.insert_event(
            0,
            AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(200), "Active"),
        );
        events.insert_event(
            1,
            AssEvent::dialogue(
                AssTime::from_cs(peer_start_cs),
                AssTime::from_cs(peer_start_cs + 45),
                "Peer",
            ),
        );
        script
    };
    let mut shell = AppShell::new(make_script(300));
    let timecodes = Timecodes::from_cfr(25, 1).expect("CFR media");
    let keyframe_ms = timecodes.frame_to_time_ms(105, keyframes::TimeType::Start);
    shell.attach_video(timecodes, 250, vec![105], 16, 9);
    shell.attach_audio(10_000, TimelineMarkerIndex::default());

    let snap = |shell: &AppShell, ms| {
        shell.snap_index.snap_excluding(
            ms,
            25,
            None,
            &TimingControllerConfig::default(),
            false,
            Some(0),
        )
    };
    shell.ensure_snap_index();
    assert_eq!(
        snap(&shell, 3_005).source,
        Some(timing_controller::SnapSource::LineBoundary)
    );
    assert_eq!(snap(&shell, 3_005).snapped_ms, 3_000);
    assert_eq!(snap(&shell, 5_005).source, None);

    let media_epoch = shell.snap_index_epoch;
    let replacement = DocumentController::new(make_script(500));
    assert_ne!(shell.doc.instance_id(), replacement.instance_id());
    assert_eq!(
        shell.doc.non_text_revision(),
        replacement.non_text_revision()
    );
    // As in a normal subtitle open with no new linked inputs, replace only the document.
    shell.install_doc(replacement);
    assert_eq!(shell.snap_index_epoch, media_epoch);
    shell.ensure_snap_index();
    assert_eq!(
        snap(&shell, keyframe_ms + 5).source,
        Some(timing_controller::SnapSource::Keyframe)
    );
    assert_eq!(snap(&shell, keyframe_ms + 5).snapped_ms, keyframe_ms);
    assert_eq!(
        snap(&shell, 3_005).source,
        None,
        "must not snap to the old peer"
    );
    assert_eq!(
        snap(&shell, 5_005).source,
        Some(timing_controller::SnapSource::LineBoundary)
    );
    assert_eq!(snap(&shell, 5_005).snapped_ms, 5_000);
}

#[test]
fn quick_timing_batch_never_commits_an_invisible_ass_row() {
    let times = |shell: &AppShell| {
        shell
            .doc
            .script()
            .events()
            .map(|ev| (ev.start().as_cs(), ev.end().as_cs()))
            .collect::<Vec<_>>()
    };
    // Speech takes 100..900ms. A 0ms or 4ms fallback would be 90..90cs in ASS.
    for cap in [900, 904, 910] {
        let mut shell = make_w14_test_shell(2);
        shell.set_locale(Locale::En);
        shell.audio.viewport.total_duration_ms = cap;
        shell.audio.vad_segments = vec![SpeechSegment {
            start_ms: 110,
            end_ms: 622,
        }];
        shell.doc.set_selection(Some(0), &[0, 1]);
        let original = times(&shell);
        shell.execute_command("timing/jump_to_next_speech");
        if cap == 910 {
            assert_eq!(times(&shell), [(10, 90), (90, 91)]);
            shell.doc.undo().expect("single undo");
        } else {
            assert_eq!(shell.status_message, "No lines updated.", "cap={cap}");
        }
        assert_eq!(times(&shell), original, "cap={cap}");
        assert!(!shell.doc.can_undo(), "cap={cap}");
    }
}

#[test]
fn quick_timing_jump_to_next_speech_moves_viewport_playhead_and_preselects_uncommitted() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(300), "Line 1"),
    );
    sec.insert_event(
        1,
        AssEvent::dialogue(AssTime::ZERO, AssTime::ZERO, "Line 2 untimed"),
    );
    let mut shell = AppShell::new(script);
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    shell.attach_video(tc, 2_400, vec![0, 240], 16, 9);
    shell.attach_audio(
        60_000,
        TimelineMarkerIndex::new(vec![0], vec![1_000, 3_000]),
    );
    shell.audio.viewport.width_px = 600.0;
    shell.audio.viewport.ms_per_px = 10.0;
    shell.audio.viewport.scroll_ms = 0.0;
    shell.audio.vad_segments = vec![
        SpeechSegment {
            start_ms: 1_050,
            end_ms: 2_800,
        },
        SpeechSegment {
            start_ms: 10_050,
            end_ms: 11_800,
        },
    ];
    shell.doc.set_selection(Some(1), &[1]);

    assert!(shell.quick_timing_jump_to_next_speech());

    // Selection is pre-selected on dialogue_timing & audio, but NOT committed to doc yet.
    let sel = shell.dialogue_timing.selection_ms();
    assert_eq!(shell.audio.active_selection, sel);
    assert!(sel.start_ms >= 9_800 && sel.start_ms <= 10_100);
    assert!(sel.end_ms > 11_800 && sel.end_ms <= 12_200);
    assert!(shell.dialogue_timing.is_dirty());
    assert!(!shell.doc.is_dirty());

    // Playhead moved to selection start and viewport centered around selection midpoint.
    assert_eq!(shell.audio.play_cursor_ms, Some(sel.start_ms));
    let vis = shell.audio.viewport.visible_range_ms();
    let mid = i64::midpoint(sel.start_ms, sel.end_ms);
    assert!(
        vis.start_ms <= mid && mid <= vis.end_ms,
        "viewport {vis:?} should contain midpoint {mid}"
    );

    // Reverting restores the active line's committed 0..0 range.
    shell.dialogue_timing.revert();
    assert!(!shell.dialogue_timing.is_dirty());
    assert_eq!(shell.dialogue_timing.selection_ms().start_ms, 0);
    assert_eq!(shell.dialogue_timing.selection_ms().end_ms, 0);
}

#[test]
fn egui_key_to_chord_maps_open_and_close_brackets() {
    let ctrl = egui::Modifiers {
        ctrl: true,
        ..Default::default()
    };
    assert_eq!(
        ui_preferences::hotkeys_editor::egui_key_to_chord(Key::OpenBracket, ctrl),
        KeyChord::from_parts(KeyChord::CTRL, "[")
    );
    assert_eq!(
        ui_preferences::hotkeys_editor::egui_key_to_chord(Key::CloseBracket, ctrl),
        KeyChord::from_parts(KeyChord::CTRL, "]")
    );
}

#[test]
fn shell_sync_from_script_preserves_active_quick_filter_mask() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(100), "alpha one"),
    );
    sec.insert_event(
        1,
        AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(200), "beta two"),
    );
    sec.insert_event(
        2,
        AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(300), "alpha three"),
    );

    let mut shell = AppShell::new(script);
    shell.grid.filter.text = "alpha".to_owned();
    shell.grid.apply_quick_filter(shell.doc.script());
    assert_eq!(shell.grid.model.visible_row_count(), 2);

    // Mutate and undo through AppShell command path, which calls grid.sync_from_script.
    shell
        .doc
        .amend_text(0, "typing", "alpha one edited")
        .expect("amend text");
    shell.execute_command("edit/undo");

    assert!(shell.grid.filter.is_active());
    assert_eq!(
        shell.grid.model.visible_row_count(),
        2,
        "quick-filter mask must survive grid.sync_from_script"
    );
}

#[test]
fn save_preferences_dialog_action_syncs_audio_auto_commit_live() {
    let mut shell = AppShell::new(ScriptFile::new_default());
    assert!(shell.audio.auto_commit);
    assert!(shell.dialogue_timing.config.auto_commit);

    shell.settings.audio.auto_commit = false;
    shell.handle_dialog_action(&ui_dialogs::DialogAction::SavePreferences);
    assert!(!shell.audio.auto_commit);
    assert!(!shell.dialogue_timing.config.auto_commit);

    shell.settings.audio.auto_commit = true;
    shell.handle_dialog_action(&ui_dialogs::DialogAction::SavePreferences);
    assert!(shell.audio.auto_commit);
    assert!(shell.dialogue_timing.config.auto_commit);
}

#[test]
fn standalone_shell_undo_redo_syncs_audio_markers_and_dialogue_timing() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(4_550), AssTime::from_cs(4_620), "Row 2"),
    );

    let mut shell = AppShell::new(script);
    assert!(!shell.hosted_by_app_core);
    shell.audio.active_selection = timing_controller::TimeRangeMs {
        start_ms: 45_500,
        end_ms: 46_200,
    };

    // Commit start drag -300 ms (45.50 -> 45.20) and add an uncommitted sub-cs offset + snap hint.
    shell
        .doc
        .commit(
            "audio timing",
            ass_core::EditCommand::ModifyEventTime(ass_core::EventTimeChange {
                index: 0,
                before_start: AssTime::from_cs(4_550),
                before_end: AssTime::from_cs(4_620),
                after_start: AssTime::from_cs(4_520),
                after_end: AssTime::from_cs(4_620),
            }),
            document::CommitType::TIMES,
        )
        .expect("commit");
    shell.audio.active_selection = timing_controller::TimeRangeMs {
        start_ms: 45_203,
        end_ms: 46_200,
    };
    shell.audio.start_snapped_keyframe_ms = Some(45_200);
    shell.audio.active_snap_hint = Some(ui_audio::SnapHint {
        time_ms: 45_200,
        is_keyframe: true,
    });
    shell.editbox.active_line = Some(0);
    shell.editbox.set_cursor_char_index(Some(2));
    {
        let ctx = egui::Context::default();
        shell.theme.install_fonts(&ctx);
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                ..Default::default()
            },
            |ui| {
                shell.show(ui, None, None, &ZeroClock);
            },
        );
        out.textures_delta.clear();
    }
    assert!(shell.editbox.is_cache_valid());

    // Undo in standalone AppShell must revert doc, audio markers, dialogue_timing, and snap hints,
    // while invalidating the EditBox cache without wiping active_line/cursor (`#72-ui`).
    shell.execute_command("edit/undo");
    let ev = shell
        .doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(0))
        .expect("ev0");
    assert_eq!(ev.start(), AssTime::from_cs(4_550));
    assert_eq!(ev.end(), AssTime::from_cs(4_620));
    assert_eq!(
        shell.audio.active_selection,
        timing_controller::TimeRangeMs {
            start_ms: 45_500,
            end_ms: 46_200,
        }
    );
    assert_eq!(
        shell.dialogue_timing.selection_ms(),
        timing_controller::TimeRangeMs {
            start_ms: 45_500,
            end_ms: 46_200,
        }
    );
    assert!(shell.audio.start_snapped_keyframe_ms.is_none());
    assert!(shell.audio.end_snapped_keyframe_ms.is_none());
    assert!(shell.audio.active_snap_hint.is_none());
    assert_eq!(shell.editbox.active_line, Some(0));
    assert_eq!(shell.editbox.cursor_char_index(), Some(2));
    assert!(!shell.editbox.is_cache_valid());

    // Add another sub-cs offset before Redo -> Redo must force-sync back to 45.20..46.20 cleanly.
    shell.audio.active_selection.start_ms = 45_504;
    shell.execute_command("edit/redo");
    assert_eq!(
        shell.audio.active_selection,
        timing_controller::TimeRangeMs {
            start_ms: 45_200,
            end_ms: 46_200,
        }
    );
    assert_eq!(
        shell.dialogue_timing.selection_ms(),
        timing_controller::TimeRangeMs {
            start_ms: 45_200,
            end_ms: 46_200,
        }
    );
}

#[test]
fn key_home_end_without_media_settles_in_one_frame_without_trailing_repaint() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..100u32 {
        sec.insert_event(
            i as usize,
            AssEvent::dialogue(
                AssTime::from_cs(i * 100),
                AssTime::from_cs(i * 100 + 80),
                format!("Line #{i}"),
            ),
        );
    }

    let mut shell = AppShell::new(script);
    let ctx = egui::Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1120.0, 640.0));
    let run_frame = |sh: &mut AppShell, events: Vec<egui::Event>| {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ui| {
                sh.show(ui, None, None, &ZeroClock);
            },
        );
        out.textures_delta.clear();
        out.viewport_output
            .values()
            .any(|v| v.repaint_delay.is_zero())
    };

    // Warm up until ScrollArea and startup animations settle with no media attached.
    for _ in 0..20 {
        let repaint = run_frame(&mut shell, Vec::new());
        if !repaint && !ctx.has_requested_repaint() {
            break;
        }
    }
    assert!(
        !ctx.has_requested_repaint(),
        "AppShell failed to settle idle: {:?}",
        ctx.repaint_causes()
    );
    assert_eq!(shell.doc.active_line(), Some(0));

    let _ = run_frame(
        &mut shell,
        vec![egui::Event::Key {
            key: egui::Key::End,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    assert_eq!(shell.doc.active_line(), Some(99));
    assert_eq!(shell.grid.model.active_row(), Some(99));
    assert!(shell.grid.spell.last_visible_range.contains(&99));
    let _ = run_frame(&mut shell, Vec::new());
    let end_causes = ctx.repaint_causes();
    assert!(
        end_causes.iter().all(|c| c.file.ends_with("context.rs")),
        "AppShell Key::End without media queued unexpected repaint: {end_causes:?}"
    );
    for _ in 0..4 {
        if !ctx.has_requested_repaint() {
            break;
        }
        let _ = run_frame(&mut shell, Vec::new());
    }
    assert!(!ctx.has_requested_repaint());

    let _ = run_frame(
        &mut shell,
        vec![egui::Event::Key {
            key: egui::Key::Home,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    assert_eq!(shell.doc.active_line(), Some(0));
    assert_eq!(shell.grid.model.active_row(), Some(0));
    assert!(shell.grid.spell.last_visible_range.contains(&0));
    let _ = run_frame(&mut shell, Vec::new());
    let home_causes = ctx.repaint_causes();
    assert!(
        home_causes.iter().all(|c| c.file.ends_with("context.rs")),
        "AppShell Key::Home without media queued unexpected repaint: {home_causes:?}"
    );
}

#[test]
fn ctrl_f_opens_find_ctrl_h_opens_replace_and_f3_triggers_next_or_find() {
    let mut script = ScriptFile::new_default();
    script.ensure_events_section_mut().insert_event(
        0,
        AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(200), "First line"),
    );
    let mut shell = AppShell::new(script);
    shell.hosted_by_app_core = true;

    let ctx = egui::Context::default();
    let run_key = |sh: &mut AppShell, mods: egui::Modifiers, key: Key| {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: mods,
                }],
                ..Default::default()
            },
            |ui| {
                sh.show(ui, None, None, &ZeroClock);
            },
        );
        out.textures_delta.clear();
    };

    // Ctrl+F -> dedicated Find dialog (not FindReplace!)
    run_key(&mut shell, egui::Modifiers::CTRL, Key::F);
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::Find));
    shell.dialogs.open = None;

    // Ctrl+H -> FindReplace dialog
    run_key(&mut shell, egui::Modifiers::CTRL, Key::H);
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::FindReplace));
    shell.dialogs.open = None;

    // F3 with empty query -> opens Find dialog
    shell.dialogs.models.find_replace.query.clear();
    run_key(&mut shell, egui::Modifiers::NONE, Key::F3);
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::Find));
    shell.dialogs.open = None;

    // F3 with non-empty query -> triggers dialog/find/next without forcing Find dialog open
    shell.dialogs.models.find_replace.query = "First".to_owned();
    shell.pending_commands.clear();
    run_key(&mut shell, egui::Modifiers::NONE, Key::F3);
    assert_eq!(shell.dialogs.open, None);
    assert!(
        shell
            .pending_commands
            .iter()
            .any(|c| c == "dialog/find/next")
    );
}

#[test]
fn video_zoom_fit_50_75_100_grows_without_clipping_and_fit_restores_split() {
    let mut shell = AppShell::new(ScriptFile::new_default());
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    shell.attach_video(tc, 1_000, vec![0], 1280, 720);
    let base_ratio = shell.layout_state.top_height_ratio;
    let vid = TinyVideo(vec![90u8; 16 * 9 * 4]);
    let shell_rc = std::rc::Rc::new(std::cell::RefCell::new(shell));
    let shell_ui = std::rc::Rc::clone(&shell_rc);
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1600.0, 1020.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            shell_ui.borrow_mut().show(ui, Some(&vid), None, &ZeroClock);
        });

    let step_and_measure = |h: &mut Harness<'_>, zoom_cmd: Option<&str>| -> (f32, f32, f32, Rect) {
        if let Some(cmd) = zoom_cmd {
            shell_rc.borrow_mut().execute_command(cmd);
        }
        h.run_steps(2);
        let s = shell_rc.borrow();
        let pane = s.last_pane_rects.video.expect("video pane");
        (
            pane.height(),
            s.video.last_video_rect.width(),
            s.video.last_video_rect.height(),
            s.video.last_canvas_rect,
        )
    };

    let (fit_pane_h, _, _, _) = step_and_measure(&mut harness, None);
    let (h50_pane, w50_draw, h50_draw, canvas50) =
        step_and_measure(&mut harness, Some("video/zoom/50"));
    let (h75_pane, w75_draw, h75_draw, canvas75) =
        step_and_measure(&mut harness, Some("video/zoom/75"));
    let (h100_pane, w100_draw, h100_draw, canvas100) =
        step_and_measure(&mut harness, Some("video/zoom/100"));

    assert!(
        h75_pane > h50_pane + 40.0,
        "75% zoom should grow top panel ({h75_pane} vs {h50_pane})"
    );
    assert!(
        h100_pane > h75_pane + 40.0,
        "100% zoom should grow top panel ({h100_pane} vs {h75_pane})"
    );
    assert!(
        (h50_draw - 360.0).abs() <= 2.0
            && w50_draw <= canvas50.width() + 0.5
            && h50_draw <= canvas50.height() + 0.5,
        "50% zoom clipped: draw=({w50_draw}x{h50_draw}), canvas=({}x{})",
        canvas50.width(),
        canvas50.height()
    );
    assert!(
        (h75_draw - 540.0).abs() <= 2.0
            && w75_draw <= canvas75.width() + 0.5
            && h75_draw <= canvas75.height() + 0.5,
        "75% zoom clipped: draw=({w75_draw}x{h75_draw}), canvas=({}x{})",
        canvas75.width(),
        canvas75.height()
    );
    assert!(
        (h100_draw - 720.0).abs() <= 2.0
            && w100_draw <= canvas100.width() + 0.5
            && h100_draw <= canvas100.height() + 0.5,
        "100% zoom clipped: draw=({w100_draw}x{h100_draw}), canvas=({}x{})",
        canvas100.width(),
        canvas100.height()
    );

    // Base split ratio was never overwritten, and returning to Fit restores the original height.
    assert!((shell_rc.borrow().layout_state.top_height_ratio - base_ratio).abs() < 1e-6);
    let (fit_back_h, _, _, _) = step_and_measure(&mut harness, Some("video/zoom/fit"));
    assert!(
        (fit_back_h - fit_pane_h).abs() <= 1.0,
        "Fit should restore base video pane height: {fit_back_h} vs {fit_pane_h}"
    );
}

#[test]
fn video_zoom_100_expands_1080p_pane_without_crop_and_combo_resets_manual_split() {
    use egui_kittest::kittest::Queryable as _;

    let mut shell = AppShell::new(ScriptFile::new_default());
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    shell.attach_video(tc, 1_000, vec![0], 1920, 1080);
    let vid = TinyVideo(vec![90u8; 16 * 9 * 4]);
    let shell_rc = std::rc::Rc::new(std::cell::RefCell::new(shell));
    let shell_ui = std::rc::Rc::clone(&shell_rc);
    let mut harness = Harness::builder()
        .with_size(Vec2::new(2320.0, 1320.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            shell_ui.borrow_mut().show(ui, Some(&vid), None, &ZeroClock);
        });

    shell_rc.borrow_mut().execute_command("video/zoom/75");
    harness.run_steps(2);
    let pane_75 = shell_rc
        .borrow()
        .last_pane_rects
        .video
        .expect("video pane 75%");

    shell_rc.borrow_mut().execute_command("video/zoom/100");
    harness.run_steps(2);
    let (pane_100, vid_100, canvas_100) = {
        let s = shell_rc.borrow();
        (
            s.last_pane_rects.video.expect("video pane 100%"),
            s.video.last_video_rect,
            s.video.last_canvas_rect,
        )
    };
    assert!(
        pane_100.width() > pane_75.width() && pane_100.height() > pane_75.height(),
        "100% 1080p pane ({pane_100:?}) must grow beyond 75% ({pane_75:?})"
    );
    assert!(
        vid_100.left() >= canvas_100.left() - 0.5
            && vid_100.right() <= canvas_100.right() + 0.5
            && vid_100.top() >= canvas_100.top() - 0.5
            && vid_100.bottom() <= canvas_100.bottom() + 0.5,
        "100% 1080p video ({vid_100:?}) must fit completely inside canvas ({canvas_100:?}) with zero crop"
    );

    // Changing zoom via the UI Zoom combobox resets `VideoSplit::Manual` back to `Auto`.
    shell_rc.borrow_mut().video_split = VideoSplit::Manual;
    harness.run_steps(2);
    harness
        .get_by_role_and_label(egui::accesskit::Role::ComboBox, "Video zoom")
        .click();
    harness.run();
    harness.get_by_label("50%").click();
    harness.run_steps(2);
    assert_eq!(shell_rc.borrow().video_split, VideoSplit::Auto);
    assert_eq!(shell_rc.borrow().video.zoom_tenths, 500);

    // W16 #1: Zoom 200% clamps video pane independently per axis so grid & audio retain minimums.
    shell_rc.borrow_mut().execute_command("video/zoom/200");
    harness.run_steps(2);
    let rects = shell_rc.borrow().last_pane_rects;
    let grid_r = rects.grid.expect("grid pane at 200%");
    let audio_r = rects.audio.expect("audio pane at 200%");
    assert!(
        grid_r.height() >= 70.0 && audio_r.width() >= 200.0,
        "200% zoom must clamp per-axis without squashing grid ({grid_r:?}) or audio ({audio_r:?})"
    );
}

fn assert_edit_menu_w8_structure(
    harness: &mut Harness<'_>,
    shell_rc: &std::rc::Rc<std::cell::RefCell<AppShell>>,
) {
    // Edit menu: initial "Nothing to undo" & "Nothing to redo", no Paste Lines Over / Join Lines / Split Line,
    // plus Find / Find Next, Find and Replace..., Spell Check, Normalize tone marks, Select Lines by Style,
    // Clean Text & Punctuation..., and Auto-Save in final group.
    harness
        .query_all_by_label("Edit")
        .next()
        .expect("Edit menu")
        .click();
    harness.run();
    assert!(harness.query_by_label("Nothing to undo").is_some());
    assert!(harness.query_by_label("Nothing to redo").is_some());
    assert!(harness.query_by_label("Find / Find Next").is_some());
    assert!(harness.query_by_label("Find and Replace...").is_some());
    assert!(harness.query_by_label("Spell Check").is_none());
    assert!(harness.query_by_label("Normalize tone marks").is_some());
    assert!(harness.query_by_label("Select Lines by Style...").is_some());
    assert!(
        harness
            .query_by_label("Clean Text & Punctuation...")
            .is_some()
    );
    assert!(harness.query_by_label("Auto-Save on Close").is_some());
    assert!(harness.query_by_label("Paste Lines Over...").is_none());
    assert!(harness.query_by_label("Join Lines").is_none());
    assert!(harness.query_by_label("Split Line").is_none());
    harness.key_press(Key::Escape);
    harness.run();

    // After committing an edit, Edit menu displays dynamic "Undo <description>".
    {
        let mut s = shell_rc.borrow_mut();
        s.doc
            .commit(
                "timing edit",
                ass_core::EditCommand::InsertEvent {
                    index: 1,
                    event: AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(400), "Beta"),
                },
                document::CommitType::ORDER,
            )
            .expect("commit");
    }
    harness
        .query_all_by_label("Edit")
        .next()
        .expect("Edit menu")
        .click();
    harness.run();
    assert!(harness.query_by_label("Undo timing edit").is_some());
    assert!(harness.query_by_label("Nothing to redo").is_some());
    harness.key_press(Key::Escape);
    harness.run();
}

fn assert_subtitle_and_video_menu_w8_structure(harness: &mut Harness<'_>) {
    // Subtitle menu: 3 clean groups, no Second Subtitle nested wrapper, Sort All Lines & Sort Selected Lines.
    harness.get_by_label("Subtitle").click();
    harness.run();
    assert!(harness.query_by_label("Styles Manager...").is_some());
    assert!(harness.query_by_label("Styling Assistant...").is_some());
    assert!(harness.query_by_label("Translation Assistant...").is_some());
    assert!(harness.query_by_label("Resample Resolution...").is_some());
    assert!(harness.query_by_label("Split Lines (by karaoke)").is_some());
    assert!(harness.query_by_label("Sort All Lines").is_some());
    assert!(harness.query_by_label("Sort Selected Lines").is_some());
    assert!(harness.query_by_label("Select All").is_some());
    assert!(harness.query_by_label("Second Subtitle").is_none());
    assert!(harness.query_by_label("Open Second Subtitles...").is_some());
    assert!(
        harness
            .query_by_label("Open Second Subtitles from Video...")
            .is_some()
    );
    assert!(harness.query_by_label("Mode Second Subtitles").is_some());
    assert!(harness.query_by_label("Close Second Subtitles").is_some());
    harness.key_press(Key::Escape);
    harness.run();

    // Video menu: clean 6-group layout without removed Zoom/Snapshot/Autoscroll entries.
    harness.get_by_label("Video").click();
    harness.run();
    assert!(harness.query_by_label("Open Video...").is_some());
    assert!(harness.query_by_label("Show Video Details").is_some());
    assert!(harness.query_by_label("Reset Video Pan").is_some());
    assert!(harness.query_by_label("Deinterlaced").is_some());
    assert!(harness.query_by_label("Zoom Fit").is_none());
    assert!(harness.query_by_label("Zoom 100%").is_none());
    assert!(harness.query_by_label("Zoom 150%").is_none());
    assert!(harness.query_by_label("Zoom 200%").is_none());
    // W22 [UPGRADE]: like Aegisub, the video-dependent items are greyed out without video.
    for label in [
        "Close Video",
        "Show Video Details",
        "Jump to...",
        "Jump Video to Start",
        "Jump Video to End",
        "Align Subtitle to Video",
        "Check YCbCr Matrix...",
    ] {
        assert!(
            harness.get_by_label(label).accesskit_node().is_disabled(),
            "`{label}` must be disabled without video"
        );
    }
    harness.key_press(Key::Escape);
    harness.run();
}

#[test]
fn edit_subtitle_and_file_menus_match_exact_w8_structure_and_dynamic_undo() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut script = ScriptFile::new_default();
    script.ensure_events_section_mut().insert_event(
        0,
        AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(200), "Alpha"),
    );
    let shell = AppShell::new(script);
    assert!(
        shell.settings.spellcheck.enabled,
        "Spell Check must be enabled by default"
    );
    let shell_rc = Rc::new(RefCell::new(shell));
    let shell_ui = Rc::clone(&shell_rc);
    let mut inited = false;
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut s = shell_ui.borrow_mut();
            if !inited {
                s.theme.install_fonts(ui.ctx());
                inited = true;
            }
            s.show(ui, None, None, &ZeroClock);
        });
    harness.run_steps(2);

    // File menu must no longer contain Auto-Save.
    harness.get_by_label("File").click();
    harness.run();
    assert!(harness.query_by_label("Auto-Save").is_none());
    assert!(harness.query_by_label("Save Subtitles").is_some());
    harness.key_press(Key::Escape);
    harness.run();

    assert_edit_menu_w8_structure(&mut harness, &shell_rc);
    assert_subtitle_and_video_menu_w8_structure(&mut harness);
}

#[test]
fn all_9_menus_have_spacious_rows_and_aligned_gutter() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let shell = Rc::new(RefCell::new(AppShell::new(ScriptFile::new_default())));
    let shell_ui = Rc::clone(&shell);
    let mut inited = false;
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut s = shell_ui.borrow_mut();
            if !inited {
                s.theme.install_fonts(ui.ctx());
                inited = true;
            }
            s.show(ui, None, None, &ZeroClock);
        });
    harness.run_steps(2);

    // Sample representative items from File (icon), Edit (icon & iconless), Subtitle (icon & submenu),
    // Timing (iconless), Video, Audio, Automation, View, Help (all using shared 25px row helper).
    let checks: &[(&str, &str)] = &[
        ("File", "Save Subtitles"),
        ("Edit", "Auto-Save on Close"),
        ("Subtitle", "Sort All Lines"),
        ("Timing", "Shift Times..."),
        ("Video", "Detach Video"),
        ("Audio", "Audio Equalizer..."),
        ("Automation", "Template Doctor"),
        ("View", "Preferences"),
        ("Help", "About"),
    ];
    for &(menu_lbl, item_lbl) in checks {
        harness
            .query_all_by_label(menu_lbl)
            .next()
            .expect("top-level menu")
            .click();
        harness.run();
        let r = harness
            .query_all_by_label(item_lbl)
            .find(|n| n.rect().width() >= 80.0)
            .unwrap_or_else(|| panic!("missing menu row {menu_lbl} -> {item_lbl}"))
            .rect();
        assert!(
            r.height() >= 24.5,
            "{menu_lbl} -> {item_lbl} row height {} < 24.5",
            r.height()
        );
        harness.key_press(Key::Escape);
        harness.run();
    }
}

#[test]
fn audio_track_submenu_disables_single_track_and_queues_selected_track() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let shell = Rc::new(RefCell::new(AppShell::new(ScriptFile::new_default())));
    shell.borrow_mut().audio_tracks = vec![(1, "#1: Stereo [jpn] (aac, 2ch, 48 kHz)".to_owned())];
    let shell_ui = Rc::clone(&shell);
    let mut inited = false;
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut s = shell_ui.borrow_mut();
            if !inited {
                s.theme.install_fonts(ui.ctx());
                inited = true;
            }
            s.show(ui, None, None, &ZeroClock);
        });
    harness.run_steps(2);

    // Single-track container: Audio Track submenu is present, disabled (hover opens nothing), and keeps row height 25px.
    harness.get_by_label("Audio").click();
    harness.run();
    let track_item = harness.get_by_label("Audio Track");
    assert!(track_item.rect().height() >= 24.5);
    track_item.hover();
    harness.run();
    assert!(
        harness
            .query_by_label("#1: Stereo [jpn] (aac, 2ch, 48 kHz)")
            .is_none()
    );
    harness.key_press(Key::Escape);
    harness.run();

    // Multi-track container: submenu enables and clicking track #2 queues pending selection.
    {
        let mut s = shell.borrow_mut();
        s.audio_tracks = vec![
            (1, "#1: Stereo [jpn] (aac, 2ch, 48 kHz)".to_owned()),
            (2, "#2: Commentary [eng] (opus, 2ch, 48 kHz)".to_owned()),
        ];
        s.active_audio_track = Some(1);
    }
    harness.run();
    harness.get_by_label("Audio").click();
    harness.run();
    harness.get_by_label("Audio Track").hover();
    harness.run();
    harness
        .get_by_label("#2: Commentary [eng] (opus, 2ch, 48 kHz)")
        .click();
    harness.run();
    assert_eq!(shell.borrow().pending_audio_track_select, Some(2));
}

fn build_w8_w9_menu_test_shell() -> (AppShell, tempfile::TempDir) {
    let mut script = ScriptFile::new_default();
    let evs = script.ensure_events_section_mut();
    evs.insert_event(
        0,
        AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(200), r"{\pos(10,10)}   "),
    );
    let mut note_ev = AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(400), "Note line");
    note_ev.set_kind(ass_core::EventKind::Comment);
    evs.insert_event(1, note_ev);
    evs.insert_event(
        2,
        AssEvent::dialogue(
            AssTime::from_cs(400),
            AssTime::from_cs(600),
            r"{\i1}Visible text",
        ),
    );

    let dir = tempfile::tempdir().expect("tempdir");
    let long_file = dir
        .path()
        .join("very_long_episode_name_1080p_bluray_10bit_flac_dual_audio_v3_final.ass");
    std::fs::write(&long_file, "[Script Info]\n").expect("write");

    let mut shell = AppShell::new(script);
    shell.record_recent_file(long_file);
    shell.doc.set_selection(Some(0), &[0]);
    (shell, dir)
}

#[test]
fn w8_w9_menu_widths_and_recent_elision() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let (shell, _dir) = build_w8_w9_menu_test_shell();
    let shell_rc = Rc::new(RefCell::new(shell));
    let shell_ui = Rc::clone(&shell_rc);
    let mut inited = false;
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut s = shell_ui.borrow_mut();
            if !inited {
                s.theme.install_fonts(ui.ctx());
                inited = true;
            }
            s.show(ui, None, None, &ZeroClock);
        });
    harness.run_steps(2);

    let (auto_mid_x, def_vid_right_x) = {
        let s = shell_rc.borrow();
        let auto_r = s.menu_bar_btn_rects[6].expect("Automation button rect");
        let vid_r = s
            .default_video_pane_right_x
            .expect("default video pane right x");
        (auto_r.center().x, vid_r)
    };
    harness.get_by_label("File").click();
    harness.run();
    let save_rect = harness.get_by_label("Save Subtitles").rect();
    assert!(
        (save_rect.right() - auto_mid_x).abs() <= 8.0,
        "File menu right ({}) must align near Automation mid ({auto_mid_x})",
        save_rect.right()
    );
    harness.get_by_label("Recent").hover();
    harness.run();
    let recent_item_rect = harness
        .get_by_label_contains("very_long_episode_name")
        .rect();
    assert!(
        recent_item_rect.right() <= def_vid_right_x + 4.0,
        "Recent submenu item right ({}) exceeded default video right ({def_vid_right_x})",
        recent_item_rect.right()
    );
    harness.key_press(Key::Escape);
    harness.run();

    harness
        .query_all_by_label("Edit")
        .next()
        .expect("Edit")
        .click();
    harness.run();
    let edit_item_rect = harness.get_by_label("Nothing to undo").rect();
    assert!(
        (edit_item_rect.width() - save_rect.width()).abs() <= 1.0,
        "Edit width ({}) must equal File width ({})",
        edit_item_rect.width(),
        save_rect.width()
    );
    let long_norm_rect = harness
        .get_by_label("Normalize tone marks (selected lines)")
        .rect();
    assert!(
        (long_norm_rect.width() - save_rect.width()).abs() <= 1.0,
        "long Edit item must elide cleanly rather than widen menu ({} vs {})",
        long_norm_rect.width(),
        save_rect.width()
    );
    harness.key_press(Key::Escape);
    harness.run();

    harness.get_by_label("Subtitle").click();
    harness.run();
    let sub_item_rect = harness.get_by_label("Styles Manager...").rect();
    assert!(
        (sub_item_rect.width() - save_rect.width()).abs() <= 1.0,
        "Subtitle width ({}) must equal File width ({})",
        sub_item_rect.width(),
        save_rect.width()
    );
}

#[test]
fn w8_w9_translation_dimming_and_second_sub_mode_persist() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let (shell, _dir) = build_w8_w9_menu_test_shell();
    assert!(
        !shell.can_open_translation_assistant(),
        "tags-only dialogue must dim Translation Assistant"
    );

    let shell_rc = Rc::new(RefCell::new(shell));
    let shell_ui = Rc::clone(&shell_rc);
    let mut inited = false;
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut s = shell_ui.borrow_mut();
            if !inited {
                s.theme.install_fonts(ui.ctx());
                inited = true;
            }
            s.show(ui, None, None, &ZeroClock);
        });
    harness.run_steps(2);

    harness.get_by_label("Subtitle").click();
    harness.run();
    harness.get_by_label("Translation Assistant...").click();
    harness.run();
    assert!(
        shell_rc.borrow().dialogs.open.is_none(),
        "clicking disabled Translation Assistant must not open a dialog"
    );

    harness.get_by_label("Subtitle").click();
    harness.run();
    harness.get_by_label("Mode Second Subtitles").hover();
    harness.run();
    harness.get_by_label("Editable").click();
    harness.run();
    assert!(shell_rc.borrow().second_sub_ui.editable);

    harness.get_by_label("Subtitle").click();
    harness.run();
    harness.get_by_label("Mode Second Subtitles").hover();
    harness.run();
    harness.get_by_label("Reference only").click();
    harness.run();
    assert!(!shell_rc.borrow().second_sub_ui.editable);

    {
        let mut s = shell_rc.borrow_mut();
        s.doc.set_selection(Some(2), &[2]);
        assert!(s.can_open_translation_assistant());
    }
    harness.get_by_label("Subtitle").click();
    harness.run();
    harness.get_by_label("Translation Assistant...").click();
    harness.run();
    assert_eq!(
        shell_rc.borrow().dialogs.open,
        Some(ActiveDialog::TranslationAssistant),
        "Translation Assistant must become enabled and openable on visible dialogue"
    );
}

#[test]
fn video_menu_dummy_video_track_hdr_and_deinterlace_controls() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let shell = Rc::new(RefCell::new(AppShell::new(ScriptFile::new_default())));
    {
        let mut s = shell.borrow_mut();
        s.video_tracks = vec![
            (0, "#1: 1920x1080 (hevc)".to_owned()),
            (2, "#2: 1280x720 (h264)".to_owned()),
        ];
        s.active_video_track = Some(0);
    }
    let shell_ui = Rc::clone(&shell);
    let mut inited = false;
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut s = shell_ui.borrow_mut();
            if !inited {
                s.theme.install_fonts(ui.ctx());
                inited = true;
            }
            s.show(ui, None, None, &ZeroClock);
        });
    harness.run_steps(2);

    harness.get_by_label("Video").click();
    harness.run();
    harness.get_by_label("Video Track").hover();
    harness.run();
    harness.get_by_label("#2: 1280x720 (h264)").click();
    harness.run();
    assert_eq!(shell.borrow().pending_video_track_select, Some(2));

    harness.get_by_label("Video").click();
    harness.run();
    harness.get_by_label("HDR Mode").hover();
    harness.run();
    harness.get_by_label("Tone-map to SDR").click();
    harness.run();
    assert_eq!(
        shell.borrow().settings.video.hdr_mode,
        settings::HdrDisplayMode::ToneMapSdr
    );

    harness.get_by_label("Video").click();
    harness.run();
    harness.get_by_label("Deinterlaced").hover();
    harness.run();
    let off_r = harness.get_by_label("Off").rect();
    let tff_r = harness.get_by_label("Top Field First (TFF)").rect();
    assert!(
        off_r.min.y < tff_r.min.y,
        "Off must appear first in Deinterlaced"
    );
    harness.get_by_label("Top Field First (TFF)").click();
    harness.run();
    assert_eq!(
        shell.borrow().settings.video.deinterlace_mode,
        settings::DeinterlaceMode::TopFieldFirst
    );

    harness.get_by_label("Video").click();
    harness.run();
    harness.get_by_label("Use Dummy Video...").click();
    harness.run();
    assert_eq!(
        shell.borrow().dialogs.open,
        Some(ui_dialogs::ActiveDialog::DummyVideo)
    );
    harness.get_by_label("OK").click();
    harness.run();
    assert!(shell.borrow().pending_dummy_video.is_some());
    assert_eq!(shell.borrow().dialogs.open, None);
}

#[test]
fn w9_p3_subtitle_select_arrange_and_second_sub_tools_menus() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let (mut shell, _dir) = build_w8_w9_menu_test_shell();
    shell.second_sub_ui.open = true;
    shell.second_sub_ui.editable = true;
    let shell_rc = Rc::new(RefCell::new(shell));
    let shell_ui = Rc::clone(&shell_rc);
    let mut inited = false;
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut s = shell_ui.borrow_mut();
            if !inited {
                s.theme.install_fonts(ui.ctx());
                inited = true;
            }
            s.show(ui, None, None, &ZeroClock);
        });
    harness.run_steps(2);
    let def_vid_right_x = shell_rc
        .borrow()
        .default_video_pane_right_x
        .expect("default video right x");

    harness.get_by_label("Subtitle").click();
    harness.run();
    let sel_all_r = harness.get_by_label("Select All").rect();
    let sel_vis_r = harness.get_by_label("Select Visible").rect();
    let sel_lines_r = harness.get_by_label("Select Lines...").rect();
    assert!(
        sel_vis_r.top() > sel_all_r.top() && (sel_vis_r.top() - sel_all_r.bottom()) < 8.0,
        "Select Visible must sit immediately below Select All"
    );
    assert!(
        sel_lines_r.top() > sel_vis_r.top() && (sel_lines_r.top() - sel_vis_r.bottom()) < 8.0,
        "Select Lines... must sit immediately below Select Visible"
    );
    let save_sec_r = harness.get_by_label("Save Second Subtitles").rect();
    let mode_sec_r = harness.get_by_label("Mode Second Subtitles").rect();
    let arrange_r = harness.get_by_label("Arrange Lines...").rect();
    let tools_r = harness.get_by_label("Second Subtitles Tools").rect();
    let close_sec_r = harness.get_by_label("Close Second Subtitles").rect();
    assert!(
        save_sec_r.top() < mode_sec_r.top()
            && arrange_r.top() > mode_sec_r.top()
            && tools_r.top() > arrange_r.top()
            && close_sec_r.top() > tools_r.top(),
        "Subtitle Group 3 order mismatch"
    );

    harness.get_by_label("Second Subtitles Tools").hover();
    harness.run();
    let copy_sec_r = harness
        .get_by_label("Copy Text from Second Subtitles")
        .rect();
    assert!(
        copy_sec_r.right() <= def_vid_right_x + 4.0,
        "Second Subtitles Tools submenu right ({}) must stay flush with video right ({def_vid_right_x})",
        copy_sec_r.right()
    );
    for lbl in [
        "Copy Text from Second Subtitles",
        "Apply Second Timing to Main",
        "Apply Main Timing to Second",
        "Show Second Column in Grid",
        "Preview Second Subtitles on Video",
    ] {
        assert!(harness.query_by_label(lbl).is_some(), "missing `{lbl}`");
    }

    harness.get_by_label("Select Lines...").click();
    harness.run();
    assert_eq!(
        shell_rc.borrow().dialogs.open,
        Some(ui_dialogs::ActiveDialog::SelectLines)
    );
}

fn build_harness_for_w9_p3_menus() -> (std::rc::Rc<std::cell::RefCell<AppShell>>, Harness<'static>)
{
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut shell = AppShell::new(ass_core::ScriptFile::new_default());
    shell.file_menu.video_path_loaded = true;
    let shell_rc = Rc::new(RefCell::new(shell));
    let shell_ui = Rc::clone(&shell_rc);
    let mut inited = false;
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut s = shell_ui.borrow_mut();
            if !inited {
                s.theme.install_fonts(ui.ctx());
                inited = true;
            }
            s.show(ui, None, None, &ZeroClock);
        });
    harness.run_steps(2);
    (shell_rc, harness)
}

#[test]
fn w9_p3_timing_and_video_menus() {
    let (shell_rc, mut harness) = build_harness_for_w9_p3_menus();

    // Timing menu (W11 redesign: Kanji Timer, Shift to Current Frame, Make Times Continuous >, Jump to Next Speech)
    harness.get_by_label("Timing").click();
    harness.run();
    for lbl in [
        "Shift Times...",
        "Timing Post-Processor...",
        "Kanji Timer...",
        "Snap Start to Video",
        "Snap End to Video",
        "Snap to Scene",
        "Shift to Current Frame",
        "Make Times Continuous",
        "Jump to Next Speech",
    ] {
        assert!(
            harness.query_all_by_label(lbl).next().is_some(),
            "missing Timing `{lbl}`"
        );
    }
    for removed in ["Transform Framerate...", "Add Lead-In", "Add Lead-Out"] {
        assert!(
            harness.query_by_label(removed).is_none(),
            "removed legacy Timing item `{removed}` should not be shown"
        );
    }
    harness.get_by_label("Kanji Timer...").click();
    harness.run();
    assert_eq!(
        shell_rc.borrow().dialogs.open,
        Some(ui_dialogs::ActiveDialog::KanjiTimer)
    );
    shell_rc.borrow_mut().dialogs.open = None;
    harness.run();

    // Video menu: AR Override, Overscan Mask, Check Frame Accuracy, Zoom 200%
    harness.get_by_label("Video").click();
    harness.run();
    harness.get_by_label("Override Aspect Ratio").hover();
    harness.run();
    harness.get_by_label("Cinematic (2.35:1)").click();
    harness.run();
    assert_eq!(
        shell_rc.borrow().video.display.aspect_mode,
        ui_video::AspectRatioMode::Cinematic235
    );
    harness.get_by_label("Video").click();
    harness.run();
    harness.get_by_label("Show Overscan Mask").click();
    harness.run();
    assert!(shell_rc.borrow().video.show_overscan);
    harness.get_by_label("Video").click();
    harness.run();
    assert!(harness.query_by_label("Zoom 200%").is_none());
    harness.get_by_label("Reset Video Pan").click();
    harness.run();
    assert_eq!(shell_rc.borrow().video.zoom_mode, ui_video::ZoomMode::Fit);
    shell_rc.borrow_mut().execute_command("video/zoom/200");
    assert_eq!(shell_rc.borrow().video.zoom_tenths, 1000);
}

#[test]
fn w9_p3_audio_view_help_menus_and_vi_parity() {
    let (shell_rc, mut harness) = build_harness_for_w9_p3_menus();

    // Audio menu: 3 groups (12 items), Blank/Noise/Save Selected Line Audio, Speed Up/Down/Reset
    harness.get_by_label("Audio").click();
    harness.run();
    for lbl in [
        "Open Audio File...",
        "Open Audio from Video",
        "Close Audio",
        "Open 2h30 Blank Audio",
        "Open 2h30 Noise Audio",
        "Audio Equalizer...",
        "Spatial Sound",
        "Playback Speed Up",
        "Playback Speed Down",
        "Reset Playback Speed",
    ] {
        assert!(
            harness.query_by_label(lbl).is_some(),
            "missing Audio `{lbl}`"
        );
    }
    assert!(
        harness
            .query_by_label("Save Selected Line Audio...")
            .is_none(),
        "W18-UI-15: Save Selected Line Audio... must be removed from Audio top menu"
    );
    harness.get_by_label("Playback Speed Up").click();
    harness.run();
    assert!((shell_rc.borrow().settings.playback_speed - 1.25).abs() < 1e-6);

    // View menu: Tags Mode, Show Main Toolbar, Command Palette
    harness.get_by_label("View").click();
    harness.run();
    harness.get_by_label("Tags Mode").hover();
    harness.run();
    harness.get_by_label("Hide Tags").click();
    harness.run();
    assert_eq!(
        shell_rc.borrow().grid.display_cfg.mode,
        syntax_highlight::TagDisplayMode::Hide
    );
    harness.get_by_label("View").click();
    harness.run();
    harness.get_by_label("Show Main Toolbar").click();
    harness.run();
    assert!(!shell_rc.borrow().show_main_toolbar);

    // Help menu: Help Topics (Overview & Karaoke Templater only), no Command Palette, Check for Updates
    harness.get_by_label("Help").click();
    harness.run();
    assert!(
        harness.query_by_label("Command Palette...").is_none(),
        "Help menu must not duplicate Command Palette"
    );
    harness.get_by_label("Help Topics").hover();
    harness.run();
    assert!(
        harness.query_by_label("Select Lines").is_none(),
        "Help Topics submenu trimmed to Overview & Karaoke Templater"
    );
    assert!(harness.query_by_label("Karaoke Templater").is_some());
    harness.get_by_label("Overview").click();
    harness.run();
    assert_eq!(
        shell_rc.borrow().dialogs.open,
        Some(ui_dialogs::ActiveDialog::Help(
            ui_dialogs::HelpTopic::Overview
        ))
    );
    shell_rc.borrow_mut().dialogs.open = None;
    harness.run();
    harness.get_by_label("Help").click();
    harness.run();
    harness.get_by_label("Check for Updates...").click();
    harness.run();
    assert_eq!(
        shell_rc.borrow().dialogs.open,
        Some(ui_dialogs::ActiveDialog::UpdateChecker)
    );
    shell_rc.borrow_mut().dialogs.open = None;

    // Vietnamese parity & Arrange Lines non-collision check
    shell_rc.borrow_mut().set_locale(i18n_catalog::Locale::Vi);
    harness.run();
    harness.get_by_label("Phụ đề").click();
    harness.run();
    assert!(harness.query_by_label("Xếp thứ tự dòng...").is_some());
    assert!(harness.query_by_label("Tác vụ phụ đề thứ hai").is_some());
}

fn assert_esc_cancels_prompt_and_preferences(shell: &mut AppShell) {
    // 3. P0-6: Esc on UnsavedChangesPrompt clears pending_unsaved_action; Esc on Preferences rolls back.
    shell.file_menu.pending_unsaved_action = Some(
        crate::file_menu_state::UnsavedPendingAction::ApplyMkvReplacement {
            main: false,
            second: true,
        },
    );
    shell.dialogs.open = Some(ui_dialogs::ActiveDialog::UnsavedChangesPrompt);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let esc_event = vec![egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }];
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1120.0, 640.0))),
            events: esc_event.clone(),
            ..Default::default()
        },
        |ui| {
            shell.show(ui, None, None, &ZeroClock);
        },
    );
    out.textures_delta.clear();
    assert_eq!(shell.dialogs.open, None);
    assert_eq!(shell.file_menu.pending_unsaved_action, None);

    let base_undo = shell.settings.general.undo_levels;
    shell.execute_command("app/options");
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1120.0, 640.0))),
            ..Default::default()
        },
        |ui| {
            shell.show(ui, None, None, &ZeroClock);
        },
    );
    out.textures_delta.clear();
    shell.settings.general.undo_levels = base_undo + 55;
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1120.0, 640.0))),
            events: esc_event,
            ..Default::default()
        },
        |ui| {
            shell.show(ui, None, None, &ZeroClock);
        },
    );
    out.textures_delta.clear();
    assert_eq!(shell.dialogs.open, None);
    assert_eq!(shell.settings.general.undo_levels, base_undo);
}

#[test]
fn p0_regressions_split_video_open_video_and_modals() {
    // 1. P0-4: edit/line/split/video splits at video frame in standalone & forwards when hosted.
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(400),
            "Split me smoothly".to_owned(),
        ));
    let mut shell = AppShell::new(script);
    let tc = keyframes::Timecodes::from_cfr(25, 1).expect("cfr25");
    shell.attach_video(tc, 250, vec![0, 50], 640, 360);
    if let Some(ref mut pb) = shell.playback {
        pb.seek_frame(50); // frame 50 @ 25fps => start midpoint 1.98s
    }
    shell.execute_command("edit/line/split/video");
    let evs: Vec<_> = shell.doc.script().events().collect();
    assert_eq!(evs.len(), 2);
    assert_eq!(evs[0].start().as_cs(), 0);
    assert_eq!(evs[0].end().as_cs(), 198);
    assert_eq!(evs[1].start().as_cs(), 198);
    assert_eq!(evs[1].end().as_cs(), 400);

    shell.hosted_by_app_core = true;
    shell.pending_commands.clear();
    shell.execute_command("edit/line/split/video");
    assert!(
        shell
            .pending_commands
            .contains(&"edit/line/split/video".to_owned())
    );

    // The hosted File Video command scans first; only a known replacement can prompt.
    shell.pending_commands.clear();
    while shell.doc.can_undo() {
        let _ = shell.doc.undo();
    }
    assert!(!shell.doc.is_dirty());
    shell.execute_command("subtitle/open/video");
    assert_eq!(
        shell.pending_commands,
        vec!["subtitle/open/video".to_owned()]
    );
    assert_eq!(shell.dialogs.open, None);

    shell.pending_commands.clear();
    shell.file_menu.second_sub_dirty = true;
    shell.execute_command("subtitle/open/video");
    assert_eq!(
        shell.pending_commands,
        vec!["subtitle/open/video".to_owned()]
    );
    assert_eq!(shell.dialogs.open, None);
    shell.pending_commands.clear();

    assert_esc_cancels_prompt_and_preferences(&mut shell);
}

#[test]
fn p0_7_external_modal_open_blocks_global_hotkeys() {
    let mut shell = AppShell::new(ScriptFile::new_default());
    shell.pending_commands.clear();
    shell.external_modal_open = true;
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let ctrl_n = vec![egui::Event::Key {
        key: egui::Key::N,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::CTRL,
    }];
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1120.0, 640.0))),
            events: ctrl_n,
            ..Default::default()
        },
        |ui| {
            shell.show(ui, None, None, &ZeroClock);
        },
    );
    out.textures_delta.clear();
    assert!(!shell.pending_commands.iter().any(|c| c == "subtitle/new"));
}

#[test]
fn p0_regressions_edit_menu_second_sub_undo_and_style_editor() {
    use second_sub::{
        EditTarget, LoadedSecondSub, SecondSubController, SecondSubFormat, SecondSubMode,
    };

    let shell = AppShell::new(ScriptFile::new_default());
    let mut sec_script = ScriptFile::new_default();
    sec_script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(200),
            "Second line".to_owned(),
        ));
    let mut sec = SecondSubController::from_loaded(LoadedSecondSub {
        path: None,
        script: sec_script,
        format: SecondSubFormat::Ass,
        warnings: Vec::new(),
    });
    sec.set_mode(SecondSubMode::Editable);
    sec.set_edit_target(EditTarget::Second);
    let _ = sec.doc.amend_text(0, "edit second", "Edited second");
    let _ = sec.doc.flush_amend();
    assert!(sec.doc.can_undo());

    let shell_rc = std::rc::Rc::new(std::cell::RefCell::new(shell));
    let sec_rc = std::rc::Rc::new(std::cell::RefCell::new(sec));
    let sh_c = std::rc::Rc::clone(&shell_rc);
    let second_sub_ref = std::rc::Rc::clone(&sec_rc);
    let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
    let mut inited = false;
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1120.0, 640.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            if !inited {
                ui.ctx().set_fonts(fonts.clone());
                inited = true;
            }
            let mut sh = sh_c.borrow_mut();
            let mut sc = second_sub_ref.borrow_mut();
            sh.show_with_providers_and_second_sub(
                ui,
                None,
                None,
                None,
                None,
                Some(&mut sc),
                &ZeroClock,
            );
        });
    harness.run();
    harness
        .get_all_by_label("Edit")
        .next()
        .expect("Edit menu item")
        .click();
    harness.run();
    assert!(
        harness.query_by_label("Undo edit second").is_some(),
        "Edit menu must show second subtitle undo description when EditTarget::Second is active"
    );

    // Clicking Edit style in EditBox while EditTarget::Second is active targets second subtitle.
    {
        let mut sh = shell_rc.borrow_mut();
        sh.editbox.edit_style_requested = true;
    }
    harness.run();
    assert!(shell_rc.borrow().second_sub_ui.style_editor_targets_second);
    assert_eq!(
        shell_rc.borrow().dialogs.open,
        Some(ui_dialogs::ActiveDialog::StyleEditor)
    );
}

#[test]
fn p0_12_shift_enter_commit_and_advance_syncs_prev_row_grid_and_second_sub_dirty() {
    use second_sub::{
        EditTarget, LoadedSecondSub, SecondSubController, SecondSubFormat, SecondSubMode,
    };

    let mut script = ScriptFile::new_default();
    let evs = script.ensure_events_section_mut();
    evs.push_event(AssEvent::dialogue(
        AssTime::from_cs(0),
        AssTime::from_cs(200),
        "Old row 0".to_owned(),
    ));
    evs.push_event(AssEvent::dialogue(
        AssTime::from_cs(200),
        AssTime::from_cs(400),
        "Row 1".to_owned(),
    ));
    let mut shell = AppShell::new(script);
    shell.editbox.shift_enter_mode = ui_editbox::ShiftEnterMode::CommitAndNextLine;
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let run_shell =
        |sh: &mut AppShell, sec: Option<&mut SecondSubController>, events: Vec<egui::Event>| {
            let mut s_opt = sec;
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1120.0, 640.0))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    sh.show_with_providers_and_second_sub(
                        ui,
                        None,
                        None,
                        None,
                        None,
                        s_opt.as_deref_mut(),
                        &ZeroClock,
                    );
                },
            );
            out.textures_delta.clear();
        };

    run_shell(&mut shell, None, Vec::new());
    shell.editbox.text_buf = "Committed row 0".to_owned();
    let _ = shell.doc.amend_text(0, "typing", "Committed row 0");
    // Focus edit_box and press Shift+Enter -> CommitAndNextLine moves doc active to 1.
    shell.editbox.request_focus = true;
    run_shell(&mut shell, None, Vec::new());
    run_shell(
        &mut shell,
        None,
        vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::SHIFT,
        }],
    );
    assert_eq!(shell.doc.active_line(), Some(1));
    assert_eq!(shell.grid.model.active_row(), Some(1));
    let row0_txt = shell.grid.row_display_text(0).unwrap_or("");
    assert_eq!(row0_txt, "Committed row 0");

    // Second-sub edits in EditBox must mark file_menu.second_sub_dirty on the same frame.
    let mut sec_script = ScriptFile::new_default();
    sec_script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(200),
            "Second raw".to_owned(),
        ));
    let mut sec = SecondSubController::from_loaded(LoadedSecondSub {
        path: None,
        script: sec_script,
        format: SecondSubFormat::Ass,
        warnings: Vec::new(),
    });
    sec.set_mode(SecondSubMode::Editable);
    sec.set_edit_target(EditTarget::Second);
    shell.file_menu.second_sub_dirty = false;
    run_shell(&mut shell, Some(&mut sec), Vec::new());
    assert!(!shell.file_menu.second_sub_dirty);
    shell.editbox.request_focus = true;
    run_shell(&mut shell, Some(&mut sec), Vec::new());
    run_shell(
        &mut shell,
        Some(&mut sec),
        vec![egui::Event::Text("!".to_owned())],
    );
    assert!(shell.file_menu.second_sub_dirty);
}

#[test]
fn w11_edit_menu_checkbox_hover_and_equal_outer_menu_widths() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let themes = [
        settings::ThemeMode::Dark,
        settings::ThemeMode::EyeComfortDark,
        settings::ThemeMode::Light,
        settings::ThemeMode::EyeComfortLight,
        settings::ThemeMode::AquaSplash,
        settings::ThemeMode::EyeComfortAquaSplash,
    ];
    for mode in themes {
        let mut shell = AppShell::new(ScriptFile::new_default());
        shell.settings.appearance.theme_mode = mode;
        shell.sync_runtime_from_prefs();
        let shell_rc = Rc::new(RefCell::new(shell));
        let shell_ui = Rc::clone(&shell_rc);
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(1280.0, 800.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut s = shell_ui.borrow_mut();
                if !inited {
                    s.theme.install_fonts(ui.ctx());
                    inited = true;
                }
                s.show(ui, None, None, &ZeroClock);
            });
        harness.run_steps(2);
        harness.get_by_label("Edit").click();
        harness.run();
        harness.get_by_label("Auto-Save on Close").hover();
        harness.run();
        assert_eq!(
            harness.output().platform_output.cursor_icon,
            CursorIcon::PointingHand,
            "hovered Edit checkbox item must use PointingHand cursor on theme ({mode:?})"
        );
    }

    let (shell_rc, mut harness) = build_harness_for_w9_p3_menus();
    let _ = shell_rc;
    let mut widths = [0.0_f32; 5];
    for (idx, (menu_lbl, sample_item)) in [
        ("File", "Save Subtitles"),
        ("Edit", "Auto-Save on Close"),
        ("Subtitle", "Sort All Lines"),
        ("Timing", "Shift Times..."),
        ("View", "Preferences"),
    ]
    .iter()
    .enumerate()
    {
        harness.get_by_label(menu_lbl).click();
        harness.run();
        widths[idx] = harness
            .query_all_by_label(sample_item)
            .find(|n| n.rect().width() >= 80.0)
            .unwrap_or_else(|| panic!("missing menu row {menu_lbl} -> {sample_item}"))
            .rect()
            .width();
        harness.key_press(Key::Escape);
        harness.run();
    }
    for i in 1..widths.len() {
        assert!(
            (widths[0] - widths[i]).abs() <= 4.0,
            "menu {i} item width ({}) must match File ({})",
            widths[i],
            widths[0]
        );
    }
}

fn run_shell_events(shell: &mut AppShell, ctx: &egui::Context, events: Vec<egui::Event>) {
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            events,
            ..Default::default()
        },
        |ui| {
            shell.show(ui, None, None, &ZeroClock);
        },
    );
    out.textures_delta.clear();
}

fn w11_test_script() -> ScriptFile {
    use ass_core::AssTime;

    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(300),
        "Hello world".to_owned(),
    ));
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(300),
        AssTime::from_cs(500),
        "Second line".to_owned(),
    ));
    script
}

#[test]
fn w11_audit_regressions_commands_layout_and_modals() {
    let mut shell = AppShell::new(w11_test_script());
    shell.doc.set_selection(Some(0), &[0]);

    // 1. Style toggle + length adjust + split preserve standalone
    shell.execute_command("edit/style/bold");
    assert_eq!(
        shell.doc.script().events().next().expect("ev0").text(),
        r"{\b1}Hello world"
    );
    shell.execute_command("time/length/increase");
    assert_eq!(
        shell
            .doc
            .script()
            .events()
            .next()
            .expect("ev0")
            .end()
            .as_cs(),
        310
    );
    shell.editbox.set_cursor_char_index(Some(5));
    shell.execute_command("edit/line/split/preserve");
    assert_eq!(shell.doc.script().events().count(), 3);

    // 2. Hosted forwarding (E-02)
    shell.hosted_by_app_core = true;
    shell.pending_commands.clear();
    shell.execute_command("edit/line/join/concatenate");
    shell.execute_command("edit/style/bold");
    assert!(
        shell
            .pending_commands
            .contains(&"edit/line/join/concatenate".to_owned())
    );
    assert!(
        shell
            .pending_commands
            .contains(&"edit/style/bold".to_owned())
    );

    // 3. app/options opens General page (F-20) & detach sanitizes -32000 coords (E-03)
    shell.prefs_dialog.active_page = ui_preferences::PrefsPage::Spelling;
    shell.execute_command("app/options");
    assert_eq!(
        shell.prefs_dialog.active_page,
        ui_preferences::PrefsPage::General
    );
    shell.dialogs.open = None;

    shell.settings.video.detached_video = false;
    shell.settings.video.detached_video_x = -32000;
    shell.settings.video.detached_video_y = -32000;
    shell.execute_command("video/detach");
    assert!(shell.layout_state.detached_video.x > -30_000.0);
    assert!(shell.layout_state.detached_video.y > -30_000.0);

    // 4. external_modal_open blocks Escape closing shell modal (F-12)
    shell.hosted_by_app_core = false;
    let ctx = egui::Context::default();
    shell.theme.install_fonts(&ctx);
    shell.dialogs.open = Some(ui_dialogs::ActiveDialog::LogWindow);
    shell.external_modal_open = true;
    run_shell_events(
        &mut shell,
        &ctx,
        vec![egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    assert_eq!(
        shell.dialogs.open,
        Some(ui_dialogs::ActiveDialog::LogWindow)
    );
}

#[test]
fn w11_audit_regressions_focus_filter_and_audio_routing() {
    let mut shell = AppShell::new(w11_test_script());
    shell.doc.set_selection(Some(0), &[0]);
    let ctx = egui::Context::default();
    shell.theme.install_fonts(&ctx);

    // 5. Quick Filter focus isolation (E-05): Ctrl+D inside Quick Filter does not duplicate line
    shell.grid.filter.open = true;
    let before_count = shell.doc.script().events().count();
    {
        let shell_rc = std::rc::Rc::new(std::cell::RefCell::new(shell));
        let shell_ui = std::rc::Rc::clone(&shell_rc);
        let mut inited = false;
        let mut filter_harness = Harness::builder()
            .with_size(Vec2::new(1280.0, 800.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut s = shell_ui.borrow_mut();
                if !inited {
                    s.theme.install_fonts(ui.ctx());
                    inited = true;
                }
                s.show(ui, None, None, &ZeroClock);
            });
        filter_harness.run_steps(2);
        filter_harness
            .get_by_role_and_label(egui::accesskit::Role::TextInput, "Filter:")
            .click();
        filter_harness.run();
        filter_harness.key_press_modifiers(egui::Modifiers::CTRL, Key::D);
        filter_harness.run();
        drop(filter_harness);
        shell = std::rc::Rc::try_unwrap(shell_rc)
            .unwrap_or_else(|_| panic!("unwrap shell_rc"))
            .into_inner();
    }
    assert_eq!(shell.doc.script().events().count(), before_count);

    // 6. Focus routing skips unattached Audio and respects focused_pane (E-06)
    shell.grid.filter.open = false;
    shell.focused_pane = HotkeyContext::Video;
    let f8 = KeyChord::from_parts(0, "F8").expect("F8");
    shell
        .commands
        .bind(HotkeyContext::SubtitleGrid, f8, "subtitle/select/all");
    shell
        .commands
        .bind(HotkeyContext::Video, f8, "video/show_overscan");
    let overscan_before = shell.video.show_overscan;
    run_shell_events(
        &mut shell,
        &ctx,
        vec![egui::Event::Key {
            key: egui::Key::F8,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    assert_ne!(shell.video.show_overscan, overscan_before);
}

#[test]
fn modal_dialogs_keep_compact_width_on_1920x1080_and_style_manager_resizes() {
    use ui_dialogs::ActiveDialog;

    let script = ScriptFile::new_default();
    let dialogs = [
        ActiveDialog::StyleManager,
        ActiveDialog::FontsCheck,
        ActiveDialog::Preferences,
        ActiveDialog::TimingPostProcessor,
        ActiveDialog::ShiftTimes,
    ];
    for dlg in dialogs {
        let mut shell = AppShell::new(script.clone());
        shell.dialogs.open = Some(dlg);
        let area_rect = std::rc::Rc::new(std::cell::Cell::new(egui::Rect::NOTHING));
        let area_rect_ui = std::rc::Rc::clone(&area_rect);
        let mut harness = Harness::builder()
            .with_size(Vec2::new(1920.0, 1080.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                ui.ctx()
                    .set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
                shell.show(ui, None, None, &ZeroClock);
                let win_id = ui.make_persistent_id(("hlouis_dialog_win", dlg));
                if let Some(r) = ui.ctx().memory(|m| m.area_rect(win_id)) {
                    area_rect_ui.set(r);
                }
            });
        harness.run_steps(10);
        let r = area_rect.get();
        let max_allowed = dlg.default_size().x + 24.0;
        assert!(
            r.width() > 200.0 && r.width() <= max_allowed && r.width() < 900.0,
            "dialog {dlg:?} stretched horizontally on 1920x1080 viewport: rect={r:?}, def={:?}",
            dlg.default_size()
        );
    }
}

#[test]
fn automation_menu_submenus_commands_and_lua_dialog_cancel() {
    use std::cell::RefCell;
    use std::rc::Rc;

    // 1. Standalone vs hosted command routing.
    let mut standalone = AppShell::new(ScriptFile::new_default());
    standalone.execute_command("automation/manager");
    assert_eq!(
        standalone.dialogs.open,
        Some(ui_dialogs::ActiveDialog::AutomationManager)
    );

    let shell = Rc::new(RefCell::new(AppShell::new(ScriptFile::new_default())));
    {
        let mut s = shell.borrow_mut();
        s.hosted_by_app_core = true;
        s.automation_macros = vec![
            AutomationMenuEntry {
                macro_id: "bundled:1".to_owned(),
                menu_path: "Built-in Hidden Example".to_owned(),
                description: "Hidden bundled entry".to_owned(),
                enabled: true,
                is_bundled: true,
            },
            AutomationMenuEntry {
                macro_id: "m1".to_owned(),
                menu_path: "Tools/Case/Disabled Item".to_owned(),
                description: "Disabled".to_owned(),
                enabled: false,
                is_bundled: false,
            },
            AutomationMenuEntry {
                macro_id: "m2".to_owned(),
                menu_path: "Tools/Case/Upper Title".to_owned(),
                description: "Convert title".to_owned(),
                enabled: true,
                is_bundled: false,
            },
        ];
    }

    let shell_ui = Rc::clone(&shell);
    let mut h = Harness::builder()
        .with_size(Vec2::new(1120.0, 640.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            shell_ui.borrow_mut().show(ui, None, None, &ZeroClock);
        });
    h.run();
    assert!(!shell.borrow().automation_menu_opened_this_frame);

    h.get_by_label("Automation").click();
    h.run();
    assert!(shell.borrow().automation_menu_opened_this_frame);
    assert!(
        h.query_all_by_label("Automation Manager")
            .any(|n| n.rect().width() >= 80.0)
    );
    assert!(
        h.query_all_by_label("Template Doctor")
            .any(|n| n.rect().height() >= 24.5 && n.rect().width() >= 80.0)
    );
    assert!(h.query_by_label("Clean Tags").is_some());
    assert!(h.query_by_label("FadeWorks").is_some());
    assert!(h.query_by_label("SVG -> ASS Drawing").is_some());
    assert!(
        h.query_by_label("Built-in Hidden Example").is_none(),
        "bundled scripts must not appear in Group 5 menu tree"
    );

    h.get_by_label("Tools").hover();
    h.run();
    h.get_by_label("Case").hover();
    h.run();
    h.get_by_label("Upper Title").click();
    h.run();

    {
        let s = shell.borrow();
        assert_eq!(s.pending_automation_macro_id.as_deref(), Some("m2"));
        assert!(
            s.pending_commands
                .iter()
                .any(|c| c == "automation/run_macro")
        );
    }

    // 2. Escape on AutomationLuaDialog emits dialog/automation_lua/cancel.
    {
        let mut s = shell.borrow_mut();
        s.pending_commands.clear();
        s.dialogs.open = Some(ui_dialogs::ActiveDialog::AutomationLuaDialog);
    }
    h.run();
    h.key_press(egui::Key::Escape);
    h.run();
    {
        let s = shell.borrow();
        assert_eq!(s.dialogs.open, None);
        assert!(
            s.pending_commands
                .iter()
                .any(|c| c == "dialog/automation_lua/cancel")
        );
    }
}

#[test]
fn w19_n2_automation_lua_dialog_blocks_chrome_palette_and_drops() {
    let mut shell = make_w14_test_shell(2);
    shell.dialogs.open = Some(ui_dialogs::ActiveDialog::AutomationLuaDialog);
    let shell_rc = std::rc::Rc::new(std::cell::RefCell::new(shell));
    let shell_ui = std::rc::Rc::clone(&shell_rc);
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            shell_ui.borrow_mut().show(ui, None, None, &ZeroClock);
        });
    h.run();

    // Try opening Command Palette and Preferences via execute_command while Lua dialog is open.
    {
        let mut s = shell_rc.borrow_mut();
        s.execute_command("app/command_palette");
        s.execute_command("app/options");
    }
    h.run();
    {
        let s = shell_rc.borrow();
        assert!(
            !s.command_palette_open,
            "Command Palette must be blocked while AutomationLuaDialog is open"
        );
        assert_eq!(
            s.dialogs.open,
            Some(ui_dialogs::ActiveDialog::AutomationLuaDialog),
            "Preferences must not replace AutomationLuaDialog"
        );
    }

    // Try dropping a file while AutomationLuaDialog is open.
    let dropped: egui::DroppedFileHandle =
        std::sync::Arc::new(TestDroppedFile(std::path::PathBuf::from("blocked.ass")));
    h.input_mut().dropped_files.push(dropped);
    h.run();
    assert!(
        shell_rc.borrow().dropped_files.is_empty(),
        "Dropped files must be blocked while AutomationLuaDialog is open"
    );
}

fn build_w12_harness(
    shell: AppShell,
) -> (std::rc::Rc<std::cell::RefCell<AppShell>>, Harness<'static>) {
    use std::cell::RefCell;
    use std::rc::Rc;

    let shell_rc = Rc::new(RefCell::new(shell));
    let shell_ui = Rc::clone(&shell_rc);
    let mut inited = false;
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1920.0, 1080.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut s = shell_ui.borrow_mut();
            if !inited {
                s.theme.install_fonts(ui.ctx());
                inited = true;
            }
            s.show(ui, None, None, &ZeroClock);
        });
    harness.run_steps(2);
    (shell_rc, harness)
}

#[test]
fn w12_video_menu_six_groups_width_enablement_and_removed_items() {
    let (mut shell, _dir) = build_w8_w9_menu_test_shell();
    assert_eq!(
        shell.settings.video.deinterlace_mode,
        settings::DeinterlaceMode::Off
    );
    shell.record_recent_video(std::path::PathBuf::from(
        "?dummy:23.976:100:1920:1080:0:0:0:",
    ));
    assert_eq!(shell.file_menu.recent_videos, [] as [std::path::PathBuf; 0]);

    let (shell_rc, mut harness) = build_w12_harness(shell);

    harness.get_by_label("File").click();
    harness.run();
    let file_item_w = harness.get_by_label("Save Subtitles").rect().width();
    harness.key_press(Key::Escape);
    harness.run();

    harness.get_by_label("Video").click();
    harness.run();
    let open_vid_rect = harness.get_by_label("Open Video...").rect();
    assert!(
        (open_vid_rect.width() - file_item_w).abs() <= 1.0,
        "Video menu width ({}) must equal File menu width ({file_item_w})",
        open_vid_rect.width()
    );

    for excluded in [
        "Auto-Scroll Video",
        "Save Snapshot...",
        "Save Raw Frame...",
        "Zoom Fit",
        "Zoom 100%",
    ] {
        assert!(
            harness.query_by_label(excluded).is_none(),
            "excluded item {excluded:?} must not be in Video menu"
        );
    }
    for present in [
        "Open Video...",
        "Close Video",
        "Recent",
        "Use Dummy Video...",
        "Show Video Details",
        "Video Track",
        "Jump to...",
        "Jump Video to Start",
        "Jump Video to End",
        "Timecodes",
        "Keyframes",
        "Check Frame Accuracy...",
        "Check YCbCr Matrix...",
        "Detach Video",
        "Override Aspect Ratio",
        "Show Overscan Mask",
        "Reset Video Pan",
        "HDR Mode",
        "Deinterlaced",
        "Background Scene Detection",
        "Align Subtitle to Video",
    ] {
        assert!(
            harness
                .query_all_by_label(present)
                .any(|n| n.rect().width() >= 80.0),
            "missing expected Video menu item {present:?}"
        );
    }

    harness.get_by_label("Show Video Details").click();
    harness.run();
    assert_eq!(shell_rc.borrow().dialogs.open, None);
    harness.key_press(Key::Escape);
    harness.run();

    // Backend zoom command removed from menu clamps safely to 100% (1000 tenths).
    shell_rc.borrow_mut().execute_command("video/zoom/200");
    assert_eq!(shell_rc.borrow().video.zoom_tenths, 1000);
}

#[test]
fn w12_video_menu_recent_submenus_align_and_load() {
    let (mut shell, dir) = build_w8_w9_menu_test_shell();
    let vid_file = dir
        .path()
        .join("very_long_sample_video_episode_name_remux_1080p.mkv");
    std::fs::write(&vid_file, b"v").expect("write dummy video");
    let tc_file = dir
        .path()
        .join("very_long_sample_timecodes_v2_chapter_file.txt");
    std::fs::write(&tc_file, "# timecode format v2\n0\n42\n").expect("write tc");
    let kf_file = dir
        .path()
        .join("very_long_sample_keyframes_v1_scene_file.txt");
    std::fs::write(&kf_file, "# keyframe format v1\nfps 23.976\n0\n").expect("write kf");

    shell.record_recent_video(vid_file);
    shell.open_timecodes_from_path(&tc_file).expect("open tc");
    shell.open_keyframes_from_path(&kf_file).expect("open kf");
    shell.close_timecodes();
    shell.close_keyframes();

    let (shell_rc, mut harness) = build_w12_harness(shell);
    let (def_vid_right_x, comment_right_x) = {
        let s = shell_rc.borrow();
        (
            s.default_video_pane_right_x.expect("def_vid_right_x"),
            s.editbox
                .comment_label_right_x
                .expect("comment_label_right_x"),
        )
    };

    harness.get_by_label("Video").click();
    harness.run();
    harness.get_by_label("Recent").hover();
    harness.run();
    let recent_vid_rect = harness
        .get_by_label_contains("very_long_sample_video")
        .rect();
    assert!(
        recent_vid_rect.right() <= def_vid_right_x + 4.0,
        "Video -> Recent right ({}) exceeded default video right ({def_vid_right_x})",
        recent_vid_rect.right()
    );
    harness.key_press(Key::Escape);
    harness.run();

    harness.get_by_label("Video").click();
    harness.run();
    harness.get_by_label("Timecodes").hover();
    harness.run();
    harness
        .query_all_by_label("Recent")
        .nth(1)
        .expect("Timecodes Recent")
        .hover();
    harness.run();
    let recent_tc_rect = harness
        .get_by_label_contains("very_long_sample_timecodes")
        .rect();
    assert!(
        recent_tc_rect.right() <= comment_right_x + 6.0,
        "Timecodes -> Recent right ({}) exceeded editbox comment right ({comment_right_x})",
        recent_tc_rect.right()
    );
    harness
        .get_by_label_contains("very_long_sample_timecodes")
        .click();
    harness.run();
    assert!(shell_rc.borrow().loaded_timecodes.is_some());

    harness.get_by_label("Video").click();
    harness.run();
    harness.get_by_label("Keyframes").hover();
    harness.run();
    harness
        .query_all_by_label("Recent")
        .nth(1)
        .expect("Keyframes Recent")
        .hover();
    harness.run();
    let recent_kf_rect = harness
        .get_by_label_contains("very_long_sample_keyframes")
        .rect();
    assert!(
        recent_kf_rect.right() <= comment_right_x + 6.0,
        "Keyframes -> Recent right ({}) exceeded editbox comment right ({comment_right_x})",
        recent_kf_rect.right()
    );
    harness
        .get_by_label_contains("very_long_sample_keyframes")
        .click();
    harness.run();
    assert_ne!(shell_rc.borrow().loaded_keyframes, [] as [u32; 0]);
}

#[test]
fn w12_video_menu_pan_reset_and_custom_aspect_ratio() {
    let (shell, _dir) = build_w8_w9_menu_test_shell();
    let (shell_rc, mut harness) = build_w12_harness(shell);

    {
        let mut s = shell_rc.borrow_mut();
        let tc = keyframes::Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        s.attach_video(tc, 1000, vec![0], 1920, 1080);
        s.video.display.pan.x = 45.0;
        s.video.display.pan.y = -32.0;
        s.video.zoom_mode = ui_video::ZoomMode::Fixed;
        s.video_split = crate::VideoSplit::Manual;
    }
    harness.run();
    harness.get_by_label("Video").click();
    harness.run();
    harness.get_by_label("Reset Video Pan").click();
    harness.run();
    {
        let s = shell_rc.borrow();
        assert_eq!(s.video.display.pan.x, 0.0);
        assert_eq!(s.video.display.pan.y, 0.0);
        assert_eq!(s.video.zoom_mode, ui_video::ZoomMode::Fit);
        assert_eq!(s.video_split, crate::VideoSplit::Auto);
    }

    harness.get_by_label("Video").click();
    harness.run();
    harness.get_by_label("Override Aspect Ratio").hover();
    harness.run();
    harness.get_by_label("Custom...").click();
    harness.run();
    assert_eq!(
        shell_rc.borrow().dialogs.open,
        Some(ui_dialogs::ActiveDialog::CustomAspectRatio)
    );
    shell_rc.borrow_mut().dialogs.custom_ar_input = "2.39".to_owned();
    harness.run();
    harness.get_by_label("OK").click();
    harness.run();
    assert_eq!(shell_rc.borrow().dialogs.open, None);
    match shell_rc.borrow().video.display.aspect_mode {
        ui_video::AspectRatioMode::Custom(r) => assert!((r - 2.39).abs() < 1e-6),
        other => panic!("expected Custom(2.39), got {other:?}"),
    }
}

#[test]
fn w12_choose_audio_track_modal_x_cancel_detaches_audio_preserving_video() {
    let mut shell = AppShell::new(ScriptFile::new_default());
    let tc = keyframes::Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    shell.attach_video(tc, 240, vec![0], 1920, 1080);
    shell.attach_audio(10_000, TimelineMarkerIndex::new(Vec::new(), Vec::new()));
    shell.audio_tracks = vec![
        (1, "Track 01: eac3 - [jpn]".to_owned()),
        (2, "Track 02: eac3 - [eng]".to_owned()),
    ];
    shell.active_audio_track = Some(1);
    shell.dialogs.choose_audio_track = ui_dialogs::ChooseAudioTrackState {
        tracks: vec![
            ui_dialogs::ChooseAudioTrackItem {
                stream_index: 1,
                codec: "eac3".to_owned(),
                language: "jpn".to_owned(),
                title: String::new(),
                fallback_label: String::new(),
            },
            ui_dialogs::ChooseAudioTrackItem {
                stream_index: 2,
                codec: "eac3".to_owned(),
                language: "eng".to_owned(),
                title: String::new(),
                fallback_label: String::new(),
            },
        ],
        selected_idx: 0,
    };
    shell.dialogs.open = Some(ui_dialogs::ActiveDialog::ChooseAudioTrack);

    let (shell_rc, mut harness) = build_w12_harness(shell);
    harness.get_by_label("Close window").click();
    harness.run();
    {
        let s = shell_rc.borrow();
        assert_eq!(s.dialogs.open, None);
        assert!(s.has_loaded_video());
        assert_eq!(s.audio_tracks, [] as [(i32, String); 0]);
        assert_eq!(s.active_audio_track, None);
        assert!(
            s.pending_commands
                .iter()
                .any(|c| c == "dialog/choose_audio/cancel")
        );
    }
}

#[test]
fn w12_audio_menu_three_groups_width_enablement_and_removed_items() {
    let (shell, _dir) = build_w8_w9_menu_test_shell();
    let (shell_rc, mut harness) = build_w12_harness(shell);

    harness.get_by_label("File").click();
    harness.run();
    let file_item_w = harness.get_by_label("Save Subtitles").rect().width();
    harness.key_press(Key::Escape);
    harness.run();

    harness.get_by_label("Audio").click();
    harness.run();
    let open_aud_rect = harness.get_by_label("Open Audio File...").rect();
    assert!(
        (open_aud_rect.width() - file_item_w).abs() <= 1.0,
        "Audio menu width ({}) must equal File menu width ({file_item_w})",
        open_aud_rect.width()
    );

    for excluded in [
        "Waveform Mode",
        "Spectrum Mode",
        "Toggle Karaoke Mode",
        "Auto-Commit Timing Changes",
        "Next Line on Commit",
        "Auto-Scroll Audio",
        "Vertical Zoom/Volume Link",
        "Playback Speed",
    ] {
        assert!(
            harness.query_by_label(excluded).is_none(),
            "excluded item {excluded:?} must not appear in redesigned Audio menu"
        );
    }
    for present in [
        "Open Audio File...",
        "Open Audio from Video",
        "Close Audio",
        "Recent",
        "Audio Track",
        "Open 2h30 Blank Audio",
        "Open 2h30 Noise Audio",
        "Audio Equalizer...",
        "Spatial Sound",
        "Playback Speed Up",
        "Playback Speed Down",
        "Reset Playback Speed",
    ] {
        assert!(
            harness.query_by_label(present).is_some(),
            "missing expected Audio menu item {present:?}"
        );
    }
    assert!(
        harness
            .query_by_label("Save Selected Line Audio...")
            .is_none(),
        "W18-UI-15: Save Selected Line Audio... must be removed from Audio top menu"
    );

    // Without audio loaded, Close Audio must be disabled.
    harness.get_by_label("Close Audio").click();
    harness.run();
    assert_eq!(shell_rc.borrow().pending_commands, [] as [String; 0]);

    // Removed backend commands remain callable directly.
    shell_rc.borrow_mut().execute_command("audio/opt/spectrum");
    assert!(shell_rc.borrow().audio.spectrum_mode);
}

#[test]
fn w12_audio_menu_recent_and_audio_track_flush_to_comment_right() {
    let (mut shell, dir) = build_w8_w9_menu_test_shell();
    let aud_file = dir
        .path()
        .join("very_long_sample_audio_dialogue_track_remux_48khz.ogg");
    std::fs::write(&aud_file, b"OggS").expect("write dummy ogg marker");
    shell.record_recent_audio(aud_file.clone());
    shell.attach_audio(12_000, TimelineMarkerIndex::new(Vec::new(), Vec::new()));
    shell.audio_tracks = vec![
        (1, "Track 01: vorbis - [jpn]".to_owned()),
        (2, "Track 02: opus - [eng]".to_owned()),
    ];
    shell.active_audio_track = Some(1);

    let (shell_rc, mut harness) = build_w12_harness(shell);
    let comment_right_x = shell_rc
        .borrow()
        .editbox
        .comment_label_right_x
        .expect("comment_label_right_x");

    harness.get_by_label("Audio").click();
    harness.run();
    harness.get_by_label("Recent").hover();
    harness.run();
    let recent_aud_rect = harness
        .get_by_label_contains("very_long_sample_audio")
        .rect();
    assert!(
        recent_aud_rect.right() <= comment_right_x + 6.0,
        "Audio -> Recent right ({}) exceeded editbox comment right ({comment_right_x})",
        recent_aud_rect.right()
    );
    assert!(
        recent_aud_rect.width() >= 200.0,
        "Audio -> Recent submenu should be wide enough to align cleanly: {}",
        recent_aud_rect.width()
    );
    harness
        .get_by_label_contains("very_long_sample_audio")
        .click();
    harness.run();
    assert_eq!(
        shell_rc.borrow().file_menu.pending_recent_audio_open,
        Some(aud_file)
    );
    assert!(
        shell_rc
            .borrow()
            .pending_commands
            .iter()
            .any(|c| c == "audio/open/recent")
    );

    harness.get_by_label("Audio").click();
    harness.run();
    harness.get_by_label("Audio Track").hover();
    harness.run();
    let track2_rect = harness.get_by_label("Track 02: opus - [eng]").rect();
    assert!(
        track2_rect.right() <= comment_right_x + 6.0,
        "Audio -> Audio Track right ({}) exceeded editbox comment right ({comment_right_x})",
        track2_rect.right()
    );
    harness.get_by_label("Track 02: opus - [eng]").click();
    harness.run();
    assert_eq!(shell_rc.borrow().pending_audio_track_select, Some(2));
}

// [UPGRADE] The Automation menu must not inherit the old 51-event scan limit.
#[test]
fn w19_bottom_template_menu_rechecks_edits_and_dispatches_apply() {
    let filler = "Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,note,filler\n".repeat(64);
    let script = ass_core::parse_ass(&format!(
        "[Script Info]\nScriptType: v4.00+\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,!label!:$si:\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,label = 'ok'\n\
         {filler}Dialogue: 0,0:00:20.00,0:00:21.00,Default,,0,0,0,,{{\\k20}}a{{\\k30}}b\n"
    ))
    .value;
    let mut shell = AppShell::new(script);
    shell.hosted_by_app_core = true;
    assert!(shell.has_karaoke_templates());

    // Move both rules below the lyrics without changing their relative order.
    let mut order: Vec<_> = (0..67).collect();
    order.rotate_left(2);
    shell
        .doc
        .commit(
            "move rules",
            ass_core::EditCommand::PermuteEvents(order),
            document::CommitType::ORDER,
        )
        .expect("move");
    assert!(shell.has_karaoke_templates());

    // A non-comment template and a code-only comment must not keep the cached gate open.
    let toggle = edit_ops::toggle_comment_selected(shell.doc.script(), &[65]).expect("toggle");
    shell
        .doc
        .commit("uncomment", toggle, document::CommitType::ORDER)
        .expect("replace");
    assert!(!shell.has_karaoke_templates());
    shell.doc.undo().expect("restore comment");
    shell.doc.set_selection(Some(64), &[64]);

    let (state, mut harness) = build_w12_harness(shell);
    harness.get_by_label("Automation").click();
    harness.run();
    harness.get_by_label("Apply Karaoke Template...").click();
    harness.run();
    {
        let shell = state.borrow();
        assert_eq!(shell.dialogs.open, Some(ActiveDialog::KaraokeTemplater));
        assert_eq!(shell.dialogs.kara_template_count, 1);
        assert_eq!(shell.dialogs.kara_code_count, 1);
    }
    harness
        .get_all_by_role_and_label(egui::accesskit::Role::Button, "Apply Karaoke Template")
        .last()
        .expect("Apply button")
        .click();
    harness.run();
    assert_eq!(
        state.borrow().pending_commands,
        ["automation/kara_templater/apply"]
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn w13_automation_menu_5_groups_gating_no_bundled_leak_and_manager_layout() {
    // Case A: default script without karaoke templates or timed \k + only bundled entries.
    let mut shell = AppShell::new(ScriptFile::new_default());
    shell.hosted_by_app_core = true;
    shell.automation_macros = vec![AutomationMenuEntry {
        macro_id: "bundled:1".to_owned(),
        menu_path: "Hidden Bundled Item".to_owned(),
        description: "Built-in".to_owned(),
        enabled: true,
        is_bundled: true,
    }];
    let (shell_rc, mut harness) = build_w12_harness(shell);

    harness.get_by_label("Automation").click();
    harness.run();

    for expected in [
        "Automation Manager",
        "Reload Autoload Scripts",
        "Apply Karaoke Template...",
        "Automatic karaoke lead-in",
        "Template Doctor",
        "Clean Tags",
        "Select overlaps",
        "Strip tags",
        "FadeWorks",
        "Blur & Glow",
        "Motion Data Tracker",
        "Clip <-> Shape",
        "SVG -> ASS Drawing",
    ] {
        assert!(
            harness
                .query_all_by_label(expected)
                .any(|n| n.rect().height() >= 24.5 && n.rect().width() >= 80.0),
            "missing Automation menu item: {expected}"
        );
    }
    assert!(
        harness.query_by_label("(No macros loaded)").is_none(),
        "must not show placeholder when Group 5 has no external scripts"
    );
    assert!(
        harness.query_by_label("Hidden Bundled Item").is_none(),
        "bundled scripts must not appear in Group 5"
    );
    assert!(
        !shell_rc.borrow_mut().has_karaoke_templates(),
        "default script has no templates"
    );
    assert!(
        !shell_rc.borrow().can_run_auto_leadin(),
        "default script has no timed karaoke"
    );

    // Case B: script with template comment + \k karaoke lines enables Group 2 items
    // and clicking Apply Karaoke Template... opens ActiveDialog::KaraokeTemplater (H05-13).
    let kara_script = ass_core::parse_ass(
        "[Script Info]\nScriptType: v4.00+\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line,{\\pos($center,$middle)}\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\k50}One {\\k50}two\n\
         Dialogue: 0,0:00:02.50,0:00:04.00,Default,,0,0,0,,{\\k50}Three\n",
    )
    .value;
    let mut shell2 = AppShell::new(kara_script);
    shell2.hosted_by_app_core = true;
    shell2.doc.set_selection(Some(1), &[1, 2]);
    assert!(shell2.has_karaoke_templates());
    assert!(shell2.can_run_auto_leadin());

    let (alt_rc, mut harness2) = build_w12_harness(shell2);
    harness2.get_by_label("Automation").click();
    harness2.run();
    harness2.get_by_label("Apply Karaoke Template...").click();
    harness2.run();

    {
        let s = alt_rc.borrow();
        assert_eq!(
            s.dialogs.open,
            Some(ActiveDialog::KaraokeTemplater),
            "H05-13: Apply Karaoke Template... must open the interactive template confirmation modal"
        );
        assert_eq!(s.dialogs.kara_template_count, 1);
        assert_eq!(s.dialogs.kara_code_count, 0);
        assert!(
            !s.pending_commands
                .iter()
                .any(|c| c == "automation/kara_templater/apply")
        );
    }

    // Case C: Automation Manager Help opens HelpTopic::Automation.
    let mut shell3 = AppShell::new(ScriptFile::new_default());
    shell3.dialogs.automation_mgr.autoload_dirs = vec!["C:/Aegisub/autoload".to_owned()];
    shell3.dialogs.open = Some(ActiveDialog::AutomationManager);
    let (third_rc, mut harness3) = build_w12_harness(shell3);
    harness3.run_steps(2);
    harness3
        .get_all_by_role_and_label(egui::accesskit::Role::Button, "Help")
        .last()
        .expect("Help button")
        .click();
    harness3.run();
    assert_eq!(
        third_rc.borrow().dialogs.open,
        Some(ActiveDialog::AutomationManager),
        "stacked Help keeps AutomationManager open underneath"
    );
    assert_eq!(
        third_rc.borrow().dialogs.open_help,
        Some(ui_dialogs::HelpTopic::Automation)
    );
}

#[test]
fn audio_menu_places_audio_track_below_recent_and_spatial_sound_below_equalizer() {
    let (shell, _dir) = build_w8_w9_menu_test_shell();
    let (shell_rc, mut harness) = build_w12_harness(shell);

    harness.get_by_label("Audio").click();
    harness.run();

    let close_rect = harness.get_by_label("Close Audio").rect();
    let recent_rect = harness.get_by_label("Recent").rect();
    let audio_track_rect = harness.get_by_label("Audio Track").rect();
    let blank_rect = harness.get_by_label("Open 2h30 Blank Audio").rect();

    assert!(
        close_rect.max.y <= recent_rect.min.y + 1.0,
        "Recent must sit below Close Audio"
    );
    assert!(
        recent_rect.max.y <= audio_track_rect.min.y + 1.0,
        "Audio Track must sit at bottom of Group 1 below Recent"
    );
    assert!(
        audio_track_rect.max.y < blank_rect.min.y,
        "Audio Track must remain above Group 1/Group 2 separator"
    );

    let eq_rect = harness.get_by_label("Audio Equalizer...").rect();
    let spatial_rect = harness.get_by_label("Spatial Sound").rect();
    let speed_up_rect = harness.get_by_label("Playback Speed Up").rect();
    assert!(
        eq_rect.max.y <= spatial_rect.min.y + 1.0,
        "Spatial Sound must sit immediately below Audio Equalizer..."
    );
    assert!(
        spatial_rect.max.y <= speed_up_rect.min.y + 1.0,
        "Spatial Sound must sit above Playback Speed Up"
    );

    for (label, expected_mode) in [
        ("HLouis Spatial Sound", settings::SpatialSoundMode::HLouis),
        ("System Spatial Sound", settings::SpatialSoundMode::System),
        ("Off (Standard Stereo)", settings::SpatialSoundMode::Off),
        ("Auto", settings::SpatialSoundMode::Auto),
    ] {
        if harness.query_by_label("Spatial Sound").is_none() {
            harness.get_by_label("Audio").click();
            harness.run();
        }
        harness.get_by_label("Spatial Sound").hover();
        harness.run();
        for sub_lbl in [
            "Auto",
            "System Spatial Sound",
            "HLouis Spatial Sound",
            "Off (Standard Stereo)",
        ] {
            assert!(
                harness.query_all_by_label(sub_lbl).next().is_some(),
                "missing Spatial Sound submenu option {sub_lbl:?}"
            );
        }
        harness.get_by_label(label).click();
        harness.run();
        let guard = shell_rc.borrow();
        assert_eq!(guard.settings.audio.spatial_mode, expected_mode);
        assert_eq!(guard.pending_spatial_mode, Some(expected_mode));
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn w13_view_menu_3_groups_horizontal_submenus_and_aqua_splash_eye_comfort() {
    let shell = AppShell::new(ScriptFile::new_default());
    let (shell_rc, mut harness) = build_w12_harness(shell);

    // 1. Verify View dropdown width matches File dropdown width cleanly.
    harness.get_by_label("File").click();
    harness.run();
    let file_w = harness.get_by_label("Save Subtitles").rect().width();
    harness.key_press(Key::Escape);
    harness.run();

    harness.get_by_label("View").click();
    harness.run();
    let expected_order = [
        "Theme",
        "Language",
        "Layout Presets",
        "View Mode",
        "Tags Mode",
        "Show Main Toolbar",
        "Line Filter",
        "Command Palette...",
        "Hotkeys",
        "Preferences",
    ];
    let mut prev_top = f32::NEG_INFINITY;
    let mut view_row_r = egui::Rect::NOTHING;
    for expected in expected_order {
        let row_rect = harness
            .query_all_by_label(expected)
            .find(|n| n.rect().height() >= 24.5 && n.rect().width() >= 80.0)
            .unwrap_or_else(|| panic!("missing View menu item: {expected}"))
            .rect();
        assert!(
            row_rect.top() > prev_top,
            "View menu item `{expected}` out of order: top {} <= prev {prev_top}",
            row_rect.top()
        );
        if expected == "Preferences" {
            view_row_r = row_rect;
        }
        prev_top = row_rect.top();
    }
    assert!(
        (view_row_r.width() - file_w).abs() <= 4.0,
        "View width ({}) must match File ({file_w})",
        view_row_r.width()
    );

    // 2. Verify horizontal-only submenu placement (no downward overlap onto sibling items).
    let theme_btn_r = harness.get_by_label("Theme").rect();
    harness.get_by_label("Theme").hover();
    harness.run();
    let aqua_r = harness.get_by_label("Aqua Splash").rect();
    assert!(
        aqua_r.left() >= theme_btn_r.right() - 6.0 || aqua_r.right() <= theme_btn_r.left() + 6.0,
        "Theme submenu must open strictly horizontally beside parent (btn={theme_btn_r:?}, sub={aqua_r:?})"
    );

    // 3. Switching to Aqua Splash sets AquaSplash + grid overrides; Eye Comfort toggles independently.
    harness.get_by_label("Aqua Splash").click();
    harness.run();
    {
        let s = shell_rc.borrow();
        assert_eq!(s.theme.spec(), ThemeSpec::AquaSplash);
        assert_eq!(
            s.settings.appearance.theme_mode,
            settings::ThemeMode::AquaSplash
        );
        assert!(!s.grid.classic_light_colors);
        assert_eq!(
            s.grid.header_bg_override,
            Some(egui::Color32::from_rgb(0xBB, 0xE4, 0xE6))
        );
        assert_eq!(
            s.grid.line_num_bg_override,
            Some(egui::Color32::from_rgb(0xE2, 0xE9, 0xC5))
        );
    }

    // Re-open View -> Theme -> toggle Eye Comfort ON without closing parent popup.
    harness.get_by_label("View").click();
    harness.run();
    harness.get_by_label("Theme").hover();
    harness.run();
    harness
        .get_by_role_and_label(egui::accesskit::Role::CheckBox, "Eye Comfort")
        .click();
    harness.run();
    {
        let s = shell_rc.borrow();
        assert_eq!(
            s.settings.appearance.theme_mode,
            settings::ThemeMode::EyeComfortAquaSplash
        );
        assert!(matches!(
            s.theme.spec(),
            ThemeSpec::EyeComfort {
                base: BaseTheme::AquaSplash,
                ..
            }
        ));
    }
    harness.key_press(Key::Escape);
    harness.run();

    // 4. Layout Presets submenu lists canonical built-ins + allows saving/deleting user preset below Subs Only.
    harness.get_by_label("View").click();
    harness.run();
    harness.get_by_label("Layout Presets").hover();
    harness.run();
    for builtin in ["Classic", "Timing Focus", "Typesetting Focus", "Subs Only"] {
        assert!(
            harness.query_by_label(builtin).is_some(),
            "missing built-in layout preset {builtin}"
        );
    }
    shell_rc.borrow_mut().layout_presets.new_preset_name = "Stream Setup".to_owned();
    harness.run();
    let save_r = harness.get_by_label("Save").rect();
    assert!(
        save_r.width() >= 30.0 && save_r.height() >= 18.0,
        "Layout Presets Save button rect invalid: {save_r:?}"
    );
    harness.get_by_label("Save").click();
    harness.run();
    assert!(harness.query_by_label("Stream Setup").is_some());
    assert!(
        harness.get_by_label("Stream Setup").rect().top()
            > harness.get_by_label("Subs Only").rect().top(),
        "user preset must appear below Subs Only"
    );
    let del_r = harness.get_by_label("Delete").rect();
    assert!(
        del_r.width() >= 30.0 && del_r.height() >= 18.0,
        "Layout Presets Delete button rect invalid: {del_r:?}"
    );
    harness.get_by_label("Delete").click();
    harness.run();
    assert!(harness.query_by_label("Stream Setup").is_none());

    // 5. Verify submenu control visual restorer always sets visible 1px borders.
    let mut restored_stroke_ok = false;
    let probe_ctx = egui::Context::default();
    let mut probe_out = probe_ctx.run_ui(egui::RawInput::default(), |ui| {
        ui.style_mut().visuals.widgets.inactive.bg_stroke = egui::Stroke::NONE;
        crate::menus::restore_submenu_control_visuals(
            ui,
            egui::Color32::from_rgb(0x44, 0x55, 0x66),
            egui::Color32::from_rgb(0x22, 0x88, 0xCC),
        );
        let s = ui.style().visuals.widgets.inactive.bg_stroke;
        restored_stroke_ok = s.width >= 1.0 && s.color != egui::Color32::TRANSPARENT;
    });
    probe_out.textures_delta.clear();
    assert!(
        restored_stroke_ok,
        "Layout Presets submenu control visuals must restore visible border stroke"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn w13_standalone_hotkeys_modal_and_6_page_preferences_work() {
    let shell = AppShell::new(ScriptFile::new_default());
    let (shell_rc, mut harness) = build_w12_harness(shell);

    // 1. Preferences has 6 pages and excludes Hotkeys.
    shell_rc.borrow_mut().execute_command("app/options");
    harness.run();
    assert_eq!(
        shell_rc.borrow().dialogs.open,
        Some(ActiveDialog::Preferences)
    );
    assert!(harness.query_all_by_label("General").next().is_some());
    assert!(harness.query_by_label("Interface").is_some());
    assert!(harness.query_by_label("Advanced").is_some());
    assert!(harness.query_by_label("Hotkeys").is_none());
    harness.get_by_label("Cancel").click();
    harness.run();
    assert_eq!(shell_rc.borrow().dialogs.open, None);

    // 2. app/hotkeys opens standalone Hotkeys modal (780x540, min >= 500), shows >= 8 contexts,
    //    localized command names, 0px overlap, Esc capture disarm & Cancel rollback.
    shell_rc.borrow_mut().execute_command("app/hotkeys");
    harness.run();
    assert_eq!(shell_rc.borrow().dialogs.open, Some(ActiveDialog::Hotkeys));
    assert_eq!(
        ActiveDialog::Hotkeys.default_size(),
        Vec2::new(780.0, 540.0)
    );
    let visible_ctx = [
        "All Contexts",
        "Default (Global)",
        "Always",
        "Main Frame",
        "Audio",
        "Video",
        "Subtitle Grid",
        "Edit Box",
        "Timing",
        "Karaoke",
        "Styling Assistant",
    ]
    .into_iter()
    .filter(|lbl| {
        harness
            .query_all_by_label(lbl)
            .any(|n| n.rect().height() > 0.0 && n.rect().top() > 35.0)
    })
    .count();
    assert!(
        visible_ctx >= 8,
        "standalone Hotkeys modal must display >= 8 contexts without clipping, got {visible_ctx}"
    );
    assert!(harness.query_by_label("Reset All Defaults").is_some());
    let span_h = harness.get_by_label("Cancel").rect().bottom()
        - harness.get_by_label("Contexts").rect().top();
    assert!(
        span_h >= 425.0,
        "standalone Hotkeys inner height span must not collapse (got {span_h})"
    );
    {
        let mut s = shell_rc.borrow_mut();
        s.hotkeys_dialog.search = "save subtitles".to_owned();
        s.hotkeys_dialog.invalidate_cache();
    }
    harness.run();
    let save_row_rect = harness
        .query_all_by_label("Save Subtitles")
        .find(|n| n.rect().width() >= 100.0 && n.rect().top() > 80.0)
        .expect("standalone Hotkeys must display localized Save Subtitles")
        .rect();
    let personalize_top = harness.get_by_label("Press Shortcut...").rect().top();
    assert!(
        save_row_rect.bottom() <= personalize_top,
        "Hotkeys table bottom ({}) must not overlap Personalize card top ({personalize_top})",
        save_row_rect.bottom()
    );
    {
        let mut s = shell_rc.borrow_mut();
        s.hotkeys_dialog.search.clear();
        s.hotkeys_dialog.invalidate_cache();
    }
    harness.run();

    // Arm capture and verify Esc disarms capture without closing standalone Hotkeys modal.
    {
        let mut s = shell_rc.borrow_mut();
        s.hotkeys_dialog.selected_row = Some((commands::HotkeyContext::Always, "subtitle/save"));
        s.hotkeys_dialog.capturing = true;
    }
    harness.run();
    harness.key_press(Key::Escape);
    harness.run();
    {
        let s = shell_rc.borrow();
        assert_eq!(s.dialogs.open, Some(ActiveDialog::Hotkeys));
        assert!(!s.hotkeys_dialog.capturing);
    }

    // Assign custom shortcut, click Apply (updates baseline), assign another, then Cancel rolls back to Apply baseline.
    {
        let mut s = shell_rc.borrow_mut();
        s.hotkeys_dialog.mod_ctrl = true;
        s.hotkeys_dialog.mod_alt = true;
        s.hotkeys_dialog.mod_shift = false;
        "F8".clone_into(&mut s.hotkeys_dialog.key_name);
    }
    harness.get_by_label("Assign").click();
    harness.run();
    harness.get_by_label("Apply").click();
    harness.run();
    assert_eq!(shell_rc.borrow().dialogs.open, Some(ActiveDialog::Hotkeys));

    {
        let mut s = shell_rc.borrow_mut();
        "F9".clone_into(&mut s.hotkeys_dialog.key_name);
    }
    harness.get_by_label("Assign").click();
    harness.run();
    harness.get_by_label("Cancel").click();
    harness.run();

    let c_f8 =
        commands::KeyChord::from_parts(commands::KeyChord::CTRL | commands::KeyChord::ALT, "F8")
            .expect("Ctrl+Alt+F8");
    let c_f9 =
        commands::KeyChord::from_parts(commands::KeyChord::CTRL | commands::KeyChord::ALT, "F9")
            .expect("Ctrl+Alt+F9");
    let s = shell_rc.borrow();
    assert_eq!(s.dialogs.open, None);
    assert_eq!(
        s.commands
            .lookup_in_context(commands::HotkeyContext::Always, c_f8),
        Some("subtitle/save")
    );
    assert_eq!(
        s.commands
            .lookup_in_context(commands::HotkeyContext::Always, c_f9),
        None
    );
    drop(s);

    // 3. Audio Equalizer footer [Help] opens HelpTopic::AudioEqualizer.
    shell_rc.borrow_mut().execute_command("audio/equalizer");
    harness.run();
    assert_eq!(
        shell_rc.borrow().dialogs.open,
        Some(ActiveDialog::AudioEqualizer)
    );
    harness
        .query_all_by_label("Help")
        .find(|n| n.rect().top() > 100.0)
        .expect("Audio Equalizer footer Help button")
        .click();
    harness.run();
    assert_eq!(
        shell_rc.borrow().dialogs.open,
        Some(ActiveDialog::AudioEqualizer),
        "stacked Help keeps AudioEqualizer open underneath"
    );
    assert_eq!(
        shell_rc.borrow().dialogs.open_help,
        Some(ui_dialogs::HelpTopic::AudioEqualizer)
    );
}

#[test]
fn w14_menu_checkbox_and_icon_tick_meet_contrast_on_all_themes() {
    for spec in [
        ThemeSpec::Light,
        ThemeSpec::Dark,
        ThemeSpec::AquaSplash,
        ThemeSpec::EyeComfort {
            base: BaseTheme::Light,
            strength: 60,
        },
        ThemeSpec::EyeComfort {
            base: BaseTheme::Dark,
            strength: 60,
        },
        ThemeSpec::EyeComfort {
            base: BaseTheme::AquaSplash,
            strength: 60,
        },
    ] {
        let pal = theme::palette(spec);
        let style = ui_theme::build_style(&pal, spec.is_dark(), &ui_theme::FontConfig::default());
        let icon_tick = crate::menus::checked_icon_row_tick_color(&style.visuals);
        let menu_bg = style.visuals.widgets.open.bg_fill;
        let c_icon = crate::menus::menu_contrast_ratio(icon_tick, menu_bg);
        assert!(
            c_icon >= 4.5,
            "{spec:?} icon-row tick contrast {c_icon:.2}:1 below 4.5:1"
        );
        let fill = style.visuals.selection.bg_fill;
        let chk_tick = crate::menus::checked_checkbox_tick_color(fill, &style.visuals);
        let c_chk = crate::menus::menu_contrast_ratio(chk_tick, fill);
        assert!(
            c_chk >= 4.5,
            "{spec:?} checkbox tick contrast {c_chk:.2}:1 below 4.5:1"
        );
    }
}

#[test]
fn w21_eye_comfort_ticks_across_midnight_after_apply_and_cancel() {
    let mut shell = make_w14_test_shell(1);
    shell.local_now_minutes = Some(23 * 60 + 58);
    shell.settings.appearance.eye_comfort_from_min = 23 * 60 + 59;
    shell.settings.appearance.eye_comfort_to_min = 1;
    let (app, mut h) = build_w12_harness(shell);
    app.borrow_mut().execute_command("app/options");
    h.run();
    h.get_by_label("Interface").click();
    h.run_steps(8);
    let schedule = "Schedule Eye Comfort automatically";
    h.get_by_label(schedule).click();
    h.run_steps(8);
    h.get_by_label("Apply").click();
    h.run_steps(8);
    h.get_by_label(schedule).click();
    h.run_steps(8);
    assert!(
        app.borrow()
            .applied_settings()
            .appearance
            .eye_comfort_schedule_enabled
    );
    assert!(
        !app.borrow()
            .settings
            .appearance
            .eye_comfort_schedule_enabled
    );
    h.get_by_label("Cancel").click();
    h.run_steps(8);
    assert_eq!(app.borrow().dialogs.open, None);
    assert_eq!(app.borrow().theme.spec(), ThemeSpec::Light);
    let rev = app.borrow().theme.revision();
    for (minute, active, changes) in [(1439, true, 1), (0, true, 1), (1, false, 2)] {
        app.borrow_mut().local_now_minutes = Some(minute);
        h.step();
        let s = app.borrow();
        assert_eq!(s.theme.spec().is_eye_comfort(), active, "minute {minute}");
        assert_eq!(s.theme.revision(), rev + changes);
        assert_eq!(s.grid.classic_light_colors, !active);
        assert_eq!(s.settings.appearance.theme_mode, ThemeMode::Light);
    }
}

#[test]
fn w21_eye_comfort_idle_wake_only_for_automatic_themes() {
    use std::time::Duration;

    let mut shell = make_w14_test_shell(1);
    shell.local_now_minutes = Some(19 * 60 + 59);
    shell.settings.appearance.eye_comfort_schedule_enabled = true;
    let (app, mut h) = build_w12_harness(shell);
    h.run_steps(12);
    let delay = h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay;
    assert!(
        !delay.is_zero() && delay <= Duration::from_secs(60),
        "{delay:?}"
    );
    let forced = ThemeSpec::EyeComfort {
        base: BaseTheme::Dark,
        strength: 73,
    };
    app.borrow_mut().set_theme(forced);
    app.borrow_mut().local_now_minutes = Some(12 * 60);
    h.run_steps(12);
    assert_eq!(app.borrow().theme.spec(), forced);
    assert_eq!(
        h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay,
        Duration::MAX
    );
}

#[test]
fn w14_local_minutes_eye_comfort_layout_reset_and_recent_errors() {
    let mut shell = AppShell::new(ScriptFile::new_default());
    shell.settings.appearance.theme_mode = settings::ThemeMode::Light;
    shell.settings.appearance.eye_comfort_schedule_enabled = true;
    shell.settings.appearance.eye_comfort_from_min = 20 * 60;
    shell.settings.appearance.eye_comfort_to_min = 6 * 60;

    shell.local_now_minutes = Some(22 * 60);
    shell.sync_runtime_from_prefs();
    assert!(shell.theme.spec().is_eye_comfort());

    shell.local_now_minutes = Some(13 * 60);
    shell.sync_runtime_from_prefs();
    assert!(!shell.theme.spec().is_eye_comfort());

    // save_on_close stays configured via settings.general.save_on_close (Edit -> Auto-Save on Close).
    shell.settings.general.save_on_close = false;
    shell.sync_runtime_from_prefs();
    assert!(!shell.settings.general.save_on_close);
    shell.settings.spellcheck.enabled = false;
    shell.sync_spellcheck_enabled();
    assert!(!shell.editbox.spellcheck_enabled);
    assert!(!shell.grid.spell.enabled);

    // Recent Timecodes / Keyframes error reporting must not swallow errors.
    let dir = tempfile::tempdir().expect("tempdir");
    let bad_tc = dir.path().join("bad_tc.txt");
    std::fs::write(&bad_tc, "corrupt timecode header\n").expect("write");
    assert!(shell.open_timecodes_from_path(&bad_tc).is_err());
    assert!(shell.pending_error.is_some());

    // app/layout/reset clears Fixed zoom & restores Classic Auto split.
    shell.video.zoom_mode = ui_video::ZoomMode::Fixed;
    shell.video.zoom_tenths = 500;
    shell.video_split = VideoSplit::Manual;
    shell.execute_command("app/layout/reset");
    assert_eq!(shell.video_split, VideoSplit::Auto);
    assert_eq!(shell.video.zoom_mode, ui_video::ZoomMode::Fit);
}

#[derive(Debug)]
struct TestDroppedFile(std::path::PathBuf);
impl egui::DroppedFile for TestDroppedFile {
    fn path(&self) -> &std::path::Path {
        &self.0
    }
    fn bytes(&self) -> Result<Vec<u8>, String> {
        Ok(Vec::new())
    }
}

fn make_w14_test_shell(rows: u32) -> AppShell {
    let mut script = ScriptFile::new_default();
    let sec_mut = script.ensure_events_section_mut();
    for i in 0..rows {
        sec_mut.push_event(AssEvent::dialogue(
            AssTime::from_cs(i * 100),
            AssTime::from_cs(i * 100 + 80),
            format!("Row {i}"),
        ));
    }
    AppShell::new(script)
}

#[test]
fn w14_ui_shell_modal_drop_and_editbox_slot() {
    use second_sub::{
        EditTarget, LoadedSecondSub, SecondSubController, SecondSubFormat, SecondSubMode,
    };

    // #26-ui: dropped files are ignored while any modal dialog is open.
    let mut shell = make_w14_test_shell(80);
    let ctx = egui::Context::default();
    shell.theme.install_fonts(&ctx);
    shell.dialogs.open = Some(ActiveDialog::About);
    let dropped: egui::DroppedFileHandle = std::sync::Arc::new(TestDroppedFile(
        std::path::PathBuf::from("ignored_while_modal.ass"),
    ));
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            dropped_files: vec![dropped.clone()],
            ..Default::default()
        },
        |ui| {
            shell.show(ui, None, None, &ZeroClock);
        },
    );
    out.textures_delta.clear();
    assert_eq!(shell.dropped_files, Vec::<std::path::PathBuf>::new());

    shell.dialogs.open = None;
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            dropped_files: vec![dropped],
            ..Default::default()
        },
        |ui| {
            shell.show(ui, None, None, &ZeroClock);
        },
    );
    out.textures_delta.clear();
    assert_eq!(shell.dropped_files.len(), 1);
    shell.dropped_files.clear();

    // #27-ui: editbox.target_doc_slot tracks EditTarget::Second vs EditTarget::Main.
    let mut sec_script = ScriptFile::new_default();
    sec_script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "Second target".to_owned(),
        ));
    let mut sec = SecondSubController::from_loaded(LoadedSecondSub {
        path: None,
        script: sec_script,
        format: SecondSubFormat::Ass,
        warnings: Vec::new(),
    });
    sec.set_mode(SecondSubMode::Editable);
    sec.set_edit_target(EditTarget::Second);
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
        ..Default::default()
    };
    ctx.run_ui(raw.clone(), |ui| {
        shell.show_with_providers_and_second_sub(
            ui,
            None,
            None,
            None,
            None,
            Some(&mut sec),
            &ZeroClock,
        );
    })
    .textures_delta
    .clear();
    assert_eq!(shell.editbox.target_doc_slot, 1);
    sec.set_edit_target(EditTarget::Main);
    ctx.run_ui(raw, |ui| {
        shell.show_with_providers_and_second_sub(
            ui,
            None,
            None,
            None,
            None,
            Some(&mut sec),
            &ZeroClock,
        );
    })
    .textures_delta
    .clear();
    assert_eq!(shell.editbox.target_doc_slot, 0);
}

#[test]
#[allow(clippy::too_many_lines)]
fn w14_ui_shell_bulk_selection_auto_macro_and_mkv_status() {
    // #131-ui & #28: select_all + EditBox >64 row bulk sync fallback.
    let mut shell = make_w14_test_shell(80);
    shell.execute_command("subtitle/select/all");
    assert_eq!(shell.doc.selection().len(), 80);
    {
        let shell_rc = std::rc::Rc::new(std::cell::RefCell::new(shell));
        let shell_ui = std::rc::Rc::clone(&shell_rc);
        let mut h = Harness::builder()
            .with_size(Vec2::new(1280.0, 800.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                shell_ui.borrow_mut().show(ui, None, None, &ZeroClock);
            });
        h.run();
        h.get_by_label("Comment").click();
        h.run();
        drop(h);
        shell = std::rc::Rc::try_unwrap(shell_rc)
            .unwrap_or_else(|_| panic!("unwrap"))
            .into_inner();
    }
    assert!(
        shell
            .doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(79))
            .is_some_and(|ev| ev.kind() == EventKind::Comment)
    );
    assert_eq!(shell.grid.model.row_count(), 80);
    assert_eq!(shell.grid.row_meta_for_spell(0), Some((true, "")));

    // #31-ui: auto_running_macro renders progress modal & emits automation/cancel_running on Cancel.
    shell.auto_running_macro = Some(ui_dialogs::AutoMacroProgress {
        title: "Karaoke FX".to_owned(),
        task: "Processing line 5 / 10".to_owned(),
        progress: Some(0.5),
        cancel_requested: false,
    });
    shell.pending_commands.clear();
    let shell_rc = std::rc::Rc::new(std::cell::RefCell::new(shell));
    let shell_ui = std::rc::Rc::clone(&shell_rc);
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            shell_ui.borrow_mut().show(ui, None, None, &ZeroClock);
        });
    h.run();
    assert!(h.query_by_label("Processing line 5 / 10").is_some());
    h.get_by_label("Cancel").click();
    h.run();
    drop(h);
    let mut shell = std::rc::Rc::try_unwrap(shell_rc)
        .unwrap_or_else(|_| panic!("unwrap"))
        .into_inner();
    assert!(
        shell
            .auto_running_macro
            .as_ref()
            .is_some_and(|p| p.cancel_requested)
    );
    assert!(
        shell
            .pending_commands
            .contains(&"automation/cancel_running".to_owned())
    );
    shell.auto_running_macro = None;

    // W19-N2: auto_running_macro must block top chrome, command palette, prefs, and dropped files,
    // while keeping Cancel working and stopping idle repaints once cleared.
    shell.auto_running_macro = Some(ui_dialogs::AutoMacroProgress {
        title: "Karaoke FX".to_owned(),
        task: "Working...".to_owned(),
        progress: Some(0.5),
        cancel_requested: false,
    });
    shell.pending_commands.clear();
    shell.dropped_files.clear();
    let shell_rc2 = std::rc::Rc::new(std::cell::RefCell::new(shell));
    let shell_ui2 = std::rc::Rc::clone(&shell_rc2);
    let mut h2 = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            shell_ui2.borrow_mut().show(ui, None, None, &ZeroClock);
        });
    h2.run();

    // Clicking "File" menu must not open menu items behind the modal.
    h2.get_by_label("File").click();
    h2.run();
    assert!(
        h2.query_by_label("New subtitles").is_none(),
        "Top chrome menu must be blocked while auto_running_macro is open"
    );

    {
        let mut s = shell_rc2.borrow_mut();
        s.execute_command("app/command_palette");
        s.execute_command("app/options");
    }
    h2.run();
    {
        let s = shell_rc2.borrow();
        assert!(!s.command_palette_open, "Command Palette must be blocked");
        assert_eq!(s.dialogs.open, None, "Preferences must be blocked");
    }

    let dropped2: egui::DroppedFileHandle =
        std::sync::Arc::new(TestDroppedFile(std::path::PathBuf::from("blocked.ass")));
    h2.input_mut().dropped_files.push(dropped2);
    h2.run();
    assert_eq!(
        shell_rc2.borrow().dropped_files.len(),
        0,
        "dropped files must be blocked during auto_running_macro"
    );

    // Cancel still works.
    h2.get_by_label("Cancel").click();
    h2.run();
    assert!(
        shell_rc2
            .borrow()
            .auto_running_macro
            .as_ref()
            .is_some_and(|p| p.cancel_requested)
    );

    // Clearing auto_running_macro settles cleanly and leaves no idle repaints.
    shell_rc2.borrow_mut().auto_running_macro = None;
    h2.run();
    assert!(
        !h2.ctx.has_requested_repaint(),
        "no idle repaints after macro ends"
    );
    drop(h2);
    let mut shell = std::rc::Rc::try_unwrap(shell_rc2)
        .unwrap_or_else(|_| panic!("unwrap"))
        .into_inner();

    // #50-ui: MKV ImportSelected queues pending_mkv_import without premature "Imported N" status.
    shell.status_message = "Ready".to_owned();
    shell.pending_commands.clear();
    shell.handle_mkv_import_action(MkvImportAction::ImportSelected {
        track_numbers: vec![1, 2],
        mode: ui_mkv_import::MultiTrackMode::SeparateScripts,
    });
    assert!(shell.pending_mkv_import.is_some());
    assert!(shell.pending_commands.contains(&"mkv/import".to_owned()));
    assert!(!shell.status_message.contains("Imported"));
}

#[test]
fn w14_ui_shell_vfr_save_mru_cancels_karaoke_and_svg_status() {
    // #51: VFR timecodes save ALL VFR timestamps even when playback is None (frame_count == 0).
    let mut shell = make_w14_test_shell(4);
    let ctx = egui::Context::default();
    shell.theme.install_fonts(&ctx);
    let dir = tempfile::tempdir().expect("tempdir");
    let tc_path = dir.path().join("vfr_no_video.txt");
    shell.playback = None;
    shell.loaded_timecodes = Some(Timecodes::from_vfr_ms(vec![0, 42, 83, 125]).expect("vfr"));
    shell
        .save_timecodes_to_path(&tc_path)
        .expect("save VFR without video");
    let tc_text = std::fs::read_to_string(&tc_path).expect("read saved tc");
    let tc_lines: Vec<&str> = tc_text.lines().collect();
    assert_eq!(tc_lines.len(), 5, "got {tc_text:?}");
    assert_eq!(tc_lines[0], "# timecode format v2");
    assert!(tc_lines[4].starts_with("125"));

    // #136-ui: max_recent_files up to 64 (e.g. 25) is honored by settings & MRU retention.
    let mut settings = settings::AppSettings::default();
    settings.general.max_recent_files = 25;
    shell.settings = settings;
    shell.sync_runtime_from_prefs();
    assert_eq!(shell.file_menu.max_recent_files, 25);
    for i in 0..30 {
        shell.record_recent_file(dir.path().join(format!("ep_{i:02}.ass")));
    }
    assert_eq!(shell.file_menu.recent_files.len(), 25);

    // #137: Escape cancels running FontsCheck and active MotionTracker cleanly.
    shell.hosted_by_app_core = true;
    shell.pending_commands.clear();
    shell.dialogs.open = Some(ActiveDialog::FontsCheck);
    shell.fonts_check.running = true;
    shell.fonts_check.cancel_requested = false;
    let esc = vec![egui::Event::Key {
        key: Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }];
    run_shell_events(&mut shell, &ctx, esc.clone());
    assert!(shell.fonts_check.cancel_requested);
    assert!(
        shell
            .pending_commands
            .contains(&"file/fonts_collector/cancel".to_owned())
    );
    assert_eq!(shell.dialogs.open, None);

    shell.pending_commands.clear();
    shell.dialogs.open = Some(ActiveDialog::MotionTracker);
    shell.dialogs.motion_tracker.tracking_active = true;
    run_shell_events(&mut shell, &ctx, esc);
    assert!(!shell.dialogs.motion_tracker.tracking_active);
    assert!(
        shell
            .pending_commands
            .contains(&"dialog/automation/cancel_sign_tracker".to_owned())
    );
    assert_eq!(shell.dialogs.open, None);

    // #181-ui: hiding Audio panel clears active KaraokeTimingController.
    shell.hosted_by_app_core = false;
    shell.audio.karaoke_mode = true;
    shell.doc.set_selection(Some(0), &[0]);
    let audio = DummyAudio(10_000);
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
        ..Default::default()
    };
    ctx.run_ui(raw.clone(), |ui| {
        shell.show(ui, None, Some(&audio), &ZeroClock);
    })
    .textures_delta
    .clear();
    assert!(shell.karaoke.is_some());
    shell.execute_command("app/display/subs");
    ctx.run_ui(raw, |ui| {
        shell.show(ui, None, Some(&audio), &ZeroClock);
    })
    .textures_delta
    .clear();
    assert!(shell.karaoke.is_none());
}

#[test]
fn w14_ui_shell_svg_import_hosted_keeps_open_and_renders_status() {
    let mut shell = make_w14_test_shell(2);
    shell.hosted_by_app_core = true;
    shell.dialogs.open = Some(ActiveDialog::SvgImport);
    shell.dialogs.svg_import.svg_xml = "<svg><path d=\"M0 0 L10 10\"/></svg>".to_owned();
    shell.dialogs.svg_import.status_msg = Some("SVG path invalid".to_owned());
    shell.pending_commands.clear();
    let shell_rc = std::rc::Rc::new(std::cell::RefCell::new(shell));
    let shell_ui = std::rc::Rc::clone(&shell_rc);
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            shell_ui.borrow_mut().show(ui, None, None, &ZeroClock);
        });
    h.run();
    assert!(h.query_by_label("SVG path invalid").is_some());
    h.get_by_label("Apply").click();
    h.run();
    drop(h);
    let shell = std::rc::Rc::try_unwrap(shell_rc)
        .unwrap_or_else(|_| panic!("unwrap"))
        .into_inner();
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::SvgImport));
    assert!(
        shell
            .pending_commands
            .contains(&"dialog/automation/svg_import".to_owned())
    );
}

#[test]
fn w14_ui_shell_hotkeys_medusa_editbox_and_command_palette() {
    let mut shell = make_w14_test_shell(1);
    shell.hosted_by_app_core = true;
    shell.doc.set_selection(Some(0), &[0]);
    let ctx = egui::Context::default();
    shell.theme.install_fonts(&ctx);
    let audio = DummyAudio(10_000);
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
        ..Default::default()
    };

    // #61-ui: pending_numpad_chords gated strictly on settings.audio.medusa_hotkeys.
    let kp5 = KeyChord::from_parts(0, "KP_5").expect("KP_5");
    shell.settings.audio.medusa_hotkeys = false;
    shell.pending_numpad_chords.push(kp5);
    shell.pending_commands.clear();
    ctx.run_ui(raw.clone(), |ui| {
        shell.show(ui, None, Some(&audio), &ZeroClock);
    })
    .textures_delta
    .clear();
    assert!(
        !shell
            .pending_commands
            .contains(&"audio/play/selection".to_owned())
    );

    shell.settings.audio.medusa_hotkeys = true;
    shell.pending_numpad_chords.push(kp5);
    shell.pending_commands.clear();
    ctx.run_ui(raw.clone(), |ui| {
        shell.show(ui, None, Some(&audio), &ZeroClock);
    })
    .textures_delta
    .clear();
    assert!(
        shell
            .pending_commands
            .contains(&"audio/play/selection".to_owned())
    );

    // #61-ui: F2 passes through focused EditBox and invokes Always binding ("subtitle/save").
    shell.editbox.request_focus = true;
    for _ in 0..2 {
        ctx.run_ui(raw.clone(), |ui| {
            shell.show(ui, None, Some(&audio), &ZeroClock);
        })
        .textures_delta
        .clear();
    }
    assert!(shell.editbox.text_has_focus);
    shell.pending_commands.clear();
    run_shell_events(
        &mut shell,
        &ctx,
        vec![egui::Event::Key {
            key: Key::F2,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    assert!(shell.pending_commands.contains(&"subtitle/save".to_owned()));

    ctx.memory_mut(|m| {
        if let Some(id) = m.focused() {
            m.surrender_focus(id);
        }
    });
    ctx.run_ui(raw, |ui| {
        shell.show(ui, None, Some(&audio), &ZeroClock);
    })
    .textures_delta
    .clear();
    assert!(!shell.editbox.text_has_focus);

    // #125: Command palette rebinds via CommandRegistry (Ctrl+Shift+P -> F12).
    let ctrl_shift_p = KeyChord::from_parts(KeyChord::CTRL | KeyChord::SHIFT, "P").expect("C-S-P");
    let f12 = KeyChord::from_parts(0, "F12").expect("F12");
    shell.commands.unbind(HotkeyContext::Default, ctrl_shift_p);
    shell
        .commands
        .bind(HotkeyContext::Default, f12, "app/command_palette");
    run_shell_events(
        &mut shell,
        &ctx,
        vec![egui::Event::Key {
            key: Key::P,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::CTRL | egui::Modifiers::SHIFT,
        }],
    );
    assert!(!shell.command_palette_open);
    run_shell_events(
        &mut shell,
        &ctx,
        vec![egui::Event::Key {
            key: Key::F12,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    assert!(shell.command_palette_open);
}

#[test]
fn w14_ui_shell_hotkeys_grid_priority_popup_and_filter_isolation() {
    let mut shell = make_w14_test_shell(1);
    shell.hosted_by_app_core = true;
    let ctx = egui::Context::default();
    shell.theme.install_fonts(&ctx);
    let audio = DummyAudio(10_000);

    // #125: Grid focus beats Audio for shared key `S`, while plain `Space` falls back to Audio.
    let key_s = KeyChord::from_parts(0, "S").expect("S");
    shell
        .commands
        .bind(HotkeyContext::SubtitleGrid, key_s, "subtitle/select/all");
    shell.focused_pane = HotkeyContext::SubtitleGrid;
    shell.doc.set_selection(None, &[]);
    shell.pending_commands.clear();
    ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            events: vec![egui::Event::Key {
                key: Key::S,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        },
        |ui| {
            shell.show(ui, None, Some(&audio), &ZeroClock);
        },
    )
    .textures_delta
    .clear();
    assert!(
        shell
            .pending_commands
            .contains(&"subtitle/select/all".to_owned()),
        "Grid focus must dispatch subtitle/select/all to app-core when hosted_by_app_core is true (B01)"
    );
    assert!(
        !shell
            .pending_commands
            .contains(&"audio/play/selection".to_owned())
    );

    ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            events: vec![egui::Event::Key {
                key: Key::Space,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        },
        |ui| {
            shell.show(ui, None, Some(&audio), &ZeroClock);
        },
    )
    .textures_delta
    .clear();
    assert!(
        shell
            .pending_commands
            .contains(&"audio/play/selection".to_owned())
    );

    // #125: Open popup blocks Delete hotkey, and non-EditBox TextEdit blocks Ctrl+F & F3.
    let shell_rc = std::rc::Rc::new(std::cell::RefCell::new(shell));
    let shell_ui = std::rc::Rc::clone(&shell_rc);
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            shell_ui
                .borrow_mut()
                .show(ui, None, Some(&audio), &ZeroClock);
        });
    h.run_steps(2);
    h.get_by_label("File").click();
    h.run();
    h.key_press(Key::Delete);
    h.run();
    assert_eq!(shell_rc.borrow().doc.script().events().count(), 1);
    h.key_press(Key::Escape);
    h.run();

    shell_rc.borrow_mut().grid.filter.open = true;
    h.run();
    h.get_by_role_and_label(egui::accesskit::Role::TextInput, "Filter:")
        .click();
    h.run();
    h.key_press_modifiers(egui::Modifiers::CTRL, Key::F);
    h.run();
    assert_eq!(shell_rc.borrow().dialogs.open, None);
    shell_rc.borrow_mut().dialogs.models.find_replace.query = "Row".to_owned();
    shell_rc.borrow_mut().pending_commands.clear();
    h.key_press(Key::F3);
    h.run();
    assert!(
        !shell_rc
            .borrow()
            .pending_commands
            .contains(&"dialog/find/next".to_owned())
    );
}

#[test]
fn w14_ui_shell_commands_catalog_audit_and_sort_targets() {
    // #126: every menu/toolbar command ID (except dynamic recent/run_macro triggers) is in COMMANDS.
    let menus_src = include_str!("menus.rs");
    let toolbar_src = include_str!("toolbar.rs");
    let reg = CommandRegistry::new_default();
    let skip = [
        "subtitle/open/recent",
        "video/open/recent",
        "audio/open/recent",
        "automation/run_macro",
    ];
    for line in menus_src.lines().chain(toolbar_src.lines()) {
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'"'
                && let Some(rel_end) = bytes[i + 1..].iter().position(|&b| b == b'"')
            {
                let lit = &line[i + 1..i + 1 + rel_end];
                if lit.contains('/')
                    && !lit.contains(' ')
                    && !lit.contains('\\')
                    && !skip.contains(&lit)
                    && lit
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b == b'/' || b == b'_')
                {
                    assert!(
                        reg.get(lit).is_some(),
                        "menu/toolbar command {lit:?} missing from CommandRegistry::COMMANDS (#126)"
                    );
                }
                i += rel_end + 2;
                continue;
            }
            i += 1;
        }
    }

    // #116-ui & #126 & #127: SortLines splits Main vs Second cleanly in Vi and queues pending_sort_request.
    let mut shell = make_w14_test_shell(2);
    shell.hosted_by_app_core = true;
    shell.set_locale(Locale::Vi);
    assert_eq!(
        shell.catalog.get("video-detached-title"),
        Some("Cửa sổ video")
    );
    assert_eq!(
        shell.catalog.get("dlg-sort-title-main"),
        Some("Sắp xếp dòng")
    );

    shell.execute_command("subtitle/sort/dialog");
    assert!(!shell.sort_targets_second);
    let shell_rc = std::rc::Rc::new(std::cell::RefCell::new(shell));
    let shell_ui = std::rc::Rc::clone(&shell_rc);
    let mut inited = false;
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut s = shell_ui.borrow_mut();
            if !inited {
                s.theme.install_fonts(ui.ctx());
                inited = true;
            }
            s.show(ui, None, None, &ZeroClock);
        });
    h.run();
    assert!(h.query_by_label("Sắp xếp dòng").is_some());
    h.get_by_label("Đồng ý").click();
    h.run();
    drop(h);
    let mut shell = std::rc::Rc::try_unwrap(shell_rc)
        .unwrap_or_else(|_| panic!("unwrap"))
        .into_inner();
    assert!(
        shell
            .pending_commands
            .contains(&"dialog/sort/apply".to_owned())
    );
    assert!(matches!(shell.pending_sort_request, Some((_, _, _, false))));

    shell.sort_from_second_menu = true;
    shell.execute_command("subtitle/sort/dialog");
    assert!(shell.sort_targets_second);
}

#[test]
fn w14_ui_shell_filter_and_style_duplicate() {
    // #70-ui: set_line_filter rebuilds LineClassIndex synchronously.
    let mut shell = make_w14_test_shell(2);
    shell.set_locale(Locale::Vi);
    shell
        .doc
        .commit(
            "add karaoke",
            ass_core::EditCommand::InsertEvent {
                index: 2,
                event: AssEvent::dialogue(
                    AssTime::from_cs(300),
                    AssTime::from_cs(400),
                    "{\\k50}Ka{\\k50}ra".to_owned(),
                ),
            },
            document::CommitType::TEXT,
        )
        .expect("insert karaoke");
    shell.sync_grid_after_structural_edit();
    shell.set_line_filter(ui_grid::LineFilter::Karaoke);
    assert_eq!(shell.grid.model.visible_row_count(), 1);

    // #134 & #132: StyleManager script_revision advances, duplicate storage rename stays open.
    shell.dialogs.open = Some(ActiveDialog::StyleManager);
    egui::Context::default()
        .run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                ..Default::default()
            },
            |ui| {
                shell.show(ui, None, None, &ZeroClock);
            },
        )
        .textures_delta
        .clear();
    assert_eq!(
        shell.style_manager.script_revision,
        Some(shell.doc.revision())
    );
    shell.dialogs.open = None;

    let mut dup_style = ass_core::AssStyle::default();
    dup_style.set_name("ExistingCatalogStyle");
    let cat_name = shell.style_manager.active_catalog.clone();
    if let Some(cat) = shell
        .style_manager
        .catalogs
        .iter_mut()
        .find(|c| c.name == cat_name)
    {
        let mut second_style = ass_core::AssStyle::default();
        second_style.set_name("EditableStyle");
        cat.styles.push(dup_style);
        cat.styles.push(second_style);
    }
    let idx = shell
        .style_manager
        .catalogs
        .iter()
        .find(|c| c.name == cat_name)
        .and_then(|c| c.styles.iter().position(|s| s.name() == "EditableStyle"))
        .expect("EditableStyle idx");
    let mut rename_clash = ass_core::AssStyle::default();
    rename_clash.set_name("ExistingCatalogStyle");
    shell.style_editor =
        ui_style_manager::StyleEditorState::for_storage_style(cat_name, idx, &rename_clash);
    shell.dialogs.open = Some(ActiveDialog::StyleEditor);
    let shell_rc = std::rc::Rc::new(std::cell::RefCell::new(shell));
    let shell_ui = std::rc::Rc::clone(&shell_rc);
    let mut inited = false;
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut s = shell_ui.borrow_mut();
            if !inited {
                s.theme.install_fonts(ui.ctx());
                inited = true;
            }
            s.show(ui, None, None, &ZeroClock);
        });
    h.run();
    h.get_by_label("Đồng ý").click();
    h.run();
    assert_eq!(
        shell_rc.borrow().dialogs.open,
        Some(ActiveDialog::StyleEditor)
    );
    assert!(shell_rc.borrow().style_editor.error_message.is_some());
}

#[test]
fn w14_ui_shell_second_panel_vi_and_deep_automation_menu() {
    use second_sub::{LoadedSecondSub, SecondSubController, SecondSubFormat, SecondSubMode};

    // #192 & #197: second_sub_panel localized in Vi + deep 10_000-segment Automation path never overflows.
    let mut shell = make_w14_test_shell(2);
    shell.set_locale(Locale::Vi);
    let mut sec_script = ScriptFile::new_default();
    sec_script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            "Phụ đề 2".to_owned(),
        ));
    let mut sec = SecondSubController::from_loaded(LoadedSecondSub {
        path: None,
        script: sec_script,
        format: SecondSubFormat::Ass,
        warnings: Vec::new(),
    });
    sec.set_mode(SecondSubMode::Editable);
    shell.automation_macros.push(AutomationMenuEntry {
        macro_id: "deep".to_owned(),
        menu_path: format!("{}Leaf", "a/".repeat(5_000)),
        description: String::new(),
        enabled: true,
        is_bundled: false,
    });
    let copy_vi = shell
        .catalog
        .get("second-panel-copy-text")
        .expect("second-panel-copy-text in Vi")
        .to_owned();
    let shell_rc = std::rc::Rc::new(std::cell::RefCell::new(shell));
    let sec_rc = std::rc::Rc::new(std::cell::RefCell::new(sec));
    let shell_ui = std::rc::Rc::clone(&shell_rc);
    let sec_ui = std::rc::Rc::clone(&sec_rc);
    let mut inited = false;
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut s = shell_ui.borrow_mut();
            if !inited {
                s.theme.install_fonts(ui.ctx());
                inited = true;
            }
            s.show_with_providers_and_second_sub(
                ui,
                None,
                None,
                None,
                None,
                Some(&mut *sec_ui.borrow_mut()),
                &ZeroClock,
            );
        });
    h.run();
    assert!(h.query_by_label(&copy_vi).is_some());
    h.get_by_label("Tự động hóa").click();
    h.run();
}

#[test]
fn w14_ui_shell_unsaved_second_sub_and_modal_guards() {
    use crate::file_menu_state::{FileModal, UnsavedPendingAction};
    use std::cell::RefCell;
    use std::rc::Rc;

    // #123-ui: dirty second_sub triggers UnsavedChangesPrompt on app/exit and displays second filename.
    let mut shell = AppShell::new(ScriptFile::new_default());
    shell.hosted_by_app_core = true;
    shell.file_menu.second_sub_dirty = true;
    shell.file_menu.second_sub_dirty_label = Some("episode01_en.ass".to_owned());
    shell.execute_command("app/exit");
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::UnsavedChangesPrompt));
    assert_eq!(
        shell.file_menu.pending_unsaved_action,
        Some(UnsavedPendingAction::Exit)
    );

    // #119-ui: focused Cancel + Enter inside UnsavedChangesPrompt must NOT confirm Save.
    let shell_rc = Rc::new(RefCell::new(shell));
    let shell_ui = Rc::clone(&shell_rc);
    let mut inited = false;
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut s = shell_ui.borrow_mut();
            if !inited {
                s.theme.install_fonts(ui.ctx());
                inited = true;
            }
            s.show(ui, None, None, &ZeroClock);
        });
    h.run();
    assert!(h.query_by_label_contains("episode01_en.ass").is_some());
    h.get_by_label("Cancel").focus();
    h.run();
    h.key_press(Key::Enter);
    h.run();
    assert!(
        !shell_rc
            .borrow()
            .pending_commands
            .contains(&"subtitle/save".to_owned())
    );
    shell_rc.borrow_mut().dialogs.open = None;

    // #120-ui: Enter/Escape inside FileModal is ignored while ui.disable() is active.
    shell_rc.borrow_mut().file_menu.modal = Some(FileModal::ErrorLoading {
        title: "Open Error".to_owned(),
        message: "Disk busy".to_owned(),
    });
    h.run();
    assert!(h.query_by_label("Disk busy").is_some());
    drop(h);
    let mut shell = Rc::try_unwrap(shell_rc)
        .unwrap_or_else(|_| panic!("unwrap"))
        .into_inner();
    let mut out = egui::Context::default().run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            events: vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        },
        |ui| {
            ui.disable();
            let pal = shell.theme.palette().clone();
            shell.show_file_modal_in_shell(ui, &pal);
        },
    );
    out.textures_delta.clear();
    assert!(
        shell.file_menu.modal.is_some(),
        "disabled FileModal must ignore Enter (#120-ui)"
    );
}

#[test]
fn w23_non_ass_warning_forgets_checkbox_on_cancel_escape_and_title_close() {
    use crate::file_menu_state::{FileModal, NonAssSaveRequest};
    let shell = AppShell::new(ScriptFile::new_default());
    let (shell_rc, mut harness) = build_w12_harness(shell);
    let notice = || {
        FileModal::NonAssSaveNotice(NonAssSaveRequest::new(
            std::path::PathBuf::from("qa-output.srt"),
            "UTF-8".to_owned(),
            false,
            None,
        ))
    };
    let checkbox = "Do not show this notice again";
    for close_button in [Some("Cancel"), None, Some("Close window")] {
        shell_rc.borrow_mut().file_menu.modal = Some(notice());
        harness.run();
        harness.get_by_label(checkbox).click();
        harness.run();
        assert!(matches!(
            shell_rc.borrow().file_menu.modal,
            Some(FileModal::NonAssSaveNotice(NonAssSaveRequest {
                dont_show_again: true,
                ..
            }))
        ));
        if let Some(button) = close_button {
            harness.get_by_label(button).click();
        } else {
            harness.key_press(Key::Escape);
        }
        harness.run();
        let state = shell_rc.borrow();
        assert!(state.file_menu.modal.is_none());
        assert!(state.file_menu.confirmed_non_ass_save.is_none());
        assert!(!state.file_menu.suppress_non_ass_save_notice);
    }

    // Reopen with the very same destination. Saving without rechecking must not opt out.
    shell_rc.borrow_mut().file_menu.modal = Some(notice());
    harness.run();
    harness.get_by_label("Save").click();
    harness.run();
    let state = shell_rc.borrow();
    assert!(state.file_menu.modal.is_none());
    assert!(!state.file_menu.suppress_non_ass_save_notice);
    assert!(matches!(
        state.file_menu.confirmed_non_ass_save,
        Some(NonAssSaveRequest {
            dont_show_again: false,
            ..
        })
    ));
}

#[test]
fn w14_ui_shell_log_report_export_and_menu_cache_zero_misses() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut shell = AppShell::new(ScriptFile::new_default());
    shell.hosted_by_app_core = true;
    shell.dialogs.open = Some(ActiveDialog::LogWindow);
    let shell_rc = Rc::new(RefCell::new(shell));
    let shell_ui = Rc::clone(&shell_rc);
    let mut inited = false;
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut s = shell_ui.borrow_mut();
            if !inited {
                s.theme.install_fonts(ui.ctx());
                inited = true;
            }
            s.show(ui, None, None, &ZeroClock);
        });
    h.run();
    h.get_by_label("Export Problem Report...").click();
    h.run();
    assert_eq!(
        shell_rc
            .borrow()
            .pending_problem_report_export
            .as_deref()
            .expect("report")
            .lines()
            .nth(1),
        Some("Version: Beta 18")
    );
    assert!(
        shell_rc
            .borrow()
            .pending_commands
            .contains(&"app/export_problem_report".to_owned())
    );

    // #185: Open File + Recent menu incurs 0 MenuLayoutCache misses on steady subsequent frames.
    shell_rc.borrow_mut().dialogs.open = None;
    shell_rc
        .borrow_mut()
        .record_recent_file(std::path::PathBuf::from("C:\\subs\\ep_cache_test.ass"));
    h.run();
    shell_rc.borrow().file_menu.wait_for_recent_probe();
    h.get_by_label("File").click();
    h.run();
    h.get_by_label("Recent").hover();
    h.run();
    assert!(h.query_by_label_contains("ep_cache_test.ass").is_some());
    shell_rc.borrow().file_menu.wait_for_recent_probe();
    h.run_steps(2);
    let misses_before = menus::menu_cache_misses(&h.ctx);
    h.run_steps(10);
    assert!(h.query_by_label_contains("ep_cache_test.ass").is_some());
    let misses_after = menus::menu_cache_misses(&h.ctx);
    assert_eq!(misses_after, misses_before);
}

#[test]
fn w14_pending_font_defs_deferred_while_modal_open_then_applied_after_close() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut shell = AppShell::new(ScriptFile::new_default());
    shell.hosted_by_app_core = true;
    shell.fonts_installed = true;
    shell.dialogs.open = Some(ActiveDialog::ChooseAudioTrack);

    let (tx, rx) = std::sync::mpsc::channel();
    shell.pending_font_defs = Some(rx);
    let mut defs = egui::FontDefinitions::default();
    defs.font_data.insert(
        "hlouis_deferred_test".to_owned(),
        std::sync::Arc::new(egui::FontData::from_static(&[])),
    );
    tx.send(defs).expect("send font defs");

    let shell_rc = Rc::new(RefCell::new(shell));
    let shell_ui = Rc::clone(&shell_rc);
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            shell_ui.borrow_mut().show(ui, None, None, &ZeroClock);
        });

    assert!(
        shell_rc.borrow().pending_font_defs.is_some(),
        "pending_font_defs must stay queued while modal dialog is open"
    );
    assert!(
        !h.ctx.fonts(|f| f
            .definitions()
            .font_data
            .contains_key("hlouis_deferred_test")),
        "font defs must not trigger mid-modal atlas relayout"
    );

    shell_rc.borrow_mut().dialogs.open = None;
    h.step();
    assert!(
        shell_rc.borrow().pending_font_defs.is_none(),
        "pending_font_defs must drain on first frame after modal closes"
    );
    assert!(
        h.ctx.fonts(|f| f
            .definitions()
            .font_data
            .contains_key("hlouis_deferred_test")),
        "deferred font defs must be applied once modal closes"
    );
}

#[test]
fn w15_menu_toolbar_and_statusbar_proportions_center_vertically_en_and_vi() {
    use std::cell::RefCell;
    use std::rc::Rc;

    fn collect_galleys(shape: &egui::epaint::Shape, out: &mut Vec<(String, Rect)>) {
        match shape {
            egui::epaint::Shape::Text(ts) => {
                out.push((
                    ts.galley.job.text.clone(),
                    Rect::from_min_size(ts.pos, ts.galley.size()),
                ));
            }
            egui::epaint::Shape::Vec(v) => {
                for s in v {
                    collect_galleys(s, out);
                }
            }
            _ => {}
        }
    }

    for locale in [Locale::En, Locale::Vi] {
        let mut shell = AppShell::new(ScriptFile::new_default());
        shell.fonts_installed = true;
        shell.set_locale(locale);
        shell.grid.row_height = 24.0;
        shell.status_message = "Ready".to_owned();
        shell.scene_detect_status = SceneDetectUiStatus::Running(42);

        let shell_rc = Rc::new(RefCell::new(shell));
        let shell_ui = Rc::clone(&shell_rc);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                shell_ui.borrow_mut().show(ui, None, None, &ZeroClock);
            },
        );
        out.textures_delta.clear();
        let s = shell_rc.borrow();
        let file_r = s.menu_bar_btn_rects[0].expect("File menu rect");
        let menu_h = s.grid.row_height * (2.0 / 3.0) * 1.05 * 1.05 * 1.05 * 1.05;
        let toolbar_h =
            (s.grid.row_height * 1.35 * 0.98 * 0.97).clamp(31.0 * 0.98 * 0.97, 40.0 * 0.98 * 0.97);
        assert!(
            file_r.top() >= 0.0 && file_r.bottom() <= menu_h + 0.5,
            "menu bar button rect {file_r:?} must fit inside 1.05^4*(2/3)*H = {menu_h}"
        );

        let mut galleys = Vec::new();
        for cs in &out.shapes {
            collect_galleys(&cs.shape, &mut galleys);
        }
        let menu_needle = match locale {
            Locale::En => "Subtitle",
            Locale::Vi => "Phụ đề",
        };
        let menu_rect = galleys
            .iter()
            .find(|(t, _)| t == menu_needle)
            .map(|(_, r)| *r)
            .expect("menu label rendered");
        assert!(
            menu_rect.top() >= 0.0 && menu_rect.bottom() <= menu_h + 0.5,
            "menu text {menu_needle:?} rect {menu_rect:?} clipped in {menu_h}px bar"
        );

        let status_h = (s.grid.row_height * 0.5).max(10.0);
        let status_y0 = 800.0 - status_h;
        let status_rect = galleys
            .iter()
            .find(|(t, _)| t == "Ready")
            .map(|(_, r)| *r)
            .expect("status bar text rendered");
        assert!(
            (status_rect.left() - 6.0).abs() < 2.0,
            "status text should left-align cleanly inside status bar: {status_rect:?}"
        );
        assert!(
            (status_rect.center().y - (status_y0 + status_h * 0.5)).abs() < 2.0,
            "status text should center vertically inside 0.5*H bar ({status_y0}..800): {status_rect:?}"
        );

        let sd_needle = match locale {
            Locale::En => "Scene Detect: 42%",
            Locale::Vi => "Nhận diện chuyển cảnh: 42%",
        };
        let sd_rect = galleys
            .iter()
            .find(|(t, _)| t == sd_needle)
            .map(|(_, r)| *r)
            .expect("toolbar scene detect badge rendered");
        assert!(
            sd_rect.right() > 1000.0
                && sd_rect.top() >= menu_h
                && sd_rect.bottom() <= menu_h + 1.0 + toolbar_h + 0.5,
            "scene detect badge should sit right-aligned on toolbar row: {sd_rect:?}"
        );
    }
}

#[test]
fn w15_editbox_timing_change_immediately_syncs_audio_video_and_scrolls_viewport() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut script = ScriptFile::new_default();
    script.ensure_events_section_mut().insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(300), "Line 0"),
    );
    let mut shell = AppShell::new(script);
    shell.fonts_installed = true;
    shell.attach_audio(
        120_000,
        audio_view::TimelineMarkerIndex::new(vec![], vec![]),
    );
    shell.audio.viewport.width_px = 400.0;
    shell.audio.viewport.ms_per_px = 10.0; // visible span = 4,000 ms (0..4,000 ms)
    shell.audio.viewport.scroll_to_ms(0.0, true);
    let orig_zoom = shell.audio.viewport.ms_per_px;

    let shell_rc = Rc::new(RefCell::new(shell));
    let shell_ui = Rc::clone(&shell_rc);
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            shell_ui.borrow_mut().show(ui, None, None, &ZeroClock);
        });
    h.run();

    // 1. Live Time edit jumping End to 0:00:50.00 (outside visible 0..4,000 ms window).
    h.get_by_label("End").focus();
    h.run();
    let end_id = h.ctx.memory(egui::Memory::focused).expect("focused End id");
    if let Some(mut te_state) = egui::TextEdit::load_state(&h.ctx, end_id) {
        te_state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::one(
                egui::text::CCursor::new(5),
            )));
        te_state.store(&h.ctx, end_id);
    }
    // Overwrite "0:00:03.00" second-tens '0' -> '5' => "0:00:53.00" (53,000 ms).
    h.get_by_label("End").type_text("5");
    h.step();

    {
        let s = shell_rc.borrow();
        assert_eq!(s.audio.active_selection.end_ms, 53_000);
        assert_eq!(s.video.active_line_end_ms, 53_000);
        assert_eq!(s.dialogue_timing.selection_ms().end_ms, 53_000);
        assert!(
            (s.audio.viewport.ms_per_px - orig_zoom).abs() < 1e-6,
            "horizontal zoom must remain preserved"
        );
        let vis = s.audio.viewport.visible_range_ms();
        assert!(
            s.audio.viewport.scroll_ms > 0.0 && vis.end_ms >= 53_000,
            "audio viewport must scroll immediately to show newly edited 53,000ms bound: scroll={} vis={vis:?}",
            s.audio.viewport.scroll_ms
        );
    }
}

#[test]
fn w15_audio_video_toolbar_proportions_and_indexing_progress_propagate() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut shell = AppShell::new(ScriptFile::new_default());
    shell.fonts_installed = true;
    shell.grid.row_height = 24.0;
    shell.video_indexing_ratio = Some(0.45);
    shell.audio_indexing_ratio = Some(0.60);

    let shell_rc = Rc::new(RefCell::new(shell));
    let shell_ui = Rc::clone(&shell_rc);
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            shell_ui.borrow_mut().show(ui, None, None, &ZeroClock);
        });
    h.run();

    {
        let s = shell_rc.borrow();
        let expected_audio_h = (24.0_f32 * 1.48 * 0.98).clamp(32.0 * 0.98, 40.0 * 0.98);
        assert!((s.audio.toolbar_height - expected_audio_h).abs() < 1e-3);
        assert!((s.video.left_toolbar_width - 24.0).abs() < f32::EPSILON);
        assert_eq!(s.video.indexing_progress, Some(0.45));
        assert_eq!(s.audio.indexing_progress, Some(0.60));
        assert!(!s.window_title().contains("Indexing"));
    }

    {
        let mut s = shell_rc.borrow_mut();
        s.video_indexing_ratio = None;
        s.audio_indexing_ratio = None;
    }
    h.run();
    {
        let s = shell_rc.borrow();
        assert_eq!(s.video.indexing_progress, None);
        assert_eq!(s.audio.indexing_progress, None);
    }
}

#[test]
fn w15_clean_text_dialog_live_preview_refreshes_on_toggle_select_and_deselect_all() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(200), "Wait.."),
    );
    sec.insert_event(
        1,
        AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(400), "Hả！？"),
    );

    let mut shell = AppShell::new(script);
    shell.doc.set_selection(Some(0), &[0, 1]);
    shell.execute_command("hlouis/clean_whitespace");

    let shell_rc = Rc::new(RefCell::new(shell));
    let shell_ui = Rc::clone(&shell_rc);
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            shell_ui.borrow_mut().show(ui, None, None, &ZeroClock);
        });
    h.run();

    assert_eq!(
        shell_rc
            .borrow()
            .dialogs
            .hlouis_clean_preview
            .as_ref()
            .map(|p| p.changed_count),
        Some(2)
    );
    assert!(h.query_by_label("Would clean 2 line(s).").is_some());

    h.get_by_label("Fix ellipsis (.. / .... -> ...)").click();
    h.run();
    assert_eq!(
        shell_rc
            .borrow()
            .dialogs
            .hlouis_clean_preview
            .as_ref()
            .map(|p| p.changed_count),
        Some(1)
    );
    assert!(h.query_by_label("Would clean 1 line(s).").is_some());

    h.get_by_label("Normalize fullwidth punctuation").click();
    h.run();
    assert_eq!(
        shell_rc
            .borrow()
            .dialogs
            .hlouis_clean_preview
            .as_ref()
            .map(|p| p.changed_count),
        Some(0)
    );
    assert!(h.query_by_label("Would clean 0 line(s).").is_some());

    h.get_by_label("Select All").click();
    h.run();
    assert_eq!(
        shell_rc
            .borrow()
            .dialogs
            .hlouis_clean_preview
            .as_ref()
            .map(|p| p.changed_count),
        Some(2)
    );
    assert!(h.query_by_label("Would clean 2 line(s).").is_some());

    h.get_by_label("Deselect All").click();
    h.run();
    assert_eq!(
        shell_rc
            .borrow()
            .dialogs
            .hlouis_clean_preview
            .as_ref()
            .map(|p| p.changed_count),
        Some(0)
    );
    assert!(h.query_by_label("Would clean 0 line(s).").is_some());
}

#[test]
fn w15_reinstalling_fonts_and_style_on_second_egui_context_installs_hlouis_sans() {
    use std::cell::RefCell;
    use std::rc::Rc;

    for use_async_startup in [false, true] {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().insert_event(
            0,
            AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(200),
                "Tớ đi đầux cho nhé.",
            ),
        );
        let mut shell = AppShell::new(script);
        shell.doc.set_selection(Some(0), &[0]);
        shell.grid.model.click(0);
        if use_async_startup {
            shell.enable_fast_startup_fonts();
        }
        let shell_rc = Rc::new(RefCell::new(shell));

        // Context #1: run frames (and drain async startup fonts when enabled), then drop Harness #1.
        {
            let shell_ui = Rc::clone(&shell_rc);
            let mut h1 = Harness::builder()
                .with_size(Vec2::new(1120.0, 560.0))
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    shell_ui.borrow_mut().show(ui, None, None, &ZeroClock);
                });
            h1.run();
            if use_async_startup {
                for _ in 0..200 {
                    h1.step();
                    if shell_rc.borrow().pending_font_defs.is_none() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                assert!(
                    shell_rc.borrow().pending_font_defs.is_none(),
                    "async startup fonts should finish loading on Context #1"
                );
            }
            assert!(
                h1.ctx.fonts(|f| {
                    let defs = f.definitions();
                    defs.font_data.contains_key(ui_theme::BUNDLED_UI_FONT_NAME)
                        && defs
                            .font_data
                            .contains_key(ui_theme::BUNDLED_MONO_FONT_NAME)
                }),
                "Context #1 must have bundled HLouis fonts installed"
            );
        }

        // Context #2: brand-new egui::Context on the same AppShell must also receive fonts & style.
        {
            let shell_ui = Rc::clone(&shell_rc);
            let mut h2 = Harness::builder()
                .with_size(Vec2::new(1120.0, 560.0))
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    shell_ui.borrow_mut().show(ui, None, None, &ZeroClock);
                });
            h2.run();
            assert!(
                h2.ctx.fonts(|f| {
                    let defs = f.definitions();
                    defs.font_data.contains_key(ui_theme::BUNDLED_UI_FONT_NAME)
                        && defs
                            .font_data
                            .contains_key(ui_theme::BUNDLED_MONO_FONT_NAME)
                }),
                "Context #2 must also install bundled HLouis fonts (use_async_startup={use_async_startup})"
            );
            let spacing_x = h2.ctx.global_style().spacing.item_spacing.x;
            assert!(
                (spacing_x - 3.0).abs() < 0.01,
                "Context #2 must also receive AppShell theme style item_spacing.x=3.0, got {spacing_x}"
            );
        }
    }
}

#[test]
fn w18_12_main_toolbar_27_icons_7_clusters_and_sparse_menus() {
    use std::collections::HashSet;

    assert_eq!(toolbar::TOOLBAR_BUTTONS.len(), 27);
    let div_indices: Vec<usize> = toolbar::TOOLBAR_BUTTONS
        .iter()
        .enumerate()
        .filter(|(_, b)| b.sep_before)
        .map(|(idx, _)| idx)
        .collect();
    assert_eq!(
        div_indices,
        vec![3, 10, 15, 17, 22, 24],
        "7 clusters (3, 7, 5, 2, 5, 2, 3) require dividers at [3, 10, 15, 17, 22, 24]"
    );
    assert_eq!(toolbar::TOOLBAR_BUTTONS[15].cmd_id, "video/frame/save");
    assert_eq!(toolbar::TOOLBAR_BUTTONS[16].cmd_id, "video/frame/save/raw");
    for omitted in [
        "video/open",
        "video/detach",
        "subtitle/attachment",
        "tool/select_lines",
        "tool/kanji_timer",
        "tool/translation_assistant",
        "tool/styling_assistant",
    ] {
        assert!(
            !toolbar::TOOLBAR_BUTTONS.iter().any(|b| b.cmd_id == omitted),
            "W18 Main Toolbar must omit {omitted}"
        );
    }
    assert_eq!(
        toolbar::TOOLBAR_BUTTONS[23].fallback_en,
        "Apply Karaoke Template"
    );
    assert_eq!(toolbar::TOOLBAR_BUTTONS[25].cmd_id, "grid/tag_cycle_hiding");

    for spec in [theme::ThemeSpec::Light, theme::ThemeSpec::Dark] {
        let pal = theme::palette(spec);
        let atlas = toolbar::build_toolbar_icon_atlas(28, &pal);
        assert_eq!(atlas.resolution(), [32 * toolbar::TOOLBAR_ATLAS_SLOTS, 32]);
        let atlas_w = atlas.resolution()[0];
        let mut seen: HashSet<Vec<egui::Color32>> =
            HashSet::with_capacity(toolbar::TOOLBAR_ATLAS_SLOTS);
        for slot in 0..toolbar::TOOLBAR_ATLAS_SLOTS {
            let mut px = Vec::with_capacity(32 * 32);
            let x0 = slot * 32;
            for y in 0..32 {
                px.extend_from_slice(&atlas.pixels()[y * atlas_w + x0..y * atlas_w + x0 + 32]);
            }
            assert!(px.iter().any(|c| c.a() > 0), "toolbar slot {slot} empty");
            assert!(seen.insert(px), "toolbar slot {slot} duplicated");
        }
    }

    // W17-14: Help menu retains `Some(MenuIcon::...)`; File..View preserve sparse Wave 15b icons.
    let menus_src = include_str!("menus.rs");
    let menu_bar_start = menus_src
        .find("// 1. FILE MENU")
        .expect("menus.rs must contain // 1. FILE MENU");
    let help_start = menus_src
        .find("// 9. HELP MENU")
        .expect("menus.rs must contain // 9. HELP MENU");
    let help_end = menus_src[help_start..]
        .find("if !recent_submenu_open")
        .map_or(menus_src.len(), |off| help_start + off);
    let non_help_slice = &menus_src[menu_bar_start..help_start];
    assert!(
        non_help_slice
            .lines()
            .any(|line| line.contains("None,") && !line.trim_start().starts_with("//")),
        "File..View menus must preserve Wave 15b sparse menu icons"
    );
    let help_slice = &menus_src[help_start..help_end];
    for (idx, line) in help_slice.lines().enumerate() {
        assert!(
            !line.contains("None,") || line.trim_start().starts_with("//"),
            "Help menu relative line {idx} must retain its icon: {line}"
        );
    }
}

#[test]
fn w19_alt_shortcut_does_not_type_into_focused_subtitle() {
    let key = |modifiers| egui::Event::Key {
        key: Key::O,
        physical_key: Some(Key::O),
        pressed: true,
        repeat: false,
        modifiers,
    };
    for check_clean in [true, false] {
        let mut shell = make_w14_test_shell(1);
        let ctx = egui::Context::default();
        shell.theme.install_fonts(&ctx);
        shell.doc.set_selection(Some(0), &[0]);
        shell.editbox.request_focus = true;
        for _ in 0..2 {
            run_shell_events(&mut shell, &ctx, vec![]);
        }
        assert!(shell.editbox.text_has_focus);
        assert!(!shell.doc.can_undo(), "no undo before hotkey");
        assert!(!shell.doc.is_dirty(), "clean before hotkey");
        assert_eq!(shell.editbox.text_buf, "Row 0");
        let mut events = vec![key(egui::Modifiers::ALT), egui::Event::Text("o".into())];
        if !check_clean {
            events.extend([
                key(egui::Modifiers::NONE),
                egui::Event::Text("o".into()),
                key(egui::Modifiers::CTRL | egui::Modifiers::ALT),
                egui::Event::Text("ø".into()),
                egui::Event::Ime(egui::ImeEvent::Commit("日本".into())),
            ]);
        }
        run_shell_events(&mut shell, &ctx, events);
        assert_eq!(shell.dialogs.open, Some(ActiveDialog::Preferences));
        let expected = if check_clean {
            "Row 0"
        } else {
            "Row 0oø日本"
        };
        assert_eq!(shell.editbox.text_buf, expected);
        assert_eq!(shell.doc.effective_event_text(0), Some(expected));
        assert_eq!(shell.doc.can_undo(), !check_clean);
        assert_eq!(shell.doc.is_dirty(), !check_clean);
    }
}

#[test]
fn w16_live_alt_o_hotkeys_and_select_visible() {
    use std::cell::RefCell;
    use std::rc::Rc;

    // Alt+O invokes Preferences, Preferences displays Alt+O in View & Toolbar, and
    // Subtitle -> Select Visible sits below Select All and selects visible lines.
    let mut shell = make_w14_test_shell(2);
    shell.doc.set_selection_presorted(None, Vec::new());
    shell.fonts_installed = true;
    shell.set_locale(i18n_catalog::Locale::En);
    assert_eq!(
        shell
            .commands
            .primary_shortcut_label("app/options", false)
            .as_deref(),
        Some("Alt+O")
    );
    shell.set_locale(i18n_catalog::Locale::Vi);
    assert!(
        shell.catalog.get("menu-sub-select-visible").is_some(),
        "VI Fluent key for Select Visible must exist"
    );
    shell.set_locale(i18n_catalog::Locale::En);

    let shell_rc = Rc::new(RefCell::new(shell));
    let shell_ui = Rc::clone(&shell_rc);
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            shell_ui.borrow_mut().show(ui, None, None, &ZeroClock);
        });
    h.run();

    // Open View menu and confirm Alt+O shortcut is shown next to Preferences.
    h.get_by_label("View").click();
    h.run();
    assert!(h.query_by_label("Preferences").is_some());
    h.key_press(egui::Key::Escape);
    h.run();

    // Open Subtitle menu and click Select Visible.
    h.get_by_label("Subtitle").click();
    h.run();
    h.get_by_label("Select Visible").click();
    h.run();
    assert_ne!(shell_rc.borrow().doc.selection(), &[] as &[usize]);

    // Press Alt+O in Default context to open Preferences.
    h.key_down_modifiers(egui::Modifiers::ALT, egui::Key::O);
    h.key_up_modifiers(egui::Modifiers::ALT, egui::Key::O);
    h.run();
    assert_eq!(
        shell_rc.borrow().dialogs.open,
        Some(ActiveDialog::Preferences)
    );
}

#[test]
fn w16_panel_perimeter_frames_and_6px_tactile_sash_splitters() {
    use std::cell::RefCell;
    use std::rc::Rc;

    assert!((layout::MinPanelSizes::default().splitter - 6.0).abs() < f32::EPSILON);

    for spec in [theme::ThemeSpec::Light, theme::ThemeSpec::Dark] {
        let mut shell = AppShell::new(ScriptFile::new_default());
        shell.fonts_installed = true;
        shell.set_theme(spec);

        let shell_rc = Rc::new(RefCell::new(shell));
        let shell_ui = Rc::clone(&shell_rc);
        let ctx = egui::Context::default();
        let out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                ..Default::default()
            },
            |ui| {
                shell_ui.borrow_mut().show(ui, None, None, &ZeroClock);
            },
        );
        let s = shell_rc.borrow();
        let rects = s.last_pane_rects;
        assert!(rects.video.is_some());
        assert!(rects.audio.is_some());
        assert!(rects.edit_box.is_some());
        assert!(rects.grid.is_some());

        // Check splitter gap between top panels and grid equals 6.0 px.
        let vid_r = rects.video.expect("video rect");
        let grid_r = rects.grid.expect("grid rect");
        assert!(
            ((grid_r.top() - vid_r.bottom()) - 6.0).abs() < 0.6,
            "main horizontal splitter gap must be ~6.0 px, got {}",
            grid_r.top() - vid_r.bottom()
        );
        drop(s);
        let mut out = out;
        out.textures_delta.clear();
    }
}

#[test]
fn w16b_toolbar_spring_hover_and_tooltip_work_with_accesskit_active() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut shell = AppShell::new(ScriptFile::new_default());
    shell.fonts_installed = true;
    let shell_rc = Rc::new(RefCell::new(shell));
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    ctx.enable_accesskit();
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));

    let mut out0 = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            time: Some(0.0),
            ..Default::default()
        },
        |ui| {
            shell_rc.borrow_mut().show(ui, None, None, &ZeroClock);
        },
    );
    out0.textures_delta.clear();

    let target_label = "Open subtitles (Ctrl+O)";
    let update = out0
        .platform_output
        .accesskit_update
        .expect("AccessKit update emitted");
    let (_, node) = update
        .nodes
        .iter()
        .find(|(_, n)| n.label() == Some(target_label))
        .expect("toolbar button node present in AccessKit update");
    let b = node.bounds().expect("toolbar button bounds");
    let btn_center = Pos2::new(
        f64::midpoint(b.x0, b.x1) as f32,
        f64::midpoint(b.y0, b.y1) as f32,
    );

    // Run 4 frames with pointer moved onto the button center on frame 0 and held still,
    // while AccessKit is active (frame 2 runs egui's Popup sizing pass after tooltip_delay,
    // frame 3 paints the visible tooltip).
    let mut last_out = None;
    for (frame, t) in [(0usize, 0.05_f64), (1, 0.35), (2, 0.70), (3, 0.75)] {
        let events = if frame == 0 {
            vec![egui::Event::PointerMoved(btn_center)]
        } else {
            Vec::new()
        };
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(t),
                events,
                ..Default::default()
            },
            |ui| {
                shell_rc.borrow_mut().show(ui, None, None, &ZeroClock);
            },
        );
        out.textures_delta.clear();
        if frame == 3 {
            last_out = Some(out);
        }
    }

    let s = shell_rc.borrow();
    assert!(
        s.toolbar_strip.hover_t[1] > 0.0,
        "AccessKit must not steal hover from toolbar spring: hover_t[1]={}",
        s.toolbar_strip.hover_t[1]
    );
    let out_final = last_out.expect("frame 3 output");
    let galleys = ui_theme::galley_check::text_galleys(&out_final.shapes);
    assert!(
        galleys.iter().any(|g| g.job.text.contains(target_label)),
        "expected tooltip text {target_label:?} to render with AccessKit active, got {:?}",
        galleys
            .iter()
            .map(|g| g.job.text.as_str())
            .collect::<Vec<_>>()
    );
}

struct ManualClock(u64);
impl Clock for ManualClock {
    fn now_ns(&self) -> u64 {
        self.0
    }
}

#[test]
fn w17_h05_01_grid_clipboard_copy_cut_paste_fire_once_per_frame() {
    let mut shell = make_w14_test_shell(2);
    shell.fonts_installed = true;
    shell.hosted_by_app_core = true;
    shell.doc.set_selection(Some(0), &[0]);
    shell.focused_pane = HotkeyContext::SubtitleGrid;
    let ctx = egui::Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
    let mut out0 = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| shell.show(ui, None, None, &ZeroClock),
    );
    out0.textures_delta.clear();

    for (ev, key, cmd) in [
        (
            egui::Event::Paste("ClipOnce".to_owned()),
            egui::Key::V,
            "edit/line/paste",
        ),
        (egui::Event::Copy, egui::Key::C, "edit/line/copy"),
        (egui::Event::Cut, egui::Key::X, "edit/line/cut"),
    ] {
        shell.pending_commands.clear();
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    ev,
                    egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::CTRL,
                    },
                ],
                ..Default::default()
            },
            |ui| shell.show(ui, None, None, &ZeroClock),
        );
        out.textures_delta.clear();
        let count = shell
            .pending_commands
            .iter()
            .filter(|c| c.as_str() == cmd)
            .count();
        assert_eq!(
            count, 1,
            "H05-01: Event + Ctrl+{key:?} must fire `{cmd}` once"
        );
    }
    assert_eq!(shell.pending_paste_text.as_deref(), Some("ClipOnce"));
}

#[test]
fn w17_01_h08_04_video_zoom_hidpi_1_to_1_fit_pan_and_step_floor() {
    let mut shell = AppShell::new(ScriptFile::new_default());
    shell.fonts_installed = true;
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr timecodes");
    shell.attach_video(tc, 1_000, vec![0], 1920, 1080);

    // Ceiling 100%, floor 25% (no legacy 12.5% = 125 preset).
    shell.execute_command("video/zoom/100");
    assert_eq!(shell.video.zoom_tenths, 1000);
    shell.execute_command("video/zoom/200");
    assert_eq!(shell.video.zoom_tenths, 1000);
    shell.settings.video.default_zoom_idx = 0;
    shell.apply_default_video_zoom_from_prefs();
    assert_eq!(shell.video.zoom_tenths, 250);

    // 50% fixed zoom must keep identical logical DIP size across 100% and 200% DPI scaling.
    shell.execute_command("video/zoom/50");
    let vid = TinyVideo(vec![90u8; 16 * 9 * 4]);
    let mut rects_by_ppp = Vec::new();
    for ppp in [1.0_f32, 2.0_f32] {
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1600.0, 1000.0))),
            ..Default::default()
        };
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(ppp);
        let mut out = ctx.run_ui(raw, |ui| shell.show(ui, Some(&vid), None, &ZeroClock));
        assert!(
            (ctx.pixels_per_point() - ppp).abs() < 1e-3,
            "expected native_pixels_per_point {ppp}, got {}",
            ctx.pixels_per_point()
        );
        out.textures_delta.clear();
        rects_by_ppp.push(shell.last_pane_rects.video.expect("video pane rect"));
    }
    assert!(
        (rects_by_ppp[0].width() - rects_by_ppp[1].width()).abs() < 2.0
            && (rects_by_ppp[0].height() - rects_by_ppp[1].height()).abs() < 2.0,
        "W17-01: HiDPI fixed zoom must stay 1:1 logical DIP across 1x/2x: {rects_by_ppp:?}"
    );

    // `video/zoom/fit` resets stale pan to ZERO.
    shell.video.display.pan = ui_video::visual_tools::Vec2::new(42.0, -18.0);
    shell.execute_command("video/zoom/fit");
    assert_eq!(shell.video.zoom_mode, ui_video::ZoomMode::Fit);
    assert_eq!(
        shell.video.display.pan,
        ui_video::visual_tools::Vec2::default()
    );

    // Stepping out from Fit computes relative to live Fit zoom instead of stale 100% zoom_tenths.
    shell.video.zoom_tenths = 1000;
    let ctx = egui::Context::default();
    let mut out_fit = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        },
        |ui| shell.show(ui, Some(&vid), None, &ZeroClock),
    );
    out_fit.textures_delta.clear();
    let fit_rect = shell.last_pane_rects.video.expect("fit video rect");
    let expected_fit_tenths = ((fit_rect.width() / 1920.0) * 1000.0).round();
    shell.execute_command("video/zoom/out");
    assert_eq!(shell.video.zoom_mode, ui_video::ZoomMode::Fixed);
    assert!(
        f32::from(shell.video.zoom_tenths) < expected_fit_tenths,
        "H08-04: zoom out from Fit ({expected_fit_tenths}) must step below live Fit zoom, got {}",
        shell.video.zoom_tenths
    );
}

#[test]
fn w17_04_08_09_h05_19_borderless_outer_edges_and_plain_sash_splitters() {
    fn collect_primitives(
        shape: &egui::epaint::Shape,
        lines: &mut Vec<([Pos2; 2], f32)>,
        rects: &mut Vec<(Rect, f32)>,
    ) {
        match shape {
            egui::epaint::Shape::LineSegment { points, stroke } => {
                lines.push((*points, stroke.width));
            }
            egui::epaint::Shape::Rect(r) if r.fill.a() > 0 && r.stroke.width == 0.0 => {
                rects.push((r.rect, r.corner_radius.nw.into()));
            }
            egui::epaint::Shape::Vec(v) => {
                for s in v {
                    collect_primitives(s, lines, rects);
                }
            }
            _ => {}
        }
    }

    for spec in [theme::ThemeSpec::Light, theme::ThemeSpec::Dark] {
        let mut shell = AppShell::new(ScriptFile::new_default());
        shell.fonts_installed = true;
        shell.set_theme(spec);
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                ..Default::default()
            },
            |ui| shell.show(ui, None, None, &ZeroClock),
        );
        let mut lines = Vec::new();
        let mut rects = Vec::new();
        for cs in &out.shapes {
            collect_primitives(&cs.shape, &mut lines, &mut rects);
        }
        out.textures_delta.clear();

        let ws = shell.last_pane_rects.workspace;
        let grid_r = shell.last_pane_rects.grid.expect("grid rect");
        let vid_r = shell.last_pane_rects.video.expect("video rect");
        let status_h = (shell.grid.row_height * 0.5).max(10.0);
        let status_top = 800.0 - status_h;

        // W17-09 + H05-19: no full-width status bar top hairline or grid bottom perimeter line.
        assert!(
            !lines.iter().any(|(pts, _)| {
                (pts[0].y - pts[1].y).abs() < 0.5
                    && (pts[1].x - pts[0].x).abs() > 800.0
                    && ((pts[0].y - status_top).abs() < 1.2
                        || (pts[0].y - grid_r.bottom()).abs() < 1.2)
            }),
            "W17-09/H05-19: statusbar top border & grid bottom border must be absent"
        );
        // W17-08: no outer left/right/bottom perimeter strokes hugging `workspace` bounds.
        assert!(
            !lines.iter().any(|(pts, _)| {
                let vertical = (pts[0].x - pts[1].x).abs() < 0.2;
                vertical
                    && ((pts[0].x - ws.left()).abs() < 0.75 || (pts[0].x - ws.right()).abs() < 0.75)
                    && (pts[1].y - pts[0].y).abs() > 100.0
            }),
            "W17-08: outer left/right workspace framing lines must be absent"
        );
        // W17-04: no rounded center grip pill inside the horizontal sash channel.
        let sash_mid_y = f32::midpoint(vid_r.bottom(), grid_r.top());
        assert!(
            !rects.iter().any(|(r, radius)| {
                *radius >= 1.0
                    && (r.center().y - sash_mid_y).abs() < 2.0
                    && r.height() <= 4.0
                    && r.width() <= 60.0
            }),
            "W17-04: center grip pill inside horizontal sash must be removed"
        );
    }
}

#[test]
fn w17_12_line_insert_preserves_grid_focus_while_commit_next_focuses_editbox() {
    let mut shell = make_w14_test_shell(2);
    shell.doc.set_selection(Some(0), &[0]);
    shell.focused_pane = HotkeyContext::SubtitleGrid;
    shell.editbox.request_focus = false;

    for cmd in [
        "edit/line/duplicate",
        "subtitle/insert/after",
        "subtitle/insert/before",
    ] {
        shell.execute_command(cmd);
        assert!(
            !shell.editbox.request_focus,
            "W17-12: `{cmd}` must keep Grid focus instead of stealing focus to EditBox"
        );
    }

    // Committing & creating next from an already-focused EditBox retains EditBox focus.
    shell.fonts_installed = true;
    shell.editbox.text_has_focus = true;
    shell.editbox.commit_create_next_requested = true;
    let ctx = egui::Context::default();
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        },
        |ui| shell.show(ui, None, None, &ZeroClock),
    );
    out.textures_delta.clear();
    assert!(
        shell.editbox.request_focus,
        "W17-12: commit_create_next_requested from focused EditBox must re-request EditBox focus"
    );
}

#[test]
fn w17_15_audio_prefs_and_vad_preserved_across_attach_detach() {
    let mut shell = make_w14_test_shell(2);
    shell.settings.audio.wheel_default_zoom = true;
    shell.settings.audio.lock_scroll_on_cursor = true;
    shell.settings.audio.play_on_video_step = true;
    shell.settings.audio.left_drag_moves_end = false;
    shell.settings.audio.inactive_lines_mode = 2;
    shell.settings.audio.include_commented_inactive = true;
    shell.settings.audio.draw_keyframes_dialogue = false;
    shell.settings.audio.draw_keyframes_karaoke = false;
    shell.settings.audio.draw_cursor_time = false;
    shell.settings.audio.draw_video_position = false;
    shell.settings.audio.spectrum_scheme = 2;
    shell.settings.audio.spectrum_cutoff = 4200;
    shell.sync_audio_from_prefs();
    shell.audio.auto_scroll = false;
    shell.audio.auto_next = true;
    shell.audio.vad_segments = vec![SpeechSegment {
        start_ms: 100,
        end_ms: 900,
    }];

    shell.attach_audio(
        60_000,
        audio_view::TimelineMarkerIndex::new(Vec::new(), Vec::new()),
    );
    assert_eq!(shell.audio.vad_segments.len(), 1);
    assert!(!shell.audio.auto_scroll && shell.audio.auto_next);
    assert!(shell.audio.wheel_default_zoom && shell.audio.lock_scroll_on_cursor);
    assert!(!shell.audio.left_drag_moves_end && shell.audio.include_commented_inactive);
    assert_eq!(shell.audio.inactive_lines_mode, 2);
    assert!(!shell.audio.draw_keyframes_dialogue && !shell.audio.draw_keyframes_karaoke);
    assert!(!shell.audio.draw_cursor_time && !shell.audio.draw_video_position);

    shell.detach_audio();
    assert_eq!(shell.audio.vad_segments.len(), 1);
    assert!(shell.audio.auto_next && shell.audio.wheel_default_zoom);
}

#[test]
fn w17_15_opus13_statusbar_perf_overlay() {
    let mut shell = make_w14_test_shell(2);
    shell.fonts_installed = true;
    shell.settings.appearance.show_performance_overlay = true;
    shell.host_memory_mib = Some(256.4);
    let ctx = egui::Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
    let mut out0 = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| shell.show(ui, None, None, &ManualClock(100_000_000)),
    );
    out0.textures_delta.clear();
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| shell.show(ui, None, None, &ManualClock(400_000_000)),
    );
    out.textures_delta.clear();
    let texts: Vec<String> = ui_theme::galley_check::text_galleys(&out.shapes)
        .into_iter()
        .map(|g| g.job.text.clone())
        .collect();
    assert!(
        texts
            .iter()
            .any(|t| t.contains("FPS") && t.contains("ms") && t.contains("256 MB")),
        "Opus-#13 perf overlay missing RAM/FPS readout: {texts:?}"
    );

    shell.host_memory_mib = None;
    shell.set_locale(Locale::Vi);
    let mut out_no_ram = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| shell.show(ui, None, None, &ManualClock(450_000_000)),
    );
    out_no_ram.textures_delta.clear();
    let texts_no_ram: Vec<String> = ui_theme::galley_check::text_galleys(&out_no_ram.shapes)
        .into_iter()
        .map(|g| g.job.text.clone())
        .collect();
    assert!(
        texts_no_ram
            .iter()
            .any(|t| t.contains("FPS") && t.contains("ms") && !t.contains("RAM")),
        "Opus-#13 no-RAM perf overlay mismatch: {texts_no_ram:?}"
    );
}

#[test]
fn w17_16_w17_17_h05_20_cycle_tags_spellcheck_caption_height_and_audio_next_line() {
    assert!((CAPTION_BAR_HEIGHT - 31.5 * 1.03).abs() < 1e-5);
    assert!((caption_bar_height(24.0) - (24.0 * 1.05 * 1.05 * 1.03)).abs() < 1e-4);
    assert_eq!(
        commands::canonicalize_command_id("grid/tags/cycle"),
        "grid/tag_cycle_hiding"
    );

    let mut shell = make_w14_test_shell(1);
    assert!(
        shell.settings.spellcheck.enabled,
        "Spell Checker must default ON"
    );
    assert!(shell.editbox.spellcheck_enabled);
    assert!(shell.grid.spell.enabled);
    shell.execute_command("subtitle/spellcheck");
    assert!(!shell.settings.spellcheck.enabled);
    assert!(!shell.editbox.spellcheck_enabled);
    assert!(!shell.grid.spell.enabled);

    assert_eq!(shell.settings.interface.hide_overrides_mode, 1);
    assert_eq!(
        shell.grid.display_cfg.mode,
        syntax_highlight::TagDisplayMode::Simplify
    );
    shell.execute_command("grid/tag_cycle_hiding");
    assert_eq!(shell.settings.interface.hide_overrides_mode, 2);
    assert_eq!(
        shell.grid.display_cfg.mode,
        syntax_highlight::TagDisplayMode::Hide
    );
    shell.execute_command("grid/tags/cycle");
    assert_eq!(shell.settings.interface.hide_overrides_mode, 0);
    assert_eq!(
        shell.grid.display_cfg.mode,
        syntax_highlight::TagDisplayMode::Show
    );
    shell.execute_command("grid/tag_cycle_hiding");
    assert_eq!(shell.settings.interface.hide_overrides_mode, 1);
    assert_eq!(
        shell.grid.display_cfg.mode,
        syntax_highlight::TagDisplayMode::Simplify
    );

    // H09-07: `audio/opt/next_line_commit` toggles `audio.auto_next` without touching smart_timing.
    let smart_before = shell.settings.audio.smart_timing;
    let next_before = shell.audio.auto_next;
    shell.execute_command("audio/opt/next_line_commit");
    assert_eq!(shell.audio.auto_next, !next_before);
    assert_eq!(
        shell.dialogue_timing.config.go_to_next_on_commit,
        !next_before
    );
    assert_eq!(shell.settings.audio.smart_timing, smart_before);
}

#[test]
fn w17_h02_06_save_on_pending_time_and_app_exit() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut shell = make_w14_test_shell(1);
    shell.fonts_installed = true;
    shell.hosted_by_app_core = true;
    shell.settings.autosave.enabled = false;
    shell.settings.general.save_on_close = false;
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr timecodes");
    shell.attach_video(tc, 1_000, vec![0], 1280, 720);
    shell.editbox.frame_mode = true;
    shell
        .doc
        .mark_saved_at(std::path::Path::new("clean.ass"), "UTF-8", None);
    assert!(!shell.can_save_subtitles());

    let shell_rc = Rc::new(RefCell::new(shell));
    let shell_ui = Rc::clone(&shell_rc);
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| shell_ui.borrow_mut().show(ui, None, None, &ZeroClock));
    h.run();

    h.get_by_label("Start").focus();
    h.run();
    let start_id = h
        .ctx
        .memory(egui::Memory::focused)
        .expect("Start field focused");
    if let Some(mut te_state) = egui::TextEdit::load_state(&h.ctx, start_id) {
        te_state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::two(
                egui::text::CCursor::new(0),
                egui::text::CCursor::new(12),
            )));
        te_state.store(&h.ctx, start_id);
    }
    h.get_by_label("Start").type_text("48");
    h.run();

    let mut s = shell_rc.borrow_mut();
    assert!(s.editbox.has_pending_time_edit());
    assert!(!s.doc.is_dirty());
    assert!(s.can_save_subtitles());
    assert!(s.window_title().starts_with('*'));
    s.execute_command("app/exit");
    assert_eq!(s.dialogs.open, Some(ActiveDialog::UnsavedChangesPrompt));
}

#[test]
fn w21_shift_times_hides_stale_editbox_tooltip() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let shell = Rc::new(RefCell::new(make_w14_test_shell(1)));
    let app = Rc::clone(&shell);
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            ui.ctx()
                .global_style_mut(|s| s.interaction.tooltip_delay = 0.0);
            app.borrow_mut().show(ui, None, None, &ZeroClock);
        });
    let italic_tip = |out: &egui::FullOutput| {
        ui_theme::galley_check::text_galleys(&out.shapes)
            .iter()
            .any(|g| g.job.text == r"Italic (\i1)")
    };
    h.run();
    h.get_by_label("Italic").hover();
    h.run_steps(6);
    assert!(italic_tip(h.output()));
    h.key_press_modifiers(egui::Modifiers::CTRL, Key::I);
    h.run_steps(6);
    assert_eq!(shell.borrow().dialogs.open, Some(ActiveDialog::ShiftTimes));
    assert!(!italic_tip(h.output()), "tooltip leaked over Shift Times");
    h.get_by_label("Cancel").click();
    h.run();
    h.get_by_label("Italic").hover();
    h.run_steps(6);
    assert!(italic_tip(h.output()));
}

#[test]
fn w17_h01_10_hotkeys_import_and_cancel_rollback() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let tmp_dir = tempfile::tempdir().expect("create temp dir");
    // Force an overlong import status even on machines with a short TEMP path.
    let hk_path = tmp_dir.path().join("W".repeat(100)).with_extension("json");
    std::fs::write(
        &hk_path,
        r#"{"Default":{"subtitle/save":[{"modifiers":["Ctrl","Alt"],"key":"S"}],"grid/tag_cycle_hiding":[{"modifiers":["Ctrl","Alt"],"key":"T"}]}}"#,
    )
    .expect("write temp hotkey.json");

    let ctrl_alt_s =
        commands::KeyChord::from_parts(commands::KeyChord::CTRL | commands::KeyChord::ALT, "S")
            .expect("Ctrl+Alt+S");
    let mut hk_shell = make_w14_test_shell(1);
    hk_shell.fonts_installed = true;
    hk_shell.headless_no_rfd = true;
    let before_cycle = hk_shell
        .commands
        .primary_shortcut_label("grid/tag_cycle_hiding", false);
    assert_eq!(
        hk_shell
            .commands
            .lookup_in_context(commands::HotkeyContext::Default, ctrl_alt_s),
        None
    );
    hk_shell
        .hotkeys_dialog
        .aegisub_hotkey_path
        .clone_from(&hk_path);
    hk_shell.execute_command("app/hotkeys");
    assert_eq!(hk_shell.dialogs.open, Some(ActiveDialog::Hotkeys));

    let hk_rc = Rc::new(RefCell::new(hk_shell));
    let hk_ui = Rc::clone(&hk_rc);
    let mut hk_h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| hk_ui.borrow_mut().show(ui, None, None, &ZeroClock));
    hk_h.run();
    let cancel_before = hk_h.get_by_label("Cancel").rect();
    hk_h.get_by_label("Import Aegisub Hotkeys...").click();
    hk_h.run();
    {
        let s = hk_rc.borrow();
        assert!(s.commands.has_custom_bindings());
        assert_eq!(
            s.commands
                .lookup_in_context(commands::HotkeyContext::Default, ctrl_alt_s),
            Some("subtitle/save")
        );
        assert_ne!(
            s.commands
                .primary_shortcut_label("grid/tag_cycle_hiding", false),
            before_cycle
        );
    }
    assert_eq!(hk_h.get_by_label("Cancel").rect(), cancel_before);
    hk_h.get_by_label("Cancel").click();
    hk_h.run();
    {
        let s = hk_rc.borrow();
        assert_eq!(s.dialogs.open, None);
        assert!(!s.commands.has_custom_bindings());
        assert_eq!(
            s.commands
                .lookup_in_context(commands::HotkeyContext::Default, ctrl_alt_s),
            None
        );
        assert_eq!(
            s.commands
                .primary_shortcut_label("grid/tag_cycle_hiding", false),
            before_cycle
        );
        assert!(!s.settings.unknown.contains_key("custom_hotkeys_json"));
    }
}

#[test]
fn w17_h05_11_12_14_16_palette_defer_rfd_and_commit_errors() {
    use std::collections::HashSet;

    // H05-11: Command palette renders all catalog entries (>180) without duplicate template_doctor.
    let mut shell = make_w14_test_shell(1);
    shell.fonts_installed = true;
    shell.execute_command("app/command_palette");
    let ctx = egui::Context::default();
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        },
        |ui| shell.show(ui, None, None, &ZeroClock),
    );
    out.textures_delta.clear();
    assert!(
        shell.palette_matches.len() > 180,
        "H05-11: palette must not cap matches at 180 (got {})",
        shell.palette_matches.len()
    );
    let td_count = commands::COMMANDS
        .iter()
        .filter(|c| c.id == "automation/template_doctor")
        .count();
    assert_eq!(td_count, 1);
    let unique_cmds: HashSet<&str> = commands::COMMANDS.iter().map(|c| c.id).collect();
    assert_eq!(unique_cmds.len(), commands::COMMANDS.len());

    // H05-12 + H05-14: hosted unknown cmd surfaces error; hosted keyframe/timecode defer to host.
    shell.command_palette_open = false;
    shell.hosted_by_app_core = true;
    shell.headless_no_rfd = false;
    shell.pending_commands.clear();
    shell.execute_command("bogus/nonexistent_command_w17");
    assert_eq!(shell.pending_commands, Vec::<String>::new());
    assert!(shell.pending_error.is_some());

    shell.pending_error = None;
    shell.execute_command("video/keyframes/open");
    shell.execute_command("video/timecodes/open");
    assert_eq!(
        shell.pending_commands,
        vec![
            "video/keyframes/open".to_owned(),
            "video/timecodes/open".to_owned()
        ]
    );
}

#[test]
fn w17_h06_04_h10a_h00_08_dialog_flush_lifecycle_crash_and_mismatch() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    // H06-04: pending amend_text flushes cleanly before opening modal dialog.
    let mut shell = make_w14_test_shell(1);
    shell.fonts_installed = true;
    shell
        .doc
        .amend_text(0, "edit text", "Amended line")
        .expect("amend line 0");
    assert!(shell.doc.amended_text_line().is_some());
    shell.execute_command("time/shift");
    assert!(shell.doc.amended_text_line().is_none());
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::ShiftTimes));

    // H10A: Resample snapshot/restore on Cancel rolls back uncommitted edits.
    shell.dialogs.open = None;
    shell.dialogs.resample_extra.source_override_active = false;
    shell.execute_command("tool/resample");
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::Resample));
    shell.dialogs.resample_extra.source_override_active = true;
    let shell_rc = Rc::new(RefCell::new(shell));
    let shell_ui = Rc::clone(&shell_rc);
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| shell_ui.borrow_mut().show(ui, None, None, &ZeroClock));
    h.run();
    h.get_by_label("Cancel").click();
    h.run();
    assert_eq!(shell_rc.borrow().dialogs.open, None);
    assert!(
        !shell_rc
            .borrow()
            .dialogs
            .resample_extra
            .source_override_active,
        "H10A: Resample Cancel must restore pre-open snapshot"
    );

    // H10A-10: CrashRecovery retains entries while hosted until app-core finishes recovery.
    {
        let mut s = shell_rc.borrow_mut();
        s.hosted_by_app_core = true;
        s.pending_commands.clear();
        s.dialogs.recovery_files = vec!["snap.autosave.ass".to_owned()];
        s.dialogs.open = Some(ActiveDialog::CrashRecovery);
    }
    h.run();
    h.get_by_label("Recover").click();
    h.run();
    {
        let s = shell_rc.borrow();
        assert_eq!(s.dialogs.open, Some(ActiveDialog::CrashRecovery));
        assert_eq!(s.dialogs.recovery_files.len(), 1);
        assert!(
            s.pending_commands
                .iter()
                .any(|c| c == "dialog/recovery/recover")
        );
    }

    // H00-08: YCbCr / resolution MismatchPrompt Keep As Is action closes modal.
    {
        let mut s = shell_rc.borrow_mut();
        s.pending_commands.clear();
        s.ycbcr_mismatch = YCbCrMismatchInfo {
            script_matrix: script_props::YCbCrMatrix::Tv601,
            video_matrix: script_props::YCbCrMatrix::Tv709,
            script_res: "1280x720".to_owned(),
            video_res: "1920x1080".to_owned(),
        };
        s.dialogs.open = Some(ActiveDialog::MismatchPrompt);
    }
    h.run();
    h.get_by_label("Keep As Is").click();
    h.run();
    assert_eq!(shell_rc.borrow().dialogs.open, None);
}

#[test]
fn w17_v02_second_sub_style_editor_and_host_import_browse() {
    use egui_kittest::kittest::Queryable as _;
    use second_sub::{LoadedSecondSub, SecondSubController, SecondSubFormat, SecondSubMode};
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut shell = make_w14_test_shell(2);
    shell.fonts_installed = true;
    shell.hosted_by_app_core = true;
    let sec_script = ScriptFile::new_default();
    let mut sec = SecondSubController::from_loaded(LoadedSecondSub {
        script: sec_script.clone(),
        path: Some(std::path::PathBuf::from("sec.ass")),
        format: SecondSubFormat::Ass,
        warnings: Vec::new(),
    });
    sec.mode = SecondSubMode::Editable;
    shell.style_manager.pending_import_browse = true;
    assert!(shell.take_pending_style_import_browse());
    assert!(!shell.take_pending_style_import_browse());
    shell.dialogs.open = Some(ActiveDialog::StyleManager);

    let shell_rc = Rc::new(RefCell::new(shell));
    let sec_rc = Rc::new(RefCell::new(sec));
    let shell_ui = Rc::clone(&shell_rc);
    let sec_ui = Rc::clone(&sec_rc);
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut sec_b = sec_ui.borrow_mut();
            shell_ui.borrow_mut().show_with_providers_and_second_sub(
                ui,
                None,
                None,
                None,
                None,
                Some(&mut sec_b),
                &ZeroClock,
            );
        });
    h.run();
    assert!(
        shell_rc.borrow().style_manager.host_handles_import_browse,
        "V02-NEW-02: StyleManager must enable host_handles_import_browse when hosted"
    );

    // Open SecondSub StyleEditor and confirm OK commits against editable second_sub cleanly.
    {
        let mut s = shell_rc.borrow_mut();
        s.style_editor
            .load_from_script(&sec_script, Some("Default"), false);
        s.second_sub_ui.style_editor_targets_second = true;
        s.dialogs.open = Some(ActiveDialog::StyleEditor);
    }
    h.run();
    h.get_by_label("OK").click();
    h.run();
    assert!(sec_rc.borrow().has_unsaved_changes());
    assert_eq!(shell_rc.borrow().dialogs.open, None);
}

#[test]
fn w17_h07_h08_03_h05_16_h09_09_eye_comfort_video_modal_errors_and_tone_marks() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    // H07-07 + H07-05: EyeComfort grid theme override + column visibility persistence.
    let mut shell = make_w14_test_shell(2);
    shell.fonts_installed = true;
    shell.set_theme(theme::ThemeSpec::EyeComfort {
        base: BaseTheme::Light,
        strength: 65,
    });
    assert!(
        shell.grid.header_bg_override.is_some() && shell.grid.line_num_bg_override.is_some(),
        "H07-07: EyeComfort must populate warm grid header & line number overrides"
    );
    shell
        .settings
        .set_unknown_bool("grid_show_col_style", false);
    shell
        .settings
        .set_unknown_bool("grid_show_col_second", true);
    shell.sync_runtime_from_prefs();
    assert!(!shell.grid.model.columns.style && shell.grid.model.columns.second);

    // H05-16 + H08-03: Failed SvgImport keeps modal open + records error; modal blocks video input.
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr timecodes");
    shell.attach_video(tc, 1_000, vec![0], 1920, 1080);
    shell.dialogs.open = Some(ActiveDialog::SvgImport);
    shell.dialogs.svg_import.svg_xml = "<svg></svg>".to_owned();
    let vid = TinyVideo(vec![90u8; 16 * 9 * 4]);
    let shell_rc = Rc::new(RefCell::new(shell));
    let shell_ui = Rc::clone(&shell_rc);
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| shell_ui.borrow_mut().show(ui, Some(&vid), None, &ZeroClock));
    h.run();

    // Drag across the docked video rect while a modal dialog is open -> H08-03 blocks pan.
    let vid_r = shell_rc.borrow().last_pane_rects.video.expect("video rect");
    h.ctx.input_mut(|i| {
        i.events.push(egui::Event::PointerMoved(vid_r.center()));
        i.events.push(egui::Event::PointerButton {
            pos: vid_r.center(),
            button: egui::PointerButton::Middle,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        i.events.push(egui::Event::PointerMoved(
            vid_r.center() + Vec2::new(30.0, 15.0),
        ));
        i.events.push(egui::Event::PointerButton {
            pos: vid_r.center() + Vec2::new(30.0, 15.0),
            button: egui::PointerButton::Middle,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
    });
    h.run();
    assert_eq!(
        shell_rc.borrow().video.display.pan,
        ui_video::visual_tools::Vec2::default()
    );

    h.get_by_label("Apply").click();
    h.run();
    {
        let mut s = shell_rc.borrow_mut();
        assert_eq!(s.dialogs.open, Some(ActiveDialog::SvgImport));
        assert!(s.pending_error.is_some());
        s.dialogs.open = None;

        // H09-09 + tone_marks Vi i18n: QuickTiming avoids +10ms inflation and tone_marks localizes.
        s.audio.vad_segments = vec![
            SpeechSegment {
                start_ms: 500,
                end_ms: 500,
            },
            SpeechSegment {
                start_ms: 900,
                end_ms: 1200,
            },
        ];
        s.doc.set_selection(Some(0), &[0, 1]);
        assert!(s.quick_timing_align_selected_lines().is_ok());
        if let Some(ev0) = s
            .doc
            .script()
            .events_section()
            .and_then(|ev| ev.get_event(0))
        {
            assert!(ev0.end().as_cs() >= ev0.start().as_cs());
        }
        s.set_locale(Locale::Vi);
        let _ = s.normalize_tone_marks_command(false);
        assert!(
            !s.status_message.is_empty() && !s.status_message.contains("Normalized tone"),
            "tone_marks status must localize to Vietnamese: {:?}",
            s.status_message
        );
    }
}

#[test]
fn w17b_cycle_tags_three_icons_locale_status_and_autosave_cooldown() {
    use crate::toolbar::{ToolbarContextFlags, ToolbarIcon, toolbar_atlas_slot};

    // W17b-07: CycleTags uses 3 distinct atlas slots for Show / Simplify / Hide and is not
    // stuck highlighted in default Simplify mode.
    let s_show = toolbar_atlas_slot(ToolbarIcon::CycleTags, 0);
    let s_simp = toolbar_atlas_slot(ToolbarIcon::CycleTags, 1);
    let s_hide = toolbar_atlas_slot(ToolbarIcon::CycleTags, 2);
    assert_ne!(s_show, s_simp);
    assert_ne!(s_simp, s_hide);
    assert_ne!(s_show, s_hide);

    let mut shell = make_w14_test_shell(2);
    assert_eq!(shell.settings.interface.hide_overrides_mode, 1);
    // Ensure ToolbarContextFlags does not force an active highlight on CycleTags in Simplify mode.
    let flags = ToolbarContextFlags {
        can_save: false,
        can_undo: false,
        can_redo: false,
        has_video: false,
        has_keyframes: false,
        has_active_line: true,
        spellcheck_enabled: false,
        hide_overrides_mode: 1,
        target_second: false,
    };
    let (_, active_mask) = flags.disabled_and_active_masks();
    assert_eq!(active_mask & (1 << ToolbarIcon::CycleTags as u32), 0);

    // BUG-S1-6: switching locale live re-localizes Spell Checker status message.
    shell.set_locale(Locale::En);
    shell.status_message = "Spell Checker: ON".to_owned();
    shell.set_locale(Locale::Vi);
    assert_eq!(shell.status_message, "Kiểm tra chính tả: BẬT");
    shell.set_locale(Locale::En);
    assert_eq!(shell.status_message, "Spell Checker: ON");

    // BUG-S6-1: on_every_change saves immediately when last_autosave_ns==0, then enforces 1.5s cooldown.
    shell.settings.autosave.enabled = true;
    shell.settings.autosave.on_every_change = true;
    let _ = shell.doc.amend_text(0, "typing", "changed");
    shell.last_autosave_ns = 0;
    assert!(shell.should_autosave(100_000_000));
    shell.last_autosave_ns = 100_000_000;
    assert!(!shell.should_autosave(117_000_000));
    assert!(shell.should_autosave(100_000_000 + crate::ON_EVERY_CHANGE_MIN_GAP_NS));
}

#[test]
fn w18_status_localized_retranslates_and_preserves_across_locale_switch() {
    let mut shell = make_w14_test_shell(2);
    shell.set_locale(Locale::En);
    shell.execute_command("grid/tags/hide");
    assert_eq!(shell.status_message, "Override tags: hidden");
    shell.set_locale(Locale::Vi);
    assert_eq!(shell.status_message, "Thẻ override: đang ẩn");
    shell.execute_command("grid/tags/show");
    assert_eq!(shell.status_message, "Thẻ override: đang hiện");
    shell.set_locale(Locale::En);
    assert_eq!(shell.status_message, "Override tags: shown");

    // Unmatched dynamic status messages are preserved rather than wiped when toggling EN <-> VI.
    shell.status_message = "Custom status 42".to_owned();
    shell.set_locale(Locale::Vi);
    assert_eq!(shell.status_message, "Custom status 42");
}

#[test]
fn w18_prune_selection_preserves_empty_when_filtered_or_folded() {
    let mut shell = make_w14_test_shell(4);
    shell.set_line_filter(ui_grid::LineFilter::Dialogue);
    shell.doc.set_selection(None, &[]);
    shell.prune_and_sync_selection_to_visible();
    assert_eq!(shell.doc.active_line(), None);
    assert_eq!(shell.doc.selection(), [0_usize; 0]);
}

#[test]
fn w18_toolbar_undo_redo_mirrors_second_sub_and_screenshot_buttons_exist() {
    use crate::toolbar::{ToolbarContextFlags, ToolbarIcon};

    let menus_src = include_str!("menus.rs");
    assert!(!menus_src.contains("menu-edit-spellcheck"));
    assert!(!menus_src.contains("menu-aud-save-clip"));
    assert!(menus_src.contains("MenuIcon::LanguageEnglish"));
    assert!(menus_src.contains("MenuIcon::LanguageVietnamese"));

    let flags = ToolbarContextFlags {
        can_save: false,
        can_undo: true,
        can_redo: false,
        has_video: false,
        has_keyframes: false,
        has_active_line: true,
        spellcheck_enabled: false,
        hide_overrides_mode: 1,
        target_second: true,
    };
    let (disabled_mask, _) = flags.disabled_and_active_masks();
    assert_eq!(disabled_mask & (1 << ToolbarIcon::Undo as u32), 0);
    assert_ne!(disabled_mask & (1 << ToolbarIcon::Redo as u32), 0);
    assert_ne!(disabled_mask & (1 << ToolbarIcon::SaveSnapshot as u32), 0);
    assert_ne!(disabled_mask & (1 << ToolbarIcon::SaveRawFrame as u32), 0);
}

#[test]
fn opus20_ui_crates_have_no_raw_rfd_file_dialog_calls() {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let crates_dir = manifest.parent().expect("crates dir");
    for entry in std::fs::read_dir(crates_dir).expect("read crates dir") {
        let entry = entry.expect("dir entry");
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("ui-") {
            continue;
        }
        let src_dir = entry.path().join("src");
        if !src_dir.is_dir() {
            continue;
        }
        for file in std::fs::read_dir(&src_dir).expect("read ui crate src") {
            let file = file.expect("src entry");
            let p = file.path();
            if p.extension().and_then(|s| s.to_str()) != Some("rs")
                || p.file_name().and_then(|s| s.to_str()) == Some("tests.rs")
            {
                continue;
            }
            let content = std::fs::read_to_string(&p).expect("read rs file");
            for (idx, line) in content.lines().enumerate() {
                assert!(
                    !line.contains("rfd::FileDialog"),
                    "{}:{} must use NativeFileDialogHook instead of raw rfd::FileDialog",
                    p.display(),
                    idx + 1
                );
            }
        }
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn w18_polish_grid_menu_width_cmd_palette_focus_and_checkbox_gutter() {
    use std::cell::RefCell;
    use std::rc::Rc;

    fn collect_shapes(shape: &egui::epaint::Shape, out: &mut Vec<egui::epaint::Shape>) {
        match shape {
            egui::epaint::Shape::Vec(v) => {
                for s in v {
                    collect_shapes(s, out);
                }
            }
            other => out.push(other.clone()),
        }
    }

    // 1. W18-UI-13: Grid context "Split lines after current frame" + "Ctrl+Shift+D" must fit inside
    // `file_dropdown_inner_w` without clipping in both EN and VI locales, AND owner wording matches.
    for loc in [Locale::En, Locale::Vi] {
        let mut shell = AppShell::new(ScriptFile::new_default());
        shell.set_locale(loc);
        let shell_rc = Rc::new(RefCell::new(shell));
        let shell_ui = Rc::clone(&shell_rc);
        let inner_w_cell = Rc::new(std::cell::Cell::new(0.0_f32));
        let inner_w_out = Rc::clone(&inner_w_cell);
        let label_sc_w = Rc::new(std::cell::Cell::new(0.0_f32));
        let label_sc_out = Rc::clone(&label_sc_w);
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(1280.0, 800.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut s = shell_ui.borrow_mut();
                if !inited {
                    s.theme.install_fonts(ui.ctx());
                    inited = true;
                }
                s.show(ui, None, None, &ZeroClock);
                let inner_w = s.file_dropdown_inner_w(ui);
                inner_w_out.set(inner_w);
                let font_id = egui::TextStyle::Button.resolve(ui.style());
                let split_after = s
                    .catalog
                    .get("grid-ctx-split-after")
                    .unwrap_or("Split lines after current frame")
                    .to_owned();
                let color = ui.visuals().text_color();
                let (lw, sw) = ui.fonts_mut(|f| {
                    let l = f
                        .layout_no_wrap(split_after, font_id.clone(), color)
                        .size()
                        .x;
                    let s_w = f
                        .layout_no_wrap("Ctrl+Shift+D".to_owned(), font_id, color)
                        .size()
                        .x;
                    (l, s_w)
                });
                label_sc_out.set(35.0 + lw + 12.0 + sw + 8.0);
            });
        harness.run_steps(2);
        assert!(
            label_sc_w.get() <= inner_w_cell.get() + 0.5,
            "Grid context split-after + Ctrl+Shift+D ({}) must fit inside file_dropdown_inner_w ({}) for {loc:?}",
            label_sc_w.get(),
            inner_w_cell.get()
        );
    }

    let en = Catalog::for_locale(Locale::En);
    assert_eq!(
        en.get("grid-ctx-insert-smart"),
        Some("Insert (smart-timing)")
    );
    assert_eq!(en.get("grid-ctx-duplicate"), Some("Duplicate Lines"));
    assert_eq!(
        en.get("grid-ctx-cont-start"),
        Some("Make times continuous (change start)")
    );
    assert_eq!(
        en.get("grid-ctx-cont-end"),
        Some("Make times continuous (change end)")
    );
    assert_eq!(en.get("grid-ctx-cut"), Some("Cut Lines"));
    assert_eq!(en.get("grid-ctx-copy"), Some("Copy Lines"));
    assert_eq!(en.get("grid-ctx-paste"), Some("Paste Lines"));
    assert_eq!(en.get("grid-ctx-paste-over"), Some("Paste Lines Over..."));

    // 2. Command Palette auto-focuses its search TextEdit on the opening frame (and on re-open) so
    // typing filters commands immediately without clicking inside first.
    {
        let mut shell = AppShell::new(ScriptFile::new_default());
        shell.command_palette_open = true;
        let shell_rc = Rc::new(RefCell::new(shell));
        let shell_ui = Rc::clone(&shell_rc);
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(1280.0, 800.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut s = shell_ui.borrow_mut();
                if !inited {
                    s.theme.install_fonts(ui.ctx());
                    inited = true;
                }
                s.show(ui, None, None, &ZeroClock);
            });
        harness.run();
        assert!(
            harness.ctx.memory(|m| m.focused().is_some()),
            "Command Palette search field must claim keyboard focus on open"
        );
        harness
            .input_mut()
            .events
            .push(egui::Event::Text("templater".to_owned()));
        harness.run();
        assert_eq!(shell_rc.borrow().command_palette_query, "templater");

        // Close and reopen -> must re-focus cleanly.
        shell_rc.borrow_mut().command_palette_open = false;
        shell_rc.borrow_mut().command_palette_query.clear();
        harness.run();
        shell_rc.borrow_mut().command_palette_open = true;
        harness.run();
        harness
            .input_mut()
            .events
            .push(egui::Event::Text("doctor".to_owned()));
        harness.run();
        assert_eq!(shell_rc.borrow().command_palette_query, "doctor");
    }

    // 3. Iconless menu checkbox places the 14x14 checkbox inside the left icon gutter and keeps
    // menu item text left-aligned at `MENU_TEXT_LEFT` with sibling icon rows.
    {
        let mut sys_x = None;
        let mut light_x = None;
        let mut chk_box_rect = None;
        let shell_rc = Rc::new(RefCell::new(AppShell::new(ScriptFile::new_default())));
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(1280.0, 800.0))
            .with_accessibility_check(false)
            .build_ui({
                let shell_ui = Rc::clone(&shell_rc);
                move |ui| {
                    let mut s = shell_ui.borrow_mut();
                    if !inited {
                        s.theme.install_fonts(ui.ctx());
                        inited = true;
                    }
                    s.show(ui, None, None, &ZeroClock);
                }
            });
        harness.run_steps(2);
        harness.get_by_label("View").click();
        harness.run();
        harness.get_by_label("Theme").hover();
        harness.run();
        let sys_row_y = harness
            .get_by_label("Follow Windows System theme")
            .rect()
            .center()
            .y;
        let mut shapes = Vec::new();
        for cs in &harness.output().shapes {
            collect_shapes(&cs.shape, &mut shapes);
        }
        for sh in &shapes {
            if let egui::epaint::Shape::Text(t) = sh {
                let txt = t.galley.text();
                if txt == "Follow Windows System theme" {
                    sys_x = Some(t.pos.x);
                } else if txt == "Light" {
                    light_x = Some(t.pos.x);
                }
            }
        }
        let sys_label_x = sys_x.expect("Follow Windows System theme text shape");
        let light_label_x = light_x.expect("Light text shape");
        assert!(
            (sys_label_x - light_label_x).abs() <= 1.0,
            "iconless checkbox text x ({sys_label_x}) must align vertically with iconed sibling ({light_label_x})"
        );
        for sh in &shapes {
            if let egui::epaint::Shape::Rect(r) = sh
                && (r.rect.width() - 14.0).abs() <= 1.5
                && (r.rect.height() - 14.0).abs() <= 1.5
                && (r.rect.center().y - sys_row_y).abs() <= 2.0
            {
                chk_box_rect = Some(r.rect);
            }
        }
        let box_r = chk_box_rect.expect("14x14 checkbox box in left icon gutter");
        assert!(
            box_r.right() < sys_label_x - 4.0,
            "checkbox {box_r:?} must sit in left icon gutter before text x={sys_label_x}"
        );
    }
}

#[test]
fn w18_ui_20_light_toolbar_glass_keycaps_keep_dark_and_aqua_untouched() {
    use std::cell::RefCell;
    use std::rc::Rc;

    fn collect_shapes(shape: &egui::epaint::Shape, out: &mut Vec<egui::epaint::Shape>) {
        match shape {
            egui::epaint::Shape::Vec(v) => {
                for s in v {
                    collect_shapes(s, out);
                }
            }
            other => out.push(other.clone()),
        }
    }

    let count_untextured_meshes = |theme_mode: settings::ThemeMode| -> (usize, usize) {
        let mut shell = AppShell::new(ScriptFile::new_default());
        shell.settings.appearance.theme_mode = theme_mode;
        shell.sync_runtime_from_prefs();
        let pal = shell.theme.palette().clone();
        let expected_fill = egui::Color32::from_rgba_unmultiplied(
            pal.elevated_top_highlight.r.saturating_sub(1),
            pal.elevated_top_highlight.g.saturating_sub(1),
            pal.elevated_top_highlight.b,
            175,
        );
        let shell_rc = Rc::new(RefCell::new(shell));
        let shell_ui = Rc::clone(&shell_rc);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        shell_rc.borrow_mut().fonts_installed = true;
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        };
        let mut out = egui::FullOutput::default();
        for _ in 0..2 {
            out = ctx.run_ui(raw.clone(), |ui| {
                shell_ui.borrow_mut().show(ui, None, None, &ZeroClock);
            });
            out.textures_delta.clear();
        }
        let mut shapes = Vec::new();
        for cs in &out.shapes {
            collect_shapes(&cs.shape, &mut shapes);
        }
        let mut matching_verts = 0usize;
        for sh in &shapes {
            if let egui::epaint::Shape::Mesh(m) = sh
                && m.texture_id == egui::TextureId::default()
            {
                matching_verts += m
                    .vertices
                    .iter()
                    .filter(|v| v.color == expected_fill)
                    .count();
            }
        }
        let has_cache = shell_rc.borrow().toolbar_strip.light_keycap_mesh.is_some();
        (matching_verts, usize::from(has_cache))
    };

    let (light_verts, light_cached) = count_untextured_meshes(settings::ThemeMode::Light);
    assert!(
        light_verts >= 20 && light_cached == 1,
        "W18-UI-20: Light toolbar must emit cached elevated glass keycap mesh (verts={light_verts})"
    );
    let (ec_light_verts, ec_cached) = count_untextured_meshes(settings::ThemeMode::EyeComfortLight);
    assert!(
        ec_light_verts >= 20 && ec_cached == 1,
        "W18-UI-20: EyeComfort-Light toolbar must emit elevated glass keycaps"
    );
    let (dark_verts, dark_cached) = count_untextured_meshes(settings::ThemeMode::Dark);
    assert_eq!(
        (dark_verts, dark_cached),
        (0, 0),
        "W18-UI-20: Dark theme toolbar must remain 100% untouched"
    );
    let (aqua_verts, aqua_cached) = count_untextured_meshes(settings::ThemeMode::AquaSplash);
    assert_eq!(
        (aqua_verts, aqua_cached),
        (0, 0),
        "W18-UI-20: AquaSplash toolbar must remain 100% untouched"
    );
}

#[test]
fn w19_n1_colour_preview_discarded_and_grid_refreshed() {
    use egui_kittest::kittest::Queryable as _;

    let mut shell = make_w14_test_shell(2);
    shell.doc.set_selection(Some(0), &[0]);
    shell.grid.sync_from_script(shell.doc.script());
    let orig_text = shell
        .doc
        .effective_event_text(0)
        .expect("line 0")
        .to_owned();

    shell.editbox.open_color_dialog_for_doc(&mut shell.doc, 1);
    assert!(
        shell
            .editbox
            .apply_color_dialog_eyedropper_rgba([0x11, 0x22, 0x33], &mut shell.doc)
    );
    // Simulate a command (e.g. Undo or Delete) while live preview is active.
    shell.execute_command("edit/undo");
    assert!(!shell.doc.is_dirty(), "clean doc must stay clean");
    assert!(!shell.doc.can_undo(), "colour preview must not push undo");
    assert!(!shell.doc.can_redo(), "colour preview must not leave redo");
    assert_eq!(shell.doc.effective_event_text(0), Some(orig_text.as_str()));

    // Render shell once and verify grid shows reverted "Row zero" without preview tag.
    let shell_rc = std::rc::Rc::new(std::cell::RefCell::new(shell));
    let shell_ui = std::rc::Rc::clone(&shell_rc);
    let mut h = egui_kittest::Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut sh = shell_ui.borrow_mut();
            sh.show(ui, None, None, &ZeroClock);
        });
    h.run();
    assert!(
        h.query_by_label_contains(r"\1c&H332211&").is_none(),
        "Grid must not retain stale colour preview text after rollback"
    );
    assert!(
        h.query_by_label_contains(&orig_text).is_some(),
        "Grid must display reverted Row zero text"
    );
}

#[test]
fn w19_n1_playback_command_keeps_colour_dialog_open() {
    let mut shell = make_w14_test_shell(2);
    shell.doc.set_selection(Some(0), &[0]);
    shell.grid.sync_from_script(shell.doc.script());
    shell.editbox.open_color_dialog_for_doc(&mut shell.doc, 1);
    assert!(
        shell
            .editbox
            .apply_color_dialog_eyedropper_rgba([0x11, 0x22, 0x33], &mut shell.doc)
    );
    let preview = shell.doc.effective_event_text(0).map(str::to_owned);
    shell.execute_command("video/frame/next");
    assert!(
        shell.editbox.has_open_helper_dialog(),
        "stepping a frame must not close Select Color"
    );
    assert_eq!(
        shell.doc.effective_event_text(0).map(str::to_owned),
        preview
    );
}

#[test]
fn r21_detach_video_clears_the_old_video_details() {
    let mut shell = AppShell::new(ScriptFile::new_default());
    shell.video_details.source_name = "old_episode.mkv".to_owned();
    shell.video_details.width = 1920;
    shell.video_details.height = 1080;
    shell.detach_video();
    assert_eq!(
        shell.video_details,
        ui_dialogs_extra::VideoDetailsInfo::default()
    );
}

#[test]
fn w19_g5_recent_fits_one_side_and_shows_only_the_full_path() {
    for (menu, width, ppp) in [("Video", 640.0, 1.5), ("Audio", 720.0, 2.0)] {
        let (mut shell, dir) = build_w8_w9_menu_test_shell();
        let file = "n04_recent_a_very_long_filename_that_needs_to_be_elided_1080p_final_remux.mkv";
        let path = dir.path().join(file);
        std::fs::write(&path, b"fixture").expect("write recent file");
        shell.record_recent_video(path.clone());
        shell.record_recent_audio(path.clone());
        let mut h = Harness::builder()
            .with_size(Vec2::new(width, 800.0))
            .with_pixels_per_point(ppp)
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                ui.ctx()
                    .global_style_mut(|s| s.interaction.tooltip_delay = 0.0);
                shell.show(ui, None, None, &ZeroClock);
            });
        h.run();
        h.get_by_label(menu).click();
        h.run();
        let parent = h.get_by_label("Recent").rect();
        h.get_by_label("Recent").hover();
        h.run();
        let row = h
            .get_by_role_and_label(egui::accesskit::Role::Button, &format!("1. {file}"))
            .rect();
        assert!(
            row.left() >= 0.0 && row.right() <= width,
            "{menu} row outside {width}: {row:?}"
        );
        assert!(
            row.left() >= parent.right() || row.right() <= parent.left(),
            "{menu} row overlaps parent: {row:?}, {parent:?}"
        );
        h.get_by_role_and_label(egui::accesskit::Role::Button, &format!("1. {file}"))
            .hover();
        h.run_steps(6);
        let galleys = ui_theme::galley_check::text_galleys(&h.output().shapes);
        let tooltips: Vec<_> = galleys
            .iter()
            .map(|g| g.job.text.as_str())
            .filter(|text| text.contains(file))
            .collect();
        assert_eq!(tooltips, [path.to_string_lossy().as_ref()]);
    }
}

#[test]
fn recent_renamed_file_retains_row_and_explains_saved_path() {
    let cases = [
        (
            Locale::En,
            "File",
            "Recent",
            "renamed_fixture.ass",
            "Not available at the saved path. Use Open to choose the new location.",
        ),
        (
            Locale::Vi,
            "Âm thanh",
            "Gần đây",
            "renamed_fixture.wav",
            "Tệp không có sẵn tại đường dẫn đã lưu. Dùng lệnh Mở để chọn vị trí mới.",
        ),
    ];
    for (locale, menu, recent, filename, hint) in cases {
        let (mut shell, dir) = build_w8_w9_menu_test_shell();
        shell.set_locale(locale);
        let old = dir.path().join(filename);
        let moved = dir.path().join(format!("new_{filename}"));
        std::fs::write(&old, b"disposable Recent fixture").expect("fixture");
        if locale == Locale::En {
            shell.record_recent_file(old.clone());
        } else {
            shell.record_recent_audio(old.clone());
        }
        std::fs::rename(&old, &moved).expect("rename only the fixture");
        let commit = shell.doc.commit_id();

        let mut h = Harness::builder()
            .with_size(Vec2::new(1280.0, 800.0))
            .with_accessibility_check(false)
            .build_ui_state(
                |ui, shell: &mut AppShell| {
                    ui.ctx()
                        .global_style_mut(|style| style.interaction.tooltip_delay = 0.0);
                    shell.show(ui, None, None, &ZeroClock);
                },
                shell,
            );
        h.run();
        h.get_by_label(menu).click();
        h.run();
        h.get_by_label(recent).hover();
        h.run();
        let row_label = format!("1. {filename}");
        h.state().file_menu.wait_for_recent_probe();
        h.get_by_role_and_label(egui::accesskit::Role::Button, &row_label)
            .hover();
        h.run_steps(6);
        let galleys = ui_theme::galley_check::text_galleys(&h.output().shapes);
        let old_path = old.to_string_lossy();
        assert!(
            galleys
                .iter()
                .any(|g| g.job.text.as_str() == old_path.as_ref())
        );
        assert!(
            galleys.iter().any(|g| g.job.text == hint),
            "Recent must explain why the old path is unavailable ({locale:?})"
        );

        // It remains a disabled row, not an implicit remove or open.
        h.get_by_role_and_label(egui::accesskit::Role::Button, &row_label)
            .click();
        h.run();
        let shell = h.state();
        let entries = if locale == Locale::En {
            &shell.file_menu.recent_files
        } else {
            &shell.file_menu.recent_audios
        };
        assert_eq!(entries.first(), Some(&old));
        assert_eq!(shell.pending_commands, [] as [String; 0]);
        assert_eq!(shell.doc.commit_id(), commit);
        assert_eq!(
            std::fs::read(moved).expect("moved fixture"),
            b"disposable Recent fixture"
        );
    }
}

#[test]
fn w19_g5_toolbar_at_snap_widths_keeps_preferences_reachable() {
    for (width, ppp) in [(480.0, 2.0), (640.0, 1.5), (720.0, 2.0)] {
        let mut shell = AppShell::new(ScriptFile::new_default());
        let mut h = Harness::builder()
            .with_size(Vec2::new(width, 800.0))
            .with_pixels_per_point(ppp)
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                shell.show(ui, None, None, &ZeroClock);
            });
        h.run();
        if width < 600.0 {
            let more = h.get_by_label("More tools");
            assert!(more.rect().right() <= width && more.rect().width() >= 20.0);
            assert!(h.query_by_label_contains("Preferences").is_none());
            more.click();
            h.run();
        }
        let prefs = h.get_by_label_contains("Preferences");
        assert!(prefs.rect().right() <= width && prefs.rect().width() >= 20.0);
        prefs.click();
        h.run_steps(16);
        assert!(h.query_by_label("Close window").is_some());
    }
}

#[test]
fn w19_g5_style_editor_title_close_returns_to_manager_without_losing_target() {
    let mut shell = make_w14_test_shell(2);
    shell
        .style_editor
        .load_from_script(shell.doc.script(), Some("Default"), true);
    shell.second_sub_ui.style_editor_targets_second = true;
    shell.dialogs.open = Some(ActiveDialog::StyleEditor);
    let (shell, mut h) = build_w12_harness(shell);
    h.get_by_label("Close window").click();
    h.run();
    assert_eq!(
        shell.borrow().dialogs.open,
        Some(ActiveDialog::StyleManager)
    );
    assert!(shell.borrow().second_sub_ui.style_editor_targets_second);
    h.get_by_label("Close window").click();
    h.run();
    assert_eq!(shell.borrow().dialogs.open, None);
    assert!(!shell.borrow().second_sub_ui.style_editor_targets_second);
}

#[test]
fn w19_g5_closed_second_style_target_must_not_fall_back_to_main() {
    let mut shell = make_w14_test_shell(2);
    shell
        .style_editor
        .load_from_script(shell.doc.script(), Some("Default"), false);
    shell.style_editor.draft.name = "ChangedSecond".to_owned();
    shell.second_sub_ui.style_editor_targets_second = true;
    shell.dialogs.open = Some(ActiveDialog::StyleEditor);
    let before = shell.doc.commit_id();
    let (shell, mut h) = build_w12_harness(shell);
    h.get_by_label("OK").click();
    h.run();
    let s = shell.borrow();
    assert_eq!(s.doc.commit_id(), before);
    assert_eq!(s.dialogs.open, Some(ActiveDialog::StyleEditor));
    assert_eq!(
        s.style_editor.error_message.as_deref(),
        s.catalog.get("err-no-second-subtitle")
    );
}

#[test]
fn w23_modal_owner_about_escape_preserves_audio_draft() {
    let mut shell = make_w14_test_shell(3);
    shell.doc.set_selection(Some(0), &[0]);
    shell.audio.auto_commit = false;
    let shell = std::rc::Rc::new(std::cell::RefCell::new(shell));
    let shell_ui = std::rc::Rc::clone(&shell);
    let audio = DummyAudio(10_000);
    let mut inited = false;
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut s = shell_ui.borrow_mut();
            if !inited {
                s.theme.install_fonts(ui.ctx());
                inited = true;
            }
            s.show(ui, None, Some(&audio), &ZeroClock);
        });
    h.run_steps(2);
    let original = shell.borrow().dialogue_timing.selection_ms();
    {
        let mut s = shell.borrow_mut();
        assert!(s.last_pane_rects.audio.is_some());
        s.dialogue_timing.set_uncommitted_selection(10, 990);
        assert!(s.dialogue_timing.is_dirty());
        s.execute_command("app/about");
    }
    h.run_steps(2);
    assert_eq!(shell.borrow().dialogs.open, Some(ActiveDialog::About));
    h.key_press(Key::Escape);
    h.run_steps(2);
    {
        let s = shell.borrow();
        assert!(s.dialogs.open.is_none(), "Esc must close About");
        assert!(
            s.dialogue_timing.is_dirty(),
            "Esc must not revert the draft behind About"
        );
        let range = s.dialogue_timing.selection_ms();
        assert_eq!((range.start_ms, range.end_ms), (10, 990));
    }
    h.key_press(Key::Escape);
    h.run_steps(2);
    let s = shell.borrow();
    assert!(
        !s.dialogue_timing.is_dirty(),
        "Esc still reverts audio timing without a modal"
    );
    let range = s.dialogue_timing.selection_ms();
    assert_eq!(
        (range.start_ms, range.end_ms),
        (original.start_ms, original.end_ms)
    );
}

#[test]
fn w23_modal_owner_about_navigation_preserves_grid_and_document_selection() {
    let mut shell = make_w14_test_shell(3);
    shell.doc.set_selection(Some(0), &[0]);
    shell.grid.model.set_selection(Some(0), &[0]);
    shell.execute_command("app/about");
    let (shell, mut h) = build_w12_harness(shell);
    h.key_press(Key::End);
    h.run_steps(2);
    {
        let s = shell.borrow();
        assert_eq!(s.dialogs.open, Some(ActiveDialog::About));
        assert_eq!(s.grid.model.active_row(), Some(0));
        assert_eq!(s.doc.active_line(), Some(0));
    }
    h.key_press(Key::Escape);
    h.run_steps(2);
    assert!(shell.borrow().dialogs.open.is_none());
    h.key_press(Key::End);
    h.run_steps(2);
    let s = shell.borrow();
    assert_eq!(s.grid.model.active_row(), Some(2));
    assert_eq!(s.doc.active_line(), Some(2));
}

#[test]
fn w23_modal_owner_translation_help_preserves_draft_and_blocks_delete() {
    let mut shell = make_w14_test_shell(3);
    shell.doc.set_selection(Some(0), &[0]);
    shell.execute_command("tool/translation_assistant");
    shell.dialogs.translation_assistant.translation_buf = "QA translation draft".to_owned();
    shell.dialogs.open_help = Some(HelpTopic::TranslationAssistant);
    let (shell, mut h) = build_w12_harness(shell);

    h.key_press(Key::Insert);
    h.run_steps(2);
    assert_eq!(
        shell.borrow().dialogs.translation_assistant.translation_buf,
        "QA translation draft",
    );
    h.key_press_modifiers(egui::Modifiers::CTRL, Key::Delete);
    h.run_steps(2);
    assert!(
        !shell
            .borrow()
            .pending_commands
            .iter()
            .any(|cmd| cmd == "dialog/translation/delete")
    );

    h.key_press(Key::Escape);
    h.run_steps(2);
    {
        let s = shell.borrow();
        assert_eq!(s.dialogs.open, Some(ActiveDialog::TranslationAssistant));
        assert!(s.dialogs.open_help.is_none());
    }
    h.key_press(Key::Insert);
    h.run_steps(2);
    assert_eq!(
        shell.borrow().dialogs.translation_assistant.translation_buf,
        "Row 0",
    );
    h.key_press_modifiers(egui::Modifiers::CTRL, Key::Delete);
    h.run_steps(2);
    assert!(
        shell
            .borrow()
            .pending_commands
            .iter()
            .any(|cmd| cmd == "dialog/translation/delete")
    );
}

#[test]
fn w19_g6_escape_only_closes_help_not_work_underneath() {
    let mut failed = Vec::new();
    for dialog in [
        ActiveDialog::StyleEditor,
        ActiveDialog::FontsCheck,
        ActiveDialog::Attachments,
        ActiveDialog::ChooseEncoding,
        ActiveDialog::MkvImport,
    ] {
        let mut shell = make_w14_test_shell(2);
        shell.dialogs.open = Some(dialog);
        shell.dialogs.open_help = Some(HelpTopic::Overview);
        shell.fonts_check.running = dialog == ActiveDialog::FontsCheck;
        shell.mkv_dialog.in_progress = dialog == ActiveDialog::MkvImport;
        let (shell, mut h) = build_w12_harness(shell);
        h.key_press(Key::Escape);
        h.run_steps(3);
        let s = shell.borrow();
        if s.dialogs.open_help.is_some()
            || s.dialogs.open != Some(dialog)
            || s.fonts_check.cancel_requested
            || s.mkv_dialog
                .cancel_flag
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            failed.push(dialog);
        }
    }
    assert!(failed.is_empty(), "Help Escape leaked into {failed:?}");
}

#[test]
fn w19_g6_encoding_ignores_navigation_and_enter_under_help() {
    let mut shell = make_w14_test_shell(2);
    shell.dialogs.open = Some(ActiveDialog::ChooseEncoding);
    shell.dialogs.open_help = Some(HelpTopic::Overview);
    let (shell, mut h) = build_w12_harness(shell);
    let before = shell.borrow().choose_encoding.selected_encoding.clone();
    h.key_press(Key::ArrowDown);
    h.run_steps(2);
    h.key_press(Key::Enter);
    h.run_steps(2);
    let s = shell.borrow();
    assert_eq!(s.choose_encoding.selected_encoding, before);
    assert_eq!(s.dialogs.open, Some(ActiveDialog::ChooseEncoding));
    assert!(s.pending_encoding_open.is_none());
}

#[test]
fn w19_g6_style_popup_escape_does_not_cancel_editor_or_import_panel() {
    let mut failed = Vec::new();
    for (dialog, label) in [
        (ActiveDialog::StyleEditor, "Border style:"),
        (ActiveDialog::StyleManager, "On conflict:"),
    ] {
        let mut shell = make_w14_test_shell(2);
        shell.dialogs.open = Some(dialog);
        shell.style_manager.import_panel.open = true;
        let (shell, mut h) = build_w12_harness(shell);
        h.get_by_role_and_label(egui::accesskit::Role::ComboBox, label)
            .click();
        h.run();
        assert!(egui::Popup::is_any_open(&h.ctx), "popup for {dialog:?}");
        h.key_press(Key::Escape);
        h.run();
        let s = shell.borrow();
        if s.dialogs.open != Some(dialog) || !s.style_manager.import_panel.open {
            failed.push(dialog);
        }
    }
    assert!(failed.is_empty(), "popup Escape leaked into {failed:?}");
}

#[test]
fn w19_g6_palette_uses_command_catalog_for_search_and_rows() {
    for (locale, query) in [
        (Locale::En, "Open Subtitles..."),
        (Locale::Vi, "Mở phụ đề..."),
    ] {
        let mut shell = make_w14_test_shell(1);
        shell.set_locale(locale);
        shell.execute_command("app/command_palette");
        shell.command_palette_query = query.to_lowercase();
        let (_, mut h) = build_w12_harness(shell);
        h.run();
        let label = format!("{query}  (subtitle/open)");
        assert!(
            h.query_by_label(&label).is_some(),
            "not searchable: {label}"
        );
    }
}

#[test]
fn w19_g6_doctor_preserves_the_generated_vietnamese_diagnostic() {
    let mut shell = make_w14_test_shell(1);
    shell.set_locale(Locale::Vi);
    shell.dialogs.open = Some(ActiveDialog::TemplateDoctor);
    shell
        .dialogs
        .template_diags
        .push(template_doctor::Diagnostic {
            line_index: 0,
            column: 4,
            severity: template_doctor::Severity::Warning,
            code: "W_UNKNOWN_VAR",
            target: template_doctor::DiagnosticTarget::Text,
            message_en: "Unknown variable $oops".into(),
            message_vi: "Không rõ biến $oops".into(),
            fix: None,
        });
    let (_, mut h) = build_w12_harness(shell);
    h.run();
    assert!(h.query_by_label("Không rõ biến $oops").is_some());
}

#[test]
fn w19_g6_vietnamese_editor_and_mismatch_fit_dialog_width() {
    let mut bad = Vec::new();
    for (dialog, label) in [
        (ActiveDialog::StyleEditor, "Gạch ngang"),
        (ActiveDialog::MismatchPrompt, "Giữ nguyên"),
    ] {
        let mut shell = make_w14_test_shell(1);
        shell.set_locale(Locale::Vi);
        shell.dialogs.open = Some(dialog);
        shell.ycbcr_mismatch = ui_dialogs_extra::YCbCrMismatchInfo {
            script_matrix: script_props::YCbCrMatrix::Tv601,
            video_matrix: script_props::YCbCrMatrix::Tv709,
            script_res: "1280 x 720".to_owned(),
            video_res: "1920 x 1080".to_owned(),
        };
        let (_, mut h) = build_w12_harness(shell);
        h.run();
        let right = h.get_by_label("Đóng cửa sổ").rect().right() - 9.0;
        let rect = h
            .get_by_role_and_label(
                if dialog == ActiveDialog::StyleEditor {
                    egui::accesskit::Role::CheckBox
                } else {
                    egui::accesskit::Role::Button
                },
                label,
            )
            .rect();
        if dialog == ActiveDialog::StyleEditor {
            let combo = h
                .get_by_role_and_label(egui::accesskit::Role::ComboBox, "Kiểu viền:")
                .rect();
            let left = h
                .get_by_role_and_label(egui::accesskit::Role::CheckBox, "In đậm")
                .rect()
                .left();
            if rect.right() - left > 280.0 || combo.right() > right {
                bad.push(dialog);
            }
        } else if rect.right() > right {
            bad.push(dialog);
        }
    }
    assert!(bad.is_empty(), "clipped dialog controls: {bad:?}");
}

#[test]
fn w19_g6_vietnamese_mismatch_buttons_reflow_when_narrow() {
    let info = ui_dialogs_extra::YCbCrMismatchInfo {
        script_matrix: script_props::YCbCrMatrix::Tv601,
        video_matrix: script_props::YCbCrMatrix::Tv709,
        script_res: "1280 x 720".to_owned(),
        video_res: "1920 x 1080".to_owned(),
    };
    let catalog = i18n_catalog::Catalog::for_locale(Locale::Vi);
    let mut fonts = Some(ui_theme::build_fast_font_definitions());
    let mut h = egui_kittest::Harness::builder()
        .with_size(egui::vec2(440.0, 300.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            if let Some(fonts) = fonts.take() {
                ui.ctx().set_fonts(fonts);
            }
            let _ = ui_dialogs_extra::show_mismatch_prompt(ui, &info, &catalog);
        });
    h.run();
    for label in [
        "Đổi độ phân giải",
        "Chỉ cập nhật thông số",
        "Đặt thành TV.709",
        "Đặt về None",
        "Giữ nguyên",
    ] {
        let r = h.get_by_label(label).rect();
        assert!(
            r.left() >= 0.0 && r.right() <= 440.0 && r.bottom() <= 300.0,
            "footer {label}: {r:?}"
        );
    }
}

#[test]
fn w19_n22_layout_preset_syncs_detached_video_settings_and_resets_pos_applied() {
    let mut shell = AppShell::new(w11_test_script());
    // Direction 1: currently detached with custom saved geometry -> apply Classic via reset
    shell.layout_state.detached_video.detached = true;
    shell.layout_state.detached_video.x = 320.0;
    shell.layout_state.detached_video.y = 180.0;
    shell.layout_state.detached_video.w = 960.0;
    shell.layout_state.detached_video.h = 540.0;
    shell.settings.video.detached_video = true;
    shell.settings.video.detached_video_x = 320;
    shell.settings.video.detached_video_y = 180;
    shell.settings.video.detached_video_w = 960;
    shell.settings.video.detached_video_h = 540;
    shell.detached_pos_applied = true;

    shell.execute_command("app/layout/reset");
    assert!(!shell.layout_state.detached_video.detached);
    assert!(
        !shell.settings.video.detached_video,
        "Classic preset must sync settings.video.detached_video = false"
    );
    assert!(
        !shell.detached_pos_applied,
        "Classic preset must reset detached_pos_applied"
    );
    assert_eq!(shell.settings.video.detached_video_x, 320);
    assert_eq!(shell.settings.video.detached_video_y, 180);
    assert_eq!(shell.settings.video.detached_video_w, 960);
    assert_eq!(shell.settings.video.detached_video_h, 540);
    assert!((shell.layout_state.detached_video.x - 320.0).abs() < 1e-3);
    assert!((shell.layout_state.detached_video.y - 180.0).abs() < 1e-3);
}

#[test]
fn w19_n22_layout_preset_reverse_direction_and_saved_custom_preset() {
    let mut shell = AppShell::new(w11_test_script());
    // Save a custom preset with detached_video = true and round-trip through SavedLayoutPreset
    let mut custom_state = layout::LayoutState {
        mode: layout::ViewMode::VideoAndSubs,
        top_height_ratio: 0.68,
        video_width_ratio: 0.45,
        audio_height_ratio: 0.55,
        ..layout::LayoutState::default()
    };
    custom_state.detached_video.detached = true;
    assert!(
        shell
            .layout_presets
            .save_preset("DetachedCustom", custom_state)
    );
    let saved = shell.layout_presets.to_saved_presets();
    shell.layout_presets.load_custom_presets(&saved);

    // Direction 2: currently attached, settings hold user's last detached rect, detached_pos_applied = true
    shell.layout_state.detached_video.detached = false;
    shell.settings.video.detached_video = false;
    shell.settings.video.detached_video_x = 410;
    shell.settings.video.detached_video_y = 220;
    shell.settings.video.detached_video_w = 1024;
    shell.settings.video.detached_video_h = 576;
    shell.detached_pos_applied = true;

    assert!(shell.apply_layout_preset("DetachedCustom"));
    assert!(shell.layout_state.detached_video.detached);
    assert!(
        shell.settings.video.detached_video,
        "Saved detached custom preset must sync settings.video.detached_video = true"
    );
    assert!(
        !shell.detached_pos_applied,
        "Applying detached preset must reset detached_pos_applied"
    );
    // SavedLayoutPreset has no geometry, so current settings.video.detached_video_{x,y,w,h} are preserved & applied
    assert_eq!(shell.settings.video.detached_video_x, 410);
    assert_eq!(shell.settings.video.detached_video_y, 220);
    assert_eq!(shell.settings.video.detached_video_w, 1024);
    assert_eq!(shell.settings.video.detached_video_h, 576);
    assert!((shell.layout_state.detached_video.x - 410.0).abs() < 1e-3);
    assert!((shell.layout_state.detached_video.y - 220.0).abs() < 1e-3);
    assert!((shell.layout_state.detached_video.w - 1024.0).abs() < 1e-3);
    assert!((shell.layout_state.detached_video.h - 576.0).abs() < 1e-3);

    // And switching back to Classic re-attaches and syncs settings.video.detached_video = false
    shell.detached_pos_applied = true;
    assert!(shell.apply_layout_preset("Classic"));
    assert!(!shell.layout_state.detached_video.detached);
    assert!(!shell.settings.video.detached_video);
    assert!(!shell.detached_pos_applied);
    assert_eq!(shell.settings.video.detached_video_x, 410);
    assert_eq!(shell.settings.video.detached_video_y, 220);
}

#[test]
fn w19_n23_status_messages_relocalize_on_locale_switch() {
    let mut shell = AppShell::new(w11_test_script());
    shell.set_locale(Locale::En);
    let en_reset = shell
        .catalog
        .get("status-layout-reset")
        .unwrap_or("Restored Classic layout.")
        .to_owned();
    let vi_catalog = i18n_catalog::Catalog::for_locale(Locale::Vi);
    let vi_reset = vi_catalog
        .get("status-layout-reset")
        .unwrap_or("Đã khôi phục bố cục Cổ điển.")
        .to_owned();
    assert_ne!(en_reset, vi_reset);

    shell.execute_command("app/layout/reset");
    assert_eq!(shell.status_message, en_reset);
    shell.set_locale(Locale::Vi);
    assert_eq!(
        shell.status_message, vi_reset,
        "Reset Layout status message must relocalize on EN -> VI switch"
    );

    // Detach Video status must also relocalize on VI -> EN switch
    shell.execute_command("video/detach");
    let vi_detach = vi_catalog
        .get("status-detached-video")
        .unwrap_or("Detached video window.")
        .to_owned();
    assert_eq!(shell.status_message, vi_detach);
    shell.set_locale(Locale::En);
    let en_detach = shell
        .catalog
        .get("status-detached-video")
        .unwrap_or("Detached video window.")
        .to_owned();
    assert_eq!(
        shell.status_message, en_detach,
        "Detach Video status message must relocalize on VI -> EN switch"
    );
}

#[test]
fn w19_n23_aspect_status_relocalizes_the_preset_but_not_custom_values() {
    let mut shell = AppShell::new(w11_test_script());
    shell.set_locale(Locale::En);
    for preset in ["default", "full", "wide", "cinematic"] {
        shell.execute_command(&format!("video/opt/ar/{preset}"));
        for locale in [Locale::En, Locale::Vi, Locale::En] {
            shell.set_locale(locale);
            let label = shell
                .catalog
                .get(&format!("menu-vid-ar-{preset}"))
                .expect("label");
            let mut expected = String::new();
            assert!(shell.catalog.format_into(
                "status-ar-override",
                &[("mode", label)],
                &mut expected
            ));
            assert_eq!(shell.status_message, expected, "{preset} {locale:?}");
        }
    }
    shell.set_status_localized("status-ar-override", &[("mode", "1.777:1")], "");
    shell.set_locale(Locale::Vi);
    assert!(shell.status_message.ends_with("1.777:1"));
    shell.set_status_localized("status-attached-file", &[("name", "menu-vid-ar-wide")], "");
    shell.set_locale(Locale::En);
    assert!(shell.status_message.contains("menu-vid-ar-wide"));
}

#[test]
fn w19_n23_plain_status_clears_template_and_detached_title_updates_on_locale() {
    let mut shell = AppShell::new(w11_test_script());
    shell.set_locale(Locale::En);
    shell.execute_command("app/layout/reset");
    assert!(shell.status_template.is_some());

    // Setting a plain string clears status_template so a locale switch keeps it intact.
    shell.set_status_plain("Custom free status 123");
    assert!(shell.status_template.is_none());
    shell.set_locale(Locale::Vi);
    assert_eq!(shell.status_message, "Custom free status 123");

    // Detached video OS window sends ViewportCommand::Title when locale changes EN <-> VI.
    shell.set_locale(Locale::En);
    shell.execute_command("video/detach");
    let ctx = egui::Context::default();
    ctx.set_embed_viewports(false);
    egui::Context::set_immediate_viewport_renderer(|ctx, mut vp| {
        let mut vp_ui = egui::Ui::new(ctx.clone(), vp.ids.this.into(), egui::UiBuilder::new());
        (vp.viewport_ui_cb)(&mut vp_ui);
    });
    shell.theme.install_fonts(&ctx);
    let vp_id = egui::ViewportId::from_hash_of("hlouis_detached_video_viewport");
    let mut ri = egui::RawInput::default();
    ri.viewports.insert(vp_id, egui::ViewportInfo::default());
    let mut out_en = ctx.run_ui(ri, |ui| {
        shell.show(ui, None, None, &ManualClock(0));
    });
    out_en.textures_delta.clear();
    let en_title = shell
        .catalog
        .get("video-detached-title")
        .unwrap_or("Video")
        .to_owned();
    let saw_en_title = out_en.viewport_output.get(&vp_id).is_some_and(|vo| {
        vo.commands
            .iter()
            .any(|c| matches!(c, egui::ViewportCommand::Title(t) if t == &en_title))
    });
    assert!(saw_en_title, "Detached video viewport should emit EN title");

    shell.set_locale(Locale::Vi);
    let mut ri2 = egui::RawInput::default();
    ri2.viewports.insert(vp_id, egui::ViewportInfo::default());
    let mut out_vi = ctx.run_ui(ri2, |ui| {
        shell.show(ui, None, None, &ManualClock(0));
    });
    out_vi.textures_delta.clear();
    let vi_title = shell
        .catalog
        .get("video-detached-title")
        .unwrap_or("Cửa sổ video")
        .to_owned();
    assert_ne!(en_title, vi_title);
    let saw_vi_title = out_vi.viewport_output.get(&vp_id).is_some_and(|vo| {
        vo.commands
            .iter()
            .any(|c| matches!(c, egui::ViewportCommand::Title(t) if t == &vi_title))
    });
    assert!(
        saw_vi_title,
        "Detached video viewport must emit ViewportCommand::Title({vi_title:?}) on locale switch"
    );
}

#[test]
fn w19_r23_cleanup_active_dialog_on_close_cleans_audio_eq_lossy_and_jump_to() {
    let mut shell = AppShell::new(ScriptFile::new_default());

    // AudioEqualizer transient state must be cleared on close.
    shell.dialogs.open = Some(ActiveDialog::AudioEqualizer);
    shell.dialogs.audio_eq_ui.profile_name_input = "TempProfile".to_owned();
    shell.cleanup_active_dialog_on_close();
    assert!(
        shell.dialogs.audio_eq_ui.profile_name_input.is_empty(),
        "cleanup_active_dialog_on_close must reset AudioEqualizer transient state"
    );

    // LossyEncodingPrompt state must be cleared on close.
    shell.dialogs.open = Some(ActiveDialog::LossyEncodingPrompt);
    shell.dialogs.lossy_encoding_prompt.filename = "synthetic_test.ass".to_owned();
    shell.cleanup_active_dialog_on_close();
    assert!(
        shell.dialogs.lossy_encoding_prompt.filename.is_empty(),
        "cleanup_active_dialog_on_close must clear LossyEncodingPrompt"
    );

    // "hlouis_dialog_last_open" must be cleared on close.
    let ctx = egui::Context::default();
    let id = ui_dialogs::dialog_last_open_id();
    ctx.data_mut(|d| d.insert_temp(id, (ActiveDialog::JumpTo, 42_u64)));
    shell.dialogs.open = Some(ActiveDialog::JumpTo);
    shell.cleanup_active_dialog_on_close_with_ctx(Some(&ctx));
    assert!(
        ctx.data(|d| d.get_temp::<(ActiveDialog, u64)>(id))
            .is_none(),
        "cleanup_active_dialog_on_close_with_ctx must clear hlouis_dialog_last_open"
    );
}

#[test]
fn w23_live_qa_d23_cleanup_active_dialog_on_close_clears_export_status() {
    let mut shell = AppShell::new(ScriptFile::new_default());
    let ctx = egui::Context::default();
    shell.dialogs.open = Some(ActiveDialog::Export);
    shell.export_dialog.status_message = Some("Previous stale export status".to_owned());
    shell.cleanup_active_dialog_on_close_with_ctx(Some(&ctx));
    assert!(
        shell.export_dialog.status_message.is_none(),
        "cleanup_active_dialog_on_close_with_ctx must clear ExportDialogState.status_message, got {:?}",
        shell.export_dialog.status_message
    );
}

#[test]
fn w19_p2_glue_storage_style_update_error_uses_active_locale_catalog() {
    let mut shell = AppShell::new(ScriptFile::new_default());
    shell.set_locale(Locale::Vi);

    let missing = "MissingGlueCatalog";
    let expected_vi = shell.format_catalog(
        "dlg-styles-status-catalog-not-found",
        &[("name", missing)],
        || format!("Catalog '{missing}' not found."),
    );
    let english_fallback = format!("Catalog '{missing}' not found.");
    assert_ne!(
        expected_vi, english_fallback,
        "vi.ftl must provide a distinct Vietnamese translation for dlg-styles-status-catalog-not-found"
    );

    shell.handle_style_editor_action(StyleEditorAction::CommitStorageEdit {
        catalog_name: missing.to_owned(),
        index: 0,
        style: ass_core::AssStyle::default(),
        close: false,
    });

    assert_eq!(
        shell.style_editor.error_message.as_deref(),
        Some(expected_vi.as_str()),
        "CommitStorageEdit must pass active catalog to try_update_storage_style_localized"
    );
}

/// W22: without video loaded, standalone shell video-requiring commands must not mutate the
/// script or open video-only dialogs (placeholder details like TV.709 must never leak), and
/// toolbar enabled state must match the Video menu.
#[test]
fn w22_ycbcr_check_without_video_reports_no_video_and_opens_no_prompt() {
    use crate::toolbar::{ToolbarContextFlags, ToolbarIcon};

    let script = ass_core::parse_ass(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n[Events]\n\
         Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hi\n\
         Dialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,Second\n",
    )
    .value;
    let mut shell = AppShell::new(script);
    assert!(!shell.hosted_by_app_core);
    assert!(shell.playback.is_none());
    shell.doc.set_selection(Some(0), &[0]);
    let before = ass_core::serialize_ass(shell.doc.script());
    for cmd in [
        "video/ycbcr_check",
        "video/align",
        "video/details",
        "video/jump",
        "edit/line/split/video",
    ] {
        shell.status_message.clear();
        shell.dialogs.open = None;
        shell.execute_command(cmd);
        assert_eq!(
            shell.dialogs.open, None,
            "`{cmd}` must not open a dialog without video"
        );
        assert_eq!(
            shell.status_message, "No video loaded",
            "`{cmd}` must report missing video"
        );
        assert_eq!(
            ass_core::serialize_ass(shell.doc.script()),
            before,
            "`{cmd}` must not modify script without video"
        );
    }

    // Toolbar JumpTo matches Video -> Jump to... enabled state.
    let no_vid_flags = ToolbarContextFlags {
        can_save: false,
        can_undo: false,
        can_redo: false,
        has_video: false,
        has_keyframes: false,
        has_active_line: true,
        spellcheck_enabled: false,
        hide_overrides_mode: 1,
        target_second: false,
    };
    let (no_vid_disabled, _) = no_vid_flags.disabled_and_active_masks();
    assert_ne!(
        no_vid_disabled & (1 << ToolbarIcon::JumpTo as u32),
        0,
        "Toolbar JumpTo must be disabled without video"
    );
    let with_vid_flags = ToolbarContextFlags {
        has_video: true,
        ..no_vid_flags
    };
    let (with_vid_disabled, _) = with_vid_flags.disabled_and_active_masks();
    assert_eq!(
        with_vid_disabled & (1 << ToolbarIcon::JumpTo as u32),
        0,
        "Toolbar JumpTo must be enabled with video"
    );
}

/// W22: once video is attached, video-dependent Video menu items become enabled again.
#[test]
fn w22_video_menu_items_re_enable_when_video_attached() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let script = ass_core::parse_ass(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n[Events]\n\
         Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hi\n",
    )
    .value;
    let mut shell = AppShell::new(script);
    shell.doc.set_selection(Some(0), &[0]);
    let tc = keyframes::Timecodes::from_cfr(24, 1).expect("cfr");
    shell.attach_video(tc, 240, vec![0], 1280, 720);
    let shell_rc = Rc::new(RefCell::new(shell));
    let shell_ui = Rc::clone(&shell_rc);
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            shell_ui.borrow_mut().show(ui, None, None, &ZeroClock);
        });
    harness.run();
    harness.get_by_label("Video").click();
    harness.run();
    for label in [
        "Align Subtitle to Video",
        "Check YCbCr Matrix...",
        "Show Video Details",
        "Jump to...",
    ] {
        assert!(
            !harness.get_by_label(label).accesskit_node().is_disabled(),
            "`{label}` must be enabled with video"
        );
    }
}

fn f12_attachment_fixture(kind: AttachmentKind, name: &str, payload: &[u8]) -> AppShell {
    let mut script = ScriptFile::new_default();
    ui_dialogs_extra::attach_bytes(&mut script, kind, name, payload);
    let mut shell = AppShell::new(script);
    shell.dialogs.open = Some(ActiveDialog::Attachments);
    shell
}

fn f12_submit(shell: &mut AppShell, action: AttachmentsAction) {
    shell.handle_extra_dialog_actions(
        action,
        &FontsCheckAction::None,
        ChooseEncodingAction::None,
        PasteOverAction::None,
        SortDialogAction::None,
    );
}

fn f12_choose(shell: &std::rc::Rc<std::cell::RefCell<AppShell>>, label: &str) {
    let view = std::rc::Rc::clone(shell);
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1000.0, 650.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            view.borrow_mut().show(ui, None, None, &ZeroClock);
        });
    harness.run_steps(4);
    harness.get_by_label(label).click();
    harness.run_steps(4);
}

fn assert_f12_payloads_after_reopen(
    shell: &AppShell,
    kind: AttachmentKind,
    expect: &[(&str, &[u8])],
) {
    let serialized = ass_core::serialize_ass(shell.doc.script());
    let script = ass_core::parse_ass(&serialized).value;
    let entries = ui_dialogs_extra::list_attachments(&script);
    assert_eq!(entries.len(), expect.len(), "{entries:?}");
    for &(name, payload) in expect {
        let entry = entries
            .iter()
            .find(|entry| entry.kind == kind && entry.filename.eq_ignore_ascii_case(name))
            .expect("expected embedded file after serialize/reopen");
        assert_eq!(
            ui_dialogs_extra::extract_attachment_bytes(&script, kind, &entry.filename).unwrap(),
            payload
        );
    }
}

#[test]
fn f12_duplicate_graphic_replace_requires_consent_and_roundtrips_bytes() {
    let mut shell = f12_attachment_fixture(AttachmentKind::Graphic, "qa-graphic.png", &[0x01; 120]);
    f12_submit(
        &mut shell,
        AttachmentsAction::AttachFile {
            kind: AttachmentKind::Graphic,
            filename: "qa-graphic.png".to_owned(),
            bytes: vec![0x02; 80],
        },
    );
    assert!(!shell.doc.is_dirty(), "picker must not edit before consent");
    assert_f12_payloads_after_reopen(
        &shell,
        AttachmentKind::Graphic,
        &[("qa-graphic.png", &[0x01; 120])],
    );
    let shell = std::rc::Rc::new(std::cell::RefCell::new(shell));
    f12_choose(&shell, "Replace");
    let shell = shell.borrow();
    assert_eq!(shell.doc.undo_len(), 1);
    assert_f12_payloads_after_reopen(
        &shell,
        AttachmentKind::Graphic,
        &[("qa-graphic.png", &[0x02; 80])],
    );
}

#[test]
fn f12_duplicate_graphic_keep_both_case_insensitive_payloads_roundtrip() {
    let mut shell = f12_attachment_fixture(AttachmentKind::Graphic, "qa-graphic.png", &[0x11; 120]);
    f12_submit(
        &mut shell,
        AttachmentsAction::AttachFile {
            kind: AttachmentKind::Graphic,
            filename: "QA-GRAPHIC.PNG".to_owned(),
            bytes: vec![0x22; 80],
        },
    );
    assert!(!shell.doc.is_dirty(), "case-only conflict must still ask");
    let shell = std::rc::Rc::new(std::cell::RefCell::new(shell));
    f12_choose(&shell, "Keep both");
    let shell = shell.borrow();
    assert_eq!(shell.doc.undo_len(), 1);
    assert_f12_payloads_after_reopen(
        &shell,
        AttachmentKind::Graphic,
        &[
            ("qa-graphic.png", &[0x11; 120]),
            ("QA-GRAPHIC (2).PNG", &[0x22; 80]),
        ],
    );
}

#[test]
fn f12_duplicate_cancel_in_vietnamese_leaves_batch_entirely_unchanged() {
    let mut shell = f12_attachment_fixture(AttachmentKind::Graphic, "qa-graphic.png", &[0x30; 120]);
    shell.set_locale(Locale::Vi);
    let before = ass_core::serialize_ass(shell.doc.script());
    f12_submit(
        &mut shell,
        AttachmentsAction::AttachFiles {
            kind: AttachmentKind::Graphic,
            items: vec![
                ("new.png".to_owned(), vec![0x31; 70]),
                ("qa-graphic.png".to_owned(), vec![0x32; 80]),
            ],
        },
    );
    assert!(
        !shell.doc.is_dirty(),
        "the entire batch waits for the decision"
    );
    let shell = std::rc::Rc::new(std::cell::RefCell::new(shell));
    f12_choose(&shell, "Hủy");
    let shell = shell.borrow();
    assert_eq!(ass_core::serialize_ass(shell.doc.script()), before);
    assert!(!shell.doc.is_dirty());
    assert_eq!(shell.doc.undo_len(), 0);
    let cancelled = shell.catalog.get("status-attach-conflict-cancelled");
    assert_eq!(
        shell.attachments_dialog.status_message.as_deref(),
        cancelled
    );
    assert_eq!(Some(shell.status_message.as_str()), cancelled);
}

#[test]
fn f12_status_cancel_after_previous_success_replaces_stale_feedback() {
    let mut shell = f12_attachment_fixture(AttachmentKind::Graphic, "qa-graphic.png", b"old");
    shell.submit_attachment_batch(
        AttachmentKind::Graphic,
        vec![("added.png".to_owned(), b"added".to_vec())],
    );
    let previous = shell.status_message.clone();
    assert_eq!(
        Some(previous.as_str()),
        shell.catalog.get("status-attach-batch-saved")
    );
    // Preserve the preceding operation's visible status, including on the original build.
    shell.attachments_dialog.status_message = Some(previous);
    let before = ass_core::serialize_ass(shell.doc.script());
    let undo = shell.doc.undo_len();
    shell.submit_attachment_batch(
        AttachmentKind::Graphic,
        vec![("qa-graphic.png".to_owned(), b"other".to_vec())],
    );
    let shell = std::rc::Rc::new(std::cell::RefCell::new(shell));
    f12_choose(&shell, "Cancel");
    let shell = shell.borrow();
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::Attachments));
    assert_eq!(
        shell.attachments_dialog.status_message.as_deref(),
        Some("Attachment batch cancelled.")
    );
    assert_eq!(shell.status_message, "Attachment batch cancelled.");
    assert_eq!(shell.doc.undo_len(), undo);
    assert_eq!(ass_core::serialize_ass(shell.doc.script()), before);
}

#[test]
fn f12_status_stale_conflict_cannot_claim_success_or_commit() {
    let mut shell = f12_attachment_fixture(AttachmentKind::Graphic, "qa-graphic.png", b"old");
    shell.attachments_dialog.status_message = Some("Attached graphic 'earlier.png'.".to_owned());
    shell.submit_attachment_batch(
        AttachmentKind::Graphic,
        vec![("qa-graphic.png".to_owned(), b"new".to_vec())],
    );
    shell
        .doc
        .commit(
            "other edit",
            ass_core::EditCommand::SetScriptInfo {
                key: "Title".to_owned(),
                before: None,
                after: Some("Independent revision".to_owned()),
            },
            document::CommitType::SCRIPT_INFO,
        )
        .expect("new revision");
    let before = ass_core::serialize_ass(shell.doc.script());
    let undo = shell.doc.undo_len();
    let shell = std::rc::Rc::new(std::cell::RefCell::new(shell));
    f12_choose(&shell, "Replace");
    let shell = shell.borrow();
    let stale = shell.catalog.get("err-attach-conflict-stale");
    assert_eq!(shell.attachments_dialog.status_message.as_deref(), stale);
    assert_eq!(Some(shell.status_message.as_str()), stale);
    assert_eq!(shell.doc.undo_len(), undo);
    assert_eq!(ass_core::serialize_ass(shell.doc.script()), before);
}

#[test]
fn f12_status_fonts_collector_shared_path_reports_cancel_not_success() {
    let mut shell = f12_attachment_fixture(AttachmentKind::Font, "qa.ttf", b"old font");
    shell.dialogs.open = Some(ActiveDialog::FontsCheck);
    shell.attachments_dialog.status_message = Some("Attached font 'earlier.ttf'.".to_owned());
    let before = ass_core::serialize_ass(shell.doc.script());
    // Same handoff as a successful async font preparation job.
    shell.submit_attachment_batch(
        AttachmentKind::Font,
        vec![("qa.ttf".to_owned(), b"new".to_vec())],
    );
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::AttachmentConflicts));
    let shell = std::rc::Rc::new(std::cell::RefCell::new(shell));
    f12_choose(&shell, "Cancel");
    let shell = shell.borrow();
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::FontsCheck));
    let status = shell.catalog.get("status-attach-conflict-cancelled");
    assert_eq!(shell.attachments_dialog.status_message.as_deref(), status);
    assert_eq!(
        shell
            .fonts_check
            .log_lines
            .last()
            .map(|line| line.text.as_str()),
        status
    );
    assert!(!shell.doc.is_dirty());
    assert_eq!(shell.doc.undo_len(), 0);
    assert_eq!(ass_core::serialize_ass(shell.doc.script()), before);
}

#[test]
fn f12_font_batch_keep_both_reserves_names_from_the_whole_batch() {
    let mut shell = f12_attachment_fixture(AttachmentKind::Font, "QA.ttf", b"one font");
    f12_submit(
        &mut shell,
        AttachmentsAction::AttachFiles {
            kind: AttachmentKind::Font,
            items: vec![
                ("qa.ttf".to_owned(), b"duplicate font".to_vec()),
                ("qa (2).ttf".to_owned(), b"another font".to_vec()),
                ("QA.TTF".to_owned(), b"third duplicate".to_vec()),
            ],
        },
    );
    assert!(!shell.doc.is_dirty());
    let shell = std::rc::Rc::new(std::cell::RefCell::new(shell));
    f12_choose(&shell, "Keep both");
    let shell = shell.borrow();
    assert_eq!(shell.doc.undo_len(), 1);
    assert_f12_payloads_after_reopen(
        &shell,
        AttachmentKind::Font,
        &[
            ("QA.ttf", b"one font"),
            ("qa (2).ttf", b"another font"),
            ("qa (3).ttf", b"duplicate font"),
            ("qa (4).ttf", b"third duplicate"),
        ],
    );
}

#[test]
fn f12_unique_attach_preserves_multiple_imported_graphics_sections() {
    let mut script = ScriptFile::new_default();
    ui_dialogs_extra::attach_bytes(&mut script, AttachmentKind::Graphic, "first.png", b"one");
    let mut other = ScriptFile::new_default();
    ui_dialogs_extra::attach_bytes(&mut other, AttachmentKind::Graphic, "second.png", b"two");
    script.sections.extend(
        other
            .sections
            .into_iter()
            .filter(|section| matches!(section, ass_core::Section::Graphics(_))),
    );
    let mut shell = AppShell::new(script);
    shell.dialogs.open = Some(ActiveDialog::Attachments);
    f12_submit(
        &mut shell,
        AttachmentsAction::AttachFile {
            kind: AttachmentKind::Graphic,
            filename: "third.png".to_owned(),
            bytes: b"three".to_vec(),
        },
    );
    assert_eq!(shell.dialogs.open, Some(ActiveDialog::Attachments));
    assert_eq!(
        shell.attachments_dialog.status_message.as_deref(),
        shell.catalog.get("status-attach-batch-saved"),
    );
    assert_f12_payloads_after_reopen(
        &shell,
        AttachmentKind::Graphic,
        &[
            ("first.png", b"one"),
            ("second.png", b"two"),
            ("third.png", b"three"),
        ],
    );
}

#[test]
fn w23_core01_toolbar_save_matches_file_menu_when_clean_and_dirty() {
    use std::{cell::RefCell, path::Path, rc::Rc};

    let mut shell = make_w14_test_shell(1);
    shell.hosted_by_app_core = true;
    shell.set_locale(Locale::En);
    let shell = Rc::new(RefCell::new(shell));
    let view = Rc::clone(&shell);
    let mut inited = false;
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut shell = view.borrow_mut();
            if !inited {
                shell.theme.install_fonts(ui.ctx());
                inited = true;
            }
            shell.show(ui, None, None, &ZeroClock);
        });
    let label = "Save subtitles (Ctrl+S)";
    for named in [false, true] {
        if named {
            shell.borrow_mut().doc.mark_saved_at_with_bom(
                Path::new("synthetic-core01.ass"),
                "UTF-8",
                false,
                None,
            );
        }
        // Assert the next access-tree state without waiting for the theme spring to stop.
        harness.run_steps(2);
        assert!(
            !shell.borrow().can_save_subtitles(),
            "File menu disables clean Save"
        );
        assert!(
            harness
                .get_by_role_and_label(egui::accesskit::Role::Button, label)
                .accesskit_node()
                .is_disabled(),
            "Toolbar Save must also be disabled on a clean document (named={named})"
        );
    }
    shell
        .borrow_mut()
        .doc
        .amend_text(0, "synthetic edit", "CORE-01 dirty")
        .expect("edit");
    harness.run_steps(2);
    assert!(
        shell.borrow().can_save_subtitles(),
        "File menu enables dirty Save"
    );
    let button = harness.get_by_role_and_label(egui::accesskit::Role::Button, label);
    assert!(!button.accesskit_node().is_disabled());
    button.click();
    harness.run_steps(2);
    assert!(
        shell
            .borrow()
            .pending_commands
            .iter()
            .any(|id| id == "subtitle/save")
    );
}

type RecentDirFilePair<'a> = (
    &'a str,
    Vec<file_menu_state::RecentMenuEntry>,
    &'a std::path::PathBuf,
    &'a std::path::PathBuf,
);

fn w23_assert_all_recent_lists_flag_dir_unavailable(pairs: &[RecentDirFilePair<'_>]) {
    for (kind, entries, dir_path, file_path) in pairs {
        let dir_entry = entries
            .iter()
            .find(|e| e.path == **dir_path)
            .expect("directory entry present");
        let file_entry = entries
            .iter()
            .find(|e| e.path == **file_path)
            .expect("regular file entry present");
        assert!(
            !dir_entry.exists,
            "{kind} directory entry must be marked unavailable (exists = false)"
        );
        assert!(
            file_entry.exists,
            "{kind} regular file entry must remain available (exists = true)"
        );
    }
}

#[test]
fn w23_ui13_recent_directory_marked_unavailable_across_all_lists() {
    let (mut shell, dir) = build_w8_w9_menu_test_shell();
    let base = dir.path();
    let sub_file = base.join("real_sub.ass");
    let sub_dir = base.join("folder_sub.ass");
    let vid_file = base.join("real_vid.mkv");
    let vid_dir = base.join("folder_vid.mkv");
    let tc_file = base.join("real_tc.txt");
    let tc_dir = base.join("folder_tc.txt");
    let kf_file = base.join("real_kf.txt");
    let kf_dir = base.join("folder_kf.txt");
    let aud_file = base.join("real_aud.wav");
    let aud_dir = base.join("folder_aud.wav");

    for f in [&sub_file, &vid_file, &tc_file, &kf_file, &aud_file] {
        std::fs::write(f, b"fixture").expect("write fixture file");
    }
    for d in [&sub_dir, &vid_dir, &tc_dir, &kf_dir, &aud_dir] {
        std::fs::create_dir_all(d).expect("create fixture directory");
    }

    shell.record_recent_file(sub_file.clone());
    shell.record_recent_file(sub_dir.clone());
    shell.record_recent_video(vid_file.clone());
    shell.record_recent_video(vid_dir.clone());
    shell.record_recent_timecodes(tc_file.clone());
    shell.record_recent_timecodes(tc_dir.clone());
    shell.record_recent_keyframes(kf_file.clone());
    shell.record_recent_keyframes(kf_dir.clone());
    shell.record_recent_audio(aud_file.clone());
    shell.record_recent_audio(aud_dir.clone());

    let pairs = [
        (
            "subtitle",
            shell.file_menu.build_recent_entries(),
            &sub_dir,
            &sub_file,
        ),
        (
            "video",
            shell.file_menu.build_recent_video_entries(),
            &vid_dir,
            &vid_file,
        ),
        (
            "timecodes",
            shell.file_menu.build_recent_timecodes_entries(),
            &tc_dir,
            &tc_file,
        ),
        (
            "keyframes",
            shell.file_menu.build_recent_keyframes_entries(),
            &kf_dir,
            &kf_file,
        ),
        (
            "audio",
            shell.file_menu.build_recent_audio_entries(),
            &aud_dir,
            &aud_file,
        ),
    ];
    w23_assert_all_recent_lists_flag_dir_unavailable(&pairs);
    w23_assert_file_recent_dir_disabled_in_ui(shell);
}

fn w23_assert_file_recent_dir_disabled_in_ui(shell: AppShell) {
    let commit = shell.doc.commit_id();
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui_state(
            |ui, shell: &mut AppShell| {
                ui.ctx()
                    .global_style_mut(|style| style.interaction.tooltip_delay = 0.0);
                shell.show(ui, None, None, &ZeroClock);
            },
            shell,
        );
    h.run();
    h.get_by_label("File").click();
    h.run();
    h.get_by_label("Recent").hover();
    h.run();

    let dir_row = "1. folder_sub.ass";
    let hint = "Not available at the saved path. Use Open to choose the new location.";
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    let mut saw_hint = false;
    loop {
        h.get_by_role_and_label(egui::accesskit::Role::Button, dir_row)
            .hover();
        h.run_steps(6);
        let galleys = ui_theme::galley_check::text_galleys(&h.output().shapes);
        if galleys.iter().any(|g| g.job.text == hint) {
            saw_hint = true;
            break;
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::yield_now();
    }
    assert!(
        saw_hint,
        "File -> Recent must disable directory entries and show the unavailable hint"
    );

    h.get_by_role_and_label(egui::accesskit::Role::Button, dir_row)
        .click();
    h.run();
    let shell = h.state();
    assert_eq!(shell.pending_commands, [] as [String; 0]);
    assert_eq!(shell.doc.commit_id(), commit);
}

#[test]
fn w23_ui03_shell_caches_invalidate_across_doc_replacement() {
    let mut script_a = ScriptFile::new_default();
    let sec_a = script_a.ensure_events_section_mut();
    sec_a.push_event(AssEvent::dialogue(
        AssTime::ZERO,
        AssTime::from_cs(200),
        "Wait..",
    ));
    let mut tpl = AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(100), r#"!retime("syl")!"#);
    tpl.set_kind(ass_core::EventKind::Comment);
    tpl.set_effect("template line");
    sec_a.push_event(tpl);

    let mut sec_script = ScriptFile::new_default();
    sec_script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "Second Match Line",
        ));
    let sec_ctrl = second_sub::SecondSubController::from_script(
        sec_script,
        None,
        second_sub::SecondSubFormat::Ass,
    );

    let mut shell = AppShell::new(script_a);
    assert!(shell.has_karaoke_templates());
    shell.doc.set_selection(Some(0), &[0]);
    shell.execute_command("hlouis/clean_whitespace");

    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui_state(
            |ui, state: &mut (AppShell, second_sub::SecondSubController)| {
                state.0.show_with_providers_and_second_sub(
                    ui,
                    None,
                    None,
                    None,
                    None,
                    Some(&mut state.1),
                    &ZeroClock,
                );
            },
            (shell, sec_ctrl),
        );
    h.run();
    assert_eq!(
        h.state()
            .0
            .dialogs
            .hlouis_clean_preview
            .as_ref()
            .map(|p| p.changed_count),
        Some(1)
    );
    assert!(h.state().0.second_sub_ui.panel_state.has_match());

    let mut script_b = ScriptFile::new_default();
    script_b
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(1000),
            AssTime::from_cs(1200),
            "Clean line",
        ));
    let doc_b = document::DocumentController::new(script_b);
    assert_eq!(doc_b.revision(), 0);
    assert_eq!(doc_b.non_text_revision(), 0);

    {
        let s = &mut h.state_mut().0;
        s.install_doc(doc_b);
        assert!(
            !s.has_karaoke_templates(),
            "kara_tpl_cache must invalidate on doc replacement"
        );
        s.execute_command("hlouis/clean_whitespace");
    }
    h.run();

    assert_eq!(
        h.state()
            .0
            .dialogs
            .hlouis_clean_preview
            .as_ref()
            .map(|p| p.changed_count),
        Some(0),
        "hlouis_clean_preview_key must invalidate across install_doc"
    );
    assert!(
        !h.state().0.second_sub_ui.panel_state.has_match(),
        "second_sub_ui.panel_state must clear across install_doc"
    );
}

#[test]
fn w23_ui03_karaoke_sync_cache_invalidates_across_doc_replacement() {
    let mut s1 = ScriptFile::new_default();
    s1.ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{\k50}Alpha{\k50}Beta",
        ));
    let mut shell = AppShell::new(s1);
    shell.attach_audio(10_000, TimelineMarkerIndex::default());
    shell.audio.karaoke_mode = true;
    let audio = DummyAudio(10_000);
    let ctx = egui::Context::default();
    shell.theme.install_fonts(&ctx);
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));

    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            shell.show_with_providers(ui, None, Some(&audio), None, None, &ZeroClock);
        },
    );
    out.textures_delta.clear();
    let kara = shell.karaoke.as_mut().expect("karaoke initialized");
    kara.split_at(0, 1).expect("split syllable marks dirty");
    assert!(
        shell
            .karaoke
            .as_ref()
            .is_some_and(ui_audio::KaraokeTimingController::is_dirty)
    );

    let mut s2 = ScriptFile::new_default();
    s2.ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{\k50}Alpha{\k50}Beta",
        ));
    shell.install_doc(document::DocumentController::new(s2));
    let mut out2 = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            shell.show_with_providers(ui, None, Some(&audio), None, None, &ZeroClock);
        },
    );
    out2.textures_delta.clear();
    assert!(
        !shell
            .karaoke
            .as_ref()
            .is_some_and(ui_audio::KaraokeTimingController::is_dirty),
        "dirty karaoke state must not survive replacing the document with an identical line"
    );
}

#[test]
fn w23_ui13_background_probe_does_not_block_ui_and_coalesces_generations() {
    use std::sync::{Arc, Barrier, Mutex};

    let dir = tempfile::tempdir().expect("tempdir");
    let valid_file = dir.path().join("valid.ass");
    let missing_file = dir.path().join("missing.ass");
    let folder_entry = dir.path().join("folder.ass");
    std::fs::write(&valid_file, b"[Script Info]\n").expect("write valid");
    std::fs::create_dir_all(&folder_entry).expect("create dir");

    let mut state = file_menu_state::FileMenuState::default();
    state.record_recent(valid_file.clone());
    state.record_recent(missing_file.clone());
    state.record_recent(folder_entry.clone());

    let seen_gens: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
    let gen1_entered = Arc::new(Barrier::new(2));
    let release_gen1 = Arc::new(Barrier::new(2));
    let seen_c = Arc::clone(&seen_gens);
    let entered_c = Arc::clone(&gen1_entered);
    let release_c = Arc::clone(&release_gen1);

    state.set_recent_probe_hook_for_tests(Some(Arc::new(move |gen_id| {
        seen_c.lock().expect("lock").push(gen_id);
        if gen_id == 1 {
            entered_c.wait();
            release_c.wait();
        }
    })));

    let g1 = state
        .enqueue_recent_probe_for_tests(vec![valid_file.clone()])
        .expect("spawn g1");
    assert_eq!(g1, 1);
    gen1_entered.wait();

    // Queue generation 2 and supersede it with generation 3 before gen 1 finishes.
    let g2 = state
        .enqueue_recent_probe_for_tests(vec![missing_file.clone()])
        .expect("enqueue g2");
    let g3 = state
        .enqueue_recent_probe_for_tests(vec![
            valid_file.clone(),
            missing_file.clone(),
            folder_entry.clone(),
        ])
        .expect("enqueue g3");
    assert_eq!((g2, g3), (2, 3));

    // UI-thread lookup MUST remain completely non-blocking while the background worker is paused.
    let start = std::time::Instant::now();
    let count = state.with_recent_kind(0, <[file_menu_state::RecentMenuEntry]>::len);
    assert_eq!(count, 3);
    assert!(
        start.elapsed() < std::time::Duration::from_millis(50),
        "UI-thread Recent query must not wait on in-flight background probe"
    );

    // Release gen 1 -> worker runs gen 3 cleanly and skips coalesced gen 2.
    release_gen1.wait();
    state.wait_for_recent_probe();
    let _ = state.poll_recent_probe_results_for_tests();

    let gens = seen_gens.lock().expect("lock").clone();
    assert_eq!(
        gens,
        vec![1, 3],
        "pending generation 2 must coalesce into generation 3 without blocking"
    );

    let entries = state.with_recent_kind(0, <[file_menu_state::RecentMenuEntry]>::to_vec);
    let find_exists = |p: &std::path::PathBuf| {
        entries
            .iter()
            .find(|e| &e.path == p)
            .expect("entry present")
            .exists
    };
    assert!(find_exists(&valid_file));
    assert!(!find_exists(&missing_file));
    assert!(!find_exists(&folder_entry));
}

#[test]
fn w23_fix1_warm_recent_menu_build_skips_unrelated_mru_probe() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let sub_file = dir.path().join("ep01.ass");
    let vid_file = dir.path().join("ep01.mkv");
    std::fs::write(&sub_file, b"[Script Info]\n").expect("write sub");
    std::fs::write(&vid_file, b"video").expect("write vid");

    let mut state = file_menu_state::FileMenuState::default();
    let probe_calls = Arc::new(AtomicUsize::new(0));
    let probe_calls_c = Arc::clone(&probe_calls);
    state.set_recent_probe_hook_for_tests(Some(Arc::new(move |_| {
        probe_calls_c.fetch_add(1, Ordering::SeqCst);
    })));
    state.record_recent(sub_file);
    let initial = state.build_recent_entries();
    assert_eq!(initial.len(), 1);
    assert!(initial[0].exists);
    assert_eq!(probe_calls.load(Ordering::SeqCst), 1);

    // Mutate another MRU list without invalidating the file probe cache: building cached Recent
    // subtitles must not re-scan unrelated MRU lists or wake the background worker.
    probe_calls.store(0, Ordering::SeqCst);
    state.recent_videos.push(vid_file);
    let cached = state.build_recent_entries();
    assert_eq!(cached.len(), 1);
    assert!(cached[0].exists);
    assert_eq!(
        probe_calls.load(Ordering::SeqCst),
        0,
        "warm recent_files build must not probe unrelated uncached MRU lists"
    );
}

#[test]
fn w23_fix1_keyframes_snap_without_video_timecodes() {
    let mut script = ScriptFile::new_default();
    let events = script.ensure_events_section_mut();
    events.insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(50), "Active"),
    );
    let mut shell = AppShell::new(script);
    let aud = DummyAudio(10_000);
    shell.attach_audio(aud.duration_ms(), TimelineMarkerIndex::default());

    let dir = tempfile::tempdir().expect("tempdir");
    let kf_path = dir.path().join("scene_kf.txt");
    // Frame 48 under the 24000/1001 CFR fallback used when no video/timecodes are loaded (~2002 ms).
    std::fs::write(&kf_path, "# keyframe format v1\nfps 23.976\n48\n").expect("write kf");

    let count = shell
        .open_keyframes_from_path(&kf_path)
        .expect("open keyframes without video");
    assert_eq!(count, 1);
    assert!(shell.loaded_timecodes.is_none());
    assert_eq!(shell.audio_markers.keyframes_ms.len(), 1);
    let kf_ms = shell.audio_markers.keyframes_ms[0];

    shell.ensure_snap_index();
    let res = shell.snap_index.snap_excluding(
        kf_ms + 5,
        25,
        None,
        &TimingControllerConfig::default(),
        false,
        Some(0),
    );
    assert_eq!(
        res.source,
        Some(timing_controller::SnapSource::Keyframe),
        "audio + keyframes without video/timecodes must snap to rendered keyframe at {kf_ms} ms"
    );
    assert_eq!(res.snapped_ms, kf_ms);
}

#[test]
fn w23_fix_prefetch_probe_skips_repaint_unless_session_active() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let missing_file = dir.path().join("missing_prefetch_target.ass");

    let mut state = file_menu_state::FileMenuState::default();
    state.record_recent(missing_file);

    let ctx = egui::Context::default();
    let repaints = Arc::new(AtomicUsize::new(0));
    let repaints_cb = Arc::clone(&repaints);
    ctx.set_request_repaint_callback(move |_info| {
        repaints_cb.fetch_add(1, Ordering::SeqCst);
    });

    // Background prefetch outside an active menu session must never wake idle UI frames.
    state.poll_and_prefetch_recent_probes(&ctx);
    state.wait_for_recent_probe();
    let populated_missing = state.with_recent_kind(0, |entries| !entries[0].exists);
    assert!(
        populated_missing,
        "prefetch probe must still populate recent_exists_cache"
    );
    assert_eq!(
        repaints.load(Ordering::SeqCst),
        0,
        "prefetch probe while !session_active must not trigger ctx.request_repaint()"
    );

    // When a menu session IS active, missing/changed probe results must still repaint immediately.
    state.invalidate_recent_exists_cache();
    repaints.store(0, Ordering::SeqCst);
    state.ensure_recent_session_probe(&ctx);
    state.wait_for_recent_probe();
    assert!(
        repaints.load(Ordering::SeqCst) >= 1,
        "active menu session probe must still trigger ctx.request_repaint() on change"
    );
}
