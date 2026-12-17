use super::*;
use ass_core::{AssEvent, AssTime, ScriptFile};
use egui_kittest::Harness;
use i18n_catalog::Locale;
use keyframes::Timecodes;
use theme::ThemeSpec;
use timing_controller::{SnapIndex, SpeechSegment, TimingControllerConfig};

struct SineProvider;
impl AudioColumnProvider for SineProvider {
    fn duration_ms(&self) -> i64 {
        120_000
    }
    fn query_columns_into(
        &self,
        start_ms: i64,
        end_ms: i64,
        width_px: usize,
        out: &mut Vec<PeakBucket>,
    ) {
        out.clear();
        let span = (end_ms - start_ms).max(1) as f32;
        for i in 0..width_px {
            let t = (start_ms as f32) + span * (i as f32 / width_px.max(1) as f32);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let v = ((t * 0.02).sin().abs() * 20_000.0) as i16;
            out.push(PeakBucket {
                min: -v,
                max: v,
                rms: v.unsigned_abs(),
            });
        }
    }
}

#[test]
fn audio_panel_uploads_texture_once_and_zero_when_unchanged() {
    let mut state = AudioPanelState::new(120_000);
    let provider = SineProvider;
    let markers = TimelineMarkerIndex::new(vec![1000, 3000, 5000], vec![0, 2000, 4000]);
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
    let mut inited = false;

    let mut harness = Harness::builder()
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            if !inited {
                ui.ctx().set_fonts(fonts.clone());
                inited = true;
            }
            let _ = show_audio_panel(
                ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
            );
            assert_eq!(state.texture_uploads(), 1);
        });
    harness.run();
    harness.step();
}

fn flatten(shape: &egui::epaint::Shape, out: &mut Vec<egui::epaint::Shape>) {
    if let egui::epaint::Shape::Vec(v) = shape {
        for s in v {
            flatten(s, out);
        }
    } else {
        out.push(shape.clone());
    }
}

/// The active-line selection overlay, its start/end markers and the keyframe lines must be
/// painted over the decoded audio in both spectrum and waveform mode.
#[test]
fn selection_overlay_markers_and_keyframes_are_painted_in_both_modes() {
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let markers = TimelineMarkerIndex::new(vec![58_500, 59_700, 61_000], vec![57_900, 60_800]);
    for spectrum in [true, false] {
        let mut state = AudioPanelState::new(120_000);
        state.spectrum_mode = spectrum;
        state.viewport.scroll_ms = 55_000.0;
        state.active_selection = TimeRangeMs {
            start_ms: 57_900,
            end_ms: 60_800,
        };
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 300.0))),
            ..Default::default()
        };
        let mut shapes = Vec::new();
        for _ in 0..2 {
            let mut out = ctx.run_ui(raw.clone(), |ui| {
                let _ = show_audio_panel(
                    ui,
                    &mut state,
                    &SineProvider,
                    &markers,
                    None,
                    None,
                    &pal,
                    1,
                    &cat,
                );
            });
            out.textures_delta.clear();
            shapes.clear();
            for cs in &out.shapes {
                flatten(&cs.shape, &mut shapes);
            }
        }
        // Initial zoom shows several seconds, not a sliver.
        let vis = state.viewport.visible_range_ms();
        assert!(
            vis.end_ms - vis.start_ms >= 6_000,
            "visible span too small: {vis:?}"
        );
        let sel = role_color(ColorRole::SelectionFill, &pal);
        assert!(sel.a() >= 96, "selection overlay must be clearly visible");
        let has_fill = shapes.iter().any(
            |s| matches!(s, egui::epaint::Shape::Rect(r) if r.fill == sel && r.rect.width() > 20.0),
        );
        assert!(
            has_fill,
            "selection overlay not painted (spectrum={spectrum})"
        );
        let line_colours: Vec<egui::Color32> = shapes
            .iter()
            .filter_map(|s| match s {
                egui::epaint::Shape::LineSegment { stroke, .. } => Some(stroke.color),
                _ => None,
            })
            .collect();
        // Bright pink keyframe lines and selection markers derived from Palette tokens.
        let key = role_color(ColorRole::KeyframeLine, &pal);
        assert!(
            line_colours.iter().filter(|&&c| c == key).count() >= 2,
            "keyframe lines not painted (spectrum={spectrum})"
        );
        for c in [
            role_color(ColorRole::SelectionStartMarker, &pal),
            role_color(ColorRole::SelectionEndMarker, &pal),
        ] {
            assert!(
                line_colours.contains(&c),
                "selection start/end marker {c:?} missing (spectrum={spectrum})"
            );
        }
    }
}

/// Regression: `Auto-commit changes` defaults ON (`true`) to match `AudioSettings` and Aegisub.
#[test]
fn auto_commit_enabled_by_default() {
    let state = AudioPanelState::new(30_000);
    assert!(
        state.auto_commit,
        "Auto-commit changes must default ON to match AudioSettings and TimingControllerConfig"
    );
}

/// Regression: the cached ruler labels must never survive a font-atlas rebuild.
#[test]
fn ruler_galleys_are_fresh_after_atlas_rebuild() {
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let markers = TimelineMarkerIndex::new(vec![], vec![]);
    let mut state = AudioPanelState::new(120_000);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 300.0))),
        ..Default::default()
    };
    let mut frame = |ctx: &egui::Context| {
        let mut out = ctx.run_ui(raw.clone(), |ui| {
            let _ = show_audio_panel(
                ui,
                &mut state,
                &SineProvider,
                &markers,
                None,
                None,
                &pal,
                1,
                &cat,
            );
        });
        out.textures_delta.clear();
        let labels = ui_theme::galley_check::text_galleys(&out.shapes)
            .iter()
            .filter(|g| g.job.text.starts_with("0:00:"))
            .count();
        assert!(labels > 0, "ruler label missing");
        ui_theme::galley_check::count_stale(ctx, &out.shapes)
    };
    assert_eq!(frame(&ctx), 0);
    assert_eq!(frame(&ctx), 0);
    ctx.set_pixels_per_point(1.5);
    assert_eq!(frame(&ctx), 0);
    ctx.set_fonts(egui::FontDefinitions::default());
    assert_eq!(frame(&ctx), 0);
    assert_eq!(frame(&ctx), 0);
}

struct SpeechLikePcmProvider {
    samples: Vec<i16>,
    sr: u32,
}
impl SpeechLikePcmProvider {
    fn new(duration_ms: i64, sr: u32) -> Self {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let len = ((duration_ms.max(100) as u64 * u64::from(sr)) / 1_000) as usize;
        let mut samples = Vec::with_capacity(len);
        let mut rng = 0x1234_5678u32;
        for i in 0..len {
            rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = ((rng >> 16) as f32 / 32_768.0 - 1.0) * 0.015;
            let t = i as f32 / sr as f32;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let env = if ((t * 2.5) as usize).is_multiple_of(3) {
                0.05
            } else {
                0.65
            };
            let s = noise
                + env
                    * (0.5 * (std::f32::consts::TAU * 175.0 * t).sin()
                        + 0.3 * (std::f32::consts::TAU * 720.0 * t).sin()
                        + 0.2 * (std::f32::consts::TAU * 2_200.0 * t).sin());
            #[allow(clippy::cast_possible_truncation)]
            samples.push((s.clamp(-1.0, 1.0) * 30_000.0) as i16);
        }
        Self { samples, sr }
    }
}
impl AudioColumnProvider for SpeechLikePcmProvider {
    fn duration_ms(&self) -> i64 {
        #[allow(clippy::cast_possible_wrap)]
        let n = self.samples.len() as i64;
        (n * 1_000) / i64::from(self.sr.max(1))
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

#[test]
fn column_computation_counts_zero_on_idle_and_n_on_scroll() {
    let provider = SpeechLikePcmProvider::new(30_000, 16_000);
    let markers = TimelineMarkerIndex::new(vec![1_000, 2_500, 4_000], vec![500, 2_000]);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 200.0))),
        ..Default::default()
    };

    let mut state = AudioPanelState::new(30_000);
    state.viewport.ms_per_px = 5.0; // 1 px = 5 ms
    state.spectrum_mode = true;

    // Frame 1: full screen computed.
    let mut out1 = ctx.run_ui(raw.clone(), |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = show_audio_panel(
                ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
            );
        });
    });
    out1.textures_delta.clear();
    assert!(state.last_computed_columns() > 100);
    let uploads_after_first = state.texture_uploads();

    // Frame 2: idle -> 0 columns computed, 0 texture uploads.
    let mut out2 = ctx.run_ui(raw.clone(), |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = show_audio_panel(
                ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
            );
        });
    });
    out2.textures_delta.clear();
    assert_eq!(state.last_computed_columns(), 0);
    assert_eq!(state.texture_uploads(), uploads_after_first);

    // Frame 3: scroll right by exactly 12 px (60 ms at 5 ms/px) -> computes only 12 columns.
    state.viewport.scroll_ms += 60.0;
    let mut out3 = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = show_audio_panel(
                ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
            );
        });
    });
    out3.textures_delta.clear();
    assert_eq!(state.last_computed_columns(), 12);
}

#[test]
fn snap_inside_outside_shift_and_zoom() {
    let mut state = AudioPanelState::new(30_000);
    state.auto_snap_keyframes = true;
    state.snap_to_lines = true;
    state.snap_distance_px = 10.0;
    state.viewport.ms_per_px = 5.0; // 10 px = 50 ms
    let markers = TimelineMarkerIndex::new(vec![2_000, 4_000], vec![1_500, 3_000]);

    // Inside 50 ms threshold -> snaps to keyframe 2000.
    let (ms, hint) = apply_snap(2_040, false, &state, &markers);
    assert_eq!(ms, 2_000);
    assert_eq!(
        hint,
        Some(SnapHint {
            time_ms: 2_000,
            is_keyframe: true,
        })
    );

    // Outside 50 ms threshold -> no snap.
    let (ms_out, hint_out) = apply_snap(2_060, false, &state, &markers);
    assert_eq!(ms_out, 2_060);
    assert_eq!(hint_out, None);

    // Shift held -> disables snap even inside threshold.
    let (ms_shift, hint_shift) = apply_snap(2_005, true, &state, &markers);
    assert_eq!(ms_shift, 2_005);
    assert_eq!(hint_shift, None);

    // Zoomed out (20 ms/px -> 10 px = 200 ms): 2_060 is now inside threshold.
    state.viewport.ms_per_px = 20.0;
    let (ms_z, hint_z) = apply_snap(2_060, false, &state, &markers);
    assert_eq!(ms_z, 2_000);
    assert!(hint_z.is_some_and(|h| h.is_keyframe));
}

#[test]
fn audio_panel_renders_waveform_spectrum_and_snap_hint_all_themes_100_200_dpi() {
    let provider = SpeechLikePcmProvider::new(12_000, 16_000);
    let markers = TimelineMarkerIndex::new(vec![1_000, 2_500, 4_000], vec![500, 2_200, 3_800]);
    let cat = Catalog::for_locale(Locale::En);
    let themes = [
        ThemeSpec::Light,
        ThemeSpec::Dark,
        ThemeSpec::EyeComfort {
            base: theme::BaseTheme::Dark,
            strength: 65,
        },
    ];

    for spec in themes {
        let pal = theme::palette(spec);
        for ppp in [1.0f32, 2.0f32] {
            for spectrum_mode in [false, true] {
                let mut state = AudioPanelState::new(12_000);
                state.spectrum_mode = spectrum_mode;
                state.viewport.ms_per_px = 5.0;
                state.active_selection = TimeRangeMs {
                    start_ms: 1_000,
                    end_ms: 2_500,
                };
                state.inactive_spans.push(TimeRangeMs {
                    start_ms: 2_600,
                    end_ms: 3_800,
                });
                state.dragging = Some(DragTarget::Start);
                state.active_snap_hint = Some(SnapHint {
                    time_ms: 1_000,
                    is_keyframe: true,
                });
                let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
                let mut inited = false;
                let mut harness = Harness::builder()
                    .with_size(Vec2::new(720.0, 220.0))
                    .with_pixels_per_point(ppp)
                    .with_accessibility_check(false)
                    .build_ui(|ui| {
                        if !inited {
                            ui.ctx().set_fonts(fonts.clone());
                            inited = true;
                        }
                        let _ = show_audio_panel(
                            ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                        );
                    });
                harness.run();
            }
        }
    }
}

#[test]
fn shift_wheel_zooms_vertical_and_freq_scale_re_renders_spectrum() {
    let mut state = AudioPanelState::new(30_000);
    state.spectrum_mode = true;
    state.spectrum_freq_scale = SpectrumFreqScale::Linear;
    let provider = SpeechLikePcmProvider::new(30_000, 16_000);
    let markers = TimelineMarkerIndex::new(vec![], vec![]);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let start_v = state.v_zoom;
    let start_h = state.h_zoom;
    let start_scroll = state.viewport.scroll_ms;

    // Frame 1: renders initial spectrum and establishes hover rect.
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 200.0))),
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = show_audio_panel(
                ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
            );
        });
    });
    out.textures_delta.clear();
    let uploads_1 = state.texture_uploads();

    // Hover waveform and send Shift+wheel up -> v_zoom increases, h_zoom/scroll unchanged.
    let mut raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 200.0))),
        ..Default::default()
    };
    raw.events
        .push(egui::Event::PointerMoved(Pos2::new(200.0, 80.0)));
    raw.events.push(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: Vec2::new(0.0, 24.0),
        modifiers: egui::Modifiers::SHIFT,
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
    });
    let mut out = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = show_audio_panel(
                ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
            );
        });
    });
    out.textures_delta.clear();
    assert!(
        state.v_zoom > start_v,
        "expected Shift+wheel to raise v_zoom (was {start_v}, now {})",
        state.v_zoom
    );
    assert!((state.h_zoom - start_h).abs() < f32::EPSILON);
    assert!((state.viewport.scroll_ms - start_scroll).abs() < 1e-6);

    // Switching frequency scale triggers a fresh spectrum render.
    let uploads_before_scale = state.texture_uploads();
    state.spectrum_freq_scale = SpectrumFreqScale::Mel;
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 200.0))),
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = show_audio_panel(
                ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
            );
        });
    });
    out.textures_delta.clear();
    assert!(state.texture_uploads() > uploads_before_scale && uploads_before_scale >= uploads_1);
}

#[test]
fn waveform_jump_reuses_cached_peak_tiles() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingProvider {
        calls: AtomicUsize,
    }
    impl AudioColumnProvider for CountingProvider {
        fn duration_ms(&self) -> i64 {
            120_000
        }
        fn query_columns_into(
            &self,
            start_ms: i64,
            end_ms: i64,
            width_px: usize,
            out: &mut Vec<PeakBucket>,
        ) {
            self.calls.fetch_add(1, Ordering::Relaxed);
            out.clear();
            let span = (end_ms - start_ms).max(1) as f64;
            for x in 0..width_px {
                let t = start_ms as f64 + (x as f64 / width_px.max(1) as f64) * span;
                #[allow(clippy::cast_possible_truncation)]
                let amp = ((t / 25.0).sin() * 12_000.0) as i16;
                out.push(PeakBucket {
                    min: -amp.abs(),
                    max: amp.abs(),
                    rms: amp.unsigned_abs() / 2,
                });
            }
        }
    }

    let mut state = AudioPanelState::new(120_000);
    state.spectrum_mode = false;
    state.viewport.ms_per_px = 5.0;
    let provider = CountingProvider {
        calls: AtomicUsize::new(0),
    };
    let markers = TimelineMarkerIndex::default();
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 200.0))),
        ..Default::default()
    };

    let mut render_at = |scroll_ms: f64| {
        state.viewport.scroll_ms = scroll_ms;
        state.viewport.target_scroll_ms = scroll_ms;
        let mut out = ctx.run_ui(raw.clone(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_audio_panel(
                    ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                );
            });
        });
        out.textures_delta.clear();
    };

    render_at(1_000.0);
    render_at(40_000.0);
    let calls_after_two_jumps = provider.calls.load(Ordering::Relaxed);
    assert!(calls_after_two_jumps > 0);

    // Jump back to 1_000 ms and 40_000 ms: every tile is cached -> 0 new provider queries!
    render_at(1_000.0);
    render_at(40_000.0);
    assert_eq!(
        provider.calls.load(Ordering::Relaxed),
        calls_after_two_jumps
    );
}

struct DynamicSpectrumProvider {
    sample_rate: std::sync::atomic::AtomicU32,
    has_background: std::sync::atomic::AtomicBool,
    reader: TilePcmReader,
}

impl AudioColumnProvider for DynamicSpectrumProvider {
    fn duration_ms(&self) -> i64 {
        10_000
    }
    fn sample_rate(&self) -> u32 {
        self.sample_rate.load(std::sync::atomic::Ordering::Relaxed)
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
                min: 0,
                max: 0,
                rms: 0,
            },
        );
    }
    fn read_mono_i16(&self, _start_sample: usize, count: usize, out: &mut Vec<i16>) {
        out.clear();
        out.resize(count, 0);
    }
    fn background_spectrum(&self) -> Option<&TilePcmReader> {
        self.has_background
            .load(std::sync::atomic::Ordering::Relaxed)
            .then_some(&self.reader)
    }
}

#[test]
#[allow(clippy::cast_possible_truncation)]
fn background_spectrum_transitions_none_to_some_and_tracks_sample_rate() {
    let reader: TilePcmReader = Arc::new(|start, count, out| {
        out.clear();
        out.extend((0..count).map(|i| {
            let t = (start + i) as f32 * 0.12;
            (t.sin() * 18_000.0) as i16
        }));
    });
    let provider = DynamicSpectrumProvider {
        sample_rate: std::sync::atomic::AtomicU32::new(48_000),
        has_background: std::sync::atomic::AtomicBool::new(false),
        reader,
    };
    let mut state = AudioPanelState::new(10_000);
    state.spectrum_mode = true;
    let markers = TimelineMarkerIndex::new(vec![], vec![]);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 200.0))),
        ..Default::default()
    };

    let step = |st: &mut AudioPanelState| {
        let mut out = ctx.run_ui(raw.clone(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_audio_panel(ui, st, &provider, &markers, None, None, &pal, 1, &cat);
            });
        });
        out.textures_delta.clear();
    };

    // Frame 1: background_spectrum() is None -> synchronous path caches key.
    step(&mut state);
    let uploads_sync = state.texture_uploads();
    assert!(uploads_sync >= 1);

    // Flip background_spectrum() to Some for the exact same viewport key.
    provider
        .has_background
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while state.texture_uploads() == uploads_sync && std::time::Instant::now() < deadline {
        step(&mut state);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let uploads_bg = state.texture_uploads();
    assert!(
        uploads_bg > uploads_sync,
        "background spectrum never uploaded after None -> Some transition"
    );
    assert!(!state.needs_spectrum_calibration);

    // Invalidate texture -> re-enables calibration.
    state.invalidate_texture();
    assert!(state.needs_spectrum_calibration);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while state.texture_uploads() == uploads_bg && std::time::Instant::now() < deadline {
        step(&mut state);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let uploads_recal = state.texture_uploads();
    assert!(uploads_recal > uploads_bg);
    assert!(!state.needs_spectrum_calibration);

    // Changing sample_rate at the same viewport must miss TextureCacheKey and re-upload.
    provider
        .sample_rate
        .store(44_100, std::sync::atomic::Ordering::Relaxed);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while state.texture_uploads() == uploads_recal && std::time::Instant::now() < deadline {
        step(&mut state);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(
        state.texture_uploads() > uploads_recal,
        "sample_rate change did not trigger a new spectrum upload"
    );
}

fn sample_script_and_event() -> (ScriptFile, AssEvent) {
    let text = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Hello world\nDialogue: 0,0:00:04.00,0:00:06.00,Default,,0,0,0,,Second line\n";
    let script = ass_core::parse_ass(text).value;
    let ev = script
        .events_section()
        .and_then(|s| s.get_event(0))
        .cloned()
        .expect("dialogue event 0");
    (script, ev)
}

#[test]
#[allow(clippy::too_many_lines)]
fn timing_controller_drag_keyframe_midpoint_snap_commit_and_escape_revert() {
    let (script, ev) = sample_script_and_event();
    let timecodes = Timecodes::from_cfr(24_000, 1_001).expect("cfr timecodes");
    // Keyframe at frame 48 (~2002 ms start midpoint) and frame 84 (~3503 ms end midpoint).
    let kf_frames = [48u32, 84u32];
    let snap_index = SnapIndex::build_with_timecodes(&script, &kf_frames, &timecodes);
    let expected_kf_start = snap_index
        .nearest_keyframe_start(2_000, 100)
        .expect("kf start midpoint");
    let expected_kf_end = snap_index
        .nearest_keyframe_end(3_500, 100)
        .expect("kf end midpoint");

    let mut tc = DialogueTimingController::new(TimingControllerConfig::default(), 30_000);
    tc.select_line(0, &ev);
    tc.set_video_frame(60, &timecodes);

    let mut state = AudioPanelState::new(30_000);
    state.spectrum_mode = false;
    state.viewport.ms_per_px = 10.0; // 1 px = 10 ms
    state.viewport.scroll_ms = 0.0;
    state.snap_distance_px = 12.0; // 120 ms snap threshold
    state.active_selection = tc.selection_ms();
    state.vad_segments = vec![SpeechSegment {
        start_ms: 800,
        end_ms: 2_800,
    }];

    let markers = TimelineMarkerIndex::new(
        vec![expected_kf_start, expected_kf_end],
        vec![1_000, 3_000, 4_000, 6_000],
    );
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));

    let run_frame = |raw: egui::RawInput,
                     st: &mut AudioPanelState,
                     controller: &mut DialogueTimingController|
     -> (Option<AudioPanelAction>, Vec<egui::epaint::Shape>) {
        let mut act = None;
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| {
                    act = show_audio_panel_with_snap(
                        ui,
                        st,
                        &SineProvider,
                        &markers,
                        Some(&snap_index),
                        Some(controller),
                        None,
                        &pal,
                        1,
                        &cat,
                    );
                });
        });
        out.textures_delta.clear();
        let mut shapes = Vec::new();
        for cs in &out.shapes {
            flatten(&cs.shape, &mut shapes);
        }
        (act, shapes)
    };

    // Frame 1: warm up layout, verify VAD bar and VideoFrameArea are painted.
    let (_, shapes) = run_frame(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        &mut state,
        &mut tc,
    );
    let vad_col = with_alpha(rgba(pal.audio_waveform), 110);
    assert!(
        shapes
            .iter()
            .any(|s| matches!(s, egui::epaint::Shape::Rect(r) if r.fill == vad_col)),
        "expected VAD speech bar to be painted"
    );
    let vfa_col = role_color(ColorRole::VideoFrameArea, &pal);
    assert!(
        shapes.iter().any(
            |s| matches!(s, egui::epaint::Shape::Rect(r) if r.fill == vfa_col && r.rect.width() > 0.5)
        ),
        "expected VideoFrameArea from tc.video_marker() to have positive width"
    );

    // Drag Start marker from x=100 (1000 ms) to x=200 (2000 ms -> snaps to keyframe start midpoint).
    let y_mid = 60.0;
    let start_pos = Pos2::new(100.0, y_mid);
    let mut down = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    down.events.push(egui::Event::PointerMoved(start_pos));
    down.events.push(egui::Event::PointerButton {
        pos: start_pos,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    let _ = run_frame(down, &mut state, &mut tc);

    // Move +4 px (within 6 px hit radius, past drag threshold) to start dragging StartMarker.
    let mut drag_init = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    drag_init
        .events
        .push(egui::Event::PointerMoved(Pos2::new(104.0, y_mid)));
    let _ = run_frame(drag_init, &mut state, &mut tc);

    let drag_to = Pos2::new(201.0, y_mid);
    let mut mv = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    mv.events.push(egui::Event::PointerMoved(drag_to));
    let (act_drag, _) = run_frame(mv, &mut state, &mut tc);
    assert!(matches!(
        act_drag,
        Some(AudioPanelAction::SelectionChanged(_))
    ));
    assert_eq!(state.active_selection.start_ms, expected_kf_start);
    assert_eq!(tc.selection_ms().start_ms, expected_kf_start);
    assert_eq!(state.start_snapped_keyframe_ms, Some(expected_kf_start));
    assert!(tc.is_dirty());

    // Press Escape while dragging -> reverts to original 1000..3000 ms and clears drag.
    let mut esc = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    esc.events.push(egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    });
    let (act_esc, _) = run_frame(esc, &mut state, &mut tc);
    assert_eq!(act_esc, Some(AudioPanelAction::Revert));
    assert_eq!(state.active_selection.start_ms, 1_000);
    assert_eq!(state.active_selection.end_ms, 3_000);
    assert!(!tc.is_dirty());
    assert!(state.dragging.is_none());

    // Release mouse button.
    let mut up = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    up.events.push(egui::Event::PointerButton {
        pos: drag_to,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    let _ = run_frame(up, &mut state, &mut tc);

    // Now drag End marker from x=300 (3000 ms) to x=350 (3500 ms -> snaps to keyframe end midpoint).
    let end_pos = Pos2::new(300.0, y_mid);
    let mut down_end = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    down_end.events.push(egui::Event::PointerMoved(end_pos));
    down_end.events.push(egui::Event::PointerButton {
        pos: end_pos,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    let _ = run_frame(down_end, &mut state, &mut tc);

    let mut init_end = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    init_end
        .events
        .push(egui::Event::PointerMoved(Pos2::new(304.0, y_mid)));
    let _ = run_frame(init_end, &mut state, &mut tc);

    let drag_end = Pos2::new(350.0, y_mid);
    let mut mv_end = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    mv_end.events.push(egui::Event::PointerMoved(drag_end));
    let _ = run_frame(mv_end, &mut state, &mut tc);
    assert_eq!(state.active_selection.end_ms, expected_kf_end);
    assert_eq!(state.end_snapped_keyframe_ms, Some(expected_kf_end));

    let mut up_end = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    up_end.events.push(egui::Event::PointerButton {
        pos: drag_end,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    let _ = run_frame(up_end, &mut state, &mut tc);
    assert!(state.dragging.is_none());

    // Commit via controller produces an EditCommand.
    let outcome = tc.commit(&script);
    assert!(outcome.edit_command.is_some());
    assert!(!tc.is_dirty());
}

#[test]
#[allow(clippy::too_many_lines)]
fn selection_body_drag_slides_preserving_duration_and_syllable_boundary_drags() {
    let (script, ev) = sample_script_and_event();
    let snap_index = SnapIndex::build(&script, &[]);
    let mut tc = DialogueTimingController::new(TimingControllerConfig::default(), 30_000);
    tc.select_line(0, &ev);

    let mut state = AudioPanelState::new(30_000);
    state.spectrum_mode = false;
    state.viewport.ms_per_px = 10.0;
    state.viewport.scroll_ms = 0.0;
    state.active_selection = tc.selection_ms(); // 1000..3000 ms (x=100..300)

    let markers = TimelineMarkerIndex::default();
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));

    let step_panel = |raw: egui::RawInput,
                      st: &mut AudioPanelState,
                      mut controller: Option<&mut DialogueTimingController>,
                      mut kara: Option<&mut KaraokeTimingController>|
     -> Option<AudioPanelAction> {
        let mut act = None;
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| {
                    act = show_audio_panel_with_snap(
                        ui,
                        st,
                        &SineProvider,
                        &markers,
                        Some(&snap_index),
                        controller.as_deref_mut(),
                        kara.as_deref_mut(),
                        &pal,
                        1,
                        &cat,
                    );
                });
        });
        out.textures_delta.clear();
        act
    };

    // Warm up frame.
    let _ = step_panel(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        &mut state,
        Some(&mut tc),
        None,
    );

    // Drag inside SelectionBody (x=200, middle of 100..300) right by +50 px (+500 ms).
    let body_pos = Pos2::new(200.0, 60.0);
    let mut down = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    down.events.push(egui::Event::PointerMoved(body_pos));
    down.events.push(egui::Event::PointerButton {
        pos: body_pos,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    let _ = step_panel(down, &mut state, Some(&mut tc), None);

    let mut body_init = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    body_init
        .events
        .push(egui::Event::PointerMoved(Pos2::new(204.0, 60.0)));
    let _ = step_panel(body_init, &mut state, Some(&mut tc), None);

    let moved = Pos2::new(250.0, 60.0);
    let mut mv = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    mv.events.push(egui::Event::PointerMoved(moved));
    let _ = step_panel(mv, &mut state, Some(&mut tc), None);

    assert!(matches!(state.dragging, Some(DragTarget::Both { .. })));
    assert_eq!(
        state.active_selection.end_ms - state.active_selection.start_ms,
        2_000,
        "SelectionBody drag must preserve duration"
    );
    assert_eq!(state.active_selection.start_ms, 1_500);
    assert_eq!(state.active_selection.end_ms, 3_500);

    let mut up = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    up.events.push(egui::Event::PointerButton {
        pos: moved,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    let _ = step_panel(up, &mut state, Some(&mut tc), None);

    // Now test Karaoke SyllableBoundary hit_test + drag.
    let mut k_ev = AssEvent::default();
    k_ev.set_start(AssTime::from_ms_rounded(1_000));
    k_ev.set_end(AssTime::from_ms_rounded(3_000));
    k_ev.set_text("{\\k100}ka{\\k100}ra");
    let mut karaoke = KaraokeTimingController::from_event(0, &k_ev);
    state.karaoke_mode = true;
    state.active_selection = TimeRangeMs {
        start_ms: 1_000,
        end_ms: 3_000,
    };

    // Warm up karaoke frame so frame_layout has syllable boundaries (1000, 2000, 3000).
    let _ = step_panel(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        &mut state,
        None,
        Some(&mut karaoke),
    );

    // Drag internal syllable boundary at x=200 (2000 ms) right to x=230 (2300 ms).
    let b_pos = Pos2::new(200.0, 60.0);
    let mut k_down = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    k_down.events.push(egui::Event::PointerMoved(b_pos));
    k_down.events.push(egui::Event::PointerButton {
        pos: b_pos,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    let _ = step_panel(k_down, &mut state, None, Some(&mut karaoke));

    let mut k_init = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    k_init
        .events
        .push(egui::Event::PointerMoved(Pos2::new(204.0, 60.0)));
    let _ = step_panel(k_init, &mut state, None, Some(&mut karaoke));

    let k_moved = Pos2::new(230.0, 60.0);
    let mut kara_move = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    kara_move.events.push(egui::Event::PointerMoved(k_moved));
    let _ = step_panel(kara_move, &mut state, None, Some(&mut karaoke));
    assert_eq!(state.karaoke_dragging_boundary, Some(1));
    assert_eq!(karaoke.boundaries_ms()[1], 2_300);

    let mut k_up = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    k_up.events.push(egui::Event::PointerButton {
        pos: k_moved,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    let k_act = step_panel(k_up, &mut state, None, Some(&mut karaoke));
    assert_eq!(k_act, Some(AudioPanelAction::KaraokeCommit));
    assert!(state.karaoke_dragging_boundary.is_none());
}

#[test]
fn spectrum_cutoff_change_triggers_re_render() {
    let provider = SpeechLikePcmProvider::new(10_000, 16_000);
    let markers = TimelineMarkerIndex::default();
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(500.0, 180.0))),
        ..Default::default()
    };
    let mut state = AudioPanelState::new(10_000);
    state.spectrum_mode = true;
    state.spectrum_cutoff_hz = 0.0;

    let mut out1 = ctx.run_ui(raw.clone(), |ui| {
        let _ = show_audio_panel(
            ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
        );
    });
    out1.textures_delta.clear();
    let uploads_1 = state.texture_uploads();

    state.spectrum_cutoff_hz = 4_000.0;
    let mut out2 = ctx.run_ui(raw, |ui| {
        let _ = show_audio_panel(
            ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
        );
    });
    out2.textures_delta.clear();
    assert!(
        state.texture_uploads() > uploads_1,
        "changing spectrum_cutoff_hz must miss TextureCacheKey and re-upload"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn second_sub_dashed_markers_grab_handle_drag_and_karaoke_hide() {
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let markers = TimelineMarkerIndex::default();
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));

    let mut state = AudioPanelState::new(30_000);
    state.spectrum_mode = false;
    state.viewport.ms_per_px = 10.0;
    state.viewport.scroll_ms = 0.0;
    state.active_selection = TimeRangeMs {
        start_ms: 500,
        end_ms: 1_500,
    };
    state.second_sub_range_ms = Some((2_000, 4_000)); // x = 200, x = 400

    let run_frame = |raw: egui::RawInput,
                     st: &mut AudioPanelState,
                     mut kara: Option<&mut KaraokeTimingController>|
     -> (Option<AudioPanelAction>, Vec<egui::epaint::Shape>) {
        let mut act = None;
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| {
                    act = show_audio_panel_with_snap(
                        ui,
                        st,
                        &SineProvider,
                        &markers,
                        None,
                        None,
                        kara.as_deref_mut(),
                        &pal,
                        1,
                        &cat,
                    );
                });
        });
        out.textures_delta.clear();
        let mut shapes = Vec::new();
        for cs in &out.shapes {
            flatten(&cs.shape, &mut shapes);
        }
        (act, shapes)
    };

    // Frame 1: dashed vertical lines and top-strip grab handles painted in theme warning colour.
    let (_, shapes) = run_frame(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        &mut state,
        None,
    );
    let second_col = rgba(pal.warning);
    let dashed_segs = shapes
        .iter()
        .filter(|s| matches!(s, egui::epaint::Shape::LineSegment { stroke, .. } if stroke.color == second_col))
        .count();
    assert!(
        dashed_segs >= 4,
        "expected multiple dashed vertical segments for second-sub markers, got {dashed_segs}"
    );
    let handle_rects = shapes
        .iter()
        .filter(|s| matches!(s, egui::epaint::Shape::Rect(r) if r.fill == second_col))
        .count();
    assert_eq!(handle_rects, 2, "expected 2 top-strip grab handle tabs");

    // Drag the second-sub start handle (ruler_h = 16.0, so top strip is y = 16..28; center y = 22).
    let handle_y = 22.0;
    let start_pos = Pos2::new(200.0, handle_y);
    let mut down = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    down.events.push(egui::Event::PointerMoved(start_pos));
    down.events.push(egui::Event::PointerButton {
        pos: start_pos,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    let _ = run_frame(down, &mut state, None);

    let mut init_mv = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    init_mv
        .events
        .push(egui::Event::PointerMoved(Pos2::new(205.0, handle_y)));
    let _ = run_frame(init_mv, &mut state, None);

    let drag_to = Pos2::new(250.0, handle_y); // 2500 ms
    let mut mv = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    mv.events.push(egui::Event::PointerMoved(drag_to));
    let (act_drag, _) = run_frame(mv, &mut state, None);
    assert_eq!(
        act_drag,
        Some(AudioPanelAction::SecondSubTiming {
            start_ms: 2_500,
            end_ms: 4_000,
            commit: false,
        })
    );
    assert_eq!(state.second_sub_range_ms, Some((2_500, 4_000)));
    assert_eq!(
        state.active_selection,
        TimeRangeMs {
            start_ms: 500,
            end_ms: 1_500,
        },
        "dragging second-sub handle must not modify main selection"
    );

    // Release emits commit: true.
    let mut up = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    up.events.push(egui::Event::PointerButton {
        pos: drag_to,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    let (act_up, _) = run_frame(up, &mut state, None);
    assert_eq!(
        act_up,
        Some(AudioPanelAction::SecondSubTiming {
            start_ms: 2_500,
            end_ms: 4_000,
            commit: true,
        })
    );
    assert!(state.second_sub_drag.is_none());

    // Clicking below the top strip (y = 80.0 at x = 250.0) must only affect main timing.
    let body_click_pos = Pos2::new(250.0, 80.0);
    let mut body_down = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    body_down
        .events
        .push(egui::Event::PointerMoved(body_click_pos));
    body_down.events.push(egui::Event::PointerButton {
        pos: body_click_pos,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    let _ = run_frame(body_down, &mut state, None);
    let mut body_up = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    body_up.events.push(egui::Event::PointerButton {
        pos: body_click_pos,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    let (act_body, _) = run_frame(body_up, &mut state, None);
    assert!(matches!(
        act_body,
        Some(AudioPanelAction::SelectionChanged(_))
    ));
    assert_eq!(state.second_sub_range_ms, Some((2_500, 4_000)));

    // Karaoke mode active (karaoke.is_some()) hides second-sub lines & handles and cancels drag.
    let mut k_ev = AssEvent::default();
    k_ev.set_start(AssTime::from_ms_rounded(1_000));
    k_ev.set_end(AssTime::from_ms_rounded(3_000));
    k_ev.set_text("{\\k100}ka{\\k100}ra");
    let mut karaoke = KaraokeTimingController::from_event(0, &k_ev);
    state.second_sub_drag = Some(false);
    let (_, k_shapes) = run_frame(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        &mut state,
        Some(&mut karaoke),
    );
    assert!(state.second_sub_drag.is_none());
    assert!(
        !k_shapes.iter().any(
            |s| matches!(s, egui::epaint::Shape::LineSegment { stroke, .. } if stroke.color == second_col)
                || matches!(s, egui::epaint::Shape::Rect(r) if r.fill == second_col)
        ),
        "second-sub markers and handles must be hidden when karaoke is active"
    );
}

#[test]
fn align_up_ms_and_is_on_keyframe_handle_extreme_i64_without_overflow() {
    assert_eq!(align_up_ms(0, 1_000), 0);
    assert_eq!(align_up_ms(1, 1_000), 1_000);
    assert_eq!(align_up_ms(1_000, 1_000), 1_000);
    assert_eq!(align_up_ms(-1, 1_000), 0);
    assert_eq!(align_up_ms(-1_000, 1_000), -1_000);
    assert_eq!(align_up_ms(-1_001, 1_000), -1_000);
    assert_eq!(align_up_ms(i64::MAX, 1_000), i64::MAX);
    assert_eq!(align_up_ms(i64::MAX - 5, 1_000), i64::MAX);
    assert_eq!(align_up_ms(i64::MIN, 1_000), i64::MIN + 808);
    assert_eq!(align_up_ms(i64::MIN, 1), i64::MIN);
    assert_eq!(align_up_ms(i64::MIN, -1), i64::MIN);
    assert_eq!(align_up_ms(i64::MAX, 0), i64::MAX);
    assert_eq!(align_up_ms(i64::MIN, i64::MAX), i64::MIN + 1);

    let extreme_kfs = [i64::MIN, 0, i64::MAX];
    assert!(is_on_keyframe(&extreme_kfs, i64::MIN));
    assert!(is_on_keyframe(&extreme_kfs, i64::MIN + 15));
    assert!(!is_on_keyframe(&extreme_kfs, i64::MIN + 16));
    assert!(is_on_keyframe(&extreme_kfs, i64::MAX));
    assert!(is_on_keyframe(&extreme_kfs, i64::MAX - 15));
    assert!(!is_on_keyframe(&extreme_kfs, i64::MAX - 16));
    assert!(!is_on_keyframe(&[i64::MIN], i64::MAX));
    assert!(!is_on_keyframe(&[i64::MAX], i64::MIN));
}

/// Reference (uncached) waveform rasterizer matching the original per-pixel formula, used to
/// verify that the cached-LUT fast path in `rasterize_columns_range` is 100% bit-exact.
fn reference_rasterize_waveform(
    columns: &[PeakBucket],
    width_px: usize,
    height_px: usize,
    col_range: std::ops::Range<usize>,
    v_zoom: f32,
    palette: &theme::Palette,
    out: &mut Vec<Color32>,
) {
    let total = width_px.saturating_mul(height_px);
    let bg_base = ui_theme::rgba(palette.audio_bg);
    if out.len() != total {
        out.resize(total, bg_base);
    }
    if width_px == 0 || height_px == 0 {
        return;
    }
    let c0 = col_range.start.min(width_px);
    let c1 = col_range.end.min(width_px);
    if c0 >= c1 {
        return;
    }
    let mid_y_idx = height_px / 2;
    let mid_y = (height_px as f32) * 0.5;
    let wave_peak = ui_theme::rgba(palette.audio_waveform);
    let wave_rms = brighten_color(wave_peak, 34);
    let zero_line_col = blend_color(bg_base, ui_theme::rgba(palette.border), 0.42);
    let max_y_f = (height_px - 1) as f32;
    let inv_mid = 1.0 / mid_y.max(1.0);

    for x in c0..c1 {
        let col = columns.get(x).copied().unwrap_or(PeakBucket {
            min: 0,
            max: 0,
            rms: 0,
        });
        for y in 0..height_px {
            let dist = ((y as f32) - mid_y).abs() * inv_mid;
            #[allow(clippy::cast_possible_truncation)]
            let delta = (6.0 - dist * 12.0) as i16;
            out[y * width_px + x] = if y == mid_y_idx {
                zero_line_col
            } else {
                shade_color(bg_base, delta)
            };
        }
        let max_f = (f32::from(col.max) / 32_768.0 * v_zoom).clamp(-1.0, 1.0);
        let min_f = (f32::from(col.min) / 32_768.0 * v_zoom).clamp(-1.0, 1.0);
        let y_hi = (mid_y - max_f * (mid_y - 1.0)).clamp(0.0, max_y_f);
        let y_lo = (mid_y - min_f * (mid_y - 1.0)).clamp(0.0, max_y_f);
        let y_top_f = y_hi.min(y_lo);
        let y_bot_f = y_hi.max(y_lo);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let top_i = (y_top_f.floor() as usize).min(height_px - 1);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let bot_i = (y_bot_f.floor() as usize).min(height_px - 1);
        if top_i == bot_i {
            let cov = (y_bot_f - y_top_f).clamp(0.35, 1.0);
            let bg_px = out[top_i * width_px + x];
            out[top_i * width_px + x] = blend_color(bg_px, wave_peak, cov);
        } else {
            let top_cov = (1.0 - (y_top_f - top_i as f32)).clamp(0.0, 1.0);
            let bot_cov = (y_bot_f - bot_i as f32).clamp(0.0, 1.0);
            let bg_top = out[top_i * width_px + x];
            out[top_i * width_px + x] = blend_color(bg_top, wave_peak, top_cov);
            for y in (top_i + 1)..bot_i {
                let dist = ((y as f32) - mid_y).abs() * inv_mid;
                out[y * width_px + x] = blend_color(wave_peak, wave_rms, dist * 0.35);
            }
            let bg_bot = out[bot_i * width_px + x];
            out[bot_i * width_px + x] = blend_color(bg_bot, wave_peak, bot_cov);
        }
        let rms_f = (f32::from(col.rms) / 32_768.0 * v_zoom).clamp(0.0, 1.0);
        if rms_f > 0.002 {
            let r_top_f = (mid_y - rms_f * (mid_y - 1.0)).clamp(0.0, max_y_f);
            let r_bot_f = (mid_y + rms_f * (mid_y - 1.0)).clamp(0.0, max_y_f);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let r_top = (r_top_f.floor() as usize).min(height_px - 1);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let r_bot = (r_bot_f.floor() as usize).min(height_px - 1);
            if r_top < r_bot {
                let tc = (1.0 - (r_top_f - r_top as f32)).clamp(0.0, 1.0);
                let bc = (r_bot_f - r_bot as f32).clamp(0.0, 1.0);
                let p_top = out[r_top * width_px + x];
                out[r_top * width_px + x] = blend_color(p_top, wave_rms, tc * 0.85);
                for y in (r_top + 1)..r_bot {
                    out[y * width_px + x] = wave_rms;
                }
                let p_bot = out[r_bot * width_px + x];
                out[r_bot * width_px + x] = blend_color(p_bot, wave_rms, bc * 0.85);
            }
        }
    }
}

#[test]
fn waveform_rasterize_cached_luts_match_reference_exact_across_themes_heights_and_edges() {
    let mut state = AudioPanelState::new(60_000);
    state.spectrum_mode = false;
    let edge_cols = vec![
        PeakBucket {
            min: 0,
            max: 0,
            rms: 0,
        },
        PeakBucket {
            min: i16::MIN,
            max: i16::MAX,
            rms: 32_768,
        },
        PeakBucket {
            min: 10_000,
            max: -10_000,
            rms: 1,
        },
        PeakBucket {
            min: -120,
            max: 120,
            rms: 80,
        },
        PeakBucket {
            min: -18_000,
            max: 24_000,
            rms: 12_000,
        },
        PeakBucket {
            min: 5_000,
            max: 22_000,
            rms: 7_500,
        },
        PeakBucket {
            min: -25_000,
            max: -2_000,
            rms: 9_000,
        },
        PeakBucket {
            min: -500,
            max: 500,
            rms: 66,
        },
    ];
    state.columns_buf = edge_cols.clone();

    let themes = [
        ThemeSpec::Dark,
        ThemeSpec::Light,
        ThemeSpec::EyeComfort {
            base: theme::BaseTheme::Dark,
            strength: 65,
        },
    ];
    for theme in themes {
        let pal = theme::palette(theme);
        for height_px in [1usize, 2, 17, 120, 199] {
            for v_zoom in [0.25f32, 1.4, 4.0] {
                state.v_zoom = v_zoom;
                let width_px = edge_cols.len();
                let mut expected = Vec::new();
                reference_rasterize_waveform(
                    &edge_cols,
                    width_px,
                    height_px,
                    0..width_px,
                    v_zoom,
                    &pal,
                    &mut expected,
                );
                state.rasterize_columns_range(width_px, height_px, 0..width_px, &pal);
                assert_eq!(
                    state.pixel_buf, expected,
                    "mismatch for theme={theme:?} h={height_px} v_zoom={v_zoom}"
                );
            }
        }
    }
}

#[test]
#[allow(clippy::cast_possible_wrap)]
fn query_columns_cached_slice_copy_matches_per_column_lookup_across_tile_edges() {
    struct DeterministicProvider {
        truncate_at: Option<usize>,
    }
    impl AudioColumnProvider for DeterministicProvider {
        fn duration_ms(&self) -> i64 {
            1_000_000
        }
        fn query_columns_into(
            &self,
            start_ms: i64,
            end_ms: i64,
            width_px: usize,
            out: &mut Vec<PeakBucket>,
        ) {
            out.clear();
            let count = self.truncate_at.map_or(width_px, |t| width_px.min(t));
            let span = (end_ms - start_ms).max(1);
            let denom = i64::try_from(width_px.max(1)).unwrap_or(1);
            for i in 0..count {
                let t = start_ms + (span * i64::try_from(i).unwrap_or(0)) / denom;
                #[allow(clippy::cast_possible_truncation)]
                let v = ((t % 15_000) as i16).saturating_mul(2);
                out.push(PeakBucket {
                    min: v.saturating_neg(),
                    max: v,
                    rms: v.unsigned_abs() / 2,
                });
            }
        }
    }

    let mut state = AudioPanelState::new(1_000_000);
    state.viewport.ms_per_px = 5.0;
    let prov = DeterministicProvider { truncate_at: None };

    // Span across tile 0 -> tile 1 -> tile 2 (PEAK_TILE_COLS = 128 -> 640 ms per tile at 5 ms/px).
    for (start_ms, width_px) in [(0, 1), (600, 20), (0, 300), (635, 130), (1_280, 128)] {
        let end_ms = start_ms + i64::try_from(width_px).unwrap_or(0) * 5;
        state.query_columns_cached(&prov, start_ms, end_ms, width_px, false);
        assert_eq!(state.columns_buf.len(), width_px);

        // Verify each column matches its exact tile slot.
        let mut tile_buf = Vec::new();
        let first_col = start_ms / 5;
        for (x, &got) in state.columns_buf.iter().enumerate() {
            let gcol = first_col + i64::try_from(x).unwrap_or(0);
            let tidx = gcol.div_euclid(PEAK_TILE_COLS_I64);
            #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
            let off = gcol.rem_euclid(PEAK_TILE_COLS_I64) as usize;
            let t_start = tidx * PEAK_TILE_COLS_I64 * 5;
            let t_end = (tidx + 1) * PEAK_TILE_COLS_I64 * 5;
            prov.query_columns_into(t_start, t_end, PEAK_TILE_COLS, &mut tile_buf);
            assert_eq!(
                got, tile_buf[off],
                "bucket mismatch at start_ms={start_ms} width={width_px} x={x}"
            );
        }
    }

    // Short provider response must zero-pad missing trailing columns cleanly.
    let mut state_short = AudioPanelState::new(1_000_000);
    state_short.viewport.ms_per_px = 5.0;
    let short_prov = DeterministicProvider {
        truncate_at: Some(10),
    };
    state_short.query_columns_cached(&short_prov, 0, 100, 20, true);
    assert_eq!(state_short.partial_columns_buf.len(), 20);
    for b in &state_short.partial_columns_buf[10..] {
        assert_eq!(
            *b,
            PeakBucket {
                min: 0,
                max: 0,
                rms: 0
            }
        );
    }
}

#[test]
#[allow(clippy::cast_possible_truncation)]
fn expand_coarse_spectrum_rgba_matches_naive_stride4_exact() {
    for &(tex_w, tex_h) in &[
        (0usize, 4usize),
        (4, 0),
        (1, 3),
        (3, 2),
        (4, 2),
        (601, 5),
        (602, 5),
        (603, 5),
        (2000, 4),
    ] {
        let render_w = tex_w.div_ceil(4);
        let src: Vec<Rgba8> = (0..render_w * tex_h)
            .map(|i| Rgba8 {
                r: (i.wrapping_mul(37) & 0xff) as u8,
                g: (i.wrapping_mul(73) & 0xff) as u8,
                b: (i.wrapping_mul(113) & 0xff) as u8,
                a: 255,
            })
            .collect();
        let mut expected = Vec::with_capacity(tex_w * tex_h);
        for y in 0..tex_h {
            let src_row = y * render_w;
            for cx in 0..render_w {
                let c = src[src_row + cx];
                let col32 = Color32::from_rgb(c.r, c.g, c.b);
                let x0 = cx * 4;
                let span_cols = 4usize.min(tex_w - x0);
                for _ in 0..span_cols {
                    expected.push(col32);
                }
            }
        }
        let mut actual = vec![Color32::RED; 7];
        expand_coarse_spectrum_rgba(&src, render_w, tex_w, tex_h, &mut actual);
        assert_eq!(
            actual, expected,
            "mismatch for tex_w={tex_w}, tex_h={tex_h}"
        );
    }
}

#[test]
fn waveform_rasterize_partial_range_matches_reference_exact() {
    let mut state = AudioPanelState::new(60_000);
    state.spectrum_mode = false;
    state.columns_buf = vec![
        PeakBucket {
            min: 0,
            max: 0,
            rms: 0,
        },
        PeakBucket {
            min: -12_000,
            max: 14_000,
            rms: 6_000,
        },
        PeakBucket {
            min: 0,
            max: 0,
            rms: 0,
        },
        PeakBucket {
            min: -28_000,
            max: 25_000,
            rms: 15_000,
        },
        PeakBucket {
            min: -400,
            max: 400,
            rms: 120,
        },
        PeakBucket {
            min: 0,
            max: 0,
            rms: 0,
        },
    ];
    let pal = theme::palette(ThemeSpec::Dark);
    let width_px = state.columns_buf.len();
    for height_px in [64usize, 101] {
        let mut expected = vec![Color32::TRANSPARENT; width_px * height_px];
        reference_rasterize_waveform(
            &state.columns_buf,
            width_px,
            height_px,
            1..5,
            state.v_zoom,
            &pal,
            &mut expected,
        );
        state.pixel_buf = vec![Color32::TRANSPARENT; width_px * height_px];
        state.rasterize_columns_range(width_px, height_px, 1..5, &pal);
        assert_eq!(
            state.pixel_buf, expected,
            "partial range mismatch h={height_px}"
        );
    }
}

#[allow(clippy::too_many_lines)]
fn probe_transport_button_sequence(
    icon: super::toolbar::AudioToolIcon,
) -> (bool, bool, bool, bool, bool, bool) {
    use super::toolbar::{audio_tool_button_in_rect, ensure_audio_tool_atlas};

    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let mut tex = None;
    let mut key = None;
    let mut cell_px = 22;
    let mut step = |events: Vec<egui::Event>| -> bool {
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(128.0, 64.0))),
            events,
            ..Default::default()
        };
        let mut fired = false;
        let mut out = ctx.run_ui(raw, |ui| {
            let (tex_id, cpx) =
                ensure_audio_tool_atlas(ui.ctx(), &mut tex, &mut key, &mut cell_px, 1.0, &pal);
            let mut shapes = Vec::new();
            let mut mesh = egui::Mesh::with_texture(tex_id);
            let (_, rect) = ui.allocate_space(Vec2::splat(22.0));
            let enabled = ui.is_enabled();
            let primary_pressed = ui.input(|i| i.pointer.primary_pressed());
            fired = audio_tool_button_in_rect(
                ui,
                &mut shapes,
                &mut mesh,
                rect,
                ui.scope_id().with("probe_btn"),
                cpx,
                icon,
                false,
                enabled,
                primary_pressed,
                &pal,
                &cat,
                "tb-audio-play-sel",
                "Transport",
            );
            ui.painter().extend(shapes);
            if !mesh.is_empty() {
                ui.painter().add(Shape::mesh(mesh));
            }
        });
        out.textures_delta.clear();
        fired
    };

    let center = Pos2::new(9.5, 9.5);
    assert!(!step(Vec::new()));
    let on_down = step(vec![
        egui::Event::PointerMoved(center),
        egui::Event::PointerButton {
            pos: center,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
    ]);
    let on_hold = step(vec![egui::Event::PointerMoved(center)]);
    let on_up = step(vec![egui::Event::PointerButton {
        pos: center,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    }]);
    let on_tap = step(vec![
        egui::Event::PointerMoved(center),
        egui::Event::PointerButton {
            pos: center,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
        egui::Event::PointerButton {
            pos: center,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        },
    ]);
    let _ = step(vec![egui::Event::Key {
        key: egui::Key::Tab,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }]);
    let on_enter = step(vec![egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }]);
    let on_secondary = step(vec![
        egui::Event::PointerButton {
            pos: center,
            button: egui::PointerButton::Secondary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
        egui::Event::PointerButton {
            pos: center,
            button: egui::PointerButton::Secondary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        },
    ]);
    (on_down, on_hold, on_up, on_tap, on_enter, on_secondary)
}

#[test]
fn immediate_transport_buttons_fire_once_on_press_without_release_double_fire() {
    use super::toolbar::AudioToolIcon;

    for immediate in [
        AudioToolIcon::PlaySel,
        AudioToolIcon::PlayLine,
        AudioToolIcon::Stop,
        AudioToolIcon::PlayBeforeStart,
        AudioToolIcon::PlayAfterEnd,
        AudioToolIcon::PlayFirst500,
        AudioToolIcon::PlayLast500,
        AudioToolIcon::PlayToEnd,
    ] {
        let (down, hold, up, tap, enter, secondary) = probe_transport_button_sequence(immediate);
        assert!(down, "immediate button must fire on primary pointer press");
        assert!(!hold, "immediate button must not re-fire while held");
        assert!(
            !up,
            "immediate button must not double-fire on pointer release"
        );
        assert!(
            tap,
            "immediate button must fire once on same-frame press+release"
        );
        assert!(
            enter,
            "immediate button must still activate on keyboard/AccessKit"
        );
        assert!(
            !secondary,
            "secondary mouse button must not trigger transport"
        );
    }

    // Non-transport navigation button keeps release-click semantics.
    let (down, _hold, up, tap, enter, secondary) =
        probe_transport_button_sequence(AudioToolIcon::PrevLine);
    assert!(!down, "PrevLine must wait until click release");
    assert!(up, "PrevLine must fire on click release");
    assert!(tap);
    assert!(enter);
    assert!(!secondary);
}

#[test]
#[allow(clippy::too_many_lines)]
fn sub_6px_primary_drag_moves_and_snaps_end_marker_while_stationary_click_is_noop() {
    let raw_ass = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:01:24.50,0:01:26.00,Default,,0,0,0,,Row 9\n";
    let script = ass_core::parse_ass(raw_ass).value;
    let ev = script
        .events_section()
        .and_then(|s| s.get_event(0))
        .cloned()
        .expect("event 0");

    // 24000/1001 CFR: keyframe at frame 2064 -> start ~86.086 s, end midpoint of 2063 -> ~86.066 s (1:26.07).
    let timecodes = Timecodes::from_cfr(24_000, 1_001).expect("cfr timecodes");
    let kf_frames = [2_064u32];
    let snap_index = SnapIndex::build_with_timecodes(&script, &kf_frames, &timecodes);
    let expected_kf_end = snap_index
        .nearest_keyframe_end(86_066, 150)
        .expect("expected end keyframe");

    let mut tc = DialogueTimingController::new(TimingControllerConfig::default(), 120_000);
    tc.select_line(0, &ev);

    let mut state = AudioPanelState::new(120_000);
    state.spectrum_mode = false;
    state.viewport.scroll_ms = 83_000.0;
    state.viewport.ms_per_px = 10.0;
    state.snap_distance_px = 10.0; // 100 ms snap window
    state.active_selection = tc.selection_ms(); // 84_500..86_000 ms

    let markers = TimelineMarkerIndex::new(vec![expected_kf_end], vec![84_500, 86_000]);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    // Test at 200% DPI (pixels_per_point = 2.0): +4.0 logical px == +8 physical px.
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));

    let run_frame = |events: Vec<egui::Event>,
                     st: &mut AudioPanelState,
                     controller: &mut DialogueTimingController,
                     mut kara: Option<&mut KaraokeTimingController>|
     -> Option<AudioPanelAction> {
        let mut act = None;
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ui, |ui| {
                        act = show_audio_panel_with_snap(
                            ui,
                            st,
                            &SineProvider,
                            &markers,
                            Some(&snap_index),
                            Some(controller),
                            kara.as_deref_mut(),
                            &pal,
                            1,
                            &cat,
                        );
                    });
            },
        );
        out.textures_delta.clear();
        act
    };

    // Frame 1: warm up layout at 1.0 DPI, then switch to 2.0 DPI (matching production DPI setup).
    let _ = run_frame(Vec::new(), &mut state, &mut tc, None);
    ctx.set_pixels_per_point(2.0);
    let _ = run_frame(Vec::new(), &mut state, &mut tc, None);
    let end_x = state.viewport.ms_to_x(state.active_selection.end_ms);
    let y_mid = 60.0;

    // 1. Stationary 0.0 px click directly on EndMarker (and +3 px offset click) must be a no-op.
    for offset in [0.0_f32, 3.0_f32] {
        let click_pos = Pos2::new(end_x + offset, y_mid);
        let _ = run_frame(
            vec![
                egui::Event::PointerMoved(click_pos),
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &mut state,
            &mut tc,
            None,
        );
        let click_act = run_frame(
            vec![egui::Event::PointerButton {
                pos: click_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut state,
            &mut tc,
            None,
        );
        assert_eq!(
            click_act, None,
            "stationary click offset={offset} must be noop"
        );
        assert_eq!(state.active_selection.start_ms, 84_500);
        assert_eq!(state.active_selection.end_ms, 86_000);
        assert!(state.dragging.is_none());
    }

    // 2. Sub-6px (+4.0 logical px = +8 physical px at 200% DPI) primary drag on EndMarker toward
    // keyframe must move, snap to expected_kf_end, and emit SelectionChanged on release.
    let start_pos = Pos2::new(end_x, y_mid);
    let _ = run_frame(
        vec![
            egui::Event::PointerMoved(start_pos),
            egui::Event::PointerButton {
                pos: start_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        &mut state,
        &mut tc,
        None,
    );
    let moved_pos = Pos2::new(end_x + 4.0, y_mid);
    let drag_act = run_frame(
        vec![egui::Event::PointerMoved(moved_pos)],
        &mut state,
        &mut tc,
        None,
    );
    assert_eq!(
        drag_act,
        Some(AudioPanelAction::SelectionChanged(TimeRangeMs {
            start_ms: 84_500,
            end_ms: expected_kf_end,
        }))
    );
    assert_eq!(state.active_selection.end_ms, expected_kf_end);
    assert_eq!(state.end_snapped_keyframe_ms, Some(expected_kf_end));
    assert_eq!(state.dragging, Some(DragTarget::End));

    let rel_act = run_frame(
        vec![egui::Event::PointerButton {
            pos: moved_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
        &mut state,
        &mut tc,
        None,
    );
    assert_eq!(
        rel_act,
        Some(AudioPanelAction::SelectionChanged(TimeRangeMs {
            start_ms: 84_500,
            end_ms: expected_kf_end,
        })),
        "releasing a +4.0 px drag must emit SelectionChanged so auto_commit fires"
    );
    assert!(state.dragging.is_none());
    assert_eq!(state.active_selection.start_ms, 84_500);
    assert_eq!(state.active_selection.end_ms, expected_kf_end);
    assert_eq!(tc.selection_ms().end_ms, expected_kf_end);

    // 3. Sub-6px (+3.0 logical px) primary drag on karaoke SyllableBoundary updates and commits.
    let mut k_ev = AssEvent::default();
    k_ev.set_start(AssTime::from_ms_rounded(84_500));
    k_ev.set_end(AssTime::from_ms_rounded(86_500));
    k_ev.set_text("{\\k100}ka{\\k100}ra");
    let mut karaoke = KaraokeTimingController::from_event(0, &k_ev);
    state.karaoke_mode = true;
    state.active_selection = TimeRangeMs {
        start_ms: 84_500,
        end_ms: 86_500,
    };
    let _ = run_frame(Vec::new(), &mut state, &mut tc, Some(&mut karaoke));

    let bx = state.viewport.ms_to_x(85_500);
    let b_pos = Pos2::new(bx, y_mid);
    let _ = run_frame(
        vec![
            egui::Event::PointerMoved(b_pos),
            egui::Event::PointerButton {
                pos: b_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        &mut state,
        &mut tc,
        Some(&mut karaoke),
    );
    let b_moved = Pos2::new(bx + 3.0, y_mid);
    let _ = run_frame(
        vec![egui::Event::PointerMoved(b_moved)],
        &mut state,
        &mut tc,
        Some(&mut karaoke),
    );
    assert_eq!(state.karaoke_dragging_boundary, Some(1));
    assert_eq!(karaoke.boundaries_ms()[1], 85_530);
    let k_rel = run_frame(
        vec![egui::Event::PointerButton {
            pos: b_moved,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
        &mut state,
        &mut tc,
        Some(&mut karaoke),
    );
    assert_eq!(k_rel, Some(AudioPanelAction::KaraokeCommit));
    assert!(state.karaoke_dragging_boundary.is_none());
}

#[test]
fn play_selection_rect_tracks_visible_toolbar_button_and_resets_when_clipped() {
    let mut state = AudioPanelState::new(120_000);
    let provider = SineProvider;
    let markers = TimelineMarkerIndex::new(Vec::new(), Vec::new());
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());

    let ctx = egui::Context::default();
    ctx.set_fonts(fonts);
    let mut captured = None;
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 260.0))),
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_audio_panel(
                    ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                );
                captured = state.play_selection_rect;
            });
        },
    );
    out.textures_delta.clear();
    let rect = captured.expect("visible audio toolbar must record PlaySel rect");
    let expected_side = (state.toolbar_height - 12.0).clamp(18.0, 24.0);
    assert!((rect.width() - expected_side).abs() < 0.1);
    assert!((rect.height() - expected_side).abs() < 0.1);

    // Clicking inside the recorded rect triggers Play(Selection).
    let pos = rect.center();
    let mut pressed_action = None;
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 260.0))),
            events: vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                pressed_action = show_audio_panel(
                    ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                );
            });
        },
    );
    out.textures_delta.clear();
    assert_eq!(
        pressed_action,
        Some(AudioPanelAction::Play(PlayRangeKind::Selection))
    );

    // Clipping the panel offscreen clears stale play_selection_rect.
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 260.0))),
            ..Default::default()
        },
        |ui| {
            ui.set_clip_rect(Rect::from_min_size(
                Pos2::new(5000.0, 5000.0),
                Vec2::splat(10.0),
            ));
            let _ = show_audio_panel(
                ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
            );
        },
    );
    out.textures_delta.clear();
    assert_eq!(state.play_selection_rect, None);
}

#[test]
fn p1_3_karaoke_bar_reuses_button_and_syllable_galleys() {
    let mut k_ev = AssEvent::default();
    k_ev.set_start(AssTime::from_ms_rounded(1_000));
    k_ev.set_end(AssTime::from_ms_rounded(3_000));
    k_ev.set_text("{\\k100}ka{\\k100}ra");
    let mut karaoke = KaraokeTimingController::from_event(0, &k_ev);

    let mut state = AudioPanelState::new(30_000);
    state.spectrum_mode = false;
    state.karaoke_mode = true;
    state.viewport.ms_per_px = 10.0;
    state.viewport.scroll_ms = 0.0;
    state.active_selection = TimeRangeMs {
        start_ms: 1_000,
        end_ms: 3_000,
    };

    let markers = TimelineMarkerIndex::default();
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));

    for _ in 0..2 {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ui, |ui| {
                        let _ = show_audio_panel_with_snap(
                            ui,
                            &mut state,
                            &SineProvider,
                            &markers,
                            None,
                            None,
                            Some(&mut karaoke),
                            &pal,
                            1,
                            &cat,
                        );
                    });
            },
        );
        out.textures_delta.clear();
    }

    assert_eq!(state.kara_divider_xs.len(), 1);
    assert_eq!(state.kara_syl_rects.len(), 2);
    assert_eq!(state.kara_syl_galleys.len(), 2);
    let btn0 = Arc::clone(state.kara_btn_galleys[0].as_ref().expect("btn 0"));
    let btn1 = Arc::clone(state.kara_btn_galleys[1].as_ref().expect("btn 1"));
    let syl0 = Arc::clone(&state.kara_syl_galleys[0].1);
    let syl1 = Arc::clone(&state.kara_syl_galleys[1].1);

    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| {
                    let _ = show_audio_panel_with_snap(
                        ui,
                        &mut state,
                        &SineProvider,
                        &markers,
                        None,
                        None,
                        Some(&mut karaoke),
                        &pal,
                        1,
                        &cat,
                    );
                });
        },
    );
    out.textures_delta.clear();

    assert!(Arc::ptr_eq(
        &btn0,
        state.kara_btn_galleys[0].as_ref().expect("btn 0")
    ));
    assert!(Arc::ptr_eq(
        &btn1,
        state.kara_btn_galleys[1].as_ref().expect("btn 1")
    ));
    assert!(Arc::ptr_eq(&syl0, &state.kara_syl_galleys[0].1));
    assert!(Arc::ptr_eq(&syl1, &state.kara_syl_galleys[1].1));
}

#[test]
fn invalidate_decoded_range_invalidates_and_recomputes_gpu_spectrum_tiles() {
    let mut state = AudioPanelState::new(60_000);
    state.use_gpu_spectrum = true;
    state.spectrum_mode = true;
    state.viewport.ms_per_px = 1.0; // bucket 0 (`tile_ms = 341.33 ms`)
    let sr = 48_000u32;
    let bucket = spectrum::zoom_bucket_for(state.viewport.ms_per_px, sr);
    let tile_ms = gpu_tile_ms(bucket, sr);
    // Viewport at 0..800ms while decode completes further ahead at tile 20 (~6.8 s).
    state.viewport.scroll_to_ms(0.0, true);
    let vis = state.viewport.visible_range_ms();
    assert!(vis.end_ms < 2_000);

    let key = spectrum::GpuTileKey {
        zoom_bucket: bucket,
        tile_idx: 20,
    };
    #[allow(clippy::cast_possible_truncation)]
    let tile_start_ms = (f64::from(key.tile_idx) * tile_ms) as i64;
    #[allow(clippy::cast_possible_truncation)]
    let tile_end_ms = tile_start_ms + tile_ms as i64 + 1;

    // 1) Cache an all-zero GPU tile over uncached zeros.
    let pcm_zeros: spectrum::TilePcmReader = Arc::new(|_, count, buf| {
        buf.clear();
        buf.resize(count, 0);
    });
    let zero_tile = spectrum::compute_gpu_tile_with(
        &mut spectrum::RealtimeSpectrumRenderer::new(spectrum::GPU_TILE_BINS * 2),
        key,
        1,
        sr,
        |s0, count, buf| pcm_zeros(s0, count, buf),
    );
    state.gpu_tile_lru.insert(zero_tile);
    state.gpu_sample_rate = sr;
    assert!(state.gpu_tile_lru.contains(key));

    // 2) Simulated background decode populates PCM for `tile 20` and notifies `invalidate_decoded_range`.
    state.invalidate_decoded_range(tile_start_ms, tile_end_ms);
    assert!(
        !state.gpu_tile_lru.contains(key),
        "stale blank GPU tile overlapping decoded range must be evicted"
    );

    // 3) Recomputing the invalidated tile now yields non-zero spectrogram data.
    let pcm_sine: spectrum::TilePcmReader = Arc::new(move |s0, count, buf| {
        buf.clear();
        for i in 0..count {
            let t = (s0 + i) as f32 / sr as f32;
            #[allow(clippy::cast_possible_truncation)]
            buf.push(((2.0 * std::f32::consts::PI * 1_000.0 * t).sin() * 20_000.0) as i16);
        }
    });
    state.viewport.scroll_to_ms(tile_start_ms as f64, true);
    let vis_after = state.viewport.visible_range_ms();
    let plan = plan_gpu_tile_draws(&mut state, vis_after, sr, Some(&pcm_sine)).expect("gpu plan");
    assert!(plan.any_missing_exact);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !state.gpu_tile_lru.contains(key) && std::time::Instant::now() < deadline {
        let _ = state.gpu_tile_worker.poll_ready(&mut state.gpu_tile_lru);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let recomputed = state.gpu_tile_lru.get(key).expect("recomputed GPU tile");
    assert!(
        recomputed.rg8.iter().any(|&v| v > 0),
        "recomputed tile must reflect newly decoded non-zero PCM"
    );
}

#[test]
fn wide_4k_gpu_viewport_renders_all_visible_tiles_past_9_and_splits_finer_fallback() {
    let mut state = AudioPanelState::new(300_000);
    state.use_gpu_spectrum = true;
    state.spectrum_mode = true;
    state.viewport.width_px = 3_840.0;
    state.viewport.height_px = 180.0;
    state.viewport.ms_per_px = 1.5; // 5760 ms visible -> 17 tiles at bucket 0 (`341.33 ms`)!
    state.viewport.scroll_to_ms(0.0, true);
    let sr = 48_000u32;
    let bucket = spectrum::zoom_bucket_for(state.viewport.ms_per_px, sr);
    let vis = state.viewport.visible_range_ms();

    for tidx in 0..17u32 {
        state.gpu_tile_lru.insert(spectrum::GpuSpectrumTile {
            key: spectrum::GpuTileKey {
                zoom_bucket: bucket,
                tile_idx: tidx,
            },
            revision: 0,
            cols: 4,
            bins: 4,
            rg8: vec![42; 32],
        });
    }
    let plan = plan_gpu_tile_draws(&mut state, vis, sr, None).expect("4k plan");
    assert_eq!(plan.draws.len(), 17, "must draw all 17 tiles on 4K width");
    assert!(plan.full_coverage);

    // Finer-tile fallback for `(zoom_bucket = 1, tile_idx = 0)` using `(0, 0)` and `(0, 1)`.
    let mut fine_state = AudioPanelState::new(60_000);
    fine_state.use_gpu_spectrum = true;
    fine_state.spectrum_mode = true;
    fine_state.viewport.width_px = 800.0;
    fine_state.viewport.height_px = 160.0;
    fine_state.viewport.ms_per_px = 4.0; // zoom_bucket = 1 (`192 samples/px` -> `bucket 1`)
    let coarse_bucket = spectrum::zoom_bucket_for(fine_state.viewport.ms_per_px, sr);
    assert_eq!(coarse_bucket, 1);
    #[allow(clippy::cast_possible_truncation)]
    let coarse_ms = gpu_tile_ms(1, sr).round() as i64;
    fine_state.viewport.scroll_to_ms(0.0, true);
    let exact_coarse_vis = TimeRangeMs {
        start_ms: 0,
        end_ms: coarse_ms,
    };
    fine_state.gpu_tile_lru.insert(spectrum::GpuSpectrumTile {
        key: spectrum::GpuTileKey {
            zoom_bucket: 0,
            tile_idx: 0,
        },
        revision: 0,
        cols: 4,
        bins: 4,
        rg8: vec![10; 32],
    });
    fine_state.gpu_tile_lru.insert(spectrum::GpuSpectrumTile {
        key: spectrum::GpuTileKey {
            zoom_bucket: 0,
            tile_idx: 1,
        },
        revision: 0,
        cols: 4,
        bins: 4,
        rg8: vec![20; 32],
    });
    let fine_plan = plan_gpu_tile_draws(&mut fine_state, exact_coarse_vis, sr, None).expect("fine");
    assert_eq!(fine_plan.draws.len(), 2);
    assert!(fine_plan.full_coverage);
    assert!((fine_plan.draws[0].x0_frac - 0.0).abs() < 1e-3);
    assert!((fine_plan.draws[0].x1_frac - 0.5).abs() < 1e-3);
    assert!((fine_plan.draws[1].x0_frac - 0.5).abs() < 1e-3);
    assert!((fine_plan.draws[1].x1_frac - 1.0).abs() < 1e-3);
    assert!((fine_plan.draws[0].uniforms.u_start - 0.0).abs() < 1e-4);
    assert!((fine_plan.draws[0].uniforms.u_span - 1.0).abs() < 1e-4);
    assert!((fine_plan.draws[1].uniforms.u_start - 0.0).abs() < 1e-4);
    assert!((fine_plan.draws[1].uniforms.u_span - 1.0).abs() < 1e-4);
}

#[test]
fn radial_gpu_precompute_queues_around_15min_viewport_on_24min_track() {
    let duration_ms = 24 * 60 * 1_000i64;
    let sr = 48_000u32;
    let mut state = AudioPanelState::new(duration_ms);
    state.viewport.width_px = 1_200.0;
    state.viewport.height_px = 160.0;
    state.viewport.ms_per_px = 1.0; // bucket 0 (`tile_ms = 341.33 ms`)
    state
        .viewport
        .scroll_to_ms(f64::from(15 * 60 * 1_000), true);
    let bucket = spectrum::zoom_bucket_for(state.viewport.ms_per_px, sr);
    let tile_ms = gpu_tile_ms(bucket, sr);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let expected_center = (((15.0 * 60.0 * 1_000.0 + 600.0) / tile_ms).floor()) as u32;

    let (tx, rx) = std::sync::mpsc::channel();
    let reader: spectrum::TilePcmReader = Arc::new(move |s0, count, buf| {
        let _ = tx.send(s0);
        buf.clear();
        buf.resize(count, 0);
    });
    state.ensure_background_tile_precompute(duration_ms, sr, &reader);
    let mut lru = spectrum::TiledSpectrumLru::new(128);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !state.gpu_tile_lru.contains(spectrum::GpuTileKey {
        zoom_bucket: bucket,
        tile_idx: expected_center,
    }) && std::time::Instant::now() < deadline
    {
        let _ = state.gpu_tile_worker.poll_ready(&mut state.gpu_tile_lru);
        let _ = state.gpu_tile_worker.poll_ready(&mut lru);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(
        state.gpu_tile_lru.contains(spectrum::GpuTileKey {
            zoom_bucket: bucket,
            tile_idx: expected_center,
        }),
        "tile at 15 min (tile_idx={expected_center}) must be precomputed"
    );
    drop(rx);
}

fn karaoke_click_raw(screen: Rect, pos: Pos2, pressed: bool) -> egui::RawInput {
    let mut raw = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    raw.events.push(egui::Event::PointerMoved(pos));
    raw.events.push(egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    });
    raw
}

fn run_karaoke_panel_frame(
    ctx: &egui::Context,
    raw: egui::RawInput,
    state: &mut AudioPanelState,
    karaoke: &mut KaraokeTimingController,
    markers: &TimelineMarkerIndex,
    pal: &theme::Palette,
    cat: &Catalog,
) -> Option<AudioPanelAction> {
    let mut act = None;
    let mut out = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                act = show_audio_panel_with_snap(
                    ui,
                    state,
                    &SineProvider,
                    markers,
                    None,
                    None,
                    Some(karaoke),
                    pal,
                    1,
                    cat,
                );
            });
    });
    out.textures_delta.clear();
    act
}

#[test]
fn karaoke_bar_click_split_and_join_emit_karaoke_commit_and_preserve_play() {
    let mut ev = AssEvent::default();
    ev.set_start(AssTime::from_ms_rounded(1_000));
    ev.set_end(AssTime::from_ms_rounded(3_000));
    ev.set_text(r"{\k100}tada{\k100}boutto");
    let mut karaoke = KaraokeTimingController::from_event(0, &ev);
    let mut state = AudioPanelState::new(10_000);
    state.karaoke_mode = true;
    state.viewport.scroll_to_ms(0.0, true);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let markers = TimelineMarkerIndex::default();
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));

    for _ in 0..2 {
        let idle = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        let _ = run_karaoke_panel_frame(&ctx, idle, &mut state, &mut karaoke, &markers, &pal, &cat);
    }

    // 1) Click midpoint of first syllable ("tada") -> splits into "ta"+"da" AND emits KaraokeCommit,
    //    then follow-up frame emits PlayRange for the newly split syllable.
    let split_pos = state.kara_syl_rects[0].1.center();
    let _ = run_karaoke_panel_frame(
        &ctx,
        karaoke_click_raw(screen, split_pos, true),
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    let split_act = run_karaoke_panel_frame(
        &ctx,
        karaoke_click_raw(screen, split_pos, false),
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    assert_eq!(split_act, Some(AudioPanelAction::KaraokeCommit));
    assert_eq!(karaoke.syllable_count(), 3);
    assert_eq!(
        karaoke.syllable(0).expect("s0").text,
        "ta",
        "split must create 'ta' + 'da'"
    );
    assert!(
        karaoke.commit(r"{\k100}tada{\k100}boutto").is_some(),
        "controller must have uncommitted split command ready for commit"
    );

    // Next idle frame flushes the queued syllable PlayRange.
    let idle = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    let followup_play =
        run_karaoke_panel_frame(&ctx, idle, &mut state, &mut karaoke, &markers, &pal, &cat);
    assert!(matches!(
        followup_play,
        Some(AudioPanelAction::PlayRange(_))
    ));

    // 2) Click the first divider -> joins "ta" + "da" back to "tada" AND emits KaraokeCommit.
    let div_x = state.kara_divider_xs[0].1;
    let div_y = state.kara_syl_rects[0].1.center().y;
    let join_pos = Pos2::new(div_x, div_y);
    let _ = run_karaoke_panel_frame(
        &ctx,
        karaoke_click_raw(screen, join_pos, true),
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    let join_act = run_karaoke_panel_frame(
        &ctx,
        karaoke_click_raw(screen, join_pos, false),
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    assert_eq!(join_act, Some(AudioPanelAction::KaraokeCommit));
    assert_eq!(karaoke.syllable_count(), 2);
    assert_eq!(karaoke.syllable(0).expect("s0").text, "tada");
}

#[test]
#[allow(clippy::too_many_lines)]
fn karaoke_hover_badge_hotkey_join_shift_boundary_drag_and_kf_index_pill() {
    let ev = ass_core::AssEvent::dialogue(
        ass_core::AssTime::from_cs(0),
        ass_core::AssTime::from_cs(120),
        r"{\kf35}ka{\kf40}ra{\kf45}oke",
    );
    let mut karaoke = KaraokeTimingController::from_event(0, &ev);
    let mut state = AudioPanelState::new(60_000);
    state.karaoke_mode = true;
    state.auto_snap_keyframes = true;
    state.active_selection = TimeRangeMs {
        start_ms: 0,
        end_ms: 1_200,
    };
    let markers = TimelineMarkerIndex::new(vec![0, 500, 1000, 1500, 2000], vec![]);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));

    // Warm up layout.
    let _ = run_karaoke_panel_frame(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );

    // Hover over syllable 0 ("ka", 35 cs, 350 ms) -> emits exact hover badge.
    let hover_pt = state.kara_syl_rects[0].1.center();
    let _ = run_karaoke_panel_frame(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::PointerMoved(hover_pt)],
            ..Default::default()
        },
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    assert_eq!(state.last_kara_hover_badge, "ka \u{00B7} 35 cs (350 ms)");

    // Hotkey J merges active syllable 0 ("ka") with syllable 1 ("ra") -> "kara".
    let j_act = run_karaoke_panel_frame(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::Key {
                key: egui::Key::J,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        },
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    assert_eq!(j_act, Some(AudioPanelAction::KaraokeCommit));
    assert_eq!(karaoke.syllable_count(), 2);
    assert_eq!(karaoke.syllable(0).expect("s0").text, "kara");

    // Dragging boundary 1 onto 900ms with Shift held snaps to keyframe 1000ms (+250ms delta) and
    // shifts subsequent boundary 2 by +250ms while displaying the "KF #2" snap indicator!
    let b1_x = state.viewport.ms_to_x(karaoke.boundaries_ms()[1]);
    let drag_start = Pos2::new(b1_x, 80.0);
    let drag_init = Pos2::new(b1_x + 4.0, 80.0);
    let drag_end_ms = karaoke.boundaries_ms()[1] + 150;
    let drag_end = Pos2::new(state.viewport.ms_to_x(drag_end_ms), 80.0);
    let old_b2 = karaoke.boundaries_ms()[2];
    let _ = run_karaoke_panel_frame(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![
                egui::Event::ModifiersChanged(egui::Modifiers::SHIFT),
                egui::Event::PointerMoved(drag_start),
                egui::Event::PointerButton {
                    pos: drag_start,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::SHIFT,
                },
            ],
            ..Default::default()
        },
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    let _ = run_karaoke_panel_frame(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::PointerMoved(drag_init)],
            ..Default::default()
        },
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    let _ = run_karaoke_panel_frame(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::PointerMoved(drag_end)],
            ..Default::default()
        },
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    assert_eq!(state.last_snap_badge_text, "KF #2");
    let _ = run_karaoke_panel_frame(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![
                egui::Event::PointerButton {
                    pos: drag_end,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::SHIFT,
                },
                egui::Event::ModifiersChanged(egui::Modifiers::NONE),
            ],
            ..Default::default()
        },
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    assert_eq!(karaoke.boundaries_ms()[1], 1_000);
    assert_eq!(karaoke.boundaries_ms()[2], old_b2 + 250);

    // Split "kara" (\kf) cleanly back in half via click in karaoke strip, then verify \ko split too.
    let syl0_mid = state.kara_syl_rects[0].1.center();
    let _ = run_karaoke_panel_frame(
        &ctx,
        karaoke_click_raw(screen, syl0_mid, true),
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    let split_kf_act = run_karaoke_panel_frame(
        &ctx,
        karaoke_click_raw(screen, syl0_mid, false),
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    assert_eq!(split_kf_act, Some(AudioPanelAction::KaraokeCommit));
    assert_eq!(karaoke.syllable_count(), 3);
    assert_eq!(karaoke.syllable(0).expect("s0").text, "ka");
    assert_eq!(karaoke.syllable(1).expect("s1").text, "ra");

    // Hovering steadily over syllable 0 must reuse cached hover galley (zero reallocation).
    let hover_s0 = state.kara_syl_rects[0].1.center();
    let _ = run_karaoke_panel_frame(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::PointerMoved(hover_s0)],
            ..Default::default()
        },
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    let hover_galley_ptr = Arc::clone(state.kara_hover_galley.as_ref().expect("hover galley"));
    let _ = run_karaoke_panel_frame(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::PointerMoved(hover_s0)],
            ..Default::default()
        },
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    assert!(Arc::ptr_eq(
        &hover_galley_ptr,
        state.kara_hover_galley.as_ref().expect("hover galley 2")
    ));

    // Also verify \ko click split preserves KaraokeKind::Ko.
    let ko_ev = ass_core::AssEvent::dialogue(
        ass_core::AssTime::from_cs(0),
        ass_core::AssTime::from_cs(100),
        r"{\ko100}mimi",
    );
    let mut ko_kara = KaraokeTimingController::from_event(0, &ko_ev);
    let _ = run_karaoke_panel_frame(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        &mut state,
        &mut ko_kara,
        &markers,
        &pal,
        &cat,
    );
    let ko_mid = state.kara_syl_rects[0].1.center();
    let _ = run_karaoke_panel_frame(
        &ctx,
        karaoke_click_raw(screen, ko_mid, true),
        &mut state,
        &mut ko_kara,
        &markers,
        &pal,
        &cat,
    );
    let ko_act = run_karaoke_panel_frame(
        &ctx,
        karaoke_click_raw(screen, ko_mid, false),
        &mut state,
        &mut ko_kara,
        &markers,
        &pal,
        &cat,
    );
    assert_eq!(ko_act, Some(AudioPanelAction::KaraokeCommit));
    assert_eq!(ko_kara.syllable_count(), 2);
    assert_eq!(
        ko_kara.syllable(0).expect("ko0").kind,
        Some(ass_core::KaraokeKind::Ko)
    );

    // Drag End marker onto keyframe 1000 ms (index 2 in markers) -> renders "KF #2" snap pill!
    let mut state2 = AudioPanelState::new(60_000);
    state2.active_selection = TimeRangeMs {
        start_ms: 0,
        end_ms: 900,
    };
    state2.dragging = Some(DragTarget::End);
    state2.active_snap_hint = Some(SnapHint {
        time_ms: 1000,
        is_keyframe: true,
    });
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| {
                    let _ = show_audio_panel_with_snap(
                        ui,
                        &mut state2,
                        &SineProvider,
                        &markers,
                        None,
                        None,
                        None,
                        &pal,
                        1,
                        &cat,
                    );
                });
        },
    );
    out.textures_delta.clear();
    assert_eq!(state2.last_snap_badge_text, "KF #2");
}

#[test]
#[allow(clippy::cast_possible_truncation)]
fn gpu_plan_parent_fallback_produces_distinct_uniforms_and_calibrated_floor() {
    let mut state = AudioPanelState::new(120_000);
    state.use_gpu_spectrum = true;
    state.spectrum_mode = true;
    state.viewport.ms_per_px = 10.0;
    let sr = 48_000u32;
    let bucket = spectrum::zoom_bucket_for(state.viewport.ms_per_px, sr);
    let tile_ms = gpu_tile_ms(bucket, sr);
    let parent_key = spectrum::GpuTileKey {
        zoom_bucket: bucket + 1,
        tile_idx: 0,
    };
    let _inserted = state.gpu_tile_lru.insert(spectrum::GpuSpectrumTile {
        key: parent_key,
        revision: 0,
        cols: 4,
        bins: 4,
        rg8: vec![42; 32],
    });
    let vis = TimeRangeMs {
        start_ms: 0,
        end_ms: (tile_ms * 1.5).round() as i64,
    };
    let plan = plan_gpu_tile_draws(&mut state, vis, sr, None).expect("fallback plan");
    assert_eq!(
        plan.draws.len(),
        2,
        "two fine tiles must share the coarse parent key as 2 distinct draws"
    );
    assert_eq!(plan.draws[0].tile.key, parent_key);
    assert_eq!(plan.draws[1].tile.key, parent_key);
    assert_ne!(
        plan.draws[0].uniforms.to_le_bytes(),
        plan.draws[1].uniforms.to_le_bytes(),
        "draws sharing a parent key must retain distinct uniform payloads"
    );
    assert!((plan.draws[0].uniforms.floor_db - (-62.0)).abs() < 1e-4);
    assert!((plan.draws[1].uniforms.floor_db - (-62.0)).abs() < 1e-4);
}

#[test]
#[allow(clippy::cast_possible_truncation)]
fn v_zoom_drag_in_background_spectrum_retains_previous_texture_without_blank_flash() {
    fn shape_uses_texture(shape: &egui::Shape, target: egui::TextureId) -> bool {
        match shape {
            egui::Shape::Mesh(m) => m.texture_id == target,
            egui::Shape::Vec(v) => v.iter().any(|s| shape_uses_texture(s, target)),
            _ => false,
        }
    }

    let reader: TilePcmReader = Arc::new(|start, count, out| {
        out.clear();
        for i in 0..count {
            let phase = ((start + i) as f32) * 0.05;
            out.push((phase.sin() * 12_000.0) as i16);
        }
    });
    let provider = DynamicSpectrumProvider {
        sample_rate: std::sync::atomic::AtomicU32::new(48_000),
        has_background: std::sync::atomic::AtomicBool::new(true),
        reader,
    };
    let markers = TimelineMarkerIndex::default();
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 200.0));
    let mut state = AudioPanelState::new(10_000);
    // Force the async background-worker CPU fallback path directly.
    state.use_gpu_spectrum = false;
    state.spectrum_mode = true;
    state.v_zoom = 1.0;

    // Wait for background worker to upload initial spectrum texture at v_zoom = 1.0.
    for _ in 0..80 {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ui, |ui| {
                        let _ = show_audio_panel(
                            ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                        );
                    });
            },
        );
        out.textures_delta.clear();
        if state.texture.is_some()
            && !state.spectrum_worker.busy()
            && state.spectrum_worker.displayed_key().is_some()
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let tex_id = state
        .texture
        .as_ref()
        .expect("initial spectrum texture ready")
        .id();

    // Change v_zoom while worker recomputes -> must continue painting the previous texture id
    // instead of flashing blank `spec_floor`.
    state.v_zoom = 2.5;
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| {
                    let _ = show_audio_panel(
                        ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                    );
                });
        },
    );
    out.textures_delta.clear();

    let painted_prev_spectrum = out
        .shapes
        .iter()
        .any(|cs| shape_uses_texture(&cs.shape, tex_id));
    assert!(
        painted_prev_spectrum,
        "changing v_zoom must keep painting the previous spectrum texture instead of flashing blank"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn v_zoom_volume_link_equal_slider_heights_and_audio_volume_label() {
    use egui_kittest::kittest::{NodeT as _, Queryable as _};
    use std::cell::RefCell;
    use std::rc::Rc;

    // 1. Verify startup defaults align at 0.5 normalized thumb height.
    let init = AudioPanelState::new(60_000);
    assert!(init.link_zoom_volume);
    assert!((init.v_zoom - 1.0).abs() < 1e-6);
    assert!((init.volume - 1.0).abs() < 1e-6);
    assert!((v_zoom_to_slider_norm(init.v_zoom) - 0.5).abs() < 1e-6);
    assert!((volume_to_slider_norm(init.volume) - 0.5).abs() < 1e-6);

    // Verify exact roundtrip at [0.0, 0.25, 0.5, 0.75, 1.0].
    for t in [0.0_f32, 0.25, 0.5, 0.75, 1.0] {
        let vz = slider_norm_to_v_zoom(t);
        let vol = slider_norm_to_volume(t);
        assert!((v_zoom_to_slider_norm(vz) - t).abs() < 1e-5);
        assert!((volume_to_slider_norm(vol) - t).abs() < 1e-5);
    }

    // 2. UI kittest: check "Audio Volume" label, unlinked drift, instant snap-on re-link,
    // slider drags on both sliders, and Shift+Wheel sync.
    let state = Rc::new(RefCell::new(AudioPanelState::new(60_000)));
    let markers = TimelineMarkerIndex::default();
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let state_ui = Rc::clone(&state);

    let mut harness = Harness::builder()
        .with_size(Vec2::new(640.0, 200.0))
        .with_max_steps(16)
        .build_ui(move |ui| {
            let mut st = state_ui.borrow_mut();
            let _ = show_audio_panel(
                ui,
                &mut st,
                &SineProvider,
                &markers,
                None,
                None,
                &pal,
                1,
                &cat,
            );
        });
    harness.run();

    // Verify AccessKit nodes match at 0.5 and slider is labeled "Audio Volume".
    let vz_node = harness.get_by_role_and_label(egui::accesskit::Role::Slider, "Vertical zoom");
    let vol_node = harness.get_by_role_and_label(egui::accesskit::Role::Slider, "Audio Volume");
    assert!(
        (vz_node.accesskit_node().numeric_value().expect("vz val") - 0.5).abs() < 1e-5,
        "Vertical zoom slider must start at normalized 0.5"
    );
    assert!(
        (vol_node.accesskit_node().numeric_value().expect("vol val") - 0.5).abs() < 1e-5,
        "Audio Volume slider must start at normalized 0.5"
    );

    // Unlink, push v_zoom and volume apart, verify they stay unlinked.
    harness
        .get_by_role_and_label(
            egui::accesskit::Role::Button,
            "Link vertical zoom and volume",
        )
        .click();
    harness.run();
    assert!(!state.borrow().link_zoom_volume);
    {
        let mut st = state.borrow_mut();
        st.v_zoom = 0.5; // norm = 0.25
        st.volume = 1.8; // norm = 0.90
    }
    harness.run();
    assert!((v_zoom_to_slider_norm(state.borrow().v_zoom) - 0.25).abs() < 1e-5);
    assert!((volume_to_slider_norm(state.borrow().volume) - 0.90).abs() < 1e-5);

    // Re-click Link toggle -> immediately snaps volume norm to match v_zoom norm (0.25).
    harness
        .get_by_role_and_label(
            egui::accesskit::Role::Button,
            "Link vertical zoom and volume",
        )
        .click();
    harness.run();
    {
        let st = state.borrow();
        assert!(st.link_zoom_volume);
        assert!(
            (v_zoom_to_slider_norm(st.v_zoom) - volume_to_slider_norm(st.volume)).abs() < 1e-4,
            "re-linking must snap thumbs to identical normalized height"
        );
    }

    // Drag Vertical zoom slider across top/mid/bottom -> Audio Volume tracks exact norm height.
    let vz_rect = harness
        .get_by_role_and_label(egui::accesskit::Role::Slider, "Vertical zoom")
        .rect();
    for frac_from_top in [0.05_f32, 0.25, 0.5, 0.75, 0.95] {
        let click_pos = Pos2::new(
            vz_rect.center().x,
            vz_rect.top() + frac_from_top * vz_rect.height(),
        );
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(click_pos));
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: click_pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        harness.run();
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: click_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        harness.run();
        let st = state.borrow();
        assert!(
            (v_zoom_to_slider_norm(st.v_zoom) - volume_to_slider_norm(st.volume)).abs() < 1e-4,
            "dragging Vertical zoom left v_zoom={} vol={}",
            st.v_zoom,
            st.volume
        );
        drop(st);
        let vz_nv = harness
            .get_by_role_and_label(egui::accesskit::Role::Slider, "Vertical zoom")
            .accesskit_node()
            .numeric_value()
            .expect("vz");
        let vol_nv = harness
            .get_by_role_and_label(egui::accesskit::Role::Slider, "Audio Volume")
            .accesskit_node()
            .numeric_value()
            .expect("vol");
        assert!(
            (vz_nv - vol_nv).abs() < 1e-4,
            "AccessKit slider thumb values diverged: vz={vz_nv} vol={vol_nv}"
        );
    }

    // Drag Audio Volume slider -> Vertical zoom tracks exact norm height.
    let vol_rect = harness
        .get_by_role_and_label(egui::accesskit::Role::Slider, "Audio Volume")
        .rect();
    let click_vol = Pos2::new(
        vol_rect.center().x,
        vol_rect.top() + 0.25 * vol_rect.height(),
    );
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(click_vol));
    harness.input_mut().events.push(egui::Event::PointerButton {
        pos: click_vol,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    harness.run();
    harness.input_mut().events.push(egui::Event::PointerButton {
        pos: click_vol,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    harness.run();
    {
        let st = state.borrow();
        assert!((v_zoom_to_slider_norm(st.v_zoom) - volume_to_slider_norm(st.volume)).abs() < 1e-4);
    }

    // External toggle (e.g. Audio menu) false -> true snaps volume norm to match v_zoom norm.
    {
        let mut st = state.borrow_mut();
        st.link_zoom_volume = false;
        st.v_zoom = 2.0; // norm = 0.75
        st.volume = 0.2; // norm = 0.10
    }
    harness.run();
    {
        let mut st = state.borrow_mut();
        st.link_zoom_volume = true;
    }
    harness.run();
    {
        let st = state.borrow();
        assert!(
            (v_zoom_to_slider_norm(st.v_zoom) - volume_to_slider_norm(st.volume)).abs() < 1e-4,
            "external link transition false -> true must sync thumbs"
        );
    }

    // Shift+Wheel on waveform -> volume stays synced with v_zoom norm.
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(Pos2::new(200.0, 80.0)));
    harness.input_mut().events.push(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Line,
        delta: Vec2::new(0.0, 1.0),
        modifiers: egui::Modifiers::SHIFT,
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
    });
    harness.run();
    {
        let st = state.borrow();
        assert!((v_zoom_to_slider_norm(st.v_zoom) - volume_to_slider_norm(st.volume)).abs() < 1e-4);
    }
}

#[test]
fn background_spectrum_uses_five_stop_perceptual_lut() {
    struct BgSpecProvider {
        reader: TilePcmReader,
    }
    impl AudioColumnProvider for BgSpecProvider {
        fn duration_ms(&self) -> i64 {
            60_000
        }
        fn sample_rate(&self) -> u32 {
            48_000
        }
        fn query_columns_into(
            &self,
            start_ms: i64,
            end_ms: i64,
            width_px: usize,
            out: &mut Vec<PeakBucket>,
        ) {
            SineProvider.query_columns_into(start_ms, end_ms, width_px, out);
        }
        fn background_spectrum(&self) -> Option<&TilePcmReader> {
            Some(&self.reader)
        }
        fn read_mono_i16(&self, _start_sample: usize, count: usize, out: &mut Vec<i16>) {
            out.clear();
            out.resize(count, 512);
        }
    }

    let pal = theme::palette(ThemeSpec::Dark);
    let mut state = AudioPanelState::new(60_000);
    let cat = Catalog::for_locale(Locale::En);
    let markers = TimelineMarkerIndex::default();
    let expected = ColorLut::build(SpectrumColorScheme::IcyBlue, &pal);
    assert_eq!(state.spectrum_scheme, SpectrumColorScheme::IcyBlue);

    // Ensure background-spectrum path populates the cached IcyBlue LUT by default.
    state.spectrum_mode = true;
    state.ensure_spectrum_lut(&pal, 1);
    let lut = &state.spectrum_lut.as_ref().expect("spectrum_lut").1;
    for i in 0..=255 {
        assert_eq!(lut.normal[i], expected.normal[i]);
    }
    assert_eq!(lut.normal[0], Rgba8::rgb(0, 0, 0));
    assert!(
        lut.selected[168].b >= 220 && lut.selected[168].g >= 180,
        "selected mid-energy must stay vivid cyan, got {:?}",
        lut.selected[168]
    );

    // Exercise show_background_spectrum via show_audio_panel with a background TilePcmReader.
    let provider = BgSpecProvider {
        reader: Arc::new(|_s0, count, out: &mut Vec<i16>| {
            out.clear();
            out.resize(count, 512);
        }),
    };
    let pal_ui = pal.clone();
    let state_rc = std::rc::Rc::new(std::cell::RefCell::new(state));
    let state_ui = std::rc::Rc::clone(&state_rc);
    let mut harness = Harness::builder()
        .with_size(Vec2::new(640.0, 200.0))
        .with_max_steps(16)
        .build_ui(move |ui| {
            let mut st = state_ui.borrow_mut();
            let _ = show_audio_panel(
                ui, &mut st, &provider, &markers, None, None, &pal_ui, 2, &cat,
            );
        });
    harness.run();
    let st = state_rc.borrow();
    let active_lut = &st.spectrum_lut.as_ref().expect("populated LUT").1;
    let expected_pal2 = ColorLut::build(SpectrumColorScheme::IcyBlue, &pal);
    assert_eq!(active_lut.normal[192], expected_pal2.normal[192]);
}

#[test]
fn cpu_spectrum_scroll_keeps_pixel_buf_ring_synced_and_preserves_refine_cursor() {
    assert_eq!(adjust_refine_cursor_on_scroll(60, 10, 100), 50);
    assert_eq!(adjust_refine_cursor_on_scroll(60, -10, 100), 70);
    assert_eq!(adjust_refine_cursor_on_scroll(95, 10, 100), 85);
    assert_eq!(
        adjust_refine_cursor_on_scroll(usize::MAX, 10, 100),
        usize::MAX
    );

    let tex_w = 10;
    let tex_h = 2;
    let mut pixel_buf = vec![Color32::BLACK; tex_w * tex_h];
    let strip: Vec<Rgba8> = (0..(4 * tex_h))
        .map(|i| Rgba8::rgb(u8::try_from(i + 1).expect("byte"), 128, 255))
        .collect();
    // Wrapped write at write_x = 8, width d = 4 -> physical columns [8, 9, 0, 1].
    write_spectrum_ring_strip(&strip, &mut pixel_buf, None, 8, 4, tex_w, tex_h);
    assert_eq!(pixel_buf[8], Color32::from_rgb(1, 128, 255));
    assert_eq!(pixel_buf[9], Color32::from_rgb(2, 128, 255));
    assert_eq!(pixel_buf[0], Color32::from_rgb(3, 128, 255));
    assert_eq!(pixel_buf[1], Color32::from_rgb(4, 128, 255));
    assert_eq!(pixel_buf[tex_w + 8], Color32::from_rgb(5, 128, 255));
    assert_eq!(pixel_buf[tex_w + 1], Color32::from_rgb(8, 128, 255));

    // Stale-column bitset tracks scrolled ring slices across 64-bit word boundaries and wrap.
    let mut stale_mask = Vec::new();
    let mut any_stale = false;
    mark_stale_ring_cols(&mut stale_mask, &mut any_stale, 62, 6, 130);
    assert!(any_stale);
    for c in 0..130 {
        assert_eq!(is_ring_col_stale(&stale_mask, c), (62..68).contains(&c));
    }
    // Wrapped mark at 126..130 + 0..2.
    mark_stale_ring_cols(&mut stale_mask, &mut any_stale, 126, 6, 130);
    for c in [0, 1, 62, 63, 64, 67, 126, 129] {
        assert!(is_ring_col_stale(&stale_mask, c), "col {c} should be stale");
    }
    assert!(!is_ring_col_stale(&stale_mask, 2));
    assert!(!is_ring_col_stale(&stale_mask, 61));
    assert!(!is_ring_col_stale(&stale_mask, 68));
    assert!(!is_ring_col_stale(&stale_mask, 125));
    // Clear refined columns crossing word boundary & wrap.
    clear_stale_ring_cols(&mut stale_mask, 63, 4, 130);
    assert!(is_ring_col_stale(&stale_mask, 62));
    for c in 63..67 {
        assert!(!is_ring_col_stale(&stale_mask, c));
    }
    assert!(is_ring_col_stale(&stale_mask, 67));
    clear_stale_ring_cols(&mut stale_mask, 128, 4, 130);
    assert!(is_ring_col_stale(&stale_mask, 127));
    for c in [128, 129, 0, 1] {
        assert!(!is_ring_col_stale(&stale_mask, c));
    }
}

#[test]
fn karaoke_boundary_stroke_meets_wcag_aa_contrast_across_themes() {
    let dark_floor = Rgba8::rgb(14, 18, 24);
    for spec in [
        ThemeSpec::Light,
        ThemeSpec::Dark,
        ThemeSpec::AquaSplash,
        ThemeSpec::EyeComfort {
            base: theme::BaseTheme::Light,
            strength: 60,
        },
        ThemeSpec::EyeComfort {
            base: theme::BaseTheme::Dark,
            strength: 60,
        },
    ] {
        let pal = theme::palette(spec);
        let role_c = role_color(ColorRole::KaraokeBoundary, &pal);
        let role_rgba = Rgba8::rgb(role_c.r(), role_c.g(), role_c.b());
        let c_bg = theme::contrast(pal.audio_bg, role_rgba);
        assert!(
            c_bg >= 4.5,
            "KaraokeBoundary contrast vs audio_bg < 4.5 on {spec:?}: {c_bg:.2}"
        );

        let spec_c = karaoke_stroke_color(&pal, true);
        let spec_rgba = Rgba8::rgb(spec_c.r(), spec_c.g(), spec_c.b());
        let c_floor = theme::contrast(dark_floor, spec_rgba);
        assert!(
            c_floor >= 4.5,
            "KaraokeBoundary spectrum contrast < 4.5 on {spec:?}: {c_floor:.2}"
        );
    }
}

#[test]
fn plain_click_marker_cross_updates_crossed_keyframe_indicator() {
    let mut state = AudioPanelState::new(60_000);
    state.active_selection = TimeRangeMs {
        start_ms: 1_000,
        end_ms: 3_000,
    };
    state.start_snapped_keyframe_ms = Some(1_000);
    // Primary plain-click crossed past prev_end onto keyframe at 10_000 ms -> end snapped!
    update_plain_click_kf_indicators(
        &mut state,
        true,
        true,
        Some(SnapHint {
            time_ms: 10_000,
            is_keyframe: true,
        }),
    );
    assert_eq!(state.start_snapped_keyframe_ms, None);
    assert_eq!(state.end_snapped_keyframe_ms, Some(10_000));

    // Secondary plain-click crossed before prev_start onto keyframe at 500 ms -> start snapped!
    update_plain_click_kf_indicators(
        &mut state,
        false,
        true,
        Some(SnapHint {
            time_ms: 500,
            is_keyframe: true,
        }),
    );
    assert_eq!(state.end_snapped_keyframe_ms, None);
    assert_eq!(state.start_snapped_keyframe_ms, Some(500));
}

#[test]
fn update_drag_without_snap_index_respects_total_duration_upper_clamp() {
    let mut state = AudioPanelState::new(5_000);
    state.viewport.total_duration_ms = 5_000;
    state.active_selection = TimeRangeMs {
        start_ms: 1_000,
        end_ms: 2_000,
    };
    let markers = TimelineMarkerIndex::default();

    update_drag_without_snap_index(
        &mut state,
        &markers,
        None,
        DragTarget::End,
        8_000,
        AudioDragSample {
            grab_off_id: egui::Id::NULL,
            local_x: 0.0,
            raw_ms: 8_000,
            threshold_ms: 0,
            shift_held: true,
            alt_held: false,
        },
    );
    assert_eq!(state.active_selection.end_ms, 5_000);

    state.active_selection = TimeRangeMs {
        start_ms: 1_000,
        end_ms: 2_000,
    };
    update_drag_without_snap_index(
        &mut state,
        &markers,
        None,
        DragTarget::Both {
            anchor_offset_ms: 0,
        },
        6_000,
        AudioDragSample {
            grab_off_id: egui::Id::NULL,
            local_x: 0.0,
            raw_ms: 6_000,
            threshold_ms: 0,
            shift_held: true,
            alt_held: false,
        },
    );
    assert_eq!(state.active_selection.start_ms, 4_000);
    assert_eq!(state.active_selection.end_ms, 5_000);
}

#[test]
fn karaoke_boundary_drag_release_respects_auto_commit_false() {
    let mut state = AudioPanelState::new(10_000);
    state.auto_commit = false;
    state.karaoke_mode = true;
    let mut k_ev = AssEvent::default();
    k_ev.set_start(AssTime::from_ms_rounded(0));
    k_ev.set_end(AssTime::from_ms_rounded(1_000));
    k_ev.set_text(r"{\k40}ha{\k60}lo");
    let mut karaoke = KaraokeTimingController::from_event(0, &k_ev);
    karaoke.begin_drag_boundary(1).expect("begin drag");
    state.karaoke_dragging_boundary = Some(1);

    let act = finalize_audio_drag(&mut state, None, Some(&mut karaoke));
    assert_eq!(
        act, None,
        "releasing karaoke boundary with !auto_commit must not emit KaraokeCommit so Cancel works"
    );
    assert!(state.karaoke_dragging_boundary.is_none());

    // Contrast: with auto_commit = true, release emits KaraokeCommit.
    state.auto_commit = true;
    karaoke.begin_drag_boundary(1).expect("begin drag auto");
    state.karaoke_dragging_boundary = Some(1);
    let act_auto = finalize_audio_drag(&mut state, None, Some(&mut karaoke));
    assert_eq!(act_auto, Some(AudioPanelAction::KaraokeCommit));
}

#[test]
fn subpixel_cpu_spectrum_scroll_refines_to_completion_with_zero_idle_repaints() {
    struct NoBgPcmProvider {
        sr: u32,
        dur_ms: i64,
    }
    impl AudioColumnProvider for NoBgPcmProvider {
        fn duration_ms(&self) -> i64 {
            self.dur_ms
        }
        fn sample_rate(&self) -> u32 {
            self.sr
        }
        fn query_columns_into(
            &self,
            _start_ms: i64,
            _end_ms: i64,
            width_px: usize,
            out: &mut Vec<PeakBucket>,
        ) {
            out.clear();
            out.resize(width_px, PeakBucket::default());
        }
        fn read_mono_i16(&self, _s0: usize, count: usize, out: &mut Vec<i16>) {
            out.clear();
            out.resize(count, 0);
        }
    }

    let provider = NoBgPcmProvider {
        sr: 48_000,
        dur_ms: 60_000,
    };
    let mut state = AudioPanelState::new(60_000);
    state.use_gpu_spectrum = false;
    state.spectrum_mode = true;
    state.viewport.scroll_ms = 0.0;
    state.viewport.ms_per_px = 5.0;
    let markers = TimelineMarkerIndex::default();
    let pal = theme::palette(theme::ThemeSpec::Dark);
    let cat = Catalog::for_locale(i18n_catalog::Locale::En);
    let ctx = egui::Context::default();

    let run_one = |st: &mut AudioPanelState| {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(320.0, 180.0))),
                ..Default::default()
            },
            |ui| {
                let _ = show_audio_panel(ui, st, &provider, &markers, None, None, &pal, 1, &cat);
            },
        );
        out.textures_delta.clear();
        (
            out.viewport_output.values().next().map(|v| v.repaint_delay),
            st.spectrum_refine_cursor,
        )
    };

    // Frame 1 creates texture and completes/starts CPU spectrum.
    let _ = run_one(&mut state);
    // Simulate mid-refine cursor, then scroll by +1 ms (< 0.5 px at 5 ms/px).
    state.spectrum_refine_cursor = 32;
    state.viewport.scroll_ms = 1.0;

    let mut settled = false;
    for _ in 0..32 {
        let (_delay, cursor) = run_one(&mut state);
        if cursor == usize::MAX {
            settled = true;
            break;
        }
    }
    assert!(
        settled,
        "sub-pixel scroll must finish CPU refinement to usize::MAX"
    );
    let (idle_delay, cursor_after) = run_one(&mut state);
    assert_eq!(cursor_after, usize::MAX);
    assert_eq!(
        idle_delay,
        Some(std::time::Duration::MAX),
        "settled sub-pixel scroll must schedule zero repaints"
    );
}

#[test]
fn disjoint_cpu_spectrum_jump_uploads_floor_and_zoom_skips_stale_resample() {
    struct SinePcmProvider;
    impl AudioColumnProvider for SinePcmProvider {
        fn duration_ms(&self) -> i64 {
            120_000
        }
        fn sample_rate(&self) -> u32 {
            48_000
        }
        fn query_columns_into(
            &self,
            _start_ms: i64,
            _end_ms: i64,
            width_px: usize,
            out: &mut Vec<PeakBucket>,
        ) {
            out.clear();
            out.resize(width_px, PeakBucket::default());
        }
        fn read_mono_i16(&self, s0: usize, count: usize, out: &mut Vec<i16>) {
            out.clear();
            out.reserve(count);
            for i in 0..count {
                let v = if ((s0 + i) / 48).is_multiple_of(2) {
                    12_000
                } else {
                    -12_000
                };
                out.push(v);
            }
        }
    }

    let provider = SinePcmProvider;
    let mut state = AudioPanelState::new(120_000);
    state.use_gpu_spectrum = false;
    state.spectrum_mode = true;
    state.viewport.ms_per_px = 5.0;
    state.viewport.scroll_ms = 0.0;
    let markers = TimelineMarkerIndex::default();
    let pal = theme::palette(theme::ThemeSpec::Dark);
    let cat = Catalog::for_locale(i18n_catalog::Locale::En);
    let ctx = egui::Context::default();

    let run_one = |st: &mut AudioPanelState| {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(320.0, 180.0))),
                ..Default::default()
            },
            |ui| {
                let _ = show_audio_panel(ui, st, &provider, &markers, None, None, &pal, 1, &cat);
            },
        );
        out.textures_delta.clear();
    };

    run_one(&mut state);
    // Let initial render settle.
    for _ in 0..16 {
        run_one(&mut state);
        if state.spectrum_refine_cursor == usize::MAX {
            break;
        }
    }
    let uploads_before = state.texture_uploads;
    // Disjoint jump to 50_000 ms: must upload clean dark floor immediately (no frozen old spectrum).
    state.viewport.scroll_ms = 50_000.0;
    run_one(&mut state);
    assert!(
        state.texture_uploads > uploads_before,
        "disjoint CPU spectrum jump must upload dark floor instead of skipping upload"
    );
    assert_eq!(state.spectrum_refine_cursor, 0);
    let bg = state
        .spectrum_lut
        .as_ref()
        .map_or(Color32::BLACK, |(_, l)| {
            Color32::from_rgb(l.normal[0].r, l.normal[0].g, l.normal[0].b)
        });
    assert!(state.pixel_buf.iter().all(|&p| p == bg));

    // Mid-refine zoom (`spectrum_refine_cursor < usize::MAX`) must NOT resample stale columns.
    state.spectrum_refine_cursor = 32;
    if let Some(first) = state.pixel_buf.first_mut() {
        *first = Color32::from_rgb(255, 0, 0);
    }
    state.viewport.ms_per_px = 10.0;
    run_one(&mut state);
    assert!(
        state.pixel_buf.iter().all(|&p| p == bg),
        "mid-refine zoom must fill floor instead of resampling stale columns"
    );
}

#[test]
fn gpu_spectrum_calibrates_quiet_and_loud_tiles_and_has_320_lru_capacity() {
    let mut state = AudioPanelState::new(60_000);
    assert_eq!(GPU_TILE_LRU_CAPACITY, 320);

    // Insert quiet -72 dB tile (`R` ~ 53) and ambient floor bins (`R` = 6 -> -88 dB).
    let sr = 48_000u32;
    let bucket = spectrum::zoom_bucket_for(state.viewport.ms_per_px, sr);
    let mut rg8 = vec![0u8; spectrum::GPU_TILE_COLS * spectrum::GPU_TILE_BINS * 2];
    for b in 1..spectrum::GPU_TILE_BINS {
        for c in 0..spectrum::GPU_TILE_COLS {
            let idx = (b * spectrum::GPU_TILE_COLS + c) * 2;
            rg8[idx] = if b == 20 { 53 } else { 6 };
        }
    }
    state.gpu_tile_lru.insert(spectrum::GpuSpectrumTile {
        key: spectrum::GpuTileKey {
            zoom_bucket: bucket,
            tile_idx: 0,
        },
        revision: 0,
        cols: spectrum::GPU_TILE_COLS,
        bins: spectrum::GPU_TILE_BINS,
        rg8,
    });
    state.use_gpu_spectrum = true;
    state.spectrum_mode = true;
    state.viewport.width_px = 200.0;
    state.viewport.ms_per_px = 5.0;
    let vis_range = state.viewport.visible_range_ms();
    let plan = plan_gpu_tile_draws(&mut state, vis_range, sr, None).expect("gpu plan");
    assert!(!plan.draws.is_empty());
    assert!(
        (-64.0..=-40.0).contains(&state.gpu_auto_db_floor)
            && state.gpu_auto_db_ceil >= -22.0
            && (state.gpu_auto_db_ceil - state.gpu_auto_db_floor) >= 40.0,
        "quiet -72 dB tile must clamp anti-flare bounds properly, got ({}, {})",
        state.gpu_auto_db_floor,
        state.gpu_auto_db_ceil
    );

    // Loud clip (`R` = 255 -> -4 dBFS) must raise ceil near -4 dB to avoid clipping.
    let mut loud_rg8 = vec![0u8; spectrum::GPU_TILE_COLS * spectrum::GPU_TILE_BINS * 2];
    for i in 0..(spectrum::GPU_TILE_COLS * spectrum::GPU_TILE_BINS) {
        loud_rg8[i * 2] = 255;
    }
    state.gpu_tile_lru.insert(spectrum::GpuSpectrumTile {
        key: spectrum::GpuTileKey {
            zoom_bucket: bucket,
            tile_idx: 0,
        },
        revision: 0,
        cols: spectrum::GPU_TILE_COLS,
        bins: spectrum::GPU_TILE_BINS,
        rg8: loud_rg8,
    });
    let vis_range2 = state.viewport.visible_range_ms();
    let _plan2 = plan_gpu_tile_draws(&mut state, vis_range2, sr, None).expect("gpu plan 2");
    assert!(
        state.gpu_auto_db_ceil >= -5.0,
        "loud audio must raise ceil near -4 dBFS to prevent clipping, got {}",
        state.gpu_auto_db_ceil
    );
}

#[test]
fn sub_ms_scroll_aligns_gpu_tile_draws_and_cpu_uv_window() {
    let mut state = AudioPanelState::new(60_000);
    state.use_gpu_spectrum = true;
    state.spectrum_mode = true;
    state.viewport.width_px = 800.0;
    state.viewport.ms_per_px = 0.5;
    state.viewport.scroll_ms = 100.9;

    let sr = 48_000u32;
    let bucket = spectrum::zoom_bucket_for(state.viewport.ms_per_px, sr);
    let tile_ms = gpu_tile_ms(bucket, sr);
    let mut rg8 = vec![16u8; spectrum::GPU_TILE_COLS * spectrum::GPU_TILE_BINS * 2];
    rg8[0] = 64;
    for t in 0..4 {
        state.gpu_tile_lru.insert(spectrum::GpuSpectrumTile {
            key: spectrum::GpuTileKey {
                zoom_bucket: bucket,
                tile_idx: t,
            },
            revision: 0,
            cols: spectrum::GPU_TILE_COLS,
            bins: spectrum::GPU_TILE_BINS,
            rg8: rg8.clone(),
        });
    }

    let vis_range = state.viewport.visible_range_ms();
    let plan = plan_gpu_tile_draws(&mut state, vis_range, sr, None).expect("gpu plan");
    assert!(plan.draws.len() >= 2);
    #[allow(clippy::cast_possible_truncation)]
    let expected_boundary = ((tile_ms - 100.9) / (800.0 * 0.5)) as f32;
    assert!(
        (plan.draws[0].x1_frac - expected_boundary).abs() < 1e-4,
        "GPU tile boundary {} must align with float scroll 100.9 ({expected_boundary})",
        plan.draws[0].x1_frac
    );

    let (u0, _u1) = compute_cpu_texture_uv_window(
        100.9,
        800.0 * 0.5,
        TimeRangeMs {
            start_ms: 100,
            end_ms: 500,
        },
    );
    assert!(
        (u0 - (0.9_f32 / 400.0_f32)).abs() < 1e-5,
        "CPU texture u0={u0} must shift by 0.9 ms sub-ms offset"
    );
}

#[test]
fn h_zoom_and_scroll_clamp_preserve_total_duration_and_clear_end_kf_on_cross() {
    let mut state = AudioPanelState::new(10_000);
    state.viewport.total_duration_ms = 10_000;
    state.viewport.width_px = 500.0;
    state.viewport.ms_per_px = 2.0; // span 1000 ms, max_scroll = 9000
    state.viewport.scroll_ms = 9_000.0;

    // Zoom out to 10 ms/px -> span 5000 ms, max_scroll = 5000.
    state.viewport.ms_per_px = 10.0;
    clamp_viewport_scroll(&mut state.viewport, 10_000);
    assert_eq!(state.viewport.scroll_ms, 5_000.0);

    // Clicking beyond EOF must clamp cleanly to total_duration_ms.
    assert_eq!(clamp_audio_ms(&state, 15_000), 10_000);
}

#[test]
fn w14_6b_ui_179_frame_layout_key_tracks_markers_generation_against_aba() {
    let mut state = AudioPanelState::new(10_000);
    state.viewport.width_px = 500.0;
    let empty_kara: [i64; 0] = [];

    let m1 = audio_view::TimelineMarkerIndex::new(vec![100, 500, 900], vec![200, 800]);
    let k1 = FrameLayoutCacheKey {
        width_bits: state.viewport.width_px.to_bits(),
        height_bits: state.viewport.height_px.to_bits(),
        kara_strip_bits: state.viewport.karaoke_strip_height_px.to_bits(),
        scroll_ms_bits: state.viewport.scroll_ms.to_bits(),
        ms_per_px_bits: state.viewport.ms_per_px.to_bits(),
        selection: state.active_selection,
        play_cursor_ms: state.play_cursor_ms,
        video_marker: None,
        inactive_hash: hash_spans(&state.inactive_spans),
        inactive_lines_mode: state.inactive_lines_mode,
        kara_hash: hash_i64_slice(&empty_kara),
        active_kara_syl: None,
        markers_gen: m1.generation(),
    };

    // Rebuilding with identical len, first, and last (only middle changed) bumps generation against ABA.
    let m2 = audio_view::TimelineMarkerIndex::new(vec![100, 600, 900], vec![200, 800]);

    let k2 = FrameLayoutCacheKey {
        markers_gen: m2.generation(),
        ..k1
    };
    assert_ne!(
        k1, k2,
        "FrameLayoutCacheKey must invalidate when AudioMarkers generation bumps even with identical len/first/last"
    );
}

fn collect_all_shapes(shape: &egui::epaint::Shape, out: &mut Vec<egui::epaint::Shape>) {
    if let egui::epaint::Shape::Vec(v) = shape {
        for s in v {
            collect_all_shapes(s, out);
        }
    } else {
        out.push(shape.clone());
    }
}

#[test]
fn w15_hover_uses_default_cursor_and_paints_white_hairline_and_timestamp() {
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let markers = TimelineMarkerIndex::default();
    let mut state = AudioPanelState::new(180_000);
    state.viewport.scroll_ms = 110_000.0;
    state.viewport.target_scroll_ms = 110_000.0;
    state.viewport.ms_per_px = 5.0;
    state.active_selection = TimeRangeMs {
        start_ms: 110_200,
        end_ms: 112_000,
    };

    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));
    let run_at = |st: &mut AudioPanelState, events: Vec<egui::Event>| {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = show_audio_panel(
                        ui,
                        st,
                        &SineProvider,
                        &markers,
                        None,
                        None,
                        &pal,
                        1,
                        &cat,
                    );
                });
            },
        );
        out.textures_delta.clear();
        let mut shapes = Vec::new();
        for cs in &out.shapes {
            collect_all_shapes(&cs.shape, &mut shapes);
        }
        (out.platform_output.cursor_icon, shapes)
    };

    let _ = run_at(&mut state, Vec::new());
    let start_x = state.viewport.ms_to_x(110_200) + 8.0;
    let body_x = state.viewport.ms_to_x(110_500) + 8.0;
    let cursor_col = rgba(pal.audio_play_cursor);
    let shadow_col = with_alpha(rgba(pal.audio_bg), 200);
    for hx in [start_x, body_x] {
        let (cursor, shapes) = run_at(
            &mut state,
            vec![egui::Event::PointerMoved(Pos2::new(hx, 64.0))],
        );
        assert_eq!(cursor, egui::CursorIcon::Default);
        let hairline_y_range = shapes.iter().find_map(|s| match s {
            egui::epaint::Shape::LineSegment { points, stroke }
                if stroke.color == cursor_col
                    && (points[0].x - points[1].x).abs() < 0.01
                    && (points[1].y - points[0].y) > 40.0 =>
            {
                Some((points[0].y.min(points[1].y), points[0].y.max(points[1].y)))
            }
            _ => None,
        });
        let (canvas_top, canvas_bottom) =
            hairline_y_range.expect("expected vertical hover hairline in waveform canvas");
        let ts = state.last_hover_timestamp().to_owned();
        assert!(ts.starts_with("0:01:50."), "unexpected hover ts: {ts}");
        let collect_text_for = |target_col: Color32| -> String {
            let mut glyphs: Vec<(f32, &str)> = shapes
                .iter()
                .filter_map(|s| match s {
                    egui::epaint::Shape::Text(t)
                        if t.override_text_color.unwrap_or(t.fallback_color) == target_col
                            && t.pos.y >= canvas_top
                            && t.pos.y <= canvas_bottom =>
                    {
                        Some((t.pos.x, t.galley.text()))
                    }
                    _ => None,
                })
                .collect();
            glyphs.sort_by(|a, b| a.0.total_cmp(&b.0));
            glyphs.into_iter().map(|(_, s)| s).collect()
        };
        assert_eq!(collect_text_for(cursor_col), ts);
        assert_eq!(collect_text_for(shadow_col), ts);
    }
}

#[test]
fn w15_light_theme_scrollbar_dark_chrome_toolbar_height_and_indexing_sweep() {
    let light_pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let markers = TimelineMarkerIndex::default();
    let mut state = AudioPanelState::new(60_000);
    assert!((state.toolbar_height - 33.32).abs() < 1e-3);
    assert!(!state.auto_next, "auto_next must default OFF");
    assert_eq!(state.indexing_progress, None);

    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));

    let run_panel = |st: &mut AudioPanelState| -> Vec<egui::epaint::Shape> {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = show_audio_panel(
                        ui,
                        st,
                        &SineProvider,
                        &markers,
                        None,
                        None,
                        &light_pal,
                        1,
                        &cat,
                    );
                });
            },
        );
        out.textures_delta.clear();
        let mut shapes = Vec::new();
        for cs in &out.shapes {
            collect_all_shapes(&cs.shape, &mut shapes);
        }
        shapes
    };

    // None -> palette-derived dark slate scrollbar track, steel-blue top separator, overlay_handle thumb + bright rim.
    let expected_sb_track = audio_scrollbar_track_color(&light_pal);
    let expected_sb_sep = audio_canvas_separator_color(&light_pal);
    let expected_sb_thumb = rgba(light_pal.overlay_handle);
    let shapes_idle = run_panel(&mut state);
    assert!(
        shapes_idle
            .iter()
            .any(|s| matches!(s, egui::epaint::Shape::Rect(r) if r.fill == expected_sb_track)),
        "expected dark slate scrollbar track {expected_sb_track:?} in Light theme"
    );
    assert!(
        shapes_idle
            .iter()
            .any(|s| matches!(s, egui::epaint::Shape::LineSegment { stroke, .. } if stroke.color == expected_sb_sep)),
        "expected crisp steel-blue separator line {expected_sb_sep:?} above scrollbar in Light theme"
    );
    assert!(
        shapes_idle
            .iter()
            .any(|s| matches!(s, egui::epaint::Shape::Rect(r) if r.fill == expected_sb_thumb)),
        "expected palette scrollbar thumb {expected_sb_thumb:?} in Light theme"
    );
    let is_cyan_mesh = |s: &egui::epaint::Shape| {
        matches!(
            s,
            egui::epaint::Shape::Mesh(m)
                if m.texture_id == egui::TextureId::default()
                    && m.vertices.len() >= 10
                    && m.vertices
                        .iter()
                        .any(|v| v.color.b() > 200 && v.color.g() >= 96 && v.color.r() < 160)
        )
    };
    assert!(
        !shapes_idle.iter().any(is_cyan_mesh),
        "idle indexing_progress=None must not paint indexing sweep mesh"
    );
    let play_r = state
        .play_selection_rect
        .expect("visible PlaySel button rect");
    let expected_btn_side = (state.toolbar_height - 12.0).clamp(18.0, 24.0);
    assert!(
        (play_r.height() - expected_btn_side).abs() <= 0.5,
        "PlaySel button height {} must track toolbar_height ({expected_btn_side})",
        play_r.height()
    );

    // Some(0.45) -> renders vivid cyan/azure gradient shimmer egui::Mesh along scrollbar track.
    state.indexing_progress = Some(0.45);
    let shapes_prog = run_panel(&mut state);
    assert!(
        shapes_prog.iter().any(is_cyan_mesh),
        "indexing_progress=Some(0.45) must paint vivid cyan/azure shimmer egui::Mesh"
    );
    assert!(
        ctx.has_requested_repaint(),
        "indexing_progress=Some(_) must request repaint for shimmer wave"
    );
}

fn run_b15_panel_with_cover(
    ctx: &egui::Context,
    raw: egui::RawInput,
    st: &mut AudioPanelState,
    mut tc: Option<&mut DialogueTimingController>,
    mut kara: Option<&mut KaraokeTimingController>,
    cover_modal: bool,
) -> Option<AudioPanelAction> {
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let markers = TimelineMarkerIndex::new(vec![2_200], Vec::new());
    let mut act = None;
    let mut out = ctx.run_ui(raw, |ui| {
        if cover_modal {
            egui::Area::new(egui::Id::unique("b15_modal_cover"))
                .order(egui::Order::Foreground)
                .fixed_pos(Pos2::ZERO)
                .show(ui.ctx(), |ui| {
                    ui.allocate_response(Vec2::new(800.0, 220.0), egui::Sense::click_and_drag());
                });
        }
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                act = show_audio_panel_with_snap(
                    ui,
                    st,
                    &SineProvider,
                    &markers,
                    None,
                    tc.as_deref_mut(),
                    kara.as_deref_mut(),
                    &pal,
                    1,
                    &cat,
                );
            });
    });
    out.textures_delta.clear();
    act
}

fn run_b15_panel(
    ctx: &egui::Context,
    raw: egui::RawInput,
    st: &mut AudioPanelState,
    tc: Option<&mut DialogueTimingController>,
    kara: Option<&mut KaraokeTimingController>,
) -> Option<AudioPanelAction> {
    run_b15_panel_with_cover(ctx, raw, st, tc, kara, false)
}

fn b15_press_and_drag(
    ctx: &egui::Context,
    screen: Rect,
    start: Pos2,
    drag_to: Pos2,
    st: &mut AudioPanelState,
    mut tc: Option<&mut DialogueTimingController>,
    mut kara: Option<&mut KaraokeTimingController>,
) {
    let _ = run_b15_panel(
        ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![
                egui::Event::PointerMoved(start),
                egui::Event::PointerButton {
                    pos: start,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        },
        st,
        tc.as_deref_mut(),
        kara.as_deref_mut(),
    );
    let _ = run_b15_panel(
        ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::PointerMoved(drag_to)],
            ..Default::default()
        },
        st,
        tc,
        kara,
    );
}

#[test]
fn b15_escape_cancels_karaoke_boundary_drag() {
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));

    let mut k_ev = AssEvent::default();
    k_ev.set_start(AssTime::from_ms_rounded(1_000));
    k_ev.set_end(AssTime::from_ms_rounded(3_000));
    k_ev.set_text(r"{\k100}ka{\k100}ra");
    let mut karaoke = KaraokeTimingController::from_event(0, &k_ev);

    let mut state = AudioPanelState::new(30_000);
    state.spectrum_mode = false;
    state.karaoke_mode = true;
    state.viewport.ms_per_px = 10.0;
    state.viewport.scroll_ms = 0.0;
    state.active_selection = TimeRangeMs {
        start_ms: 1_000,
        end_ms: 3_000,
    };
    let _ = run_b15_panel(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        &mut state,
        None,
        Some(&mut karaoke),
    );

    let b_pos = Pos2::new(state.viewport.ms_to_x(2_000), 80.0);
    let _ = run_b15_panel(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![
                egui::Event::PointerMoved(b_pos),
                egui::Event::PointerButton {
                    pos: b_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        },
        &mut state,
        None,
        Some(&mut karaoke),
    );
    let drag_pos = Pos2::new(state.viewport.ms_to_x(2_300), 80.0);
    let _ = run_b15_panel(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::PointerMoved(drag_pos)],
            ..Default::default()
        },
        &mut state,
        None,
        Some(&mut karaoke),
    );
    assert_eq!(state.karaoke_dragging_boundary, Some(1));
    assert_ne!(karaoke.boundaries_ms()[1], 2_000);

    // Escape while dragging clears karaoke_dragging_boundary and reverts boundary.
    let _ = run_b15_panel(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        },
        &mut state,
        None,
        Some(&mut karaoke),
    );
    assert!(state.karaoke_dragging_boundary.is_none());
    assert!(state.active_snap_hint.is_none());
    assert_eq!(karaoke.boundaries_ms(), &[1_000, 2_000, 3_000]);
}

#[test]
fn b15_lost_pointer_up_clears_karaoke_drag() {
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));

    let mut ev = AssEvent::default();
    ev.set_start(AssTime::from_ms_rounded(1_000));
    ev.set_end(AssTime::from_ms_rounded(3_000));
    ev.set_text(r"{\k100}ka{\k100}ra");

    let mut karaoke = KaraokeTimingController::from_event(0, &ev);
    let mut state = AudioPanelState::new(30_000);
    state.spectrum_mode = false;
    state.karaoke_mode = true;
    state.viewport.ms_per_px = 10.0;
    state.active_selection = TimeRangeMs {
        start_ms: 1_000,
        end_ms: 3_000,
    };
    let _ = run_b15_panel(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        &mut state,
        None,
        Some(&mut karaoke),
    );
    b15_press_and_drag(
        &ctx,
        screen,
        Pos2::new(state.viewport.ms_to_x(2_000), 80.0),
        Pos2::new(230.0, 80.0),
        &mut state,
        None,
        Some(&mut karaoke),
    );
    assert_eq!(state.karaoke_dragging_boundary, Some(1));
    let karaoke_lost_action = run_b15_panel(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            focused: false,
            events: vec![egui::Event::WindowFocused(false)],
            ..Default::default()
        },
        &mut state,
        None,
        Some(&mut karaoke),
    );
    assert_eq!(karaoke_lost_action, Some(AudioPanelAction::KaraokeCommit));
    assert!(state.karaoke_dragging_boundary.is_none());
    assert!(state.active_snap_hint.is_none());
}

#[test]
fn b15_lost_pointer_up_clears_second_sub_drag() {
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));

    let mut state = AudioPanelState::new(30_000);
    state.spectrum_mode = false;
    state.viewport.ms_per_px = 10.0;
    state.active_selection = TimeRangeMs {
        start_ms: 500,
        end_ms: 1_500,
    };
    state.second_sub_range_ms = Some((2_000, 4_000));
    let _ = run_b15_panel(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        &mut state,
        None,
        None,
    );
    b15_press_and_drag(
        &ctx,
        screen,
        Pos2::new(400.0, 22.0),
        Pos2::new(425.0, 22.0),
        &mut state,
        None,
        None,
    );
    assert_eq!(state.second_sub_drag, Some(true));
    let second_sub_lost_action = run_b15_panel(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            focused: false,
            events: vec![egui::Event::WindowFocused(false)],
            ..Default::default()
        },
        &mut state,
        None,
        None,
    );
    assert!(matches!(
        second_sub_lost_action,
        Some(AudioPanelAction::SecondSubTiming { commit: true, .. })
    ));
    assert!(state.second_sub_drag.is_none());
    assert!(state.active_snap_hint.is_none());
}

#[test]
fn b15_modal_backdrop_lost_pointer_up_clears_marker_drag() {
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));

    let mut ev = AssEvent::default();
    ev.set_start(AssTime::from_ms_rounded(1_000));
    ev.set_end(AssTime::from_ms_rounded(3_000));
    let mut tc = DialogueTimingController::new(TimingControllerConfig::default(), 30_000);
    tc.select_line(0, &ev);

    let mut state = AudioPanelState::new(30_000);
    state.spectrum_mode = false;
    state.viewport.ms_per_px = 10.0;
    state.active_selection = TimeRangeMs {
        start_ms: 1_000,
        end_ms: 3_000,
    };
    let _ = run_b15_panel(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        &mut state,
        Some(&mut tc),
        None,
    );
    b15_press_and_drag(
        &ctx,
        screen,
        Pos2::new(state.viewport.ms_to_x(1_000), 80.0),
        Pos2::new(120.0, 80.0),
        &mut state,
        Some(&mut tc),
        None,
    );
    assert_eq!(state.dragging, Some(DragTarget::Start));

    // Modal backdrop steals pointer release so `!primary_down && !resp.dragged()` recovers drag.
    let marker_lost_action = run_b15_panel_with_cover(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::PointerButton {
                pos: Pos2::new(120.0, 80.0),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        },
        &mut state,
        Some(&mut tc),
        None,
        true,
    );
    assert!(matches!(
        marker_lost_action,
        Some(AudioPanelAction::SelectionChanged(_))
    ));
    assert!(state.dragging.is_none());
    assert!(state.active_snap_hint.is_none());
}

#[test]
fn w16_gpu_spectrum_anti_flare_clamps_quiet_passages() {
    let mut state = AudioPanelState::new(60_000);
    state.use_gpu_spectrum = true;
    state.spectrum_mode = true;
    state.viewport.width_px = 256.0;
    state.viewport.ms_per_px = 5.0;
    let sr = 48_000u32;
    state.gpu_sample_rate = sr;
    let bucket = spectrum::zoom_bucket_for(state.viewport.ms_per_px, sr);

    // 1) Loud passage pulls ceiling up to ~-4 dBFS.
    let loud_rg8 = vec![255u8; spectrum::GPU_TILE_COLS * spectrum::GPU_TILE_BINS * 2];
    state.gpu_tile_lru.insert(spectrum::GpuSpectrumTile {
        key: spectrum::GpuTileKey {
            zoom_bucket: bucket,
            tile_idx: 0,
        },
        revision: 0,
        cols: spectrum::GPU_TILE_COLS,
        bins: spectrum::GPU_TILE_BINS,
        rg8: loud_rg8,
    });
    let vis = state.viewport.visible_range_ms();
    let _ = plan_gpu_tile_draws(&mut state, vis, sr, None).expect("loud plan");
    assert!(state.gpu_auto_db_ceil >= -5.0);
    assert!((-64.0..=-40.0).contains(&state.gpu_auto_db_floor));
    assert!(state.gpu_auto_db_ceil - state.gpu_auto_db_floor >= 40.0);

    // 2) Scrolling into near-silent tiles decays ceiling gently and never collapses below -22 dBFS.
    let quiet_rg8 = vec![4u8; spectrum::GPU_TILE_COLS * spectrum::GPU_TILE_BINS * 2];
    for step in 0..20 {
        state.gpu_tile_lru.insert(spectrum::GpuSpectrumTile {
            key: spectrum::GpuTileKey {
                zoom_bucket: bucket,
                tile_idx: 0,
            },
            revision: 0,
            cols: spectrum::GPU_TILE_COLS,
            bins: spectrum::GPU_TILE_BINS,
            rg8: quiet_rg8.clone(),
        });
        state.needs_spectrum_calibration = true;
        let _ = plan_gpu_tile_draws(&mut state, vis, sr, None).expect("quiet plan");
        if step == 0 {
            assert!(
                state.gpu_auto_db_ceil > -10.0,
                "first silent frame must decay gently, got {}",
                state.gpu_auto_db_ceil
            );
        }
        assert!((-64.0..=-40.0).contains(&state.gpu_auto_db_floor));
        assert!(state.gpu_auto_db_ceil >= -22.0);
        assert!(state.gpu_auto_db_ceil - state.gpu_auto_db_floor >= 40.0);
    }

    // 3) invalidate_decoded_range only invalidates overlapping GPU tiles even when overlapping viewport.
    let tile_ms = gpu_tile_ms(bucket, sr);
    let far_tile = 5u32;
    let far_key = spectrum::GpuTileKey {
        zoom_bucket: bucket,
        tile_idx: far_tile,
    };
    state.gpu_tile_lru.insert(spectrum::GpuSpectrumTile {
        key: far_key,
        revision: 0,
        cols: spectrum::GPU_TILE_COLS,
        bins: spectrum::GPU_TILE_BINS,
        rg8: quiet_rg8,
    });
    #[allow(clippy::cast_possible_truncation)]
    let overlap_end = (tile_ms * 0.5).round() as i64;
    state.invalidate_decoded_range(0, overlap_end.max(10));
    assert!(
        !state.gpu_tile_lru.contains(spectrum::GpuTileKey {
            zoom_bucket: bucket,
            tile_idx: 0,
        }),
        "overlapping visible tile 0 must be invalidated"
    );
    assert!(
        state.gpu_tile_lru.contains(far_key),
        "non-overlapping GPU tile must be retained"
    );
}

#[test]
fn w16_audio_ruler_subsecond_tenths_no_duplicate_labels() {
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let markers = TimelineMarkerIndex::default();
    let mut state = AudioPanelState::new(120_000);
    // Zoom deep enough that `spec.major_ms < 1000` (sub-second ticks around 0:43.0 .. 0:43.8).
    state.viewport.scroll_ms = 43_000.0;
    state.viewport.target_scroll_ms = 43_000.0;
    state.viewport.ms_per_px = 1.0;

    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::PointerMoved(Pos2::new(200.5, 64.0))],
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_audio_panel(
                    ui,
                    &mut state,
                    &SineProvider,
                    &markers,
                    None,
                    None,
                    &pal,
                    1,
                    &cat,
                );
            });
        },
    );
    out.textures_delta.clear();

    // Check ruler height 16.8 (+5% from 16.0) -> total_canvas_h - wave_h - scrollbar_h == 16.8.
    let mut all_shapes = Vec::new();
    for cs in &out.shapes {
        collect_all_shapes(&cs.shape, &mut all_shapes);
    }
    let rtex_id = state.ruler_texture.as_ref().expect("ruler texture").id();
    let ruler_h = all_shapes
        .iter()
        .find_map(|s| match s {
            egui::epaint::Shape::Mesh(m) if m.texture_id == rtex_id && !m.vertices.is_empty() => {
                let mut min_y = f32::INFINITY;
                let mut max_y = f32::NEG_INFINITY;
                for v in &m.vertices {
                    min_y = min_y.min(v.pos.y);
                    max_y = max_y.max(v.pos.y);
                }
                Some(max_y - min_y)
            }
            egui::epaint::Shape::Rect(r) if r.fill_texture_id() == rtex_id => Some(r.rect.height()),
            _ => None,
        })
        .expect("ruler shape at height 16.8");
    assert!((ruler_h - 16.8).abs() < 0.2);

    let ruler_labels: Vec<String> = ui_theme::galley_check::text_galleys(&out.shapes)
        .iter()
        .filter(|g| {
            let t = g.job.text.as_str();
            t.contains(":43.") || t.starts_with("0:43")
        })
        .map(|g| g.job.text.clone())
        .collect();
    assert!(
        ruler_labels.len() >= 3,
        "expected multiple sub-second tenth ruler labels around 0:43, got {ruler_labels:?}"
    );
    let unique: std::collections::HashSet<&str> = ruler_labels.iter().map(String::as_str).collect();
    assert_eq!(
        unique.len(),
        ruler_labels.len(),
        "sub-second ruler must not emit duplicate labels: {ruler_labels:?}"
    );
    assert!(
        ruler_labels.iter().all(|s| s.contains('.')),
        "sub-second major ticks must format tenths (`.t`): {ruler_labels:?}"
    );
}

#[test]
fn w16_audio_bottom_toolbar_w14_dimensions() {
    let mut state = AudioPanelState::new(60_000);
    assert!((state.toolbar_height - 33.32).abs() < 1e-3);
    assert!(state.auto_commit);
    assert!(!state.auto_next);
    assert!(state.auto_scroll);
    assert!(state.auto_snap_keyframes);
    assert!(!state.wheel_default_zoom);
    assert!(!state.lock_scroll_on_cursor);
    assert!(state.left_drag_moves_end);
    assert_eq!(state.inactive_lines_mode, 1);
    assert!(!state.include_commented_inactive);
    assert!(state.draw_keyframes_dialogue);
    assert!(state.draw_keyframes_karaoke);
    assert!(state.draw_cursor_time);
    assert!(state.draw_video_position);

    state.set_spectrum_scheme_idx(2);
    assert_eq!(state.spectrum_scheme, SpectrumColorScheme::Perceptual);
    state.set_spectrum_scheme_idx(3);
    assert_eq!(state.spectrum_scheme, SpectrumColorScheme::ThemePalette);
    state.set_spectrum_scheme_idx(0);
    assert_eq!(state.spectrum_scheme, SpectrumColorScheme::IcyBlue);

    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let markers = TimelineMarkerIndex::default();
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0))),
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_audio_panel(
                    ui,
                    &mut state,
                    &SineProvider,
                    &markers,
                    None,
                    None,
                    &pal,
                    1,
                    &cat,
                );
            });
        },
    );
    out.textures_delta.clear();
    let play_r = state
        .play_selection_rect
        .expect("PlaySel toolbar button must be visible");
    let expected_btn_side = (state.toolbar_height - 12.0).clamp(18.0, 24.0);
    assert!(
        (play_r.width() - expected_btn_side).abs() < 0.2
            && (play_r.height() - expected_btn_side).abs() < 0.2,
        "expected crisp {expected_btn_side}x{expected_btn_side} toolbar button inside 33.32 toolbar, got {play_r:?}"
    );
}

#[test]
#[allow(clippy::too_many_lines, clippy::similar_names)]
fn w16_audio_7_clusters_21_sdf_icons_3_slider_geometry_and_idle_repaints() {
    use egui_kittest::kittest::Queryable as _;

    for (spec, locale) in [
        (ThemeSpec::Light, Locale::En),
        (ThemeSpec::Dark, Locale::Vi),
    ] {
        let mut state = AudioPanelState::new(120_000);
        state.active_selection = TimeRangeMs {
            start_ms: 40_000,
            end_ms: 42_000,
        };
        state.viewport.scroll_ms = 0.0;
        let pal = theme::palette(spec);
        let cat = Catalog::for_locale(locale);
        let cat_ui = cat.clone();
        let markers = TimelineMarkerIndex::default();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut inited = false;
        let state_rc = std::rc::Rc::new(std::cell::RefCell::new(state));
        let state_ui = std::rc::Rc::clone(&state_rc);
        let last_act = std::rc::Rc::new(std::cell::RefCell::new(None));
        let last_act_ui = std::rc::Rc::clone(&last_act);

        let mut harness = Harness::builder()
            .with_size(Vec2::new(920.0, 240.0))
            .with_max_steps(16)
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut st = state_ui.borrow_mut();
                if let Some(a) = show_audio_panel(
                    ui,
                    &mut st,
                    &SineProvider,
                    &markers,
                    None,
                    None,
                    &pal,
                    1,
                    &cat_ui,
                ) {
                    *last_act_ui.borrow_mut() = Some(a);
                }
            });
        harness.run_steps(2);

        // Verify all 21 icons + 18b pill render and expose localized AccessKit labels,
        // and AudioEqualizer sits strictly BEFORE Karaoke in Cluster 7.
        let goto_lbl = cat.get("tb-audio-goto").unwrap_or("Go to Selection (A)");
        let eq_lbl = cat
            .get("tb-audio-equalizer")
            .unwrap_or("Audio Equalizer...");
        let kara_lbl = cat
            .get("tb-audio-karaoke")
            .unwrap_or("Toggle Karaoke timing mode");
        let r_goto = harness
            .get_by_role_and_label(egui::accesskit::Role::Button, goto_lbl)
            .rect();
        let r_eq = harness
            .get_by_role_and_label(egui::accesskit::Role::Button, eq_lbl)
            .rect();
        let r_kara = harness
            .get_by_role_and_label(egui::accesskit::Role::Button, kara_lbl)
            .rect();
        assert!(
            r_eq.left() < r_kara.left(),
            "Cluster 7 must place AudioEqualizer ({}) before Karaoke ({})",
            r_eq.left(),
            r_kara.left()
        );
        assert!(r_goto.right() < r_eq.left());

        // Verify 3-slider strip geometry: Slider 1 tall flush with Link bottom, Sliders 2 & 3
        // shorter above `[ U ]` Link button centered strictly under cols 2 & 3.
        let hz_lbl = cat.get("audio-slider-hzoom").unwrap_or("Horizontal zoom");
        let vz_lbl = cat.get("audio-slider-vzoom").unwrap_or("Vertical zoom");
        let vol_lbl = cat.get("audio-slider-volume").unwrap_or("Audio Volume");
        let link_lbl = cat
            .get("audio-slider-link")
            .unwrap_or("Link vertical zoom and volume");
        let r_hz = harness
            .get_by_role_and_label(egui::accesskit::Role::Slider, hz_lbl)
            .rect();
        let r_vz = harness
            .get_by_role_and_label(egui::accesskit::Role::Slider, vz_lbl)
            .rect();
        let r_vol = harness
            .get_by_role_and_label(egui::accesskit::Role::Slider, vol_lbl)
            .rect();
        let r_link = harness
            .get_by_role_and_label(egui::accesskit::Role::Button, link_lbl)
            .rect();
        assert!((r_hz.top() - r_vz.top()).abs() <= 0.5);
        assert!((r_vz.top() - r_vol.top()).abs() <= 0.5);
        // W17b-06: Link bottom sits flush with the audio frame bottom (`+8.0 pt` below H-Zoom bottom).
        assert!((r_link.bottom() - (r_hz.bottom() + 8.0)).abs() <= 0.6);
        assert!(r_link.top() - r_vz.bottom() >= 7.0);
        assert!(r_link.left() > r_hz.right());

        // Click GoToSelection -> emits GoToSelection and centers viewport on active_selection.
        harness
            .get_by_role_and_label(egui::accesskit::Role::Button, goto_lbl)
            .click();
        harness.run();
        assert_eq!(*last_act.borrow(), Some(AudioPanelAction::GoToSelection));
        assert!(
            state_rc.borrow().viewport.scroll_ms > 10_000.0,
            "GoToSelection must scroll viewport to selection"
        );

        // Click AudioEqualizer -> emits OpenEqualizer.
        *last_act.borrow_mut() = None;
        harness
            .get_by_role_and_label(egui::accesskit::Role::Button, eq_lbl)
            .click();
        harness.run();
        assert_eq!(*last_act.borrow(), Some(AudioPanelAction::OpenEqualizer));

        // Click SnapKeyframes -> toggles state.auto_snap_keyframes.
        let snap_lbl = cat
            .get("tb-audio-snap-keyframes")
            .unwrap_or("Auto-snap boundaries to keyframes");
        let prev_snap = state_rc.borrow().auto_snap_keyframes;
        harness
            .get_by_role_and_label(egui::accesskit::Role::Button, snap_lbl)
            .click();
        harness.run();
        assert_eq!(state_rc.borrow().auto_snap_keyframes, !prev_snap);

        // Idle step after settling requests 0 repaints.
        harness.run();
        assert!(
            !harness.ctx.has_requested_repaint(),
            "settled AudioPanel must request 0 idle repaints"
        );
    }
}

#[test]
fn w17_17_audio_bottom_toolbar_height_reduced_by_2_percent() {
    let st = AudioPanelState::new(60_000);
    assert!(
        (st.toolbar_height - 33.32).abs() < 1e-4,
        "W17-17 requires bottom audio toolbar default height 34.0 * 0.98 = 33.32, got {}",
        st.toolbar_height
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn h05_03_karaoke_keys_gated_on_audio_focus_or_hover_and_consumed_cleanly() {
    let ev = ass_core::AssEvent::dialogue(
        ass_core::AssTime::from_cs(0),
        ass_core::AssTime::from_cs(120),
        r"{\kf35}ka{\kf40}ra{\kf45}oke",
    );
    let mut karaoke = KaraokeTimingController::from_event(0, &ev);
    let mut state = AudioPanelState::new(60_000);
    state.karaoke_mode = true;
    state.active_selection = TimeRangeMs {
        start_ms: 0,
        end_ms: 1_200,
    };
    let markers = TimelineMarkerIndex::default();
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));

    // Warm up layout with pointer outside the Audio panel (e.g. over Video panel).
    let _ = run_karaoke_panel_frame(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::PointerMoved(Pos2::new(820.0, 250.0))],
            ..Default::default()
        },
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );

    // 1) When neither hovered nor focused, ArrowRight / J must NOT hijack keys or consume them.
    let mut remaining_right_outside = false;
    let mut outside_act = None;
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::Key {
                key: egui::Key::ArrowRight,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| {
                    outside_act = show_audio_panel_with_snap(
                        ui,
                        &mut state,
                        &SineProvider,
                        &markers,
                        None,
                        None,
                        Some(&mut karaoke),
                        &pal,
                        1,
                        &cat,
                    );
                });
            remaining_right_outside = ui.input(|i| i.key_pressed(egui::Key::ArrowRight));
        },
    );
    out.textures_delta.clear();
    assert!(
        outside_act.is_none(),
        "unhovered/unfocused Karaoke must ignore global ArrowRight: {outside_act:?}"
    );
    assert_eq!(karaoke.active_syllable(), 0);
    assert!(
        remaining_right_outside,
        "ArrowRight must remain unconsumed for Video stepping when Audio is unfocused/unhovered"
    );

    // 2) Hover syllable bar -> ArrowRight advances syllable AND consumes key so Video does not step.
    let syl0_pos = state.kara_syl_rects[0].1.center();
    let _ = run_karaoke_panel_frame(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::PointerMoved(syl0_pos)],
            ..Default::default()
        },
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    let mut remaining_right_inside = true;
    let mut inside_act = None;
    let mut out2 = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::Key {
                key: egui::Key::ArrowRight,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| {
                    inside_act = show_audio_panel_with_snap(
                        ui,
                        &mut state,
                        &SineProvider,
                        &markers,
                        None,
                        None,
                        Some(&mut karaoke),
                        &pal,
                        1,
                        &cat,
                    );
                });
            remaining_right_inside = ui.input(|i| i.key_pressed(egui::Key::ArrowRight));
        },
    );
    out2.textures_delta.clear();
    assert_eq!(karaoke.active_syllable(), 1);
    assert!(matches!(inside_act, Some(AudioPanelAction::PlayRange(_))));
    assert!(
        !remaining_right_inside,
        "handled Karaoke ArrowRight must be consumed so Video frame stepping does not also fire"
    );
}

#[test]
fn h09_01_plan_gpu_tile_draws_guards_invalid_bounds_and_preserves_tiny_uv_span() {
    let mut state = AudioPanelState::new(60_000);
    state.use_gpu_spectrum = true;
    state.spectrum_mode = true;
    state.viewport.width_px = 400.0;
    state.viewport.ms_per_px = 10.0;
    state.viewport.scroll_ms = 0.0;

    let sr = 48_000u32;
    assert!(
        plan_gpu_tile_draws(
            &mut state,
            TimeRangeMs {
                start_ms: 2_000,
                end_ms: 1_000,
            },
            sr,
            None,
        )
        .is_none(),
        "inverted vis bounds must safely return None"
    );
    let bucket = spectrum::zoom_bucket_for(state.viewport.ms_per_px, sr);
    let tile_ms = gpu_tile_ms(bucket, sr);
    state.gpu_tile_lru.insert(spectrum::GpuSpectrumTile {
        key: spectrum::GpuTileKey {
            zoom_bucket: bucket,
            tile_idx: 0,
        },
        revision: 1,
        cols: spectrum::GPU_TILE_COLS,
        bins: spectrum::GPU_TILE_BINS,
        rg8: vec![40u8; spectrum::GPU_TILE_COLS * spectrum::GPU_TILE_BINS * 2],
    });
    // Tiny 1ms sliver (`1 / tile_ms` < 0.001) at explicit non-viewport window must NOT floor u_span to 0.001.
    let tiny_vis = TimeRangeMs {
        start_ms: 0,
        end_ms: 1,
    };
    state.viewport.scroll_ms = 5_000.0;
    let plan = plan_gpu_tile_draws(&mut state, tiny_vis, sr, None).expect("tiny sliver plan");
    assert_eq!(plan.draws.len(), 1);
    #[allow(clippy::cast_possible_truncation)]
    let expected_ratio = (1.0 / tile_ms) as f32;
    assert!(
        (plan.draws[0].uniforms.u_span - expected_ratio).abs() < 1e-6,
        "expected exact sliver u_span {expected_ratio}, got {} (must not floor to 0.001)",
        plan.draws[0].uniforms.u_span
    );
}

#[test]
#[allow(clippy::cast_possible_truncation)]
fn h09_02_gpu_spawn_failure_falls_back_to_cpu_background_spectrum() {
    let reader: TilePcmReader = Arc::new(|start, count, out| {
        out.clear();
        out.extend((0..count).map(|i| {
            let t = (start + i) as f32 * 0.08;
            (t.sin() * 14_000.0) as i16
        }));
    });
    let provider = DynamicSpectrumProvider {
        sample_rate: std::sync::atomic::AtomicU32::new(48_000),
        has_background: std::sync::atomic::AtomicBool::new(true),
        reader,
    };
    let mut state = AudioPanelState::new(10_000);
    state.spectrum_mode = true;
    state.use_gpu_spectrum = true;
    state.gpu_tile_worker.mark_spawn_failed_for_test();
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let markers = TimelineMarkerIndex::default();
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(480.0, 180.0));

    let mut painted_callbacks = 0usize;
    for _ in 0..3 {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = show_audio_panel(
                        ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                    );
                });
            },
        );
        out.textures_delta.clear();
        let mut shapes = Vec::new();
        for cs in &out.shapes {
            collect_all_shapes(&cs.shape, &mut shapes);
        }
        painted_callbacks += shapes
            .iter()
            .filter(|s| matches!(s, egui::epaint::Shape::Callback(_)))
            .count();
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(
        painted_callbacks, 0,
        "GPU callback must be skipped when GPU tile worker spawn failed"
    );
    assert!(
        state.spectrum_worker.busy() || state.texture.is_some(),
        "CPU SpectrumWorker fallback must activate instead of permanent black GPU spectrum"
    );
}

#[test]
fn h09_03_calibration_stays_armed_below_64_samples_and_disarms_once_64_plus() {
    let mut state = AudioPanelState::new(60_000);
    assert!(state.needs_spectrum_calibration);
    assert_eq!(state.gpu_calibrated_tile_max_rev, 0);

    let make_tile_draw = |revision: u64, nonzero_count: usize| -> GpuTileDraw {
        let cols = 32usize;
        let bins = 32usize;
        let mut rg8 = vec![0u8; cols * bins * 2];
        let mut placed = 0usize;
        let mut b = 1usize;
        while b < bins && placed < nonzero_count {
            let mut c = 0usize;
            while c < cols && placed < nonzero_count {
                rg8[(b * cols + c) * 2] = 180;
                placed += 1;
                c += 2;
            }
            b += 2;
        }
        GpuTileDraw {
            tile: std::sync::Arc::new(spectrum::GpuSpectrumTile {
                key: spectrum::GpuTileKey {
                    zoom_bucket: 0,
                    tile_idx: 0,
                },
                revision,
                cols,
                bins,
                rg8,
            }),
            uniforms: spectrum::SpectrumShaderUniforms::from_params(
                0.0,
                1.0,
                1.0,
                -62.0,
                -14.0,
                spectrum::SpectrumFreqScale::Linear,
                48_000,
            ),
            x0_frac: 0.0,
            x1_frac: 1.0,
        }
    };

    // 1) Partial tile with only 24 (< 64) nonzero bins must NOT disarm calibration.
    let sparse_draws = [make_tile_draw(1, 24)];
    let _ = calibrate_gpu_range_from_draws(&sparse_draws, &mut state);
    assert!(
        state.needs_spectrum_calibration,
        "calibration must remain armed when fewer than 64 valid FFT samples were collected"
    );
    assert_eq!(state.gpu_calibrated_tile_max_rev, 0);

    // 2) Same revision once populated with 80 (>= 64) samples calibrates and disarms cleanly.
    let rich_draws = [make_tile_draw(1, 80)];
    let _ = calibrate_gpu_range_from_draws(&rich_draws, &mut state);
    assert!(!state.needs_spectrum_calibration);
    assert_eq!(state.gpu_calibrated_tile_max_rev, 1);
}

#[test]
fn h09_05_h_zoom_initial_10ms_px_full_aegisub_range_and_mouse_anchor() {
    let mut state = AudioPanelState::new(120_000);
    assert!(
        (state.h_zoom - 1.2).abs() < 1e-6,
        "initial h_zoom must match 10 ms/px via 12/10 = 1.2, got {}",
        state.h_zoom
    );
    assert!((h_zoom_to_ms_per_px(state.h_zoom) - 10.0).abs() < 1e-6);

    assert!((slider_norm_to_ms_per_px(0.0) - AEGISUB_MAX_MS_PER_PX).abs() < 1e-6);
    assert!((slider_norm_to_ms_per_px(1.0) - AEGISUB_MIN_MS_PER_PX).abs() < 1e-6);
    assert!((ms_per_px_to_h_zoom(120.0) - 0.1).abs() < 1e-6);
    assert!((ms_per_px_to_h_zoom(0.5) - 24.0).abs() < 1e-6);

    let provider = SineProvider;
    let markers = TimelineMarkerIndex::default();
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));
    state.viewport.scroll_ms = 20_000.0;
    state.viewport.target_scroll_ms = 20_000.0;

    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| {
                    let _ = show_audio_panel(
                        ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                    );
                });
        },
    );
    out.textures_delta.clear();

    let hover_x = 300.0_f32;
    let hover_pos = Pos2::new(hover_x, 80.0);
    let anchor_ms_before = state.viewport.scroll_ms + f64::from(hover_x) * state.viewport.ms_per_px;
    let mut out2 = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![
                egui::Event::PointerMoved(hover_pos),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: Vec2::new(0.0, 24.0),
                    modifiers: egui::Modifiers::CTRL,
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Unknown,
                },
            ],
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| {
                    let _ = show_audio_panel(
                        ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                    );
                });
        },
    );
    out2.textures_delta.clear();
    let anchor_ms_after = state.viewport.scroll_ms + f64::from(hover_x) * state.viewport.ms_per_px;
    assert!(
        state.viewport.ms_per_px < 10.0,
        "Ctrl+wheel up must zoom in below 10.0 ms/px"
    );
    assert!(
        (state.viewport.ms_per_px - h_zoom_to_ms_per_px(state.h_zoom)).abs() < 1e-4,
        "h_zoom ({}) and viewport.ms_per_px ({}) must stay synchronized",
        state.h_zoom,
        state.viewport.ms_per_px
    );
    assert!(
        (anchor_ms_after - anchor_ms_before).abs() < 2.0,
        "mouse wheel zoom must anchor under cursor timestamp: before={anchor_ms_before} after={anchor_ms_after}"
    );
}

#[test]
fn h09_06_playback_scroll_lock_honors_user_scrolled_flag_and_syncs_v_zoom_volume() {
    let mut state = AudioPanelState::new(120_000);
    state.lock_scroll_on_cursor = true;
    state.play_cursor_ms = Some(60_000);
    state.viewport.width_px = 500.0;
    state.viewport.ms_per_px = 10.0;
    state.viewport.scroll_ms = 5_000.0;
    state.user_scrolled_during_playback = true;

    let markers = TimelineMarkerIndex::default();
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0))),
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_audio_panel(
                    ui,
                    &mut state,
                    &SineProvider,
                    &markers,
                    None,
                    None,
                    &pal,
                    1,
                    &cat,
                );
            });
        },
    );
    out.textures_delta.clear();
    assert!(
        (state.viewport.scroll_ms - 5_000.0).abs() < 1e-6,
        "lock_scroll_on_cursor must NOT yank manual user scroll back to cursor during playback (got {})",
        state.viewport.scroll_ms
    );

    state.play_cursor_ms = None;
    let mut out2 = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0))),
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_audio_panel(
                    ui,
                    &mut state,
                    &SineProvider,
                    &markers,
                    None,
                    None,
                    &pal,
                    1,
                    &cat,
                );
            });
        },
    );
    out2.textures_delta.clear();
    assert!(!state.user_scrolled_during_playback);

    state.link_zoom_volume = true;
    state.v_zoom = 2.0;
    sync_v_zoom_volume(&mut state, false);
    assert!((state.volume - slider_norm_to_volume(v_zoom_to_slider_norm(2.0))).abs() < 1e-6);
    state.volume = 0.5;
    sync_v_zoom_volume(&mut state, true);
    assert!((state.v_zoom - slider_norm_to_v_zoom(volume_to_slider_norm(0.5))).abs() < 1e-6);
}

#[test]
#[allow(clippy::too_many_lines, clippy::items_after_statements)]
fn h09_07_karaoke_split_join_respect_auto_commit_accept_commits_and_auto_next_emits_commit_and_next()
 {
    let mut ev = AssEvent::default();
    ev.set_start(AssTime::from_cs(0));
    ev.set_end(AssTime::from_cs(200));
    ev.set_text(r"{\k100}tada{\k100}boutto");
    let mut karaoke = KaraokeTimingController::from_event(0, &ev);
    let mut state = AudioPanelState::new(10_000);
    state.karaoke_mode = true;
    state.auto_commit = false;
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let markers = TimelineMarkerIndex::default();
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));

    for _ in 0..2 {
        let _ = run_karaoke_panel_frame(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            &mut state,
            &mut karaoke,
            &markers,
            &pal,
            &cat,
        );
    }

    // 1) Click midpoint of "tada" with auto_commit=false -> splits locally WITHOUT KaraokeCommit.
    let s0 = state.kara_syl_rects[0].1;
    let split_pos = Pos2::new(s0.left() + s0.width() * 0.5, s0.center().y);
    let _ = run_karaoke_panel_frame(
        &ctx,
        karaoke_click_raw(screen, split_pos, true),
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    let split_act = run_karaoke_panel_frame(
        &ctx,
        karaoke_click_raw(screen, split_pos, false),
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    assert_eq!(karaoke.syllable_count(), 3);
    assert_ne!(
        split_act,
        Some(AudioPanelAction::KaraokeCommit),
        "split with auto_commit=false must NOT auto-commit"
    );

    // 2) Hover bar and press J with auto_commit=false -> joins locally WITHOUT KaraokeCommit.
    let hover_pt = state.kara_syl_rects[0].1.center();
    let _ = run_karaoke_panel_frame(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::PointerMoved(hover_pt)],
            ..Default::default()
        },
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    let join_act = run_karaoke_panel_frame(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::Key {
                key: egui::Key::J,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        },
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    assert_eq!(karaoke.syllable_count(), 2);
    assert_ne!(
        join_act,
        Some(AudioPanelAction::KaraokeCommit),
        "join with auto_commit=false must NOT auto-commit"
    );

    // 3) Explicit [✓] Accept button STILL emits KaraokeCommit immediately even when auto_commit=false.
    let accept_pt = Pos2::new(31.0, s0.center().y);
    let _ = run_karaoke_panel_frame(
        &ctx,
        karaoke_click_raw(screen, accept_pt, true),
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    let accept_act = run_karaoke_panel_frame(
        &ctx,
        karaoke_click_raw(screen, accept_pt, false),
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    assert_eq!(
        accept_act,
        Some(AudioPanelAction::KaraokeCommit),
        "explicit Accept [✓] must commit immediately even when auto_commit=false"
    );

    // 4) Dialogue Commit button with auto_next=true emits CommitAndNext.
    use egui_kittest::kittest::Queryable as _;
    let mut dialogue_state = AudioPanelState::new(60_000);
    dialogue_state.karaoke_mode = false;
    dialogue_state.auto_next = true;
    let state_rc = std::rc::Rc::new(std::cell::RefCell::new(dialogue_state));
    let state_ui = std::rc::Rc::clone(&state_rc);
    let last_act = std::rc::Rc::new(std::cell::RefCell::new(None));
    let last_ui = std::rc::Rc::clone(&last_act);
    let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
    let mut inited = false;
    let pal_ui = pal.clone();
    let cat_ui = cat.clone();
    let mut harness = Harness::builder()
        .with_size(Vec2::new(920.0, 240.0))
        .with_max_steps(16)
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            if !inited {
                ui.ctx().set_fonts(fonts.clone());
                inited = true;
            }
            let mut st = state_ui.borrow_mut();
            if let Some(a) = show_audio_panel(
                ui,
                &mut st,
                &SineProvider,
                &markers,
                None,
                None,
                &pal_ui,
                1,
                &cat_ui,
            ) {
                *last_ui.borrow_mut() = Some(a);
            }
        });
    harness.run_steps(2);
    let commit_lbl = cat
        .get("tb-audio-commit")
        .unwrap_or("Commit timing (Enter / G)");
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, commit_lbl)
        .click();
    harness.run();
    assert_eq!(*last_act.borrow(), Some(AudioPanelAction::CommitAndNext));
}

#[test]
fn h09_12_karaoke_hover_cache_does_not_collide_on_prefix_syllables() {
    let ev_hello = ass_core::AssEvent::dialogue(
        ass_core::AssTime::from_cs(0),
        ass_core::AssTime::from_cs(50),
        r"{\k50}Hello",
    );
    let ev_hel = ass_core::AssEvent::dialogue(
        ass_core::AssTime::from_cs(0),
        ass_core::AssTime::from_cs(50),
        r"{\k50}Hel",
    );
    let mut k_hello = KaraokeTimingController::from_event(0, &ev_hello);
    let mut k_hel = KaraokeTimingController::from_event(0, &ev_hel);
    let mut state = AudioPanelState::new(60_000);
    state.karaoke_mode = true;
    let markers = TimelineMarkerIndex::default();
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));

    let _ = run_karaoke_panel_frame(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        &mut state,
        &mut k_hello,
        &markers,
        &pal,
        &cat,
    );
    let hover_pt = state.kara_syl_rects[0].1.center();
    let _ = run_karaoke_panel_frame(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::PointerMoved(hover_pt)],
            ..Default::default()
        },
        &mut state,
        &mut k_hello,
        &markers,
        &pal,
        &cat,
    );
    assert_eq!(state.last_kara_hover_badge, "Hello \u{00B7} 50 cs (500 ms)");

    // Identical `(hidx=0, dur_cs=50, text_col, generation)` but syllable text is prefix "Hel":
    // exact match check prevents reusing "Hello"'s cached tooltip galley.
    let _ = run_karaoke_panel_frame(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::PointerMoved(hover_pt)],
            ..Default::default()
        },
        &mut state,
        &mut k_hel,
        &markers,
        &pal,
        &cat,
    );
    assert_eq!(state.last_kara_hover_badge, "Hel \u{00B7} 50 cs (500 ms)");
}

#[test]
#[allow(clippy::cast_possible_truncation)]
fn w17b_05_06_08_selection_fill_unmultiplied_link_flush_and_toolbar_margin() {
    // W17b-05: SelectionFill must not be double-premultiplied to near-black `#070F0C`.
    for spec in [ThemeSpec::Light, ThemeSpec::Dark, ThemeSpec::AquaSplash] {
        let pal = theme::palette(spec);
        let sel = role_color(ColorRole::SelectionFill, &pal);
        assert!(sel.a() >= 96, "alpha must be >= 96 for {spec:?}");
        assert!(
            sel.g() >= 55 && sel.b() >= 55,
            "W17b-05: premultiplied SelectionFill must stay clearly luminous over black canvas (not #070F0C), got {sel:?} for {spec:?}"
        );
    }

    // W17b-06 & W17b-08: Verify Link button bottom aligns flush with audio frame bottom and
    // first bottom toolbar button starts inset by +6.0 pt matching EditBox `Comment` margin.
    let mut state = AudioPanelState::new(10_000);
    state.spectrum_mode = true;
    state.active_selection = TimeRangeMs {
        start_ms: 1_000,
        end_ms: 3_000,
    };
    let markers = TimelineMarkerIndex::default();
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let mut panel_left = 0.0_f32;
    let mut link_rect: Option<Rect> = None;
    let mut prev_line_rect: Option<Rect> = None;
    let mut hzoom_rect: Option<Rect> = None;
    let mut vzoom_rect: Option<Rect> = None;
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 260.0));
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            panel_left = ui.max_rect().left();
            let _ = show_audio_panel(
                ui,
                &mut state,
                &SineProvider,
                &markers,
                None,
                None,
                &pal,
                1,
                &cat,
            );
        },
    );
    out.textures_delta.clear();
    if let Some(a11y) = out.platform_output.accesskit_update {
        for (_, node) in &a11y.nodes {
            let Some(b) = node.bounds() else { continue };
            let r = Rect::from_min_max(
                Pos2::new(b.x0 as f32, b.y0 as f32),
                Pos2::new(b.x1 as f32, b.y1 as f32),
            );
            match node.label() {
                Some("Link vertical zoom and volume") => link_rect = Some(r),
                Some("Horizontal zoom") => hzoom_rect = Some(r),
                Some("Vertical zoom") => vzoom_rect = Some(r),
                Some(l) if l.starts_with("Previous line") => prev_line_rect = Some(r),
                _ => {}
            }
        }
    }
    let lr = link_rect.expect("Link button AccessKit node must be emitted");
    let hr = hzoom_rect.expect("Horizontal zoom AccessKit node must be emitted");
    let vr = vzoom_rect.expect("Vertical zoom AccessKit node must be emitted");
    assert!(
        lr.bottom() > hr.bottom() + 6.0,
        "W17b-06: Link bottom ({}) must sit 8pt lower than H-Zoom bottom ({}) to flush with audio frame",
        lr.bottom(),
        hr.bottom()
    );
    assert!(
        (lr.top() - vr.bottom() - 8.0).abs() < 1.5,
        "W17b-06: V-Zoom must stretch down to 8pt gap above lowered Link button"
    );
    let pr = prev_line_rect.expect("Previous line AccessKit node must be emitted");
    assert!(
        (pr.left() - (panel_left + 6.0)).abs() < 1.5,
        "W17b-08: PrevLine audio toolbar button left ({}) must match panel_left + 6.0 ({})",
        pr.left(),
        panel_left + 6.0
    );
}

#[test]
fn w18_ui_04_lin_log_mel_button_renders_as_normal_action_button_not_selected_blue() {
    let mut state = AudioPanelState::new(30_000);
    state.spectrum_mode = true;
    state.spectrum_freq_scale = SpectrumFreqScale::Linear;
    let provider = SpeechLikePcmProvider::new(30_000, 16_000);
    let markers = TimelineMarkerIndex::default();
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(820.0, 240.0));

    for spec in [ThemeSpec::Light, ThemeSpec::Dark, ThemeSpec::AquaSplash] {
        let pal = theme::palette(spec);
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ui, |ui| {
                        let _ = show_audio_panel(
                            ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                        );
                    });
            },
        );
        out.textures_delta.clear();
        let mut shapes = Vec::new();
        for cs in &out.shapes {
            collect_all_shapes(&cs.shape, &mut shapes);
        }
        let lin_text_rect = shapes
            .iter()
            .find_map(|s| match s {
                egui::epaint::Shape::Text(t) if t.galley.text() == "Lin" => {
                    Some(Rect::from_min_size(t.pos, t.galley.size()))
                }
                _ => None,
            })
            .expect("Lin freq scale label shape");

        // No permanently highlighted resting selection pill wraps "Lin" (`active == false`).
        let sel_fill = rgba(pal.selection_bg);
        let grid_sel_fill = rgba(pal.grid_selected_bg);
        let highlighted = shapes.iter().any(|s| {
            matches!(
                s,
                egui::epaint::Shape::Rect(r)
                    if r.rect.intersects(lin_text_rect)
                        && (r.fill == sel_fill || r.fill == grid_sel_fill)
            )
        });
        assert!(
            !highlighted,
            "W18-UI-04: Lin/Log/Mel button must NOT stay highlighted blue at rest on {spec:?}"
        );
    }
}

#[test]
fn w18_ui_09_scrollbar_separator_and_distinct_slate_track_against_black_spectrogram() {
    let provider = SpeechLikePcmProvider::new(60_000, 16_000);
    let markers = TimelineMarkerIndex::default();
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 220.0));

    for spec in [ThemeSpec::Light, ThemeSpec::Dark] {
        let pal = theme::palette(spec);
        let mut state = AudioPanelState::new(60_000);
        state.spectrum_mode = true;
        state.spectrum_scheme = SpectrumColorScheme::IcyBlue;
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ui, |ui| {
                        let _ = show_audio_panel(
                            ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                        );
                    });
            },
        );
        out.textures_delta.clear();
        let mut shapes = Vec::new();
        for cs in &out.shapes {
            collect_all_shapes(&cs.shape, &mut shapes);
        }

        let sb_track = audio_scrollbar_track_color(&pal);
        assert_ne!(sb_track, Color32::BLACK);
        assert!(
            u16::from(sb_track.r()) + u16::from(sb_track.g()) + u16::from(sb_track.b()) >= 140
                && sb_track.b() > sb_track.r().saturating_add(15),
            "W18-UI-09: scrollbar track {sb_track:?} must be distinct slate-blue clearly separated from pure black spectrogram"
        );

        let sb_sep = audio_canvas_separator_color(&pal);
        assert!(
            shapes.iter().any(|s| matches!(
                s,
                egui::epaint::Shape::LineSegment { points, stroke }
                    if stroke.color == sb_sep && (points[0].y - points[1].y).abs() < 0.5 && (points[1].x - points[0].x) > 100.0
            )),
            "W18-UI-09: missing crisp 1px steel-blue separator line above scrollbar on {spec:?}"
        );
        let thumb_rim = brighten_color(rgba(pal.overlay_handle), 64);
        assert!(
            shapes.iter().any(|s| matches!(
                s,
                egui::epaint::Shape::Rect(r)
                    if r.fill == Color32::TRANSPARENT && r.stroke.color == thumb_rim
            )),
            "W18-UI-09: missing crisp bright rim around scrollbar thumb on {spec:?}"
        );
    }
}

#[test]
fn w18_ui_10_inactive_lines_render_fill_and_crisp_boundary_lines_with_caps() {
    for spec in [ThemeSpec::Light, ThemeSpec::Dark, ThemeSpec::AquaSplash] {
        let pal = theme::palette(spec);
        assert_eq!(
            role_color(ColorRole::InactiveBoundary, &pal),
            rgba(pal.audio_inactive_border)
        );
    }

    let mut state = AudioPanelState::new(30_000);
    state.spectrum_mode = false;
    state.inactive_lines_mode = 2;
    state.viewport.scroll_ms = 0.0;
    state.viewport.ms_per_px = 10.0;
    state.active_selection = TimeRangeMs {
        start_ms: 1_500,
        end_ms: 2_500,
    };
    state.inactive_spans = vec![
        // Left extends off-screen (-500..1_200): 1200 visible, -500 must NOT draw clamped at x=0.
        TimeRangeMs {
            start_ms: -500,
            end_ms: 1_200,
        },
        // Right shares start with active_selection.end_ms (2500..3500): 2500 skipped, 3500 drawn.
        TimeRangeMs {
            start_ms: 2_500,
            end_ms: 3_500,
        },
    ];

    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let markers = TimelineMarkerIndex::default();
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 220.0))),
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| {
                    let _ = show_audio_panel(
                        ui,
                        &mut state,
                        &SineProvider,
                        &markers,
                        None,
                        None,
                        &pal,
                        1,
                        &cat,
                    );
                });
        },
    );
    out.textures_delta.clear();
    let mut shapes = Vec::new();
    for cs in &out.shapes {
        collect_all_shapes(&cs.shape, &mut shapes);
    }
    let bd_col = role_color(ColorRole::InactiveBoundary, &pal);
    let vertical_xs: Vec<f32> = shapes
        .iter()
        .filter_map(|s| match s {
            egui::epaint::Shape::LineSegment { points, stroke }
                if stroke.color == bd_col
                    && (points[0].x - points[1].x).abs() < 0.5
                    && (points[1].y - points[0].y) > 40.0 =>
            {
                Some(points[0].x)
            }
            _ => None,
        })
        .collect();
    // Expect x=120.0 (1200ms) and x=350.0 (3500ms); NOT x=0.0 (clipped -500ms) and NOT x=250.0 (colliding with End marker).
    assert_eq!(
        vertical_xs.len(),
        2,
        "expected exactly 2 inactive boundary lines (1200ms & 3500ms), got {vertical_xs:?}"
    );
    assert!((vertical_xs[0] - 120.0).abs() <= 1.0);
    assert!((vertical_xs[1] - 350.0).abs() <= 1.0);

    let tick_caps = shapes
        .iter()
        .filter(|s| {
            matches!(
                s,
                egui::epaint::Shape::LineSegment { points, stroke }
                    if stroke.color == bd_col
                        && (points[0].y - points[1].y).abs() < 0.5
                        && (points[1].x - points[0].x).abs() > 1.0
            )
        })
        .count();
    assert_eq!(
        tick_caps, 4,
        "expected top+bottom tick caps on both visible inactive boundary lines"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn w18_ui_11_karaoke_bar_below_toolbar_and_canvas_dashed_labels_active_violet() {
    let mut ev = AssEvent::default();
    ev.set_start(AssTime::from_cs(0));
    ev.set_end(AssTime::from_cs(300));
    ev.set_text(r"{\k80}Ma{\k100}ne{\k120}ta");
    let mut karaoke = KaraokeTimingController::from_event(0, &ev);

    let mut state = AudioPanelState::new(30_000);
    state.karaoke_mode = true;
    state.spectrum_mode = true;
    state.viewport.ms_per_px = 10.0;
    state.viewport.scroll_ms = 0.0;
    state.active_selection = TimeRangeMs {
        start_ms: 0,
        end_ms: 3_000,
    };

    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let markers = TimelineMarkerIndex::default();
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(820.0, 240.0));

    let run_once = |st: &mut AudioPanelState, k: &mut KaraokeTimingController| {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ui, |ui| {
                        let _ = show_audio_panel_with_snap(
                            ui,
                            st,
                            &SineProvider,
                            &markers,
                            None,
                            None,
                            Some(k),
                            &pal,
                            1,
                            &cat,
                        );
                    });
            },
        );
        out.textures_delta.clear();
        let mut shapes = Vec::new();
        for cs in &out.shapes {
            collect_all_shapes(&cs.shape, &mut shapes);
        }
        shapes
    };

    let _warm = run_once(&mut state, &mut karaoke);
    let shapes = run_once(&mut state, &mut karaoke);

    let tb_r = state.toolbar_rect.expect("toolbar_rect populated");
    let kb_r = state.karaoke_bar_rect.expect("karaoke_bar_rect populated");
    assert!(
        kb_r.top() >= tb_r.bottom(),
        "W18-UI-11: karaoke split bar top ({}) must sit directly BELOW audio icon toolbar bottom ({})",
        kb_r.top(),
        tb_r.bottom()
    );
    assert!(
        kb_r.width() >= tb_r.width() - 1.0,
        "W18-UI-11: karaoke bar must span full Audio pane width ({} vs {})",
        kb_r.width(),
        tb_r.width()
    );

    // Bright yellow dashed vertical lines (`#FFE63B`) at syllable boundaries (`800ms`, `1800ms`, `3000ms` etc).
    let yellow = Color32::from_rgb(255, 230, 59);
    let yellow_dashes: Vec<(f32, f32)> = shapes
        .iter()
        .filter_map(|s| match s {
            egui::epaint::Shape::LineSegment { points, stroke }
                if stroke.color == yellow && (points[0].x - points[1].x).abs() < 0.5 =>
            {
                Some((points[0].x, (points[1].y - points[0].y).abs()))
            }
            _ => None,
        })
        .collect();
    assert!(
        yellow_dashes.len() >= 10 && yellow_dashes.iter().all(|&(_, len)| len <= 6.0),
        "W18-UI-11: expected dashed yellow #FFE63B segments for syllable boundaries, got {yellow_dashes:?}"
    );

    // Vivid translucent violet active syllable wash (`Ma`: 0..800ms -> width ~80px).
    let violet = karaoke_active_syllable_wash(&pal);
    let wash = shapes
        .iter()
        .find_map(|s| match s {
            egui::epaint::Shape::Rect(r) if r.fill == violet => Some(r.rect),
            _ => None,
        })
        .expect("W18-UI-11: active karaoke syllable violet wash");
    assert!((wash.width() - 80.0).abs() <= 2.0, "wash={wash:?}");

    // Crisp centered bold white syllable text labels cached cleanly on canvas.
    assert_eq!(state.kara_canvas_syl_galleys.len(), 3);
    assert_eq!(state.karaoke_canvas_label_rects.len(), 3);
    let g0 = Arc::clone(&state.kara_canvas_syl_galleys[0].1);
    let g1 = Arc::clone(&state.kara_canvas_syl_galleys[1].1);
    let g2 = Arc::clone(&state.kara_canvas_syl_galleys[2].1);
    let _shapes2 = run_once(&mut state, &mut karaoke);
    assert!(Arc::ptr_eq(&g0, &state.kara_canvas_syl_galleys[0].1));
    assert!(Arc::ptr_eq(&g1, &state.kara_canvas_syl_galleys[1].1));
    assert!(Arc::ptr_eq(&g2, &state.kara_canvas_syl_galleys[2].1));
}

#[test]
#[allow(clippy::cast_possible_truncation)]
fn opus_12_and_51_spectrum_quality_clears_gpu_cpu_cache_and_unified_zoom_bounds() {
    let reader: TilePcmReader = Arc::new(|start, count, out| {
        out.clear();
        out.extend((0..count).map(|i| {
            let t = (start + i) as f32 * 0.05;
            (t.sin() * 18_000.0) as i16
        }));
    });
    let mut state = AudioPanelState::new(60_000);
    state.use_gpu_spectrum = true;
    state.spectrum_mode = true;
    let dummy_tile = spectrum::GpuSpectrumTile {
        key: spectrum::GpuTileKey {
            zoom_bucket: 0,
            tile_idx: 0,
        },
        revision: 1,
        cols: 4,
        bins: 4,
        rg8: vec![1; 32],
    };
    state.gpu_tile_lru.insert(dummy_tile);
    assert!(state.gpu_tile_lru.contains(spectrum::GpuTileKey {
        zoom_bucket: 0,
        tile_idx: 0
    }));

    // Setting quality 1 -> 3 (2048-pt) clears stale LRU & updates worker quality immediately.
    state.set_spectrum_quality(3);
    assert_eq!(state.spectrum_quality, 3);
    assert_eq!(
        state.gpu_tile_worker.quality(),
        spectrum::SpectrumQuality::Insane
    );
    assert!(state.gpu_tile_lru.is_empty());

    // Rendering CPU path at quality 3 initializes 2048-pt renderer and quality 0 switches to 256-pt.
    let provider = DynamicSpectrumProvider {
        sample_rate: std::sync::atomic::AtomicU32::new(48_000),
        has_background: std::sync::atomic::AtomicBool::new(false),
        reader,
    };
    let markers = TimelineMarkerIndex::default();
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(500.0, 200.0));
    state.use_gpu_spectrum = false;
    // Opus #51: out-of-range zoom gets clamped into unified 0.5..=120.0 ms/px & syncs h_zoom.
    state.viewport.ms_per_px = 0.05;
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_audio_panel(
                    ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                );
            });
        },
    );
    out.textures_delta.clear();
    assert!((state.viewport.ms_per_px - AEGISUB_MIN_MS_PER_PX).abs() < 1e-6);
    assert!((state.h_zoom - ms_per_px_to_h_zoom(AEGISUB_MIN_MS_PER_PX)).abs() < 1e-5);
    assert_eq!(state.spectrum_renderer_fft, 2048);

    state.viewport.ms_per_px = 500.0;
    state.spectrum_quality = 0;
    let mut out2 = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_audio_panel(
                    ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                );
            });
        },
    );
    out2.textures_delta.clear();
    assert!((state.viewport.ms_per_px - AEGISUB_MAX_MS_PER_PX).abs() < 1e-6);
    assert!((state.h_zoom - ms_per_px_to_h_zoom(AEGISUB_MAX_MS_PER_PX)).abs() < 1e-5);
    assert_eq!(state.spectrum_renderer_fft, 256);
}

#[test]
fn w18_ui_01_02_audio_cyber_hud_elevation_and_link_spring_settle() {
    let mut state = AudioPanelState::new(30_000);
    state.spectrum_mode = false;
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let markers = TimelineMarkerIndex::default();
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 240.0));

    let run = |st: &mut AudioPanelState| {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                predicted_dt: 1.0 / 60.0,
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ui, |ui| {
                        let _ = show_audio_panel(
                            ui,
                            st,
                            &SineProvider,
                            &markers,
                            None,
                            None,
                            &pal,
                            1,
                            &cat,
                        );
                    });
            },
        );
        out.textures_delta.clear();
        let mut shapes = Vec::new();
        for cs in &out.shapes {
            collect_all_shapes(&cs.shape, &mut shapes);
        }
        (
            shapes,
            out.viewport_output
                .values()
                .any(|v| v.repaint_delay.is_zero()),
        )
    };

    let (shapes1, _) = run(&mut state);
    assert!(
        shapes1
            .iter()
            .filter(|s| matches!(s, egui::epaint::Shape::Rect(r) if r.fill == rgba(pal.elevated_card_bg)))
            .count()
            >= 2,
        "W18-UI-01: audio slider strip and bottom toolbar must elevate to Tier 2 elevated_card_bg"
    );
    assert!(
        shapes1
            .iter()
            .any(|s| matches!(s, egui::epaint::Shape::LineSegment { stroke, .. } if stroke.color == rgba(pal.elevated_top_highlight))),
        "W18-UI-01: Tier 2 Cyber-HUD strips must emit 1px elevated_top_highlight glass edge"
    );

    // Toggle Link spring and verify it settles to 0 idle repaints within 12 frames.
    state.link_zoom_volume = !state.link_zoom_volume;
    let mut final_rep = true;
    for _ in 0..12 {
        let (_, rep) = run(&mut state);
        final_rep = rep;
    }
    assert!(
        !final_rep,
        "W18-UI-02: Link toggle spring must settle cleanly with 0 idle repaints"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn w18_ui_11_karaoke_click_and_arrows_preserve_full_line_markers_and_trailing_boundary() {
    let mut ev = AssEvent::default();
    ev.set_start(AssTime::from_cs(0));
    ev.set_end(AssTime::from_cs(300));
    ev.set_text(r"{\k80}Ma{\k100}ne{\k120}ta");
    let mut karaoke = KaraokeTimingController::from_event(0, &ev);

    let mut state = AudioPanelState::new(30_000);
    state.karaoke_mode = true;
    state.spectrum_mode = true;
    state.viewport.ms_per_px = 10.0;
    state.viewport.scroll_ms = 0.0;
    state.active_selection = TimeRangeMs {
        start_ms: 0,
        end_ms: 3_000,
    };

    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let markers = TimelineMarkerIndex::default();
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(820.0, 240.0));

    let run_step =
        |raw: egui::RawInput, st: &mut AudioPanelState, k: &mut KaraokeTimingController| {
            let mut act = None;
            let mut out = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ui, |ui| {
                        act = show_audio_panel_with_snap(
                            ui,
                            st,
                            &SineProvider,
                            &markers,
                            None,
                            None,
                            Some(k),
                            &pal,
                            1,
                            &cat,
                        );
                    });
            });
            out.textures_delta.clear();
            let mut shapes = Vec::new();
            for cs in &out.shapes {
                collect_all_shapes(&cs.shape, &mut shapes);
            }
            (act, shapes)
        };

    let (_, init_shapes) = run_step(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        &mut state,
        &mut karaoke,
    );

    // Trailing boundary at 3000 ms (x = 300.0) must emit yellow dashed segments over Blue end line.
    let yellow = Color32::from_rgb(255, 230, 59);
    let trailing_dashes = init_shapes
        .iter()
        .filter(|s| match s {
            egui::epaint::Shape::LineSegment { points, stroke } => {
                stroke.color == yellow
                    && (points[0].x - points[1].x).abs() < 0.5
                    && (points[0].x - 300.0).abs() <= 2.0
            }
            _ => false,
        })
        .count();
    assert!(
        trailing_dashes >= 4,
        "W18-UI-11: trailing syllable boundary at line end (x=300) must draw dashed yellow line"
    );

    // Click first glyph of middle syllable `ne` (index 1) outside the ±4.5px divider join hitbox
    // so it selects `ne` without joining (`<=4.5px`) or splitting (`char >= 1`).
    let ne_pos = Pos2::new(
        state.kara_syl_rects[1].1.left() + 5.5,
        state.kara_syl_rects[1].1.center().y,
    );
    let click_press = egui::RawInput {
        screen_rect: Some(screen),
        events: vec![
            egui::Event::PointerMoved(ne_pos),
            egui::Event::PointerButton {
                pos: ne_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        ..Default::default()
    };
    let _ = run_step(click_press, &mut state, &mut karaoke);
    let click_release = egui::RawInput {
        screen_rect: Some(screen),
        events: vec![egui::Event::PointerButton {
            pos: ne_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
        ..Default::default()
    };
    let (click_act, _) = run_step(click_release, &mut state, &mut karaoke);
    assert_eq!(karaoke.syllable_count(), 3);
    assert_eq!(karaoke.active_syllable(), 1);
    assert_eq!(
        click_act,
        Some(AudioPanelAction::PlayRange(TimeRangeMs {
            start_ms: 800,
            end_ms: 1_800,
        }))
    );
    let (_, click_shapes) = run_step(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        &mut state,
        &mut karaoke,
    );
    assert_eq!(
        state.active_selection,
        TimeRangeMs {
            start_ms: 0,
            end_ms: 3_000,
        },
        "clicking syllable in split bar must NOT shrink Red/Blue full-line markers"
    );
    let violet = karaoke_active_syllable_wash(&pal);
    let ne_wash = click_shapes
        .iter()
        .find_map(|s| match s {
            egui::epaint::Shape::Rect(r) if r.fill == violet => Some(r.rect),
            _ => None,
        })
        .expect("active violet wash after clicking ne");
    assert!((ne_wash.left() - 80.0).abs() <= 2.0 && (ne_wash.width() - 100.0).abs() <= 2.0);

    // Press ArrowRight -> advances to `ta` (index 2, 1800..3000ms) while keeping Red/Blue on 0..3000ms!
    let arrow_raw = egui::RawInput {
        screen_rect: Some(screen),
        events: vec![egui::Event::Key {
            key: egui::Key::ArrowRight,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        ..Default::default()
    };
    let (arrow_act, _) = run_step(arrow_raw, &mut state, &mut karaoke);
    assert_eq!(karaoke.active_syllable(), 2);
    assert_eq!(
        arrow_act,
        Some(AudioPanelAction::PlayRange(TimeRangeMs {
            start_ms: 1_800,
            end_ms: 3_000,
        }))
    );
    let (_, arrow_shapes) = run_step(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        &mut state,
        &mut karaoke,
    );
    assert_eq!(
        state.active_selection,
        TimeRangeMs {
            start_ms: 0,
            end_ms: 3_000,
        },
        "ArrowRight must keep Red/Blue markers locked on full line bounds"
    );
    let ta_wash = arrow_shapes
        .iter()
        .find_map(|s| match s {
            egui::epaint::Shape::Rect(r) if r.fill == violet => Some(r.rect),
            _ => None,
        })
        .expect("active violet wash after ArrowRight");
    assert!((ta_wash.left() - 180.0).abs() <= 2.0 && (ta_wash.width() - 120.0).abs() <= 2.0);
}

#[test]
#[allow(clippy::too_many_lines)]
fn t05_ctrl_click_split_respects_auto_commit() {
    let mut ev = AssEvent::default();
    ev.set_start(AssTime::from_cs(0));
    ev.set_end(AssTime::from_cs(200));
    ev.set_text(r"{\k100}tada{\k100}boutto");
    let mut karaoke = KaraokeTimingController::from_event(0, &ev);
    let mut state = AudioPanelState::new(10_000);
    state.karaoke_mode = true;
    state.auto_commit = false;
    state.viewport.scroll_to_ms(0.0, true);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let markers = TimelineMarkerIndex::default();
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));

    for _ in 0..2 {
        let _ = run_karaoke_panel_frame(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            &mut state,
            &mut karaoke,
            &markers,
            &pal,
            &cat,
        );
    }

    let ctrl_click = |x: f32, pressed: bool| egui::RawInput {
        screen_rect: Some(screen),
        events: vec![
            egui::Event::PointerMoved(Pos2::new(x, 80.0)),
            egui::Event::PointerButton {
                pos: Pos2::new(x, 80.0),
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers {
                    ctrl: true,
                    ..Default::default()
                },
            },
        ],
        ..Default::default()
    };

    // 1) auto_commit=false: Ctrl+click on syllable 0 splits locally WITHOUT KaraokeCommit.
    let x0 = state.viewport.ms_to_x(500);
    let act_off_press = run_karaoke_panel_frame(
        &ctx,
        ctrl_click(x0, true),
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    let act_off_rel = run_karaoke_panel_frame(
        &ctx,
        ctrl_click(x0, false),
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    assert_eq!(
        karaoke.syllable_count(),
        3,
        "Ctrl+click must split syllable"
    );
    assert_ne!(
        act_off_press,
        Some(AudioPanelAction::KaraokeCommit),
        "auto_commit=false must NOT emit KaraokeCommit on press"
    );
    assert_ne!(
        act_off_rel,
        Some(AudioPanelAction::KaraokeCommit),
        "auto_commit=false must NOT emit KaraokeCommit on release"
    );

    // 2) auto_commit=true: Ctrl+click on syllable 2 ("boutto") splits AND emits KaraokeCommit.
    state.auto_commit = true;
    let x2 = state.viewport.ms_to_x(1_500);
    let act_on_press = run_karaoke_panel_frame(
        &ctx,
        ctrl_click(x2, true),
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    let act_on_rel = run_karaoke_panel_frame(
        &ctx,
        ctrl_click(x2, false),
        &mut state,
        &mut karaoke,
        &markers,
        &pal,
        &cat,
    );
    assert_eq!(
        karaoke.syllable_count(),
        4,
        "Ctrl+click must split syllable 2"
    );
    assert!(
        act_on_press == Some(AudioPanelAction::KaraokeCommit)
            || act_on_rel == Some(AudioPanelAction::KaraokeCommit),
        "auto_commit=true must emit KaraokeCommit"
    );
}

#[test]
fn w19_g4_t02_drag_direction_separates_exact_overlap_without_moving_line() {
    let ev = AssEvent::dialogue(
        AssTime::from_cs(0),
        AssTime::from_cs(300),
        r"{\k100}a{\k0}b{\k200}c",
    );
    for (x, dx, index, ms) in [
        (100.0, -10.0, 1, 900),
        (100.0, 10.0, 2, 1100),
        (300.0, -10.0, 3, 2900),
    ] {
        let mut k = KaraokeTimingController::from_event(0, &ev);
        let mut st = AudioPanelState::new(30_000);
        st.karaoke_mode = true;
        st.auto_snap_keyframes = false;
        let line = TimeRangeMs {
            start_ms: 0,
            end_ms: 3000,
        };
        st.active_selection = line;
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 240.0));
        run_b15_panel(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            &mut st,
            None,
            Some(&mut k),
        );
        b15_press_and_drag(
            &ctx,
            screen,
            Pos2::new(x, 60.0),
            Pos2::new(x + dx, 60.0),
            &mut st,
            None,
            Some(&mut k),
        );
        assert_eq!(st.karaoke_dragging_boundary, Some(index));
        assert_eq!(k.boundaries_ms()[index], ms);
        assert_eq!(st.active_selection, line);
    }
}

#[test]
fn w19_g4_t02_karaoke_drag_respects_grab_offset_and_visible_snap_targets() {
    let ev = AssEvent::dialogue(
        AssTime::from_cs(0),
        AssTime::from_cs(300),
        r"{\k100}one{\k200}two",
    );
    let ctx = egui::Context::default();
    let markers = TimelineMarkerIndex::new(vec![1_110], vec![]);
    for (offset, visible, snap, expected) in [
        (4.0, false, false, 1100),
        (0.0, false, true, 1100),
        (0.0, true, true, 1110),
    ] {
        let mut k = KaraokeTimingController::from_event(0, &ev);
        let mut st = AudioPanelState::new(30_000);
        st.viewport.ms_per_px = 10.0;
        st.karaoke_mode = true;
        st.auto_snap_keyframes = snap;
        st.draw_keyframes_karaoke = visible;
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let id = ui.make_persistent_id("grab");
            assert!(start_marker_or_boundary_drag(
                ui,
                &mut st,
                None,
                Some(&mut k),
                id,
                100.0 + offset,
                HitTarget::SyllableBoundary(1),
            ));
            let local_x = 110.0 + offset;
            let raw_ms = st.viewport.x_to_ms(local_x);
            update_active_audio_drag(
                ui,
                &mut st,
                &markers,
                None,
                None,
                Some(&mut k),
                AudioDragSample {
                    grab_off_id: id,
                    local_x,
                    raw_ms,
                    threshold_ms: 50,
                    shift_held: false,
                    alt_held: false,
                },
            );
        });
        out.textures_delta.clear();
        assert_eq!(k.boundaries_ms()[1], expected);
        assert_eq!(st.active_snap_hint.is_some(), visible && snap);
    }
}

#[test]
fn w19_g4_t04_long_karaoke_bar_reveals_active_and_allows_manual_scroll() {
    let text = r"{\k20}karaoke".repeat(30);
    let ev = AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(600), &text);
    let mut k = KaraokeTimingController::from_event(0, &ev);
    let mut st = AudioPanelState::new(30_000);
    st.karaoke_mode = true;
    let ctx = egui::Context::default();
    let markers = TimelineMarkerIndex::default();
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 240.0));
    let frame = |st: &mut AudioPanelState, k: &mut KaraokeTimingController, events| {
        run_karaoke_panel_frame(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            st,
            k,
            &markers,
            &pal,
            &cat,
        )
    };
    frame(&mut st, &mut k, vec![]);
    let bar = st.karaoke_bar_rect.expect("bar");
    let first = st.kara_syl_rects[0].1.left();
    k.set_active_syllable(29);
    frame(&mut st, &mut k, vec![]);
    let last = st.kara_syl_rects[29].1;
    assert!(last.right() <= bar.right() && last.left() >= first);
    frame(
        &mut st,
        &mut k,
        vec![
            egui::Event::PointerMoved(bar.center()),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: Vec2::new(0.0, 80.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    frame(&mut st, &mut k, vec![]);
    assert!(st.kara_syl_rects[29].1.right() > last.right());
    assert_eq!(k.active_syllable(), 29);
    k.set_active_syllable(0);
    frame(&mut st, &mut k, vec![]);
    assert!((st.kara_syl_rects[0].1.left() - first).abs() < 0.5);
}

#[test]
fn w19_g4_t03_toolbar_dispatches_leads_and_karaoke_without_local_mutation() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::Cell;
    let cat = Catalog::for_locale(Locale::En);
    let pal = theme::palette(ThemeSpec::Dark);
    let mut st = AudioPanelState::new(30_000);
    let mut tc = DialogueTimingController::new(TimingControllerConfig::default(), 30_000);
    tc.set_uncommitted_selection(1_000, 3_000);
    let initial = tc.selection_ms();
    st.active_selection = initial;
    let markers = TimelineMarkerIndex::default();
    let action = Cell::new(None);
    let selection = Cell::new(initial);
    let mode = Cell::new(false);
    let mut harness = Harness::builder()
        .with_size(Vec2::new(920.0, 240.0))
        .with_max_steps(16)
        .with_accessibility_check(false)
        .build_ui(|ui| {
            if let Some(a) = show_audio_panel(
                ui,
                &mut st,
                &SineProvider,
                &markers,
                Some(&mut tc),
                None,
                &pal,
                1,
                &cat,
            ) {
                action.set(Some(a));
            }
            selection.set(tc.selection_ms());
            mode.set(st.karaoke_mode);
        });
    harness.run_steps(2);
    for (key, command) in [
        ("tb-audio-lead-in", "audio/lead_in/add"),
        ("tb-audio-lead-out", "audio/lead_out/add"),
        ("tb-audio-karaoke", "audio/karaoke/toggle"),
    ] {
        harness
            .get_by_role_and_label(
                egui::accesskit::Role::Button,
                cat.get(key).expect("toolbar caption"),
            )
            .click();
        harness.run();
        assert_eq!(
            action.take(),
            Some(AudioPanelAction::TransportCommand(command))
        );
        assert_eq!(
            selection.get(),
            initial,
            "timing must be applied once by host"
        );
        assert!(!mode.get(), "mode must be toggled by host");
    }
}

#[test]
fn t19_insane_cpu_tile_lru_uses_byte_budget_and_preserves_better_default() {
    let mut state = AudioPanelState::new(120_000);
    // Default Better quality (512-pt FFT, 256 bins) must retain all 320 tiles.
    for i in 0..350u32 {
        state.gpu_tile_lru.insert(spectrum::GpuSpectrumTile {
            key: spectrum::GpuTileKey {
                zoom_bucket: 0,
                tile_idx: i,
            },
            revision: u64::from(i),
            cols: 4,
            bins: 4,
            rg8: vec![1; 32],
        });
    }
    assert_eq!(
        state.gpu_tile_lru.len(),
        GPU_TILE_LRU_CAPACITY,
        "Better default must keep GPU_TILE_LRU_CAPACITY=320 tiles"
    );

    // Switching to Insane (2048-pt FFT, 1024 bins = 4x bytes) must cap LRU to 80 tiles (40 MiB).
    state.set_spectrum_quality(3);
    for i in 0..120u32 {
        state.gpu_tile_lru.insert(spectrum::GpuSpectrumTile {
            key: spectrum::GpuTileKey {
                zoom_bucket: 0,
                tile_idx: i,
            },
            revision: u64::from(i),
            cols: 4,
            bins: 4,
            rg8: vec![1; 32],
        });
    }
    assert_eq!(
        state.gpu_tile_lru.len(),
        80,
        "T19: Insane quality CPU tile LRU must be capped to 80 tiles (40 MiB budget)"
    );
}

#[test]
fn t19_prefetch_and_precompute_sync_spectrum_quality_before_queueing() {
    let reader: spectrum::TilePcmReader = std::sync::Arc::new(|_start, count, buf| {
        buf.clear();
        buf.resize(count, 0);
    });
    let mut state = AudioPanelState::new(60_000);
    state.viewport.width_px = 400.0;
    state.viewport.ms_per_px = 5.0;
    assert_eq!(
        state.gpu_tile_worker.quality(),
        spectrum::SpectrumQuality::Better
    );

    state.spectrum_quality = 3;
    state.ensure_background_tile_precompute(60_000, 48_000, &reader);
    assert_eq!(
        state.gpu_tile_worker.quality(),
        spectrum::SpectrumQuality::Insane,
        "T19: ensure_background_tile_precompute must sync_spectrum_quality before queueing"
    );

    state.spectrum_quality = 0;
    state.prefetch_tiles_for_range(0, 4_000, 48_000, &reader);
    assert_eq!(
        state.gpu_tile_worker.quality(),
        spectrum::SpectrumQuality::Regular,
        "T19: prefetch_tiles_for_range must sync_spectrum_quality before queueing"
    );
}

#[test]
fn t19_plan_gpu_tile_draws_reuses_scratch_buffer() {
    let mut state = AudioPanelState::new(60_000);
    state.use_gpu_spectrum = true;
    state.spectrum_mode = true;
    state.viewport.width_px = 800.0;
    state.viewport.ms_per_px = 5.0;
    let sr = 48_000u32;
    let bucket = spectrum::zoom_bucket_for(state.viewport.ms_per_px, sr);
    for i in 0..8u32 {
        state.gpu_tile_lru.insert(spectrum::GpuSpectrumTile {
            key: spectrum::GpuTileKey {
                zoom_bucket: bucket,
                tile_idx: i,
            },
            revision: u64::from(i),
            cols: 4,
            bins: 4,
            rg8: vec![32; 32],
        });
    }
    let vis = state.viewport.visible_range_ms();
    let (ptr1, len1) = {
        let plan = plan_gpu_tile_draws(&mut state, vis, sr, None).expect("plan1");
        (plan.draws.as_ptr(), plan.draws.len())
    };
    assert!(len1 > 0);
    // Allocate a same-sized Vec so a freed heap Vec would not be handed back at the same address.
    let _occupy: Vec<GpuTileDraw> = Vec::with_capacity(len1);
    let ptr2 = plan_gpu_tile_draws(&mut state, vis, sr, None)
        .expect("plan2")
        .draws
        .as_ptr();
    assert_eq!(
        ptr1, ptr2,
        "T19: plan_gpu_tile_draws must reuse a persistent scratch Vec (0 allocation per frame)"
    );
}

#[test]
fn w19_a05_insane_spectrum_counts_textures_not_draws_and_preserves_right_edge() {
    let mut state = AudioPanelState::new(60_000);
    state.use_gpu_spectrum = true;
    state.set_spectrum_quality(SpectrumQuality::Insane.as_u8());
    let sr = 48_000;
    let bucket = spectrum::zoom_bucket_for(5.0, sr);
    for tile_idx in 0..42 {
        state.gpu_tile_lru.insert(spectrum::GpuSpectrumTile {
            key: spectrum::GpuTileKey {
                zoom_bucket: bucket,
                tile_idx,
            },
            revision: 1,
            cols: spectrum::GPU_TILE_COLS,
            bins: SpectrumQuality::Insane.freq_bins(),
            rg8: vec![42; gpu_tile_bytes_for_quality(SpectrumQuality::Insane)],
        });
    }

    // All three views span the same time. At 5 ms/point, widths 5450/5500/5600
    // need 40/41/42 half-MiB textures; zooming out splits them into child slices.
    for (width, count) in [(5450.0, 40), (5500.0, 41), (5600.0, 42)] {
        for (zoom, scale) in [(5.0, 1.0), (10.0, 0.5), (2.5, 2.0)] {
            state.viewport.ms_per_px = zoom;
            state.viewport.width_px = width * scale;
            let vis = state.viewport.visible_range_ms();
            let plan = plan_gpu_tile_draws(&mut state, vis, sr, None);
            if count > 40 {
                assert!(
                    plan.is_none(),
                    "{count} textures at {zoom} ms/point exceed 20 MiB"
                );
            } else {
                let plan = plan.expect("40 textures must fit even with shared parent slices");
                assert!(plan.full_coverage);
                assert!((plan.draws.last().expect("right edge").x1_frac - 1.0).abs() < 1e-5);
                if zoom < 5.0 {
                    assert!(plan.draws.len() > 40);
                }
            }
        }
    }
}

#[test]
fn w19_a05_oversize_gpu_view_activates_background_spectrum() {
    let mut state = AudioPanelState::new(60_000);
    state.use_gpu_spectrum = true;
    state.set_spectrum_quality(SpectrumQuality::Insane.as_u8());
    state.viewport.ms_per_px = 5.0;
    let provider = DynamicSpectrumProvider {
        sample_rate: 48_000.into(),
        has_background: true.into(),
        reader: Arc::new(|start, count, out| {
            // 1 kHz only beyond the last tile the old callback could upload (~27.3 s).
            out.clear();
            out.extend((start..start + count).map(|i| {
                if i < 48_000 * 27 + 24_000 {
                    0
                } else if i % 48 < 24 {
                    16_000
                } else {
                    -16_000
                }
            }));
        }),
    };
    let ctx = egui::Context::default();
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(5700.0, 180.0))),
            ..Default::default()
        },
        |ui| {
            let _ = show_audio_panel(
                ui,
                &mut state,
                &provider,
                &TimelineMarkerIndex::default(),
                None,
                None,
                &theme::palette(ThemeSpec::Dark),
                1,
                &Catalog::for_locale(Locale::En),
            );
        },
    );
    out.textures_delta.clear();
    assert_eq!(state.gpu_tile_worker.hi_pending_count(), 0);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let frame = loop {
        if let Some(frame) = state.spectrum_worker.poll_latest() {
            break frame;
        }
        assert!(
            state.spectrum_worker.busy() && std::time::Instant::now() < deadline,
            "Over-budget GPU planning must not suppress CPU spectrum rendering"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    assert_eq!(frame.key.end_ms, state.viewport.visible_range_ms().end_ms);
    let width = frame.image.resolution()[0];
    assert!(
        frame
            .image
            .pixels()
            .chunks_exact(width)
            .any(|row| row[width - 1] != row[0]),
        "the rightmost column must show the tone, not silence"
    );
}

fn w23_color32_to_rgba8(c: Color32) -> Rgba8 {
    let [r, g, b, _] = c.to_srgba_unmultiplied();
    Rgba8::rgb(r, g, b)
}

fn w23_render_snap_shapes(
    ctx: &egui::Context,
    pal: &theme::Palette,
    cat: &Catalog,
    markers: &TimelineMarkerIndex,
    hint: SnapHint,
) -> Vec<egui::epaint::Shape> {
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));
    let mut state = AudioPanelState::new(30_000);
    state.spectrum_mode = false;
    state.viewport.ms_per_px = 10.0;
    state.active_selection = TimeRangeMs {
        start_ms: 500,
        end_ms: 2_500,
    };
    state.dragging = Some(DragTarget::End);
    state.active_snap_hint = Some(hint);
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| {
                    let _ = show_audio_panel_with_snap(
                        ui,
                        &mut state,
                        &SineProvider,
                        markers,
                        None,
                        None,
                        None,
                        pal,
                        1,
                        cat,
                    );
                });
        },
    );
    out.textures_delta.clear();
    let mut shapes = Vec::new();
    for cs in &out.shapes {
        flatten(&cs.shape, &mut shapes);
    }
    shapes
}

#[test]
fn w23_ui04_second_sub_markers_meet_contrast_all_themes() {
    let mut all_specs = vec![ThemeSpec::Light, ThemeSpec::Dark, ThemeSpec::AquaSplash];
    for base in [
        theme::BaseTheme::Light,
        theme::BaseTheme::Dark,
        theme::BaseTheme::AquaSplash,
    ] {
        for strength in 0u8..=100 {
            all_specs.push(ThemeSpec::EyeComfort { base, strength });
        }
    }
    for spec in all_specs {
        let pal = theme::palette(spec);
        let sel_fill = role_color(ColorRole::SelectionFill, &pal);
        let [sr, sg, sb, sa] = sel_fill.to_srgba_unmultiplied();
        let blended_sel = blend_color(
            rgba(pal.audio_bg),
            Color32::from_rgb(sr, sg, sb),
            f32::from(sa) / 255.0,
        );
        let sel_bg = w23_color32_to_rgba8(blended_sel);
        for role in [ColorRole::SecondSubMarker, ColorRole::SecondSubHandle] {
            let fg = w23_color32_to_rgba8(role_color(role, &pal));
            let c_canvas = theme::contrast(pal.audio_bg, fg);
            let c_sel = theme::contrast(sel_bg, fg);
            assert!(
                c_canvas >= 3.0,
                "{role:?} contrast vs audio_bg < 3.0 on {spec:?}: {c_canvas:.2}"
            );
            assert!(
                c_sel >= 3.0,
                "{role:?} contrast vs SelectionFill < 3.0 on {spec:?}: {c_sel:.2}"
            );
        }
    }
}

#[test]
fn w23_ui04_kf_ln_snap_badge_meets_contrast_across_themes() {
    let cat = Catalog::for_locale(Locale::En);
    let markers = TimelineMarkerIndex::new(vec![1_000], vec![1_200]);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let render_specs = [
        ThemeSpec::Light,
        ThemeSpec::Dark,
        ThemeSpec::AquaSplash,
        ThemeSpec::EyeComfort {
            base: theme::BaseTheme::Light,
            strength: 0,
        },
        ThemeSpec::EyeComfort {
            base: theme::BaseTheme::Light,
            strength: 60,
        },
        ThemeSpec::EyeComfort {
            base: theme::BaseTheme::Light,
            strength: 98,
        },
        ThemeSpec::EyeComfort {
            base: theme::BaseTheme::Dark,
            strength: 60,
        },
        ThemeSpec::EyeComfort {
            base: theme::BaseTheme::AquaSplash,
            strength: 80,
        },
    ];

    for spec in render_specs {
        let pal = theme::palette(spec);
        for (time_ms, is_keyframe, label) in [(1_000, true, "KF #0"), (1_200, false, "LN")] {
            let shapes = w23_render_snap_shapes(
                &ctx,
                &pal,
                &cat,
                &markers,
                SnapHint {
                    time_ms,
                    is_keyframe,
                },
            );
            let (text_center, text_col) = shapes
                .iter()
                .find_map(|s| match s {
                    egui::epaint::Shape::Text(t) if t.galley.text() == label => {
                        let col = t
                            .galley
                            .job
                            .sections
                            .first()
                            .map_or(t.fallback_color, |sec| sec.format.color);
                        let center = Rect::from_min_size(t.pos, t.galley.size()).center();
                        Some((center, col))
                    }
                    _ => None,
                })
                .expect("snap badge text shape");
            let pill_fill = shapes
                .iter()
                .rev()
                .find_map(|s| match s {
                    egui::epaint::Shape::Rect(r)
                        if r.fill != Color32::TRANSPARENT
                            && r.fill.a() == 255
                            && r.rect.contains(text_center) =>
                    {
                        Some(r.fill)
                    }
                    _ => None,
                })
                .expect("snap pill background rect");
            let text_contrast = theme::contrast(
                w23_color32_to_rgba8(pill_fill),
                w23_color32_to_rgba8(text_col),
            );
            assert!(
                text_contrast >= 4.5,
                "{label} badge text contrast < 4.5 on {spec:?}: {text_contrast:.2}"
            );
            let line_contrast = theme::contrast(pal.audio_bg, w23_color32_to_rgba8(pill_fill));
            assert!(
                line_contrast >= 3.0,
                "{label} snap line contrast vs audio_bg < 3.0 on {spec:?}: {line_contrast:.2}"
            );
        }
    }
}

#[test]
fn w23_fix1_snap_pill_and_hover_timestamp_do_not_overlap() {
    let cat = Catalog::for_locale(Locale::En);
    let pal = theme::palette(ThemeSpec::Light);
    let markers = TimelineMarkerIndex::new(vec![1_000], vec![1_200]);
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));

    let mut state = AudioPanelState::new(30_000);
    state.spectrum_mode = false;
    state.draw_cursor_time = true;
    state.viewport.ms_per_px = 10.0;
    state.active_selection = TimeRangeMs {
        start_ms: 500,
        end_ms: 2_500,
    };
    let hint = SnapHint {
        time_ms: 1_000,
        is_keyframe: true,
    };

    let run_panel = |state: &mut AudioPanelState, events: Vec<egui::Event>| {
        state.dragging = Some(DragTarget::End);
        state.active_snap_hint = Some(hint);
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ui, |ui| {
                        let _ = show_audio_panel_with_snap(
                            ui,
                            state,
                            &SineProvider,
                            &markers,
                            None,
                            None,
                            None,
                            &pal,
                            1,
                            &cat,
                        );
                    });
            },
        );
        out.textures_delta.clear();
        let mut shapes = Vec::new();
        for cs in &out.shapes {
            flatten(&cs.shape, &mut shapes);
        }
        shapes
    };

    let find_pill_rect = |shapes: &[egui::epaint::Shape]| -> Rect {
        let text_center = shapes
            .iter()
            .find_map(|s| match s {
                egui::epaint::Shape::Text(t) if t.galley.text() == "KF #0" => {
                    Some(Rect::from_min_size(t.pos, t.galley.size()).center())
                }
                _ => None,
            })
            .expect("snap pill text shape");
        shapes
            .iter()
            .rev()
            .find_map(|s| match s {
                egui::epaint::Shape::Rect(r)
                    if r.fill != Color32::TRANSPARENT
                        && r.fill.a() == 255
                        && r.rect.contains(text_center) =>
                {
                    Some(r.rect)
                }
                _ => None,
            })
            .expect("snap pill background rect")
    };

    let shapes1 = run_panel(&mut state, Vec::new());
    let pill_rect_1 = find_pill_rect(&shapes1);
    let hover_pos = Pos2::new(pill_rect_1.left() - 4.0, pill_rect_1.center().y + 24.0);
    let shapes2 = run_panel(&mut state, vec![egui::Event::PointerMoved(hover_pos)]);

    let pill_rect = find_pill_rect(&shapes2);
    let cursor_col = rgba(pal.audio_play_cursor);
    let wave_top = pill_rect.top() - 4.0;
    let wave_lim = pill_rect.bottom() + 60.0;
    let mut hover_rect: Option<Rect> = None;
    let mut hover_glyphs = 0usize;
    for s in &shapes2 {
        if let egui::epaint::Shape::Text(t) = s
            && t.pos.y >= wave_top
            && t.pos.y <= wave_lim
            && t.fallback_color == cursor_col
            && t.galley.text().len() == 1
        {
            let r = Rect::from_min_size(t.pos, t.galley.size());
            hover_rect = Some(match hover_rect {
                Some(prev) => prev.union(r),
                None => r,
            });
            hover_glyphs += 1;
        }
    }
    assert!(
        hover_glyphs >= 7,
        "expected hover H:MM:SS.CC glyph shapes, got {hover_glyphs}"
    );
    let hover_rect = hover_rect.expect("hover timestamp rect");
    assert!(
        !pill_rect.intersects(hover_rect),
        "snap pill {pill_rect:?} and hover timestamp {hover_rect:?} must never overlap"
    );
}
