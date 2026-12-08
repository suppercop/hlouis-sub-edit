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
    let cuts = [24u32, 60, 100];
    let dummy =
        DummyVideoProvider::new_with_scene_cuts(64, 64, 130, &cuts, Some("dummy-ep01".to_owned()));
    app.attach_video_provider(Box::new(dummy), None);
    assert!(!app.scene_detect.is_active());
    assert!(!app.scene_detect.is_running());
    assert_eq!(app.shell.loaded_keyframes, vec![0]);

    // 2. Toggle ON via command: progressive arrival finds all cuts and updates playback + audio markers.
    app.execute_command("video/scene_detection/toggle")
        .expect("toggle on");
    assert!(app.shell.settings.video.scene_detection);
    assert!(
        wait_for_scene_detect(&mut app),
        "scene detect should finish"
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

    // 3. Toggle OFF: cancels and restores provider keyframes; toggle back ON: instant cache hit.
    app.execute_command("video/scene_detection/toggle")
        .expect("toggle off");
    assert!(!app.shell.settings.video.scene_detection);
    assert!(!app.scene_detect.is_active());
    assert_eq!(app.shell.loaded_keyframes, vec![0]);

    app.execute_command("video/scene_detection/toggle")
        .expect("toggle on again");
    assert!(app.scene_detect.is_completed());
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
