//! W5 regression tests for `ui-audio` theme token compliance and edge-case safety.

use audio_peaks::PeakBucket;
use audio_view::TimelineMarkerIndex;
use egui::{Color32, Pos2, Rect, Vec2};
use i18n_catalog::{Catalog, Locale};
use theme::ThemeSpec;
use ui_audio::{AudioColumnProvider, AudioPanelState, show_audio_panel};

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
