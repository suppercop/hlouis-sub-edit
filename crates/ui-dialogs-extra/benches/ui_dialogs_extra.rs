use ass_core::ScriptFile;
use criterion::{Criterion, criterion_group, criterion_main};
use i18n_catalog::{Catalog, Locale};
use std::fmt::Write as _;
use std::hint::black_box;
use ui_dialogs_extra::{
    AttachmentKind, AttachmentsDialogState, CleanScriptInfoConfig, ExportDialogState, ExportFormat,
    ExportOptions, FontAvailability, FontsCheckState, FramerateTransformConfig,
    FramerateTransformMode, PasteOverState, attach_bytes, build_exported_script,
    show_attachments_manager, show_export_dialog, show_fonts_check, show_paste_over,
};

struct BenchFontProvider;
impl FontAvailability for BenchFontProvider {
    fn has_font(&self, family: &str) -> bool {
        family.eq_ignore_ascii_case("Arial")
    }
}

fn build_bench_script(lines: usize) -> ScriptFile {
    let mut s = String::from(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\nExtraKey: drop\n\n\
         [Aegisub Project Garbage]\nLast Style Storage: Default\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
         Style: Sign,MissingFontPro,42,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,-1,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    for i in 0..lines {
        let sec = i * 2;
        let _ = writeln!(
            s,
            "Dialogue: 0,0:{:02}:{:02}.00,0:{:02}:{:02}.50,{},,0,0,0,,{{\\fad(100,100)}}Line {i} Tiếng Việt",
            (sec / 60) % 60,
            sec % 60,
            ((sec + 1) / 60) % 60,
            (sec + 1) % 60,
            if i % 5 == 0 { "Sign" } else { "Default" },
        );
    }
    ass_core::parse_ass(&s).value
}

fn bench_ui_dialogs_extra(c: &mut Criterion) {
    let mut script = build_bench_script(200);
    let payload: Vec<u8> = (0..16_384)
        .map(|i| u8::try_from(i % 251).unwrap_or(0))
        .collect();
    attach_bytes(&mut script, AttachmentKind::Font, "FontA.ttf", &payload);
    attach_bytes(&mut script, AttachmentKind::Font, "FontB.ttf", &payload);
    attach_bytes(&mut script, AttachmentKind::Graphic, "Logo.png", &payload);

    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let raw = egui::RawInput::default();

    let mut exp_state = ExportDialogState {
        headless_no_rfd: true,
        ..ExportDialogState::default()
    };
    c.bench_function("ui_dialogs_extra_export_frame", |b| {
        b.iter(|| {
            let out = ctx.run_ui(raw.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let act = show_export_dialog(ui, &mut exp_state, &script, None, &cat);
                    let _ = black_box(act);
                });
            });
            black_box(out.shapes.len());
        });
    });

    let mut att_state = AttachmentsDialogState {
        headless_no_rfd: true,
        ..AttachmentsDialogState::default()
    };
    c.bench_function("ui_dialogs_extra_attachments_frame", |b| {
        b.iter(|| {
            let out = ctx.run_ui(raw.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let act = show_attachments_manager(ui, &mut att_state, &script, &cat);
                    let _ = black_box(act);
                });
            });
            black_box(out.shapes.len());
        });
    });

    let mut po_state = PasteOverState::default();
    c.bench_function("ui_dialogs_extra_paste_over_frame", |b| {
        b.iter(|| {
            let out = ctx.run_ui(raw.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let act = show_paste_over(ui, &mut po_state, 5, 5, &cat);
                    let _ = black_box(act);
                });
            });
            black_box(out.shapes.len());
        });
    });

    let mut fonts_state = FontsCheckState::default();
    fonts_state.run_check(&script, &BenchFontProvider);
    c.bench_function("ui_dialogs_extra_fonts_check_frame", |b| {
        b.iter(|| {
            let out = ctx.run_ui(raw.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let act = show_fonts_check(
                        ui,
                        &mut fonts_state,
                        &script,
                        Some(&BenchFontProvider),
                        &cat,
                    );
                    let _ = black_box(act);
                });
            });
            black_box(out.shapes.len());
        });
    });

    let opts = ExportOptions {
        format: ExportFormat::Ass,
        framerate: FramerateTransformConfig {
            enabled: true,
            mode: FramerateTransformMode::CfrToCfr,
            input_fps: 24_000.0 / 1_001.0,
            output_fps: 25.0,
            reverse: false,
        },
        clean_info: CleanScriptInfoConfig::default(),
    };
    c.bench_function("ui_dialogs_extra_export_transform_200", |b| {
        b.iter(|| {
            let (out, summary) = build_exported_script(black_box(&script), black_box(&opts));
            black_box((out.events().count(), summary.output_events));
        });
    });
}

criterion_group!(benches, bench_ui_dialogs_extra);
criterion_main!(benches);
