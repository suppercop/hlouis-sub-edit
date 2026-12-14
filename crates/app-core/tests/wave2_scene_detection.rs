use app_core::media::{DummyVideoProvider, VideoProvider};
use app_core::scene_detection::{SceneFrameConsumer, SceneFrameSource};
use app_core::{EditorApp, dialogs_extra_bridge};
use ass_core::parse_ass;
use keyframes::{TimeType, Timecodes};
use std::sync::Arc;
use std::time::{Duration, Instant};
use timing_controller::DragTarget;
use ui_dialogs::ActiveDialog;

fn sample_script() -> ass_core::ScriptFile {
    let raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,5,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line one\nDialogue: 0,0:00:03.00,0:00:04.50,Default,,0,0,0,,Line two\nDialogue: 0,0:00:05.00,0:00:06.00,Default,,0,0,0,,Line three\n";
    parse_ass(raw).value
}

fn wait_for_scene_detect(app: &mut EditorApp) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        app.poll_scene_detection();
        if app.scene_detect.is_completed() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    app.poll_scene_detection();
    app.scene_detect.is_completed()
}

#[test]
fn scene_detection_default_off_progressive_cache_hit_toggle_and_external_file_wins() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut app = EditorApp::new(sample_script());
    app.scene_detect
        .set_cache_dir(Some(tmp.path().to_path_buf()));

    // 1. Default OFF: zero cost, nothing runs.
    assert!(!app.shell.settings.video.scene_detection);
    assert_eq!(
        app.shell.scene_detect_status,
        ui_shell::SceneDetectUiStatus::Hidden
    );
    let cuts = [24u32, 60, 100];
    let dummy =
        DummyVideoProvider::new_with_scene_cuts(64, 64, 130, &cuts, Some("dummy-ep01".to_owned()));
    app.attach_video_provider(Box::new(dummy), None);
    assert!(!app.scene_detect.is_active());
    assert!(!app.scene_detect.is_running());
    assert_eq!(
        app.shell.scene_detect_status,
        ui_shell::SceneDetectUiStatus::Hidden
    );
    assert_eq!(app.shell.loaded_keyframes, vec![0]);

    // 2. Toggle ON via command: progressive arrival finds all cuts and updates playback + audio markers.
    app.execute_command("video/scene_detection/toggle")
        .expect("toggle on");
    assert!(app.shell.settings.video.scene_detection);
    assert!(matches!(
        app.shell.scene_detect_status,
        ui_shell::SceneDetectUiStatus::Running(_) | ui_shell::SceneDetectUiStatus::Completed
    ));
    assert!(
        wait_for_scene_detect(&mut app),
        "scene detect should finish"
    );
    assert_eq!(
        app.shell.scene_detect_status,
        ui_shell::SceneDetectUiStatus::Completed
    );
    assert!(!app.scene_detect.from_cache());
    for &cut in &cuts {
        assert!(
            app.shell.loaded_keyframes.contains(&cut),
            "expected cut frame {cut} in {:?}",
            app.shell.loaded_keyframes
        );
    }
    let pb_kfs = app
        .shell
        .playback
        .as_ref()
        .expect("playback")
        .keyframes()
        .to_vec();
    assert_eq!(pb_kfs, app.shell.loaded_keyframes);
    assert!(
        app.shell.audio_markers.keyframes_ms.len() > cuts.len(),
        "audio markers should include detected keyframes"
    );

    // 3. Toggle OFF after completed: resets to Hidden; toggle back ON: instant cache hit -> Completed.
    app.execute_command("video/scene_detection/toggle")
        .expect("toggle off");
    assert!(!app.shell.settings.video.scene_detection);
    assert!(!app.scene_detect.is_active());
    assert_eq!(
        app.shell.scene_detect_status,
        ui_shell::SceneDetectUiStatus::Hidden
    );
    assert_eq!(app.shell.loaded_keyframes, vec![0]);

    app.execute_command("video/scene_detection/toggle")
        .expect("toggle on again");
    assert!(app.scene_detect.is_completed());
    assert_eq!(
        app.shell.scene_detect_status,
        ui_shell::SceneDetectUiStatus::Completed
    );
    assert!(
        app.scene_detect.from_cache(),
        "second run must hit on-disk cache"
    );
    for &cut in &cuts {
        assert!(app.shell.loaded_keyframes.contains(&cut));
    }

    // 4. External encoder keyframe file loaded by user ALWAYS wins over cache hit & progressive updates.
    let kf_path = tmp.path().join("encoder_kfs.txt");
    std::fs::write(&kf_path, "# keyframe format v1\nfps 0\n0\n15\n45\n").expect("write kf file");
    app.shell
        .open_keyframes_from_path(&kf_path)
        .expect("open keyframes");
    assert_eq!(app.shell.loaded_keyframes, vec![0, 15, 45]);

    // Re-attach same video with scene detection enabled (cache hit) -> external file MUST still win.
    let dummy2 =
        DummyVideoProvider::new_with_scene_cuts(64, 64, 130, &cuts, Some("dummy-ep01".to_owned()));
    app.attach_video_provider(Box::new(dummy2), None);
    assert_eq!(
        app.shell.loaded_keyframes,
        vec![0, 15, 45],
        "external keyframe file must always win over scene detection"
    );
}

struct VerifierTapProvider {
    inner: DummyVideoProvider,
    tap_used: bool,
    fallback_called: std::sync::atomic::AtomicBool,
}

impl VideoProvider for VerifierTapProvider {
    fn width(&self) -> u32 {
        self.inner.width()
    }
    fn height(&self) -> u32 {
        self.inner.height()
    }
    fn frame_count(&self) -> u32 {
        self.inner.frame_count()
    }
    fn timecodes(&self) -> &Timecodes {
        self.inner.timecodes()
    }
    fn keyframes(&self) -> &[u32] {
        self.inner.keyframes()
    }
    fn frame_rgba(&self, frame: u32) -> Option<&[u8]> {
        self.inner.frame_rgba(frame)
    }
    fn attach_scene_consumer(&mut self, mut consumer: Box<dyn SceneFrameConsumer>) -> bool {
        self.tap_used = true;
        // Simulate verifier feeding pre-downscaled 16x16 Y8 frames with a cut at frame 20.
        let dark = vec![20u8; 16 * 16];
        let bright = vec![235u8; 16 * 16];
        for f in 0..40u32 {
            let plane = if f < 20 { &dark } else { &bright };
            if !consumer.on_downscaled_y8(f, plane, 16, 16, 16) {
                return true;
            }
        }
        consumer.finish();
        true
    }
    fn scene_detect_source(&self) -> Option<Box<dyn SceneFrameSource>> {
        self.fallback_called
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.inner.scene_detect_source()
    }
    fn scene_cache_key(&self) -> Option<String> {
        Some("verifier-tap-test".to_owned())
    }
}

#[test]
fn scene_detection_prefers_verifier_tap_over_fallback() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut app = EditorApp::new(sample_script());
    app.scene_detect
        .set_cache_dir(Some(tmp.path().to_path_buf()));
    app.shell.settings.video.scene_detection = true;

    let prov = VerifierTapProvider {
        inner: DummyVideoProvider::new_with_scene_cuts(64, 64, 40, &[], None),
        tap_used: false,
        fallback_called: std::sync::atomic::AtomicBool::new(false),
    };
    app.attach_video_provider(Box::new(prov), None);
    app.poll_scene_detection();

    assert!(app.scene_detect.is_completed());
    assert!(
        app.shell.loaded_keyframes.contains(&20),
        "verifier tap should detect cut at frame 20, got {:?}",
        app.shell.loaded_keyframes
    );
}

struct CacheBudgetSpyVideo {
    inner: DummyVideoProvider,
    calls: Arc<std::sync::Mutex<Vec<u64>>>,
}

impl VideoProvider for CacheBudgetSpyVideo {
    fn width(&self) -> u32 {
        self.inner.width()
    }
    fn height(&self) -> u32 {
        self.inner.height()
    }
    fn frame_count(&self) -> u32 {
        self.inner.frame_count()
    }
    fn timecodes(&self) -> &Timecodes {
        self.inner.timecodes()
    }
    fn keyframes(&self) -> &[u32] {
        self.inner.keyframes()
    }
    fn frame_rgba(&self, frame: u32) -> Option<&[u8]> {
        self.inner.frame_rgba(frame)
    }
    fn request_frame(&mut self, frame: u32) {
        self.inner.request_frame(frame);
    }
    fn set_frame_cache_max_mb(&mut self, max_mb: u64) {
        self.calls.lock().expect("lock").push(max_mb);
    }
}

#[test]
fn feature_b_wired_apis_jump_end_revert_snap_budget_and_align() {
    let mut app = EditorApp::new(sample_script());
    app.shell.doc.set_selection(Some(0), &[0]);

    // 1. playback::seek_line_end via video/jump/end and video/jump/start.
    app.execute_command("video/jump/end").expect("jump end");
    let end_frame = app.shell.playback.as_ref().expect("pb").current_frame();
    let tc = app.video.timecodes().clone();
    let expected_end = tc.time_ms_to_frame(2000, TimeType::End);
    assert_eq!(
        end_frame, expected_end,
        "video/jump/end must land on last visible frame strictly before end_ms"
    );

    app.execute_command("video/jump/start").expect("jump start");
    let start_frame = app.shell.playback.as_ref().expect("pb").current_frame();
    assert_eq!(start_frame, tc.time_ms_to_frame(1000, TimeType::Start));

    // 2. SnapIndex::build_with_timecodes (Start vs End keyframe midpoint snapping).
    // Frame 24 is a keyframe on DummyVideoProvider (24000/1001 fps).
    let kf24_start_ms = tc.frame_to_time_ms(24, TimeType::Start);
    let kf48_end_ms = tc.frame_to_time_ms(47, TimeType::End);
    assert_ne!(kf24_start_ms, kf48_end_ms);
    let snapped_start = app.snap_boundary_ms(kf24_start_ms + 3, 50);
    assert_eq!(snapped_start, Some(kf24_start_ms));

    // Drag End boundary near kf48_end_ms -> snaps to kf24_end_ms (End midpoint)!
    app.begin_audio_timing_drag(DragTarget::End);
    let drag_res = app.update_audio_timing_drag(kf48_end_ms + 2, 50, false);
    assert_eq!(drag_res.snapped_ms, kf48_end_ms);
    assert_eq!(app.shell.audio.active_selection.end_ms, kf48_end_ms);

    // 3. DialogueTimingController::revert cancels drag without polluting undo history.
    let undo_before = app.shell.doc.undo_len();
    app.execute_command("audio/timing/revert")
        .expect("revert drag");
    assert_eq!(app.shell.audio.active_selection.start_ms, 1000);
    assert_eq!(app.shell.audio.active_selection.end_ms, 2000);
    assert_eq!(app.shell.doc.undo_len(), undo_before);

    // 4. VideoProvider::set_frame_cache_max_mb forwarded via settings and provider attach.
    let cache_calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    app.attach_video_provider(
        Box::new(CacheBudgetSpyVideo {
            inner: DummyVideoProvider::new(64, 64, 50, 4),
            calls: Arc::clone(&cache_calls),
        }),
        None,
    );
    app.shell.settings.video.frame_cache_max_mb = 64;
    app.apply_prefs_to_shell();
    app.shell.settings.video.frame_cache_max_mb = 512;
    app.apply_settings_to_shell();
    assert_eq!(
        cache_calls.lock().expect("lock").as_slice(),
        &[256, 64, 512]
    );

    // 5. align-to-video command (video/align) commits undoable \pos(x,y).
    let mut solid_video = DummyVideoProvider::new(100, 100, 20, 4);
    solid_video.fill_solid_rgba([40, 80, 120, 255]);
    app.attach_video_provider(Box::new(solid_video), None);
    app.shell.doc.set_selection(Some(0), &[0]);
    app.execute_command("video/align").expect("align to video");
    let aligned_text = app
        .shell
        .doc
        .script()
        .events_section()
        .expect("events")
        .get_event(0)
        .expect("ev0")
        .text()
        .to_owned();
    assert!(
        aligned_text.contains(r"\pos(960,540)"),
        "expected centered PlayRes (960,540), got: {aligned_text}"
    );
    app.execute_command("edit/undo").expect("undo align");
    let undone_text = app
        .shell
        .doc
        .script()
        .events_section()
        .expect("events")
        .get_event(0)
        .expect("ev0")
        .text()
        .to_owned();
    assert_eq!(undone_text, "Line one");
}

#[test]
fn feature_c_deduplication_continuous_project_links_and_ycbcr() {
    let tmp = tempfile::tempdir().expect("tempdir");

    // 1. time/continuous/start & end delegate to frame_tools::make_times_continuous.
    let mut app = EditorApp::new(sample_script());
    app.shell.doc.set_selection(Some(0), &[0, 1, 2]);
    app.execute_command("time/continuous/end")
        .expect("continuous end");
    let sec = app.shell.doc.script().events_section().expect("events");
    assert_eq!(sec.get_event(0).expect("e0").end().as_cs(), 300);
    assert_eq!(sec.get_event(1).expect("e1").end().as_cs(), 500);

    // 2. check_remembered_video_for_subtitle uses project crate (resolving relative path).
    let video_file = tmp.path().join("ep01.mkv");
    std::fs::write(&video_file, b"fake-mkv").expect("write video");
    let sub_file = tmp.path().join("ep01.ass");
    let ass_with_garbage = "[Script Info]\nScriptType: v4.00+\n\n[Aegisub Project Garbage]\nVideo File: ep01.mkv\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hi\n";
    std::fs::write(&sub_file, ass_with_garbage).expect("write sub");
    app.open_file(&sub_file).expect("open sub");
    assert_eq!(
        app.pending_remembered_video.as_deref(),
        Some(video_file.as_path())
    );

    // 3. video/ycbcr_check delegates to script_props::check_ycbcr_mismatch.
    // Absent header on 1280x720 video -> SetHeader(TV.709).
    let mut hd_app = EditorApp::new(sample_script());
    hd_app.attach_video_provider(Box::new(DummyVideoProvider::new(1280, 720, 20, 2)), None);
    assert_eq!(
        dialogs_extra_bridge::check_ycbcr_mismatch_for_current_video(&hd_app),
        script_props::YCbCrMismatchDecision::SetHeader(script_props::YCbCrMatrix::Tv709)
    );
    hd_app
        .execute_command("video/ycbcr_check")
        .expect("ycbcr auto set");
    assert_eq!(
        hd_app
            .shell
            .doc
            .script()
            .script_info()
            .and_then(|i| i.get("YCbCr Matrix")),
        Some("TV.709")
    );

    // Explicit TV.601 header on 1280x720 video -> PromptUser opens MismatchPrompt.
    let mismatch_raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\nYCbCr Matrix: TV.601\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hi\n";
    let mut mm_app = EditorApp::new(parse_ass(mismatch_raw).value);
    mm_app.attach_video_provider(Box::new(DummyVideoProvider::new(1280, 720, 20, 2)), None);
    mm_app
        .execute_command("video/ycbcr_check")
        .expect("ycbcr prompt");
    assert_eq!(
        mm_app.shell.dialogs.open,
        Some(ActiveDialog::MismatchPrompt)
    );
}

#[test]
fn w15_scene_detect_stopped_mid_run_sets_stopped_pct_and_reset_clears() {
    struct GatedSource {
        entered_mid: Arc<std::sync::atomic::AtomicBool>,
        release: Arc<std::sync::atomic::AtomicBool>,
    }
    impl SceneFrameSource for GatedSource {
        fn frame_count(&self) -> u32 {
            10
        }
        fn width(&self) -> usize {
            16
        }
        fn height(&self) -> usize {
            16
        }
        fn read_luma_frame(&mut self, frame: u32, out_y8: &mut Vec<u8>) -> bool {
            if frame == 4 {
                self.entered_mid
                    .store(true, std::sync::atomic::Ordering::Release);
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
                while !self.release.load(std::sync::atomic::Ordering::Acquire)
                    && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                return false;
            }
            out_y8.clear();
            out_y8.resize(16 * 16, 16);
            true
        }
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let mut app = EditorApp::new(sample_script());
    app.scene_detect
        .set_cache_dir(Some(tmp.path().to_path_buf()));

    let entered_mid = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let src = Box::new(GatedSource {
        entered_mid: Arc::clone(&entered_mid),
        release: Arc::clone(&release),
    });
    assert!(!app.scene_detect.start_with_source(src, None, Some(24.0)));
    app.shell.settings.video.scene_detection = true;
    app.sync_scene_detect_ui_status();
    assert_eq!(
        app.shell.scene_detect_status,
        ui_shell::SceneDetectUiStatus::Running(0)
    );

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !entered_mid.load(std::sync::atomic::Ordering::Acquire)
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(entered_mid.load(std::sync::atomic::Ordering::Acquire));

    app.poll_scene_detection();
    let mid_status = app.shell.scene_detect_status;
    assert!(
        matches!(mid_status, ui_shell::SceneDetectUiStatus::Running(p) if p > 0 && p < 100),
        "expected intermediate Running(pct), got {mid_status:?}"
    );

    // Disable scene detection mid-run -> transitions cleanly to Stopped(pct).
    release.store(true, std::sync::atomic::Ordering::Release);
    app.set_scene_detection_enabled(false);
    assert!(
        matches!(
            app.shell.scene_detect_status,
            ui_shell::SceneDetectUiStatus::Stopped(p) if p > 0 && p < 100
        ),
        "disabling mid-run must show Stopped(pct), got {:?}",
        app.shell.scene_detect_status
    );

    // Disabling again after cancel (not running) clears to Hidden.
    app.set_scene_detection_enabled(false);
    assert_eq!(
        app.shell.scene_detect_status,
        ui_shell::SceneDetectUiStatus::Hidden
    );
}

#[test]
fn w15_editor_app_editbox_time_and_frame_edit_updates_audio_markers_and_selection() {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use playback::Clock;
    use std::cell::RefCell;
    use std::rc::Rc;

    struct ZeroClock;
    impl Clock for ZeroClock {
        fn now_ns(&self) -> u64 {
            0
        }
    }

    let mut app = EditorApp::new_without_demo_media(sample_script());
    app.execute_command("audio/open/blank")
        .expect("open blank audio");
    app.shell.audio.viewport.width_px = 400.0;
    app.shell.audio.viewport.ms_per_px = 10.0; // visible = 4,000 ms
    app.shell.audio.viewport.scroll_to_ms(0.0, true);
    let orig_zoom = app.shell.audio.viewport.ms_per_px;

    let app_rc = Rc::new(RefCell::new(app));
    let app_ui = Rc::clone(&app_rc);
    let mut h = Harness::builder()
        .with_size(egui::vec2(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            app_ui.borrow_mut().show(ui, &ZeroClock);
        });
    h.run();

    // 1. Live Time edit (`0:00:02.00` -> `0:00:52.00`) updates selection, markers, & scrolls viewport.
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
    h.get_by_label("End").type_text("5");
    h.step();
    {
        let a = app_rc.borrow();
        assert_eq!(a.shell.audio.active_selection.end_ms, 52_000);
        assert!(
            a.shell.audio_markers.line_boundaries_ms.contains(&52_000),
            "audio markers must rebuild on live EditBox time change: {:?}",
            a.shell.audio_markers.line_boundaries_ms
        );
        assert!(
            a.shell.audio.viewport.visible_range_ms().end_ms >= 52_000,
            "audio viewport must scroll cleanly into view"
        );
        assert!((a.shell.audio.viewport.ms_per_px - orig_zoom).abs() < 1e-6);
    }

    // 2. Frame mode: typing waits for Enter, then immediately updates selection + audio markers.
    h.get_by_label("Frame").click();
    h.run();
    h.get_by_label("End").focus();
    h.run();
    let frame_widget_id = h
        .ctx
        .memory(egui::Memory::focused)
        .expect("focused Frame End id");
    if let Some(mut te_state) = egui::TextEdit::load_state(&h.ctx, frame_widget_id) {
        te_state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::two(
                egui::text::CCursor::new(0),
                egui::text::CCursor::new(10),
            )));
        te_state.store(&h.ctx, frame_widget_id);
    }
    h.get_by_label("End").type_text("120");
    h.step();
    assert_eq!(
        app_rc.borrow().shell.audio.active_selection.end_ms,
        52_000,
        "Frame mode typing must NOT commit selection before Enter"
    );

    h.key_press(egui::Key::Enter);
    h.step();
    {
        let a = app_rc.borrow();
        let new_end = a.shell.audio.active_selection.end_ms;
        assert!(
            new_end > 4_800 && new_end < 6_000,
            "Frame 120 at fallback ~23.976fps must commit (~5000ms), got {new_end}"
        );
        assert!(
            a.shell.audio_markers.line_boundaries_ms.contains(&new_end),
            "audio markers must rebuild immediately on Frame Enter"
        );
    }
}

struct W22ZeroClock;
impl playback::Clock for W22ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

fn assert_no_video_direct_commands(app: &mut EditorApp, label: &str, before: &str) {
    const NO_OP_CMDS: [&str; 29] = [
        "video/align",
        "video/ycbcr_check",
        "video/details",
        "video/jump",
        "video/frame/copy",
        "video/frame/copy/raw",
        "video/jump/start",
        "video/jump/end",
        "video/frame/next",
        "video/frame/prev",
        "video/frame/next/keyframe",
        "video/frame/prev/keyframe",
        "video/frame/next/large",
        "video/frame/prev/large",
        "video/frame/next/boundary",
        "video/frame/prev/boundary",
        "time/snap/scene",
        "time/snap/start_video",
        "time/snap/end_video",
        "time/frame/current",
        "edit/line/split/before",
        "edit/line/split/after",
        "edit/line/split/video",
        "edit/line/duplicate/shift",
        "edit/line/duplicate/shift_back",
        "subtitle/insert/before/videotime",
        "subtitle/insert/after/videotime",
        "dialog/mismatch/resample",
        "dialog/mismatch/header_only",
    ];
    let undo_before = app.shell.doc.undo_len();
    for cmd in NO_OP_CMDS {
        app.shell.status_message.clear();
        app.shell.dialogs.open = None;
        app.execute_command(cmd)
            .unwrap_or_else(|e| panic!("{label}: `{cmd}` must not fail: {e}"));
        assert_eq!(
            ass_core::serialize_ass(app.shell.doc.script()),
            before,
            "{label}: `{cmd}` must not modify the script without video"
        );
        assert_eq!(app.shell.doc.undo_len(), undo_before, "{label}: `{cmd}`");
        assert_eq!(
            app.shell.dialogs.open, None,
            "{label}: `{cmd}` must not open a dialog without video"
        );
        assert_eq!(
            app.shell.status_message, "No video loaded",
            "{label}: `{cmd}` must report the missing video"
        );
    }
}

fn assert_no_video_palette_err_and_dialogs(app: &mut EditorApp, label: &str, before: &str) {
    // UI / Command Palette / shortcut path (`shell.execute_command` + host tick).
    let ctx = egui::Context::default();
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
    for cmd in [
        "video/align",
        "video/ycbcr_check",
        "video/details",
        "video/jump",
        "time/snap/scene",
    ] {
        app.shell.status_message.clear();
        app.shell.dialogs.open = None;
        app.shell.execute_command(cmd);
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| app.show(ui, &W22ZeroClock),
        );
        out.textures_delta.clear();
        assert!(
            app.shell.pending_commands.is_empty(),
            "{label}: `{cmd}` must drain pending_commands"
        );
        assert_eq!(
            ass_core::serialize_ass(app.shell.doc.script()),
            before,
            "{label}: palette/hotkey `{cmd}` must not modify the script without video"
        );
        assert_eq!(app.shell.dialogs.open, None, "{label}: palette `{cmd}`");
        assert_eq!(
            app.shell.status_message, "No video loaded",
            "{label}: palette `{cmd}` must report missing video"
        );
    }

    for cmd in [
        "video/frame/save",
        "video/frame/save/raw",
        "dialog/automation/sample_blur",
    ] {
        app.shell.dialogs.blur_sampled_sigma = None;
        assert!(
            app.execute_command(cmd).is_err(),
            "{label}: `{cmd}` must return Err without video"
        );
        assert_eq!(ass_core::serialize_ass(app.shell.doc.script()), before);
        assert_eq!(app.shell.dialogs.blur_sampled_sigma, None);
    }

    let opts = align_to_video::AlignOptions::default();
    assert!(
        app.apply_align_to_video(1, 1, opts, None).is_err(),
        "{label}: apply_align_to_video must refuse without video"
    );

    // Transform Framerate in video VFR mode must refuse without video or timecodes.
    app.shell.dialogs.transform_fps.use_video_vfr_input = true;
    assert!(
        app.execute_command("dialog/transform_framerate/apply")
            .is_err(),
        "{label}: VFR transform framerate must refuse without video/timecodes"
    );
    app.shell.dialogs.transform_fps.use_video_vfr_input = false;

    // TPP keyframe snapping must NOT see the 2x2 placeholder's fake keyframe 0.
    app.shell.dialogs.models.tpp.enable_lead_in = false;
    app.shell.dialogs.models.tpp.enable_lead_out = false;
    app.shell.dialogs.models.tpp.enable_adjacent = false;
    app.shell.dialogs.models.tpp.enable_keyframes = true;
    app.shell.dialogs.models.tpp.kf_start_before_ms = 2000;
    app.shell.dialogs.models.tpp.kf_start_after_ms = 2000;
    app.execute_command("dialog/tpp/apply")
        .expect("tpp without video");
    assert_eq!(
        ass_core::serialize_ass(app.shell.doc.script()),
        before,
        "{label}: TPP must not snap to placeholder keyframe 0 without video or keyframes"
    );
}

/// W22: with no video loaded (fresh session or after Close Video), video-dependent commands must
/// leave the script and video-only dialogs untouched and say "No video loaded".
#[test]
fn w22_video_commands_without_video_leave_script_untouched() {
    let check = |app: &mut EditorApp, label: &str| {
        assert!(app.shell.playback.is_none(), "{label}: no video expected");
        app.select_line(0);
        let before = ass_core::serialize_ass(app.shell.doc.script());
        assert_no_video_direct_commands(app, label, &before);
        assert_no_video_palette_err_and_dialogs(app, label, &before);
    };

    let mut fresh = EditorApp::new_without_demo_media(sample_script());
    check(&mut fresh, "fresh session");

    let mut closed = EditorApp::new(sample_script());
    closed.attach_video_provider(Box::new(DummyVideoProvider::new(64, 64, 20, 2)), None);
    closed
        .execute_command("video/details")
        .expect("open details");
    assert_eq!(closed.shell.dialogs.open, Some(ActiveDialog::VideoDetails));
    closed.execute_command("video/close").expect("close video");
    assert_eq!(
        closed.shell.dialogs.open, None,
        "Close Video must dismiss stale VideoDetails dialog"
    );
    check(&mut closed, "after Close Video");
}

/// W22: a queued dialog action cannot target placeholder media after Close Video.
#[test]
fn w22_stale_video_actions_leave_new_dialog_and_markers_intact() {
    for cmd in [
        "dialog/jump_to/apply",
        "dialog/mismatch/resample",
        "dialog/mismatch/header_only",
    ] {
        let mut app = EditorApp::new_without_demo_media(sample_script());
        app.select_line(1);
        app.attach_video_provider(Box::new(DummyVideoProvider::new(64, 64, 100, 2)), None);
        app.execute_command("video/jump").expect("open jump");
        app.shell.dialogs.models.jump_to.frame = 30;
        app.execute_command("video/close").expect("close");
        assert_eq!(app.shell.dialogs.open, None);
        let before = ass_core::serialize_ass(app.shell.doc.script());
        app.shell.dialogs.open = Some(ActiveDialog::Preferences);
        app.execute_command(cmd).expect("stale action");
        assert_eq!(app.shell.audio.video_marker_ms, None, "{cmd}");
        assert_eq!(app.shell.doc.active_line(), Some(1), "{cmd}");
        assert_eq!(ass_core::serialize_ass(app.shell.doc.script()), before);
        assert_eq!(
            app.shell.dialogs.open,
            Some(ActiveDialog::Preferences),
            "{cmd}"
        );
        assert_eq!(app.shell.status_message, "No video loaded", "{cmd}");
    }
}

/// W22: an unavailable command is a no-op, even in the middle of a typing session.
#[test]
fn w22_rejected_align_preserves_uncommitted_text() {
    let mut app = EditorApp::new_without_demo_media(sample_script());
    app.select_line(0);
    app.shell.set_locale(i18n_catalog::Locale::Vi);
    app.shell
        .doc
        .amend_text(0, "typing", "Draft")
        .expect("amend");
    let undo_before = app.shell.doc.undo_len();
    let before = ass_core::serialize_ass(app.shell.doc.script());
    app.execute_command("video/align")
        .expect("align without video");
    assert_eq!(app.shell.status_message, "Chưa nạp video");
    assert_eq!(app.shell.doc.amended_text_line(), Some((0, "Draft")));
    assert_eq!(app.shell.doc.undo_len(), undo_before);
    assert_eq!(ass_core::serialize_ass(app.shell.doc.script()), before);
}

/// W22: external keyframes / timecodes files without video still unlock their respective tools.
#[test]
fn w22_external_keyframes_and_timecodes_work_without_video() {
    let mut kf_only = EditorApp::new_without_demo_media(sample_script());
    kf_only.select_line(0);
    let dir = tempfile::tempdir().expect("timing files");
    let ctx = egui::Context::default();
    let kf = dir.path().join("cuts.keyframes.txt");
    std::fs::write(&kf, "# keyframe format v1\nfps 23.976\n0\n48\n96\n").expect("write cuts");
    kf_only.open_any(&kf, &ctx).expect("open keyframes");
    assert!(kf_only.shell.playback.is_none());
    kf_only
        .execute_command("time/snap/scene")
        .expect("snap to loaded keyframes");
    let ev0 = kf_only.shell.doc.script().events().next().expect("ev0");
    assert_eq!(ev0.start().as_cs(), 0);
    assert!(ev0.end().as_cs() > 100);

    let mut tc_only = EditorApp::new_without_demo_media(sample_script());
    tc_only.select_line(0);
    let tc = dir.path().join("timeline.timecodes.txt");
    let mut timeline = String::from("# timecode format v2\n");
    for frame in 0..=160 {
        timeline.push_str(&(frame * 40).to_string());
        timeline.push('\n');
    }
    std::fs::write(&tc, timeline).expect("write timecodes");
    tc_only.open_any(&tc, &ctx).expect("open timecodes");
    assert!(tc_only.shell.playback.is_none());
    tc_only
        .execute_command("edit/line/duplicate/shift")
        .expect("duplicate/shift with loaded timecodes");
    assert_eq!(tc_only.shell.doc.script().events().count(), 4);
    let shifted = tc_only.shell.doc.script().events().nth(1).expect("copy");
    // 25 fps, shifted from frames 25..=49 to 26..=50. ASS boundaries are midpoints.
    assert_eq!(shifted.start().as_cs(), 102);
    assert_eq!(shifted.end().as_cs(), 202);
    for app in [&mut kf_only, &mut tc_only] {
        let before = ass_core::serialize_ass(app.shell.doc.script());
        app.execute_command("video/align")
            .expect("align without video");
        assert_eq!(app.shell.status_message, "No video loaded");
        assert_eq!(ass_core::serialize_ass(app.shell.doc.script()), before);
    }
}
