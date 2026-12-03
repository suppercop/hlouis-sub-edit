use ass_core::{AssEvent, AssTime, ScriptFile};
use audio_peaks::PeakBucket;
use audio_view::TimelineMarkerIndex;
use criterion::{Criterion, criterion_group, criterion_main};
use egui::{Pos2, RawInput, Rect, Vec2};
use keyframes::Timecodes;
use playback::Clock;
use std::hint::black_box;
use timing_controller::SpeechSegment;
use ui_audio::AudioColumnProvider;
use ui_shell::AppShell;
use ui_video::{RgbaFrameRef, VideoFrameSupplier};

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

struct BenchVideo {
    rgba: Vec<u8>,
}
impl VideoFrameSupplier for BenchVideo {
    fn total_frames(&self) -> u32 {
        24_000
    }
    fn is_keyframe(&self, frame: u32) -> bool {
        frame.is_multiple_of(24)
    }
    fn frame_revision(&self, _frame: u32) -> u64 {
        1
    }
    fn frame_rgba(&self, _frame: u32) -> Option<RgbaFrameRef<'_>> {
        Some(RgbaFrameRef {
            width: 128,
            height: 72,
            rgba: &self.rgba,
        })
    }
}

struct BenchAudio;
impl AudioColumnProvider for BenchAudio {
    fn duration_ms(&self) -> i64 {
        1_000_000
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
                min: -12_000,
                max: 12_000,
                rms: 8_000,
            },
        );
    }
}

fn make_script(n: usize) -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..n {
        #[allow(clippy::cast_possible_truncation)]
        let s = (i as u32) * 5;
        sec.insert_event(
            i,
            AssEvent::dialogue(
                AssTime::from_cs(s),
                AssTime::from_cs(s + 120),
                format!(r"{{\i1}}Sample subtitle dialogue line #{i}{{\i0}}"),
            ),
        );
    }
    script
}

fn bench_ui_shell(c: &mut Criterion) {
    let script = make_script(200_000);
    let mut shell = AppShell::new(script);
    if let Ok(tc) = Timecodes::from_cfr(24_000, 1_001) {
        shell.attach_video(tc, 24_000, vec![0, 24, 48], 128, 72);
    }
    shell.attach_audio(
        1_000_000,
        TimelineMarkerIndex::new(vec![0, 2_000], vec![0, 500]),
    );
    shell.grid.model.click(100_000);
    shell.grid.scroll_to_active();

    let vid = BenchVideo {
        rgba: vec![48u8; 128 * 72 * 4],
    };
    let aud = BenchAudio;
    let ctx = egui::Context::default();
    let raw = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
        ..Default::default()
    };

    for _ in 0..3 {
        let _ = ctx.run_ui(raw.clone(), |ui| {
            shell.show(ui, Some(&vid), Some(&aud), &ZeroClock);
        });
    }

    c.bench_function("ui_shell_full_frame_200k_lines", |b| {
        b.iter(|| {
            let out = ctx.run_ui(raw.clone(), |ui| {
                shell.show(ui, Some(&vid), Some(&aud), &ZeroClock);
            });
            black_box(out.shapes.len());
        });
    });

    // Uncached path: advance active row, grid scroll, and audio viewport each frame so grid,
    // editbox, and audio panes all execute their non-cached paths.
    let mut step = 0usize;
    c.bench_function("ui_shell_full_frame_200k_uncached", |b| {
        b.iter(|| {
            step = (step + 37) % 199_000;
            shell.grid.model.click(step);
            shell.grid.scroll_to_active();
            shell.doc.set_selection(Some(step), &[step]);
            #[allow(clippy::cast_precision_loss)]
            let scroll_ms = ((step % 2_000) as f64) * 250.0;
            shell.audio.viewport.scroll_ms = scroll_ms;
            shell.audio.viewport.target_scroll_ms = scroll_ms;
            let out = ctx.run_ui(raw.clone(), |ui| {
                shell.show(ui, Some(&vid), Some(&aud), &ZeroClock);
            });
            black_box(out.shapes.len());
        });
    });

    // Quick-timing VAD jump benchmark with fresh state.
    let mut qt_script = ScriptFile::new_default();
    let qt_sec = qt_script.ensure_events_section_mut();
    for i in 0..500usize {
        #[allow(clippy::cast_possible_truncation)]
        let s = (i as u32) * 300;
        qt_sec.insert_event(
            i,
            AssEvent::dialogue(AssTime::from_cs(s), AssTime::from_cs(s + 180), "Line"),
        );
    }
    let mut qt_shell = AppShell::new(qt_script);
    if let Ok(tc) = Timecodes::from_cfr(24_000, 1_001) {
        let kfs: Vec<u32> = (0..3_000u32).map(|k| k * 48).collect();
        qt_shell.attach_video(tc, 144_000, kfs, 128, 72);
    }
    qt_shell.attach_audio(6_000_000, TimelineMarkerIndex::new(Vec::new(), Vec::new()));
    qt_shell.audio.viewport.width_px = 640.0;
    qt_shell.audio.viewport.ms_per_px = 10.0;
    qt_shell.audio.vad_segments = (0..1_000i64)
        .map(|k| SpeechSegment {
            start_ms: k * 3_000 + 250,
            end_ms: k * 3_000 + 1_900,
        })
        .collect();
    qt_shell.ensure_snap_index();

    let mut line_idx = 1usize;
    c.bench_function("ui_shell_quick_timing_jump", |b| {
        b.iter(|| {
            line_idx = 1 + (line_idx % 498);
            qt_shell.doc.set_selection(Some(line_idx), &[line_idx]);
            black_box(qt_shell.quick_timing_jump_to_next_speech());
        });
    });

    // Recent-menu build benchmark with fresh state (10-entry MRU list).
    let mut recent_state = ui_shell::file_menu_state::FileMenuState::default();
    for i in 0..10usize {
        recent_state.record_recent(std::path::PathBuf::from(format!(
            "episode_{i:02}_vn_master.ass"
        )));
    }
    c.bench_function("ui_shell_recent_menu_build", |b| {
        b.iter(|| {
            black_box(recent_state.build_recent_entries());
        });
    });
}

criterion_group!(benches, bench_ui_shell);
criterion_main!(benches);
