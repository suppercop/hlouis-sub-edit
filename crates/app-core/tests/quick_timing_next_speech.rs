//! App-level end-to-end test for Quick Timing ("Jump to next speech"):
//! drives the `"timing/jump_to_next_speech"` menu/context-menu command on a synthetic
//! 16 kHz mono audio buffer through VAD -> viewport/playhead move -> pre-selection ->
//! commit -> single undo step.

#![forbid(unsafe_code)]

use app_core::EditorApp;
use ass_core::parse_ass;
use audio_view::TimelineMarkerIndex;
use egui::{Pos2, RawInput, Rect, Vec2};
use playback::Clock;
use std::f32::consts::PI;
use timing_controller::{VadConfig, detect_speech_segments_i16};

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

fn make_script(lines: &str) -> ass_core::ScriptFile {
    let raw = format!(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n{lines}"
    );
    parse_ass(&raw).value
}

#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn synth_speech_i16(total_ms: usize, sr: u32, intervals_ms: &[(usize, usize)]) -> Vec<i16> {
    let total_samples = (total_ms * sr as usize) / 1000;
    let mut out = vec![0i16; total_samples];
    let mut seed = 0x1234_5678u32;
    for (i, slot) in out.iter_mut().enumerate() {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let white = ((seed >> 8) as f32 / 8_388_608.0) - 1.0;
        let mut v = white * 0.004;
        let ms = (i * 1000) / sr as usize;
        if intervals_ms.iter().any(|&(a, b)| ms >= a && ms < b) {
            let t = i as f32 / sr as f32;
            let mut voice = 0.0f32;
            for k in 1..=8 {
                voice += (2.0 * PI * 160.0 * k as f32 * t).sin() / (k as f32);
            }
            v += voice * 0.28;
        }
        *slot = (v.clamp(-1.0, 1.0) * 32_767.0) as i16;
    }
    out
}

#[test]
fn jump_to_next_speech_command_drives_synthetic_audio_buffer_and_commits_in_one_undo_step() {
    let sr = 16_000u32;
    // Synthetic 6 s mono buffer with speech at [1230..2430] ms and [3650..4650] ms.
    let pcm = synth_speech_i16(6_000, sr, &[(1_230, 2_430), (3_650, 4_650)]);
    let detected = detect_speech_segments_i16(&pcm, sr, VadConfig::default());
    assert!(
        detected.len() >= 2,
        "synthetic buffer must yield >= 2 speech spans, got {detected:?}"
    );
    let speech0 = detected[0];

    let script = make_script(
        "Dialogue: 0,0:00:00.00,0:00:00.80,Default,,0,0,0,,Previous line\n\
         Dialogue: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,,Target untimed line\n",
    );
    let mut app = EditorApp::new(script);
    app.shell
        .attach_audio(6_000, TimelineMarkerIndex::new(Vec::new(), Vec::new()));
    app.shell.audio.viewport.ms_per_px = 2.0;
    app.shell.audio.viewport.width_px = 600.0;
    app.shell.audio.viewport.scroll_ms = 0.0;
    app.vad_cache.set_ready("synth.wav".to_owned(), detected);

    // Select line 1 (untimed) and execute the menu/context-menu command.
    app.shell.doc.set_selection(Some(1), &[1]);
    app.shell.grid.model.click(1);
    app.shell.execute_command("timing/jump_to_next_speech");

    // Pump one UI frame so AppCore drains `pending_commands` through `run_host_command`.
    let ctx = egui::Context::default();
    let clock = ZeroClock;
    let mut out = ctx.run_ui(
        RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        },
        |ui| app.show(ui, &clock),
    );
    out.textures_delta.clear();

    // 1. Audio selection pre-selected on 100 ms ticks without overlapping line 0 (end = 800 ms).
    let sel = app.shell.audio.active_selection;
    assert!(
        sel.start_ms >= 800,
        "must not overlap previous line: {sel:?}"
    );
    assert_eq!(
        sel.start_ms % 100,
        0,
        "non-keyframe start must be on 100 ms tick: {sel:?}"
    );
    assert_eq!(
        sel.end_ms % 100,
        0,
        "non-keyframe end must be on 100 ms tick: {sel:?}"
    );
    assert!(
        sel.start_ms < speech0.start_ms && speech0.start_ms - sel.start_ms < 200,
        "start {sel:?} must precede speech onset {speech0:?} by < 200 ms"
    );
    assert!(
        sel.end_ms > speech0.end_ms && sel.end_ms - speech0.end_ms <= 400,
        "end {sel:?} must follow speech end {speech0:?} by <= 400 ms"
    );

    // 2. Audio playhead & viewport moved to the speech span.
    assert_eq!(app.shell.audio.play_cursor_ms, Some(sel.start_ms));
    assert!(
        app.shell.audio.viewport.scroll_ms > 0.0,
        "audio viewport should scroll toward speech span"
    );

    // 3. Not yet committed in script until user commits.
    let before_commit = app
        .shell
        .doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(1))
        .expect("line 1");
    assert_eq!(before_commit.start().as_ms(), 0);
    assert_eq!(before_commit.end().as_ms(), 0);

    // 4. User listens and commits as usual -> ONE undo step.
    app.execute_command("audio/commit").expect("audio commit");
    let committed = app
        .shell
        .doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(1))
        .expect("line 1 committed");
    assert_eq!(
        committed.start().as_ms(),
        u64::try_from(sel.start_ms).unwrap_or(0)
    );
    assert_eq!(
        committed.end().as_ms(),
        u64::try_from(sel.end_ms).unwrap_or(0)
    );

    // Single undo step reverts line 1 back to 0..0.
    app.execute_command("edit/undo").expect("undo");
    let undone = app
        .shell
        .doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(1))
        .expect("line 1 undone");
    assert_eq!(undone.start().as_ms(), 0);
    assert_eq!(undone.end().as_ms(), 0);
}
