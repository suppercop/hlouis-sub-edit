use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use ass_core::ScriptFile;
use automation4::{AutomationHost, AutomationSandboxPolicy, AutomationVideoContext};

#[test]
fn h23_vfr_ms_from_frame_and_frame_from_ms_extrapolate_and_saturate() {
    // 4-frame VFR table (indices 0..=3) at nominal 24 fps (41.67 ms/frame).
    let vfr = AutomationVideoContext {
        width: 1920,
        height: 1080,
        aspect_ratio: 16.0 / 9.0,
        aspect_ratio_type: 0,
        fps_num: 24,
        fps_den: 1,
        frame_times_ms: vec![0, 40, 85, 125],
        keyframes: vec![0],
    };

    // Inside table: exact timestamps.
    assert_eq!(vfr.ms_from_frame(0), 0);
    assert_eq!(vfr.ms_from_frame(3), 125);

    // At and past the end of the table: must extrapolate using FPS rather than clamping to 125.
    // Frame 4 is 1 frame past index 3: 125 + round(1000 / 24) = 125 + 42 = 167.
    assert_eq!(vfr.ms_from_frame(4), 167);
    assert!(
        vfr.ms_from_frame(4) > vfr.ms_from_frame(3),
        "ms_from_frame(N) must exceed ms_from_frame(N-1)"
    );
    // Frame 27 is 24 frames past index 3: 125 + 1000 = 1125.
    assert_eq!(vfr.ms_from_frame(27), 1125);

    // frame_from_ms past the last timestamp must extrapolate instead of clamping to 3.
    assert_eq!(vfr.frame_from_ms(125), 3);
    assert_eq!(vfr.frame_from_ms(167), 4);
    assert_eq!(vfr.frame_from_ms(1125), 27);

    // Negative frames/timestamps clamp to 0.
    assert_eq!(vfr.ms_from_frame(-1), 0);
    assert_eq!(vfr.ms_from_frame(i64::MIN), 0);
    assert_eq!(vfr.frame_from_ms(-1), 0);
    assert_eq!(vfr.frame_from_ms(i64::MIN), 0);

    // Huge frames/timestamps saturate instead of wrapping or falling back to frame 0.
    let huge_ms = vfr.ms_from_frame(i64::MAX);
    assert_eq!(huge_ms, i64::MAX);
    let huge_frame = vfr.frame_from_ms(i64::MAX);
    assert!(huge_frame > 1_000_000_000);

    // VFR table with fps_num = 0 derives nominal FPS from timestamps when len >= 2.
    let vfr_derived = AutomationVideoContext {
        width: 1280,
        height: 720,
        aspect_ratio: 16.0 / 9.0,
        aspect_ratio_type: 0,
        fps_num: 0,
        fps_den: 0,
        frame_times_ms: vec![0, 50, 100], // 20 fps -> 50 ms/frame
        keyframes: vec![0],
    };
    assert_eq!(vfr_derived.ms_from_frame(3), 150);
    assert_eq!(vfr_derived.frame_from_ms(150), 3);
}

#[test]
fn h17_background_macro_runner_drop_is_nonblocking_and_worker_finishes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script_path = dir.path().join("slow_init.lua");
    let lua_src = r#"
script_name = "Slow Init Macro"
aegisub.register_macro("SlowInit", "desc", function(subs, sel)
    return sel
end)
"#;
    std::fs::write(&script_path, lua_src).expect("write lua");

    let mut host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    host.load_script(&script_path).expect("load macro");
    let macro_id = host.macros()[0].macro_id.clone();
    let script = ScriptFile::default();

    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let worker_finished = Arc::new(AtomicBool::new(false));
    let worker_finished_bg = Arc::clone(&worker_finished);

    let runner = host
        .start_macro_background(
            &macro_id,
            &script,
            &[],
            None,
            None,
            None,
            None,
            None,
            Some(Box::new(move || {
                let _ = started_tx.send(());
                std::thread::sleep(Duration::from_millis(80));
                worker_finished_bg.store(true, Ordering::SeqCst);
                None
            })),
        )
        .expect("start background macro");

    // Wait until the worker thread is actively busy inside extents_factory.
    started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("worker started");

    let drop_start = Instant::now();
    drop(runner);
    let drop_elapsed = drop_start.elapsed();

    assert!(
        drop_elapsed < Duration::from_millis(8),
        "BackgroundMacroRunner::drop blocked for {drop_elapsed:?} (must be < 8 ms)"
    );

    // Worker must still run to completion without being lost.
    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while !worker_finished.load(Ordering::SeqCst) && Instant::now() < wait_deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        worker_finished.load(Ordering::SeqCst),
        "worker thread did not finish after runner drop"
    );
}
