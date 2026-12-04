//! Integration tests for live dynamic `end_ms` synchronization during `Play current line`
//! (Item #11) and `Auto-commit changes` default + persistence (Item #10).

#![forbid(unsafe_code)]

use app_core::EditorApp;
use app_core::media::{AudioProvider, WavAudioProvider};
use ass_core::{AssEvent, AssTime, ScriptFile};
use audio_peaks::PeakBucket;
use playback::Clock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::tempdir;
use timing_controller::{PlayRangeKind, TimeRangeMs};
use ui_audio::AudioPanelAction;
use ui_video::VideoPanelAction;

#[derive(Clone)]
struct SharedClock(Arc<AtomicU64>);

impl SharedClock {
    fn new(ns: u64) -> Self {
        Self(Arc::new(AtomicU64::new(ns)))
    }

    fn advance_ms(&self, ms: u64) {
        self.0.fetch_add(ms * 1_000_000, Ordering::Relaxed);
    }
}

impl Clock for SharedClock {
    fn now_ns(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

#[derive(Default)]
struct SpyAudioState {
    playing: bool,
    start_ms: i64,
    end_ms: i64,
    started_ns: u64,
    play_calls: Vec<(i64, i64)>,
    set_end_calls: Vec<i64>,
    stop_calls: usize,
}

struct SpyAudioProvider {
    inner: WavAudioProvider,
    clock: SharedClock,
    state: Arc<Mutex<SpyAudioState>>,
}

impl SpyAudioProvider {
    fn new(clock: SharedClock, duration_ms: i64) -> (Self, Arc<Mutex<SpyAudioState>>) {
        let state = Arc::new(Mutex::new(SpyAudioState::default()));
        (
            Self {
                inner: WavAudioProvider::synthetic(duration_ms, 16_000),
                clock,
                state: Arc::clone(&state),
            },
            state,
        )
    }
}

impl AudioProvider for SpyAudioProvider {
    fn sample_rate(&self) -> u32 {
        self.inner.sample_rate()
    }

    fn channels(&self) -> u16 {
        self.inner.channels()
    }

    fn duration_ms(&self) -> i64 {
        self.inner.duration_ms()
    }

    fn read_mono_i16(&self, start_sample: usize, count: usize, out: &mut Vec<i16>) {
        self.inner.read_mono_i16(start_sample, count, out);
    }

    fn query_peaks_into(
        &self,
        start_ms: i64,
        end_ms: i64,
        width_px: usize,
        out: &mut Vec<PeakBucket>,
    ) {
        self.inner.query_peaks_into(start_ms, end_ms, width_px, out);
    }

    fn play(&mut self, start_ms: i64, end_ms: i64) {
        if let Ok(mut st) = self.state.lock() {
            st.playing = true;
            st.start_ms = start_ms;
            st.end_ms = end_ms;
            st.started_ns = self.clock.now_ns();
            st.play_calls.push((start_ms, end_ms));
        }
    }

    fn stop(&mut self) {
        if let Ok(mut st) = self.state.lock() {
            st.playing = false;
            st.stop_calls += 1;
        }
    }

    fn set_end_ms(&mut self, end_ms: i64) {
        if let Ok(mut st) = self.state.lock() {
            st.end_ms = end_ms;
            st.set_end_calls.push(end_ms);
        }
    }

    fn position_ms(&self) -> Option<i64> {
        let st = self.state.lock().ok()?;
        if !st.playing {
            return None;
        }
        let nanos = self.clock.now_ns().saturating_sub(st.started_ns);
        let elapsed_ms = i64::try_from(nanos / 1_000_000).unwrap_or(i64::MAX);
        let pos = st.start_ms.saturating_add(elapsed_ms);
        (pos < st.end_ms).then_some(pos)
    }
}

fn script_with_lines(lines: &[(i64, i64, &str)]) -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for (idx, &(start_ms, end_ms, text)) in lines.iter().enumerate() {
        let ev = AssEvent::dialogue(
            AssTime::from_ms_rounded(u64::try_from(start_ms.max(0)).unwrap_or(0)),
            AssTime::from_ms_rounded(u64::try_from(end_ms.max(0)).unwrap_or(0)),
            text,
        );
        sec.insert_event(idx, ev);
    }
    script
}

fn step_playback_frame(app: &mut EditorApp, clock: &SharedClock) -> bool {
    app.media_pre_show(clock);
    let mut decode_q = [0u32; 4];
    app.shell
        .playback
        .as_mut()
        .is_some_and(|pb| !pb.tick(clock, &mut decode_q).reached_end && pb.is_playing())
}

fn commit_line_end_ms(app: &mut EditorApp, line_idx: usize, new_end_ms: i64) {
    let end_time = AssTime::from_ms_rounded(u64::try_from(new_end_ms.max(0)).unwrap_or(0));
    app.shell
        .doc
        .amend_time(line_idx, true, "edit end", end_time)
        .expect("amend end time");
    app.shell.doc.flush_amend().expect("flush amend");
    app.sync_ui_from_doc();
}

#[test]
fn auto_commit_default_true_and_settings_roundtrip() {
    let script = script_with_lines(&[(1_000, 2_000, "Line 1")]);
    let mut app = EditorApp::new(script);
    assert!(
        app.shell.audio.auto_commit,
        "Auto-commit changes must default ON in EditorApp"
    );
    assert!(
        app.shell.settings.audio.auto_commit,
        "AudioSettings::default().auto_commit must be true"
    );
    assert!(
        app.shell.dialogue_timing.config.auto_commit,
        "TimingControllerConfig::default().auto_commit must be true"
    );

    let dir = tempdir().expect("temp settings dir");
    let settings_path = dir.path().join("settings.json");
    app.shell.audio.auto_commit = false;
    app.save_settings(&settings_path).expect("save_settings");

    let mut app2 = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app2.load_settings(&settings_path).expect("load_settings");
    assert!(
        !app2.shell.audio.auto_commit,
        "saved false auto_commit must be restored into shell.audio"
    );
    assert!(
        !app2.shell.dialogue_timing.config.auto_commit,
        "saved false auto_commit must be restored into dialogue_timing"
    );
}

#[test]
fn play_current_line_extends_end_dynamically_without_restarting() {
    let script = script_with_lines(&[(1_000, 2_000, "Line 1")]);
    let mut app = EditorApp::new(script);
    let clock = SharedClock::new(1_000_000_000);
    let (spy_audio, spy_state) = SpyAudioProvider::new(clock.clone(), 30_000);
    app.audio = Some(Box::new(spy_audio));
    let ctx = egui::Context::default();

    // Start via the standard command (`audio/play/line`).
    app.execute_command("audio/play/line")
        .expect("audio/play/line");
    app.media_post_show(&ctx, &clock);
    assert_eq!(spy_state.lock().expect("lock").play_calls, [(1_000, 2_000)]);

    clock.advance_ms(700);
    assert!(step_playback_frame(&mut app, &clock));
    assert_eq!(
        app.shell.playback.as_ref().expect("pb").current_time_ms(),
        1_700
    );

    // Extend the active line's committed end time mid-playback to 3_500 ms.
    commit_line_end_ms(&mut app, 0, 3_500);
    app.media_pre_show(&clock);

    {
        let st = spy_state.lock().expect("lock");
        assert_eq!(
            st.play_calls.len(),
            1,
            "extending current line end must not restart playback from start"
        );
        assert_eq!(st.set_end_calls, [3_500]);
        assert_eq!(st.stop_calls, 0);
    }
    let pb = app.shell.playback.as_ref().expect("pb");
    assert!(pb.is_playing());
    assert_eq!(pb.range_end_ms(), 3_500);

    // Advance past the original 2_000 ms boundary -> playback continues seamlessly.
    clock.advance_ms(800);
    assert!(step_playback_frame(&mut app, &clock));
    assert_eq!(
        app.shell.playback.as_ref().expect("pb").current_time_ms(),
        2_500
    );

    // Auto-commit via audio selection drag while playing also extends further live (to 4_200 ms).
    app.shell.last_audio_action = Some(AudioPanelAction::SelectionChanged(TimeRangeMs {
        start_ms: 1_000,
        end_ms: 4_200,
    }));
    app.shell.audio.active_selection = TimeRangeMs {
        start_ms: 1_000,
        end_ms: 4_200,
    };
    app.media_post_show(&ctx, &clock);
    app.media_pre_show(&clock);
    assert_eq!(
        app.shell.playback.as_ref().expect("pb").range_end_ms(),
        4_200
    );
    assert_eq!(
        spy_state.lock().expect("lock").set_end_calls,
        [3_500, 4_200]
    );

    // Reaches extended end cleanly.
    clock.advance_ms(1_800);
    assert!(!step_playback_frame(&mut app, &clock));
    assert_eq!(
        app.shell.playback.as_ref().expect("pb").current_time_ms(),
        4_200
    );
}

#[test]
fn play_current_line_shortens_ahead_of_playhead_stops_at_new_end() {
    let script = script_with_lines(&[(1_000, 4_000, "Line 1")]);
    let mut app = EditorApp::new(script);
    let clock = SharedClock::new(1_000_000_000);
    let (spy_audio, spy_state) = SpyAudioProvider::new(clock.clone(), 30_000);
    app.audio = Some(Box::new(spy_audio));
    let ctx = egui::Context::default();

    // Start via VideoPanelAction::PlayLine entry point.
    app.shell.last_video_action = Some(VideoPanelAction::PlayLine);
    app.media_post_show(&ctx, &clock);
    assert_eq!(spy_state.lock().expect("lock").play_calls, [(1_000, 4_000)]);

    clock.advance_ms(500);
    assert!(step_playback_frame(&mut app, &clock));
    assert_eq!(
        app.shell.playback.as_ref().expect("pb").current_time_ms(),
        1_500
    );

    // Shorten end ahead of playhead (1_500 ms -> 2_200 ms): updates live without stopping/restarting.
    commit_line_end_ms(&mut app, 0, 2_200);
    app.media_pre_show(&clock);
    {
        let st = spy_state.lock().expect("lock");
        assert_eq!(st.play_calls.len(), 1);
        assert_eq!(st.set_end_calls, [2_200]);
        assert_eq!(st.stop_calls, 0);
    }
    assert!(app.shell.playback.as_ref().expect("pb").is_playing());

    clock.advance_ms(400);
    assert!(step_playback_frame(&mut app, &clock));
    assert_eq!(
        app.shell.playback.as_ref().expect("pb").current_time_ms(),
        1_900
    );

    clock.advance_ms(400);
    assert!(!step_playback_frame(&mut app, &clock));
    assert_eq!(
        app.shell.playback.as_ref().expect("pb").current_time_ms(),
        2_200
    );
}

#[test]
fn play_current_line_shortens_behind_playhead_stops_immediately() {
    let script = script_with_lines(&[(1_000, 4_000, "Line 1")]);
    let mut app = EditorApp::new(script);
    let clock = SharedClock::new(1_000_000_000);
    let (spy_audio, spy_state) = SpyAudioProvider::new(clock.clone(), 30_000);
    app.audio = Some(Box::new(spy_audio));
    let ctx = egui::Context::default();

    app.execute_command("audio/play/line")
        .expect("audio/play/line");
    app.media_post_show(&ctx, &clock);

    clock.advance_ms(1_500);
    assert!(step_playback_frame(&mut app, &clock));
    assert_eq!(
        app.shell.playback.as_ref().expect("pb").current_time_ms(),
        2_500
    );

    // Shorten active line end behind current playhead (2_500 ms >= 2_000 ms): must stop immediately.
    commit_line_end_ms(&mut app, 0, 2_000);
    app.media_pre_show(&clock);
    assert!(!app.shell.playback.as_ref().expect("pb").is_playing());
    assert!(
        spy_state.lock().expect("lock").stop_calls >= 1,
        "audio output must stop immediately when shortened behind playhead"
    );
    assert_eq!(spy_state.lock().expect("lock").play_calls.len(), 1);
}

#[test]
fn play_selection_and_switched_line_do_not_track_wrong_line_end() {
    let script = script_with_lines(&[(1_000, 3_000, "Line 1"), (4_000, 6_000, "Line 2")]);
    let mut app = EditorApp::new(script);
    let clock = SharedClock::new(1_000_000_000);
    let (spy_audio, spy_state) = SpyAudioProvider::new(clock.clone(), 30_000);
    app.audio = Some(Box::new(spy_audio));
    let ctx = egui::Context::default();

    // Prime initial active-line selection sync (as frame 1 does) before triggering Play(Selection).
    app.media_post_show(&ctx, &clock);

    // 1) Play(Selection) must NOT dynamically retarget when doc line 0 end changes.
    app.shell.last_audio_action = Some(AudioPanelAction::Play(PlayRangeKind::Selection));
    app.media_post_show(&ctx, &clock);
    assert_eq!(
        app.shell.playback.as_ref().expect("pb").range_end_ms(),
        3_000
    );
    clock.advance_ms(500);
    assert!(step_playback_frame(&mut app, &clock));
    commit_line_end_ms(&mut app, 0, 5_000);
    app.media_pre_show(&clock);
    assert!(
        spy_state.lock().expect("lock").set_end_calls.is_empty(),
        "Play(Selection) must not inherit CurrentLine dynamic end updates"
    );
    assert_eq!(
        app.shell.playback.as_ref().expect("pb").range_end_ms(),
        3_000
    );

    app.stop_playback();
    spy_state.lock().expect("lock").set_end_calls.clear();

    // 2) Play(CurrentLine) on line 0, then switch selection to line 1 and edit line 1:
    // line 0 playback range must NOT jump to line 1's end time.
    app.select_line(0);
    commit_line_end_ms(&mut app, 0, 3_000);
    app.execute_command("audio/play/line")
        .expect("audio/play/line");
    app.media_post_show(&ctx, &clock);
    clock.advance_ms(500);
    assert!(step_playback_frame(&mut app, &clock));

    app.select_line(1);
    commit_line_end_ms(&mut app, 1, 7_500);
    app.media_pre_show(&clock);
    assert!(
        spy_state.lock().expect("lock").set_end_calls.is_empty(),
        "switching to another line while playing must not retarget line 0's end to line 1's end"
    );
    assert_eq!(
        app.shell.playback.as_ref().expect("pb").range_end_ms(),
        3_000
    );
}
