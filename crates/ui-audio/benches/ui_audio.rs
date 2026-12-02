use audio_peaks::PeakBucket;
use audio_view::TimelineMarkerIndex;
use criterion::{Criterion, criterion_group, criterion_main};
use i18n_catalog::{Catalog, Locale};
use std::hint::black_box;
use theme::ThemeSpec;
use timing_controller::{DialogueTimingController, SnapIndex, TimingControllerConfig};
use ui_audio::{
    AudioColumnProvider, AudioPanelState, show_audio_panel, show_audio_panel_with_snap,
};

struct BenchProvider;
impl AudioColumnProvider for BenchProvider {
    fn duration_ms(&self) -> i64 {
        7_200_000
    }
    fn query_columns_into(
        &self,
        _start_ms: i64,
        _end_ms: i64,
        width_px: usize,
        out: &mut Vec<PeakBucket>,
    ) {
        out.clear();
        for i in 0..width_px {
            #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
            let v = ((i & 63) * 400) as i16;
            out.push(PeakBucket {
                min: -v,
                max: v,
                rms: v.unsigned_abs(),
            });
        }
    }
}

// Realistic 10 s PCM signal for first-screen and incremental scroll benchmarks at 2000 px.
struct PcmBenchProvider {
    samples: Vec<i16>,
    sr: u32,
}
#[allow(clippy::cast_precision_loss)]
impl AudioColumnProvider for PcmBenchProvider {
    fn duration_ms(&self) -> i64 {
        30_000
    }
    fn sample_rate(&self) -> u32 {
        self.sr
    }
    fn read_mono_i16(&self, start_sample: usize, count: usize, out: &mut Vec<i16>) {
        out.clear();
        if start_sample >= self.samples.len() {
            return;
        }
        let end = (start_sample + count).min(self.samples.len());
        out.extend_from_slice(&self.samples[start_sample..end]);
    }
    fn query_columns_into(
        &self,
        start_ms: i64,
        end_ms: i64,
        width_px: usize,
        out: &mut Vec<PeakBucket>,
    ) {
        out.clear();
        let span = (end_ms - start_ms).max(1) as f64;
        let sr_f = f64::from(self.sr);
        let n = self.samples.len();
        for col in 0..width_px {
            let t0 = start_ms as f64 + (col as f64 / width_px.max(1) as f64) * span;
            let t1 = start_ms as f64 + ((col + 1) as f64 / width_px.max(1) as f64) * span;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let s0 = ((t0.max(0.0) * sr_f) / 1_000.0) as usize;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let s1 = (((t1.max(0.0) * sr_f) / 1_000.0) as usize).max(s0 + 1);
            if s0 >= n {
                out.push(PeakBucket {
                    min: 0,
                    max: 0,
                    rms: 0,
                });
                continue;
            }
            let mut mn = i16::MAX;
            let mut mx = i16::MIN;
            let mut sq = 0u64;
            let slice = &self.samples[s0..s1.min(n)];
            for &s in slice {
                mn = mn.min(s);
                mx = mx.max(s);
                let v = i64::from(s);
                sq = sq.saturating_add((v * v).unsigned_abs());
            }
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let rms = ((sq as f64 / slice.len().max(1) as f64).sqrt()) as u16;
            out.push(PeakBucket {
                min: mn,
                max: mx,
                rms,
            });
        }
    }
}

#[allow(
    clippy::too_many_lines,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn bench_ui_audio(c: &mut Criterion) {
    let mut state = AudioPanelState::new(7_200_000);
    let provider = BenchProvider;
    let kfs: Vec<i64> = (0..2_000).map(|i| i * 3_500).collect();
    let bounds: Vec<i64> = (0..20_000).map(|i| i * 350).collect();
    let markers = TimelineMarkerIndex::new(kfs, bounds);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);

    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let raw_input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::Vec2::new(2040.0, 260.0),
        )),
        ..Default::default()
    };

    // Warm up one frame so the waveform texture is uploaded once.
    let _ = ctx.run_ui(raw_input.clone(), |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = show_audio_panel(
                ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
            );
        });
    });
    assert_eq!(state.texture_uploads(), 1);

    c.bench_function("ui_audio_frame_2000px_20000_lines", |b| {
        b.iter(|| {
            let out = ctx.run_ui(raw_input.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let act = show_audio_panel(
                        ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                    );
                    let _ = black_box(act);
                });
            });
            black_box(out.shapes.len());
        });
    });
    assert_eq!(
        state.texture_uploads(),
        1,
        "zero texture re-upload when unchanged"
    );

    let sr = 16_000u32;
    let samples: Vec<i16> = (0..(sr as usize * 30))
        .map(|i| {
            let t = i as f32 / sr as f32;
            let burst = if ((t * 2.0) as usize).is_multiple_of(3) {
                0.08
            } else {
                0.65
            };
            let sig = burst
                * (0.55 * (std::f32::consts::TAU * 180.0 * t).sin()
                    + 0.30 * (std::f32::consts::TAU * 720.0 * t).sin()
                    + 0.15 * (std::f32::consts::TAU * 2_100.0 * t).sin());
            #[allow(clippy::cast_possible_truncation)]
            let v = (sig * 28_000.0) as i16;
            v
        })
        .collect();
    let pcm_provider = PcmBenchProvider { samples, sr };

    c.bench_function("ui_audio_first_screen_10s_2000px", |b| {
        b.iter(|| {
            let mut st = AudioPanelState::new(30_000);
            st.viewport.ms_per_px = 5.0; // 10 s across 2000 px
            let mut out = ctx.run_ui(raw_input.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let act = show_audio_panel(
                        ui,
                        &mut st,
                        &pcm_provider,
                        &markers,
                        None,
                        None,
                        &pal,
                        1,
                        &cat,
                    );
                    let _ = black_box(act);
                });
            });
            out.textures_delta.clear();
            black_box(out.shapes.len());
        });
    });

    let mut scroll_state = AudioPanelState::new(30_000);
    scroll_state.viewport.ms_per_px = 5.0; // 10 s across 2000 px
    let mut warm = ctx.run_ui(raw_input.clone(), |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = show_audio_panel(
                ui,
                &mut scroll_state,
                &pcm_provider,
                &markers,
                None,
                None,
                &pal,
                1,
                &cat,
            );
        });
    });
    warm.textures_delta.clear();
    let mut scroll_step = 0i64;
    c.bench_function("ui_audio_scroll_10s_2000px", |b| {
        b.iter(|| {
            // Scroll by 8 px (40 ms at 5 ms/px) back and forth within 0..10_000 ms.
            scroll_step = (scroll_step + 1) % 200;
            let pos = if scroll_step < 100 {
                scroll_step * 40
            } else {
                (200 - scroll_step) * 40
            };
            scroll_state.viewport.scroll_ms = pos as f64;
            let mut out = ctx.run_ui(raw_input.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let act = show_audio_panel(
                        ui,
                        &mut scroll_state,
                        &pcm_provider,
                        &markers,
                        None,
                        None,
                        &pal,
                        1,
                        &cat,
                    );
                    let _ = black_box(act);
                });
            });
            out.textures_delta.clear();
            black_box(out.shapes.len());
        });
    });
}

#[allow(clippy::cast_precision_loss, clippy::too_many_lines)]
fn bench_ui_audio_timing_drag(c: &mut Criterion) {
    let mut state = AudioPanelState::new(7_200_000);
    state.viewport.ms_per_px = 5.0;
    let provider = BenchProvider;
    let kfs: Vec<i64> = (0..2_000).map(|i| i * 3_500).collect();
    let bounds: Vec<i64> = (0..20_000).map(|i| i * 350).collect();
    let markers = TimelineMarkerIndex::new(kfs.clone(), bounds.clone());
    let snap_index = SnapIndex::from_raw(kfs, bounds);
    let mut tc = DialogueTimingController::new(TimingControllerConfig::default(), 7_200_000);
    tc.set_uncommitted_selection(1_000, 3_500);
    state.active_selection = tc.selection_ms();
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);

    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(2040.0, 260.0));
    let mut warm = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_audio_panel_with_snap(
                    ui,
                    &mut state,
                    &provider,
                    &markers,
                    Some(&snap_index),
                    Some(&mut tc),
                    None,
                    &pal,
                    1,
                    &cat,
                );
            });
        },
    );
    warm.textures_delta.clear();

    // Begin dragging the End marker (at x ~= 708 px) so each bench iteration exercises live drag + SnapIndex.
    let mut start_drag = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    let start_pos = egui::Pos2::new(708.0, 80.0);
    start_drag.events.push(egui::Event::PointerMoved(start_pos));
    start_drag.events.push(egui::Event::PointerButton {
        pos: start_pos,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    let mut out0 = ctx.run_ui(start_drag, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = show_audio_panel_with_snap(
                ui,
                &mut state,
                &provider,
                &markers,
                Some(&snap_index),
                Some(&mut tc),
                None,
                &pal,
                1,
                &cat,
            );
        });
    });
    out0.textures_delta.clear();

    let mut step = 0i32;
    c.bench_function("ui_audio_timing_drag_frame_2000px", |b| {
        b.iter(|| {
            step = (step + 1) % 200;
            let x = 600.0 + (step as f32) * 2.0;
            let mut raw = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            raw.events
                .push(egui::Event::PointerMoved(egui::Pos2::new(x, 80.0)));
            let mut out = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let act = show_audio_panel_with_snap(
                        ui,
                        &mut state,
                        &provider,
                        &markers,
                        Some(&snap_index),
                        Some(&mut tc),
                        None,
                        &pal,
                        1,
                        &cat,
                    );
                    let _ = black_box(act);
                });
            });
            out.textures_delta.clear();
            black_box(out.shapes.len());
        });
    });
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn bench_ui_audio_scroll_24min_60_frames(c: &mut Criterion) {
    struct Episode24MinProvider;
    impl AudioColumnProvider for Episode24MinProvider {
        fn duration_ms(&self) -> i64 {
            1_440_000 // 24 minutes
        }
        fn query_columns_into(
            &self,
            start_ms: i64,
            end_ms: i64,
            width_px: usize,
            out: &mut Vec<PeakBucket>,
        ) {
            out.clear();
            let span = (end_ms - start_ms).max(1);
            for i in 0..width_px {
                let t = start_ms
                    + (span * i64::try_from(i).unwrap_or(0))
                        / i64::try_from(width_px.max(1)).unwrap_or(1);
                let v = (((t / 7) & 63) * 400) as i16;
                out.push(PeakBucket {
                    min: -v,
                    max: v,
                    rms: v.unsigned_abs() / 2,
                });
            }
        }
    }

    let provider = Episode24MinProvider;
    let kfs: Vec<i64> = (0..480).map(|i| i * 3_000).collect();
    let bounds: Vec<i64> = (0..1_200).map(|i| i * 1_200).collect();
    let markers = TimelineMarkerIndex::new(kfs, bounds);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let raw_input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::Vec2::new(1920.0, 240.0),
        )),
        ..Default::default()
    };

    let mut state = AudioPanelState::new(1_440_000);
    state.spectrum_mode = false;
    state.viewport.ms_per_px = 5.0; // ~9.3 s viewport across 24-min episode
    let mut warm = ctx.run_ui(raw_input.clone(), |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = show_audio_panel(
                ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
            );
        });
    });
    warm.textures_delta.clear();

    let mut base_pos = 0i64;
    c.bench_function("ui_audio_scroll_24min_60_frames", |b| {
        b.iter(|| {
            // Sweep 60 consecutive horizontal scroll frames (12 px = 60 ms per frame) across the
            // 24-minute episode, wrapping cleanly within 0..1_400_000 ms.
            let mut total_shapes = 0usize;
            for f in 0..60i64 {
                let pos = (base_pos + f * 60) % 1_400_000;
                state.viewport.scroll_ms = pos as f64;
                state.viewport.target_scroll_ms = pos as f64;
                let mut out = ctx.run_ui(raw_input.clone(), |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let act = show_audio_panel(
                            ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                        );
                        let _ = black_box(act);
                    });
                });
                out.textures_delta.clear();
                total_shapes += out.shapes.len();
            }
            base_pos = (base_pos + 60 * 60) % 1_400_000;
            black_box(total_shapes);
        });
    });
}

criterion_group!(
    benches,
    bench_ui_audio,
    bench_ui_audio_timing_drag,
    bench_ui_audio_scroll_24min_60_frames
);
criterion_main!(benches);
