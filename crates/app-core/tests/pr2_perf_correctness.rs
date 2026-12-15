//! Regression tests for PR2 perf & correctness fixes:
//! 1. Subtitle push policy (full script once on playback start, zero pushes per frame while
//!    playing, transitive ASS collision closure in fast snippets, rounded `frame_cs`).
//! 2. `DummyVideoProvider` zero-copy prefetch cache.
//! 3. Off-UI-thread `AutosaveWorker` in `EditorApp::poll_autosave` with atomic on-disk format.

use app_core::EditorApp;
use app_core::media::{DummyVideoProvider, VideoProvider};
use ass_core::{AssEvent, AssTime, ScriptFile, parse_ass};
use playback::Clock;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::tempdir;

struct StepClock(AtomicU64);
impl StepClock {
    fn new(ns: u64) -> Self {
        Self(AtomicU64::new(ns))
    }
    fn advance_ms(&self, ms: u64) {
        self.0.fetch_add(ms * 1_000_000, Ordering::Relaxed);
    }
}
impl Clock for StepClock {
    fn now_ns(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

struct SpyVideo {
    inner: DummyVideoProvider,
    pushes: Arc<Mutex<Vec<(u64, String)>>>,
}

impl VideoProvider for SpyVideo {
    fn width(&self) -> u32 {
        self.inner.width()
    }
    fn height(&self) -> u32 {
        self.inner.height()
    }
    fn frame_count(&self) -> u32 {
        self.inner.frame_count()
    }
    fn timecodes(&self) -> &keyframes::Timecodes {
        self.inner.timecodes()
    }
    fn keyframes(&self) -> &[u32] {
        self.inner.keyframes()
    }
    fn frame_rgba(&self, frame: u32) -> Option<&[u8]> {
        self.inner.frame_rgba(frame)
    }
    fn prefetch_frame(&mut self, frame: u32) {
        self.inner.prefetch_frame(frame);
    }
    fn set_subtitles(&mut self, ass_text: String) {
        self.inner.set_subtitles(ass_text.clone());
        let ep = self.inner.last_subtitle_epoch();
        self.pushes.lock().expect("lock").push((ep, ass_text));
    }
    fn set_subtitles_with_epoch(&mut self, ass_text: String, epoch: u64) {
        self.inner.set_subtitles_with_epoch(ass_text.clone(), epoch);
        self.pushes.lock().expect("lock").push((epoch, ass_text));
    }
    fn last_subtitle_epoch(&self) -> u64 {
        self.inner.last_subtitle_epoch()
    }
}

fn large_script(lines: usize) -> ScriptFile {
    let mut raw = String::from(
        "[Script Info]\n\
         ScriptType: v4.00+\n\
         PlayResX: 1920\n\
         PlayResY: 1080\n\n\
         [V4+ Styles]\n\
         Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
         [Events]\n\
         Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    // Transitive collision chain at frame_cs = 200 (2.00s):
    // Line D (0.20..0.60) overlaps Line C (0.50..1.50), which overlaps Line B (1.00..3.00).
    // Line B is active at 2.00s; neither C nor D overlaps 2.00s directly, yet both affect B's slot.
    raw.push_str("Dialogue: 0,0:00:00.20,0:00:00.60,Default,,0,0,0,,LineD_root\n");
    raw.push_str("Dialogue: 0,0:00:00.50,0:00:01.50,Default,,0,0,0,,LineC_mid\n");
    raw.push_str("Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,LineB_active\n");
    // Unrelated line that ended at 0.20s (touching D's start) must NOT be pulled in.
    raw.push_str("Dialogue: 0,0:00:00.00,0:00:00.20,Default,,0,0,0,,LineE_before\n");
    for i in 4..lines {
        let s = i * 4;
        let e = s + 2;
        let _ = writeln!(
            raw,
            "Dialogue: 0,0:{:02}:{:02}.00,0:{:02}:{:02}.00,Default,,0,0,0,,Filler_{i}",
            s / 60,
            s % 60,
            e / 60,
            e % 60
        );
    }
    parse_ass(&raw).value
}

#[test]
fn subtitle_push_full_once_on_play_never_per_frame_and_snippet_keeps_transitive_collisions() {
    let mut app = EditorApp::new(large_script(120));
    let pushes = Arc::new(Mutex::new(Vec::new()));
    app.video = Box::new(SpyVideo {
        inner: DummyVideoProvider::new(64, 36, 2400, 12),
        pushes: Arc::clone(&pushes),
    });
    let ctx = egui::Context::default();
    let clock = StepClock::new(0);

    // 1. Transitive collision closure in both public snippet API and fast cached snippet path.
    let pub_snippet = app.render_ass_snippet_for_time_cs(200);
    assert!(pub_snippet.contains("LineB_active"));
    assert!(pub_snippet.contains("LineC_mid"));
    assert!(pub_snippet.contains("LineD_root"));
    assert!(!pub_snippet.contains("LineE_before"));
    assert!(!pub_snippet.contains("Filler_50"));

    // 2. Initial frame pushes full script once; paused frame seeks without doc edits push 0 times.
    app.media_post_show(&ctx, &clock);
    assert_eq!(pushes.lock().expect("lock").len(), 1);
    assert!(pushes.lock().expect("lock")[0].1.contains("Filler_119"));

    for f in [10u32, 50, 120, 300] {
        app.shell.playback.as_mut().expect("pb").seek_frame(f);
        app.media_post_show(&ctx, &clock);
    }
    assert_eq!(
        pushes.lock().expect("lock").len(),
        1,
        "paused seeks without doc edits must not re-push when renderer has full script"
    );

    // 3. Paused edit pushes a fast snippet immediately (including transitive collisions).
    app.shell.playback.as_mut().expect("pb").seek_frame(48); // ~2002 ms -> 200 cs
    app.shell
        .doc
        .amend_text(2, "typing", "LineB_edited")
        .expect("amend");
    app.media_post_show(&ctx, &clock);
    assert_eq!(pushes.lock().expect("lock").len(), 2);
    {
        let log = pushes.lock().expect("lock");
        let last = &log[1].1;
        assert!(last.contains("LineB_edited"));
        assert!(last.contains("LineC_mid"));
        assert!(last.contains("LineD_root"));
        assert!(!last.contains("Filler_119"));
    }

    // 4. Starting playback pushes the full script ONCE, then advancing 30 frames pushes 0 times.
    app.play_range(0, 5_000, &clock);
    app.media_post_show(&ctx, &clock);
    assert_eq!(pushes.lock().expect("lock").len(), 3);
    assert!(
        pushes.lock().expect("lock")[2].1.contains("Filler_119"),
        "playback start must push the full script once"
    );

    for _ in 0..30 {
        clock.advance_ms(42);
        if let Some(pb) = app.shell.playback.as_mut() {
            let _ = pb.tick(&clock, &mut []);
        }
        app.media_post_show(&ctx, &clock);
    }
    assert_eq!(
        pushes.lock().expect("lock").len(),
        3,
        "playback frames must never re-push subtitles when document did not change"
    );
}

#[test]
fn subtitle_push_rounds_frame_cs_instead_of_truncating() {
    let mut script = large_script(120);
    // Add a line starting at exactly 0:00:01.00 (100 cs = 1000 ms).
    script.ensure_events_section_mut().insert_event(
        0,
        AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(150),
            "RoundedBoundaryLine",
        ),
    );
    let mut app = EditorApp::new(script);
    let pushes = Arc::new(Mutex::new(Vec::new()));
    app.video = Box::new(SpyVideo {
        inner: DummyVideoProvider::new(64, 36, 2400, 12),
        pushes: Arc::clone(&pushes),
    });
    let ctx = egui::Context::default();
    let clock = StepClock::new(0);

    // Seek to frame 24 at 23.976 fps -> current_time_ms = 1001 ms, or construct a 998 ms VFR frame.
    let tc = keyframes::Timecodes::from_vfr_ms(vec![0, 998, 2000]).expect("vfr");
    app.shell.attach_video(tc, 3, vec![0], 64, 36);
    app.shell.playback.as_mut().expect("pb").seek_frame(1); // 998 ms -> rounds to 100 cs (truncation gave 99 cs)
    app.media_post_show(&ctx, &clock);
    app.shell
        .doc
        .amend_text(0, "typing", "RoundedBoundaryLine_edited")
        .expect("amend");
    app.media_post_show(&ctx, &clock);

    let log = pushes.lock().expect("lock");
    let last = &log.last().expect("push").1;
    assert!(
        last.contains("RoundedBoundaryLine_edited"),
        "998 ms frame must round to 100 cs and include the 0:00:01.00 line in the fast snippet"
    );
}

#[test]
fn dummy_video_provider_prefetch_shares_ring_buffers_without_cloning() {
    let mut v = DummyVideoProvider::new(320, 180, 2000, 8);
    let ring0_ptr = v.frame_rgba(0).expect("ring0").as_ptr();
    v.prefetch_frame(8); // maps to ring index 0
    assert!(v.is_prefetched(8));
    let prefetched_ptr = v.frame_rgba(8).expect("prefetched").as_ptr();
    assert_eq!(
        ring0_ptr, prefetched_ptr,
        "prefetched frame must borrow the pre-baked ring buffer rather than cloning 225 KiB"
    );
}

#[test]
fn poll_autosave_runs_off_ui_thread_and_writes_recoverable_atomic_snapshot() {
    let dir = tempdir().expect("tempdir");
    let autosave_dir = dir.path().join("autosave");
    let mut app = EditorApp::new_without_demo_media(large_script(10));
    app.autosave_cfg.autosave_dir.clone_from(&autosave_dir);
    app.autosave_cfg.max_keep = 2;
    "episode_09.ass".clone_into(&mut app.shell.script_name);
    app.shell.autosave_interval_ns = 1_000;

    app.shell
        .doc
        .amend_text(0, "edit", "Async autosaved line")
        .expect("amend");
    assert!(app.shell.doc.is_autosave_dirty());

    // Enqueues on AutosaveWorker and returns without blocking on disk write/fsync.
    let _ = app.poll_autosave(2_000).expect("enqueue autosave");
    let saved_path = app
        .flush_autosave()
        .expect("flush autosave")
        .expect("autosave path");
    assert!(saved_path.exists());
    assert!(!app.shell.doc.is_autosave_dirty());

    let content = std::fs::read_to_string(&saved_path).expect("read autosave");
    assert!(content.contains("Async autosaved line"));

    // Verify the written file follows the exact crash-recovery naming format.
    let mut fresh = EditorApp::new_without_demo_media(ScriptFile::new_default());
    fresh.autosave_cfg.autosave_dir = autosave_dir;
    "episode_09.ass".clone_into(&mut fresh.shell.script_name);
    // The writer still owns this snapshot. Only an orphan should be offered.
    assert_eq!(fresh.check_crash_recovery(), 0);
    drop(app);
    assert_eq!(fresh.check_crash_recovery(), 1);
}
