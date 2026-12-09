//! W5 regression tests for `ui-audio` theme token compliance, scroll smoothness, edge-case safety,
//! settings persistence, and zero-cost AccessKit accessibility.

use audio_peaks::PeakBucket;
use audio_view::TimelineMarkerIndex;
use egui::{Color32, Pos2, Rect, Vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable as _;
use i18n_catalog::{Catalog, Locale};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use theme::ThemeSpec;
use ui_audio::{AudioColumnProvider, AudioPanelState, TilePcmReader, show_audio_panel};

struct EmptyProvider;
impl AudioColumnProvider for EmptyProvider {
    fn duration_ms(&self) -> i64 {
        0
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
}

struct ToneBgProvider {
    reader: TilePcmReader,
    duration: i64,
    peak_queries: AtomicUsize,
}

impl AudioColumnProvider for ToneBgProvider {
    fn duration_ms(&self) -> i64 {
        self.duration
    }
    fn sample_rate(&self) -> u32 {
        48_000
    }
    fn background_spectrum(&self) -> Option<&TilePcmReader> {
        Some(&self.reader)
    }
    fn query_columns_into(
        &self,
        _start_ms: i64,
        _end_ms: i64,
        width_px: usize,
        out: &mut Vec<PeakBucket>,
    ) {
        self.peak_queries.fetch_add(1, Ordering::Relaxed);
        out.clear();
        out.resize(
            width_px,
            PeakBucket {
                min: -8_000,
                max: 8_000,
                rms: 4_000,
            },
        );
    }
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

#[test]
fn active_toolbar_toggle_uses_dark_theme_token_not_hardcoded_light_blue() {
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let markers = TimelineMarkerIndex::default();
    let mut state = AudioPanelState::new(30_000);
    state.auto_commit = true;
    state.auto_next = true;
    state.auto_scroll = true;
    state.spectrum_mode = true;

    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0))),
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = show_audio_panel(
                ui,
                &mut state,
                &EmptyProvider,
                &markers,
                None,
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

    let legacy_hardcoded_light_blue = Color32::from_rgb(198, 224, 250);
    assert!(
        !shapes.iter().any(
            |s| matches!(s, egui::epaint::Shape::Rect(r) if r.fill == legacy_hardcoded_light_blue)
        ),
        "active audio toolbar buttons must use theme selection_bg, not hardcoded light blue in Dark mode"
    );
    let expected_active_bg = ui_theme::rgba(pal.selection_bg);
    assert!(
        shapes
            .iter()
            .any(|s| matches!(s, egui::epaint::Shape::Rect(r) if r.fill == expected_active_bg)),
        "expected active audio toolbar toggles to paint with palette.selection_bg"
    );
    // Scrollbar thumb uses palette.focus_ring, not legacy hardcoded RGB(56, 136, 226).
    let expected_thumb = ui_theme::rgba(pal.focus_ring);
    assert!(
        shapes
            .iter()
            .any(|s| matches!(s, egui::epaint::Shape::Rect(r) if r.fill == expected_thumb)),
        "expected scrollbar thumb / slider thumb to use palette.focus_ring"
    );
}

#[test]
fn empty_audio_and_nan_slider_values_render_without_panicking() {
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let markers = TimelineMarkerIndex::default();
    let mut state = AudioPanelState::new(0);
    state.h_zoom = f32::NAN;
    state.v_zoom = f32::NAN;
    state.volume = f32::NAN;
    state.viewport.ms_per_px = f64::NAN;

    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(320.0, 140.0))),
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = show_audio_panel(
                ui,
                &mut state,
                &EmptyProvider,
                &markers,
                None,
                None,
                &pal,
                1,
                &cat,
            );
        });
    });
    out.textures_delta.clear();
    assert!(state.h_zoom.is_finite());
    assert!(state.v_zoom.is_finite());
    assert!(state.volume.is_finite());
}

#[test]
fn ctrl_and_shift_wheel_recover_from_nan_zoom_values() {
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let markers = TimelineMarkerIndex::default();
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 200.0));
    let mut state = AudioPanelState::new(60_000);
    state.h_zoom = f32::NAN;
    state.v_zoom = f32::NAN;

    // Hover over waveform canvas (x=200, y=80) and send Ctrl+wheel.
    let mut raw_ctrl = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    raw_ctrl
        .events
        .push(egui::Event::PointerMoved(Pos2::new(200.0, 80.0)));
    raw_ctrl.events.push(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Line,
        delta: Vec2::new(0.0, 1.0),
        modifiers: egui::Modifiers {
            ctrl: true,
            ..Default::default()
        },
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
    });
    let mut out = ctx.run_ui(raw_ctrl, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = show_audio_panel(
                ui,
                &mut state,
                &EmptyProvider,
                &markers,
                None,
                None,
                &pal,
                1,
                &cat,
            );
        });
    });
    out.textures_delta.clear();
    assert!(state.h_zoom.is_finite() && (0.25..=8.0).contains(&state.h_zoom));
    assert!(state.viewport.ms_per_px.is_finite());

    // Now poison v_zoom with NaN and send Shift+wheel.
    state.v_zoom = f32::NAN;
    let mut raw_shift = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    raw_shift
        .events
        .push(egui::Event::PointerMoved(Pos2::new(200.0, 80.0)));
    raw_shift.events.push(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Line,
        delta: Vec2::new(0.0, 1.0),
        modifiers: egui::Modifiers {
            shift: true,
            ..Default::default()
        },
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
    });
    let mut out2 = ctx.run_ui(raw_shift, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = show_audio_panel(
                ui,
                &mut state,
                &EmptyProvider,
                &markers,
                None,
                None,
                &pal,
                1,
                &cat,
            );
        });
    });
    out2.textures_delta.clear();
    assert!(state.v_zoom.is_finite() && (0.25..=4.0).contains(&state.v_zoom));
    assert!(state.volume.is_finite() && (0.0..=2.0).contains(&state.volume));
}

#[test]
fn background_spectrum_scroll_keeps_shifted_texture_without_blank_flicker() {
    #[allow(clippy::cast_possible_truncation)]
    let reader: TilePcmReader = Arc::new(|start, count, out| {
        out.clear();
        out.extend((0..count).map(|i| {
            let t = (start + i) as f32 * 0.08;
            (t.sin() * 20_000.0) as i16
        }));
    });
    let provider = ToneBgProvider {
        reader,
        duration: 1_440_000,
        peak_queries: AtomicUsize::new(0),
    };
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let markers = TimelineMarkerIndex::default();
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 200.0))),
        ..Default::default()
    };
    let mut state = AudioPanelState::new(1_440_000);
    state.spectrum_mode = true;
    state.viewport.ms_per_px = 5.0;

    // Wait for initial background spectrum texture upload.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while state.texture_uploads() == 0 && std::time::Instant::now() < deadline {
        let mut out = ctx.run_ui(raw.clone(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_audio_panel(
                    ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                );
            });
        });
        out.textures_delta.clear();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(state.texture_uploads() >= 1, "initial spectrum must upload");

    // Immediately scroll by 40 px (200 ms) and render without waiting for the worker:
    // the canvas MUST still emit a textured Mesh (shifted previous texture), NEVER a blank-only frame!
    state.viewport.scroll_ms = 200.0;
    state.viewport.target_scroll_ms = 200.0;
    let mut out = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = show_audio_panel(
                ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
            );
        });
    });
    out.textures_delta.clear();
    let mut shapes = Vec::new();
    for cs in &out.shapes {
        flatten(&cs.shape, &mut shapes);
    }
    let has_textured_mesh = shapes
        .iter()
        .any(|s| matches!(s, egui::epaint::Shape::Mesh(m) if !m.vertices.is_empty()));
    assert!(
        has_textured_mesh,
        "scrolling in background spectrum mode must keep drawing the shifted previous texture instead of flashing blank"
    );
}

#[test]
fn subpixel_scroll_and_offscreen_invalidation_do_not_trigger_full_rebuild() {
    let reader: TilePcmReader = Arc::new(|_, count, out| {
        out.clear();
        out.resize(count, 0);
    });
    let provider = ToneBgProvider {
        reader,
        duration: 1_440_000,
        peak_queries: AtomicUsize::new(0),
    };
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let markers = TimelineMarkerIndex::default();
    let ctx = egui::Context::default();
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 200.0))),
        ..Default::default()
    };
    let mut state = AudioPanelState::new(1_440_000);
    state.spectrum_mode = false;
    state.viewport.ms_per_px = 10.0;

    let run_once = |st: &mut AudioPanelState| {
        let mut out = ctx.run_ui(raw.clone(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_audio_panel(ui, st, &provider, &markers, None, None, &pal, 1, &cat);
            });
        });
        out.textures_delta.clear();
    };

    run_once(&mut state);
    let uploads_after_init = state.texture_uploads();
    let queries_after_init = provider.peak_queries.load(Ordering::Relaxed);
    assert_eq!(uploads_after_init, 1);

    // Sub-pixel scroll (2 ms at 10 ms/px = 0.2 px): 0 texture uploads, 0 computed columns.
    state.viewport.scroll_ms = 2.0;
    run_once(&mut state);
    assert_eq!(state.texture_uploads(), uploads_after_init);
    assert_eq!(state.last_computed_columns(), 0);

    // Off-screen decoded range invalidation (minute 18 while viewing minute 0):
    // must NOT wipe visible texture or cached peak tiles in waveform mode!
    state.invalidate_decoded_range(1_080_000, 1_100_000);
    run_once(&mut state);
    assert_eq!(state.texture_uploads(), uploads_after_init);
    assert_eq!(
        provider.peak_queries.load(Ordering::Relaxed),
        queries_after_init
    );
}

#[test]
fn audio_sliders_save_restart_restored_roundtrip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("settings.json");

    // 1. User adjusts H-zoom, V-zoom, and Volume on AudioPanelState.
    let mut state = AudioPanelState::new(1_440_000);
    state.link_zoom_volume = false;
    state.h_zoom = 4.0;
    state.viewport.ms_per_px = (12.0 / f64::from(state.h_zoom)).clamp(0.5, 200.0);
    state.v_zoom = 2.75;
    state.volume = 0.65;

    // 2. Save to AppSettings JSON on disk.
    let mut saved = settings::AppSettings::default();
    saved.ui_state.audio_h_zoom_ms_per_px = state.viewport.ms_per_px;
    saved.ui_state.audio_v_zoom = state.v_zoom;
    saved.ui_state.audio_volume = state.volume;
    let json = saved.save_json().expect("serialize settings");
    std::fs::write(&path, json).expect("write settings");

    // 3. Simulate restart: read from disk and restore into a brand-new AudioPanelState.
    let loaded_json = std::fs::read_to_string(&path).expect("read settings");
    let restored_settings = settings::AppSettings::load_json(&loaded_json).expect("load settings");
    let mut restarted = AudioPanelState::new(1_440_000);
    restarted.viewport.ms_per_px = restored_settings
        .ui_state
        .audio_h_zoom_ms_per_px
        .clamp(0.5, 200.0);
    #[allow(clippy::cast_possible_truncation)]
    {
        restarted.h_zoom = (12.0 / restarted.viewport.ms_per_px).clamp(0.25, 8.0) as f32;
    }
    restarted.v_zoom = restored_settings.ui_state.audio_v_zoom.clamp(0.25, 4.0);
    restarted.volume = restored_settings.ui_state.audio_volume.clamp(0.0, 2.0);

    assert!((restarted.viewport.ms_per_px - 3.0).abs() < 1e-6);
    assert!((restarted.h_zoom - 4.0).abs() < 1e-4);
    assert!((restarted.v_zoom - 2.75).abs() < 1e-6);
    assert!((restarted.volume - 0.65).abs() < 1e-6);
}

#[test]
fn audio_panel_exposes_accesskit_labels_for_toolbar_and_sliders() {
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let markers = TimelineMarkerIndex::default();
    let mut state = AudioPanelState::new(60_000);
    state.spectrum_mode = true;

    let mut harness = Harness::builder()
        .with_size(Vec2::new(900.0, 240.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let _ = show_audio_panel(
                ui,
                &mut state,
                &EmptyProvider,
                &markers,
                None,
                None,
                &pal,
                1,
                &cat,
            );
        });
    harness.run();

    for button_label in [
        "Previous line (Z)",
        "Next line (X)",
        "Play selection (S / Space)",
        "Stop audio (H)",
        "Commit timing (Enter / G)",
        "Go to Selection (A)",
        "Auto-snap boundaries to keyframes",
        "Toggle Spectrum / Waveform display",
        "Spectrum frequency mapping (Linear / Log / Mel)",
        "Audio Equalizer...",
        "Toggle Karaoke timing mode",
        "Link vertical zoom and volume",
    ] {
        let _ = harness.get_by_role_and_label(egui::accesskit::Role::Button, button_label);
    }
    for slider_label in [
        "Audio timeline scroll",
        "Horizontal zoom",
        "Vertical zoom",
        "Audio Volume",
    ] {
        let _ = harness.get_by_role_and_label(egui::accesskit::Role::Slider, slider_label);
    }
}
