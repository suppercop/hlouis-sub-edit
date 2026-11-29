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
