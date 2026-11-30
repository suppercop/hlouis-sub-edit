//! End-to-end integration test for Stage-1 timing provenance wiring, undo/redo consistency,
//! and Stage-2 reconciliation banner -> single-undo Update -> Ctrl+Z restore.

use app_core::media::{MediaEvent, VideoMeta};
use app_core::{EditorApp, build_demo_script};
use ass_core::AssTime;
use ass_tools::{KeyframeSnapConfig, TppOptions};
use keyframes::{TimeType, Timecodes};

const FRAME_23976_NS: i64 = 41_708_333;

fn vfr_timecodes(frames: usize, start_ns: i64) -> Timecodes {
    let ms: Vec<i64> = (0..frames)
        .map(|i| {
            let ns = start_ns + i64::try_from(i).expect("i") * FRAME_23976_NS;
            (ns + 500_000) / 1_000_000
        })
        .collect();
    Timecodes::from_vfr_ms(ms).expect("vfr")
}

fn video_meta(tc: Timecodes, frame_count: u32, keyframes: Vec<u32>) -> VideoMeta {
    VideoMeta {
        width: 1280,
        height: 720,
        frame_count,
        timecodes: tc,
        keyframes,
        sar: (1, 1),
    }
}

/// 5 lines: 0 snapped via `time/snap/start_video` at keyframe 24, 1 near keyframe 48 (snapped
/// via `apply_tpp`), 2 snapped via audio keyframe snap + `audio/commit` at keyframe 72, 3 snapped
/// at keyframe 96 and then UNDONE (must not appear in banner), 4 manual non-keyframe
/// `audio/commit` (must never be touched).
fn seed_script() -> ass_core::ScriptFile {
    let mut script = build_demo_script(5);
    let sec = script.events_section_mut().expect("events");
    for (idx, (start_cs, end_cs)) in [(50, 250), (195, 350), (260, 450), (360, 550), (500, 650)]
        .into_iter()
        .enumerate()
    {
        let ev = sec.get_event_mut(idx).expect("event");
        ev.set_start(AssTime::from_cs(start_cs));
        ev.set_end(AssTime::from_cs(end_cs));
    }
    script
}

fn event_starts(app: &EditorApp) -> Vec<AssTime> {
    app.shell
        .doc
        .script()
        .events()
        .map(ass_core::AssEvent::start)
        .collect()
}

#[test]
fn stage1_snap_three_lines_verified_1frame_offset_banner_update_and_single_undo() {
    let mut app = EditorApp::new_without_demo_media(seed_script());
    let keyframes = vec![0, 24, 48, 72, 96, 120];
    let tc1 = vfr_timecodes(200, 0);

    // 1. Stage-1 open: VideoReady followed by Stage-1 packet map (verified = false).
    let meta_s1 = video_meta(tc1.clone(), 200, keyframes.clone());
    app.handle_media_event(MediaEvent::VideoReady(meta_s1.clone()));
    app.handle_media_event(MediaEvent::VideoRefined {
        meta: meta_s1,
        position: None,
        verified: false,
    });
    assert!(app.stage1_tracker.is_active());

    // 2a. Line 0: snap Start to current video frame (keyframe 24).
    app.shell.doc.set_selection(Some(0), &[0]);
    app.shell
        .playback
        .as_mut()
        .expect("playback")
        .seek_frame(24);
    app.execute_command("time/snap/start_video")
        .expect("snap start_video");

    // 2b. Line 1: TPP keyframe snap onto keyframe 48.
    let kf48_cs = tc1.frame_to_time_cs(48, TimeType::Start);
    let kf_cs_table = [kf48_cs];
    app.apply_tpp(TppOptions {
        keyframes: Some(KeyframeSnapConfig {
            keyframes_cs: &kf_cs_table,
            start_before_ms: 100,
            start_after_ms: 100,
            end_before_ms: 0,
            end_after_ms: 0,
        }),
        ..TppOptions::default()
    })
    .expect("apply_tpp");

    // 2c. Line 2: audio drag snapped to keyframe 72, then `audio/commit`.
    let audio_kf_ms = tc1.frame_to_time_ms(72, TimeType::Start);
    app.shell.doc.set_selection(Some(2), &[2]);
    app.shell.audio.active_selection.start_ms = audio_kf_ms;
    app.shell.audio.active_selection.end_ms = 4_500;
    app.shell.audio.start_snapped_keyframe_ms = Some(audio_kf_ms);
    app.shell.audio.end_snapped_keyframe_ms = None;
    app.execute_command("audio/commit")
        .expect("audio/commit kf72");

    // 2d. Line 3: snap to keyframe 96, then Ctrl+Z undo -> tracker must drop Line 3.
    app.shell.doc.set_selection(Some(3), &[3]);
    app.shell
        .playback
        .as_mut()
        .expect("playback")
        .seek_frame(96);
    app.execute_command("time/snap/start_video")
        .expect("snap line 3");
    app.execute_command("edit/undo").expect("undo line 3 snap");

    // 2e. Line 4: manual audio timing NOT snapped to a keyframe -> must never be reconciled.
    app.shell.doc.set_selection(Some(4), &[4]);
    app.shell.audio.active_selection.start_ms = 5_100;
    app.shell.audio.active_selection.end_ms = 6_500;
    app.shell.audio.start_snapped_keyframe_ms = None;
    app.shell.audio.end_snapped_keyframe_ms = None;
    app.execute_command("audio/commit")
        .expect("audio/commit manual");

    let stage1_starts: Vec<AssTime> = event_starts(&app);

    // 3. Stage-2 verified map swaps in with a 1-frame (+41.7 ms) global offset.
    let tc2 = vfr_timecodes(200, FRAME_23976_NS);
    let meta_s2 = video_meta(tc2.clone(), 200, keyframes);
    app.handle_media_event(MediaEvent::VideoRefined {
        meta: meta_s2,
        position: None,
        verified: true,
    });

    // 4. Banner shows 3 lines (0, 1, 2); script is NOT silently modified yet.
    let proposal = app.pending_reconcile.as_ref().expect("banner proposal");
    assert_eq!(proposal.line_count(), 3);
    let before_update: Vec<AssTime> = event_starts(&app);
    assert_eq!(before_update, stage1_starts);

    // 5. Clicking Update applies all 3 in a single undo step.
    let res = app
        .accept_reconciliation()
        .expect("accept")
        .expect("result");
    assert_eq!(res.applied, 3);
    assert_eq!(res.skipped_stale, 0);
    assert_eq!(res.affected_rows, vec![0, 1, 2]);
    assert!(app.pending_reconcile.is_none());

    let sec = app.shell.doc.script().events_section().expect("sec");
    assert_eq!(
        sec.get_event(0).expect("e0").start(),
        AssTime::from_cs(tc2.frame_to_time_cs(24, TimeType::Start))
    );
    assert_eq!(
        sec.get_event(1).expect("e1").start(),
        AssTime::from_cs(tc2.frame_to_time_cs(48, TimeType::Start))
    );
    assert_eq!(
        sec.get_event(2).expect("e2").start(),
        AssTime::from_cs(tc2.frame_to_time_cs(72, TimeType::Start))
    );
    // Undone line 3 and manual audio line 4 remain untouched.
    assert_eq!(sec.get_event(3).expect("e3").start(), stage1_starts[3]);
    assert_eq!(sec.get_event(4).expect("e4").start(), stage1_starts[4]);

    // 6. Single Ctrl+Z restores all 3 lines to their Stage-1 timings.
    app.execute_command("edit/undo")
        .expect("undo reconciliation");
    let after_undo: Vec<AssTime> = event_starts(&app);
    assert_eq!(after_undo, stage1_starts);
}

#[test]
fn duplicate_line_keeps_original_reconciliation_and_does_not_misaddress_duplicate() {
    let mut app = EditorApp::new_without_demo_media(seed_script());
    let keyframes = vec![0, 24, 48, 72, 96, 120];
    let tc1 = vfr_timecodes(200, 0);
    let meta_s1 = video_meta(tc1, 200, keyframes.clone());
    app.handle_media_event(MediaEvent::VideoReady(meta_s1.clone()));
    app.handle_media_event(MediaEvent::VideoRefined {
        meta: meta_s1,
        position: None,
        verified: false,
    });

    // Snap line 0 to keyframe 24.
    app.shell.doc.set_selection(Some(0), &[0]);
    app.shell.playback.as_mut().expect("pb").seek_frame(24);
    app.execute_command("time/snap/start_video").expect("snap");

    // Duplicate line 0 -> line 1 must receive a distinct stable_id.
    app.execute_command("edit/line/duplicate").expect("dup");
    let sec = app.shell.doc.script().events_section().expect("sec");
    assert_ne!(
        sec.get_event(0).expect("e0").stable_id(),
        sec.get_event(1).expect("e1").stable_id()
    );

    // User edits duplicate (line 1) manually via audio commit.
    app.shell.doc.set_selection(Some(1), &[1]);
    app.shell.audio.active_selection.start_ms = 1_500;
    app.shell.audio.active_selection.end_ms = 2_500;
    app.shell.audio.start_snapped_keyframe_ms = None;
    app.execute_command("audio/commit").expect("commit dup");

    // Stage 2 swaps in with +2 frame offset -> line 0 MUST still reconcile, line 1 untouched.
    let tc2 = vfr_timecodes(200, 2 * FRAME_23976_NS);
    app.handle_media_event(MediaEvent::VideoRefined {
        meta: video_meta(tc2.clone(), 200, keyframes),
        position: None,
        verified: true,
    });
    let prop = app.pending_reconcile.as_ref().expect("proposal");
    assert_eq!(prop.line_count(), 1);
    assert_eq!(prop.frame_range_label(), "2");
    let res = app.accept_reconciliation().expect("accept").expect("res");
    assert_eq!(res.applied, 1);
    assert_eq!(res.affected_rows, vec![0]);
    let sec = app.shell.doc.script().events_section().expect("sec");
    assert_eq!(
        sec.get_event(0).expect("e0").start(),
        AssTime::from_cs(tc2.frame_to_time_cs(24, TimeType::Start))
    );
    assert_eq!(sec.get_event(1).expect("e1").start(), AssTime::from_cs(150));
}

#[test]
fn undo_text_amend_does_not_drop_earlier_stage1_snap() {
    let mut app = EditorApp::new_without_demo_media(seed_script());
    let keyframes = vec![0, 24, 48, 72, 96, 120];
    let tc1 = vfr_timecodes(200, 0);
    let meta_s1 = video_meta(tc1, 200, keyframes.clone());
    app.handle_media_event(MediaEvent::VideoReady(meta_s1.clone()));
    app.handle_media_event(MediaEvent::VideoRefined {
        meta: meta_s1,
        position: None,
        verified: false,
    });

    // Snap line 0 to keyframe 24.
    app.shell.doc.set_selection(Some(0), &[0]);
    app.shell.playback.as_mut().expect("pb").seek_frame(24);
    app.execute_command("time/snap/start_video").expect("snap");

    // Type text via amend_text, then Ctrl+Z ONCE to undo only the typing.
    app.shell
        .doc
        .amend_text(0, "typing", "Edited text")
        .expect("amend");
    app.execute_command("edit/undo").expect("undo typing");

    // Stage 2 swaps in -> line 0 is still snapped and MUST be proposed.
    let tc2 = vfr_timecodes(200, FRAME_23976_NS);
    app.handle_media_event(MediaEvent::VideoRefined {
        meta: video_meta(tc2, 200, keyframes),
        position: None,
        verified: true,
    });
    let prop = app
        .pending_reconcile
        .as_ref()
        .expect("proposal must survive text undo");
    assert_eq!(prop.line_count(), 1);
}

#[test]
fn snap_start_past_end_tracks_clamped_end_and_refined_swap_repushes_snippet() {
    use app_core::media::{DummyVideoProvider, VideoProvider};
    use std::sync::{Arc, Mutex};

    struct PushSpy {
        inner: DummyVideoProvider,
        pushes: Arc<Mutex<Vec<String>>>,
    }
    impl VideoProvider for PushSpy {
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
        fn request_frame(&mut self, frame: u32) {
            self.inner.request_frame(frame);
        }
        fn set_subtitles(&mut self, ass_text: String) {
            self.pushes.lock().expect("lock").push(ass_text);
        }
        fn frame_rgba(&self, frame: u32) -> Option<&[u8]> {
            self.inner.frame_rgba(frame)
        }
    }
    struct ZeroClock;
    impl playback::Clock for ZeroClock {
        fn now_ns(&self) -> u64 {
            0
        }
    }

    let mut app = EditorApp::new_without_demo_media(seed_script());
    let pushes = Arc::new(Mutex::new(Vec::new()));
    app.video = Box::new(PushSpy {
        inner: DummyVideoProvider::new(320, 180, 200, 24),
        pushes: Arc::clone(&pushes),
    });
    let keyframes = vec![0, 24, 48, 72, 96, 120];
    let tc1 = vfr_timecodes(200, 0);
    let meta_s1 = video_meta(tc1, 200, keyframes.clone());
    app.handle_media_event(MediaEvent::VideoReady(meta_s1.clone()));
    app.handle_media_event(MediaEvent::VideoRefined {
        meta: meta_s1,
        position: None,
        verified: false,
    });

    // Snap line 0's End to keyframe 24, then snap Start to keyframe 96 (clamping End to 96 too).
    app.shell.doc.set_selection(Some(0), &[0]);
    app.shell.playback.as_mut().expect("pb").seek_frame(24);
    app.execute_command("time/snap/end_video")
        .expect("snap end");
    app.shell.playback.as_mut().expect("pb").seek_frame(96);
    app.execute_command("time/snap/start_video")
        .expect("snap start past end");

    // Push initial subtitle snippet while paused at frame 96.
    let ctx = egui::Context::default();
    app.media_post_show(&ctx, &ZeroClock);
    let count_before_swap = pushes.lock().expect("lock").len();

    // Stage 2 swaps in with +2 frame offset while paused.
    let tc2 = vfr_timecodes(200, 2 * FRAME_23976_NS);
    app.handle_media_event(MediaEvent::VideoRefined {
        meta: video_meta(tc2.clone(), 200, keyframes),
        position: None,
        verified: true,
    });
    // Refined swap must invalidate last_snippet_frame_cs so media_post_show re-pushes.
    app.media_post_show(&ctx, &ZeroClock);
    assert!(pushes.lock().expect("lock").len() > count_before_swap);

    // Both Start and clamped End must reconcile cleanly.
    let prop = app.pending_reconcile.as_ref().expect("proposal");
    assert_eq!(prop.line_count(), 1);
    assert!(prop.updates[0].new_start.is_some());
    assert!(prop.updates[0].new_end.is_some());
    let res = app.accept_reconciliation().expect("accept").expect("res");
    assert_eq!(res.applied, 1);
    let e0 = app
        .shell
        .doc
        .script()
        .events_section()
        .expect("sec")
        .get_event(0)
        .expect("e0");
    assert!(e0.end() >= e0.start());
    assert_eq!(
        e0.start(),
        AssTime::from_cs(tc2.frame_to_time_cs(96, TimeType::Start))
    );
}
