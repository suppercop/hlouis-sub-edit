use ass_core::ScriptFile;
use criterion::{Criterion, criterion_group, criterion_main};
use i18n_catalog::{Catalog, Locale};
use std::fmt::Write as _;
use std::hint::black_box;
use styles_catalog::ConflictPolicy;
use theme::ThemeSpec;
use ui_style_manager::{
    PreviewBackdrop, StyleEditorState, StyleManagerState, StylePreviewCache, StylePreviewTarget,
    show_style_editor, show_styles_manager,
};

struct BenchPreviewRenderer;
impl StylePreviewTarget for BenchPreviewRenderer {
    fn render_preview(
        &self,
        _script: &ScriptFile,
        _time_ms: i64,
        width: u32,
        height: u32,
        frame_rgba: &mut [u8],
    ) {
        let len = (width as usize).min(frame_rgba.len() / 4);
        for px in frame_rgba.as_chunks_mut::<4>().0.iter_mut().take(len) {
            *px = [240, 180, 60, 255];
        }
        black_box(height);
    }
}

fn build_bench_script(styles: usize, events: usize) -> ScriptFile {
    let mut s = String::from(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n",
    );
    for i in 0..styles {
        let _ = writeln!(
            s,
            "Style: Style{i},Arial,{},&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1",
            36 + (i % 20)
        );
    }
    s.push_str("\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n");
    for i in 0..events {
        let style_idx = i % styles.max(1);
        let _ = writeln!(
            s,
            "Dialogue: 0,0:00:01.00,0:00:03.00,Style{style_idx},,0,0,0,,Line {i} Tiếng Việt"
        );
    }
    ass_core::parse_ass(&s).value
}

fn bench_ui_style_manager(c: &mut Criterion) {
    let script = build_bench_script(20, 500);
    let cat = Catalog::for_locale(Locale::En);
    let pal = theme::palette(ThemeSpec::Dark);
    let fonts = vec![
        "Arial".to_owned(),
        "Noto Sans".to_owned(),
        "Segoe UI".to_owned(),
    ];

    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let raw = egui::RawInput::default();

    let mut mgr_state = StyleManagerState::new_in_memory();
    if let Some(storage) = mgr_state.active_catalog_mut() {
        storage.copy_from_script(&script, None, ConflictPolicy::Overwrite);
    }

    c.bench_function("ui_style_manager_list_frame_20s_500e", |b| {
        b.iter(|| {
            let out = ctx.run_ui(raw.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let act = show_styles_manager(ui, &mut mgr_state, &script, &cat);
                    let _ = black_box(act);
                });
            });
            black_box(out.shapes.len());
        });
    });

    let mut ed_state = StyleEditorState::default();
    ed_state.load_from_script(&script, Some("Style0"), true);
    let renderer = BenchPreviewRenderer;
    // Warm up preview cache once so idle frame measures cached steady state.
    let _ = ctx.run_ui(raw.clone(), |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = show_style_editor(
                ui,
                &mut ed_state,
                &script,
                &fonts,
                Some(&renderer),
                &pal,
                &cat,
            );
        });
    });

    c.bench_function("ui_style_manager_editor_idle_frame", |b| {
        b.iter(|| {
            let out = ctx.run_ui(raw.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let act = show_style_editor(
                        ui,
                        &mut ed_state,
                        &script,
                        &fonts,
                        Some(&renderer),
                        &pal,
                        &cat,
                    );
                    let _ = black_box(act);
                });
            });
            black_box(out.shapes.len());
        });
    });

    let mut preview_cache = StylePreviewCache::default();
    c.bench_function("ui_style_manager_preview_miss", |b| {
        b.iter(|| {
            preview_cache.invalidate();
            let id = preview_cache.ensure_texture(
                &ctx,
                &ed_state.draft,
                PreviewBackdrop::Checkerboard,
                480,
                92,
                Some(&renderer),
            );
            black_box(id);
        });
    });
}

criterion_group!(benches, bench_ui_style_manager);
criterion_main!(benches);
