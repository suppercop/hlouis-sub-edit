use ass_core::{AssEvent, AssTime, ScriptFile};
use criterion::{Criterion, criterion_group, criterion_main};
use egui::FontId;
use second_sub::{SecondSubController, SecondSubFormat, SecondSubMode};
use std::hint::black_box;
use syntax_highlight::IncrementalTokenizer;
use theme::ThemeSpec;
use ui_editbox::{
    SecondSubPanelState, SpellErrorInfo, build_highlighted_layout_job,
    build_highlighted_layout_job_with_spell, show_second_sub_panel,
};

fn bench_ui_editbox(c: &mut Criterion) {
    let unit = r"{\pos(960,540)\t(0,250,\fscx120\fscy120\blur2)\c&H00FFFF&}Typeset ";
    let mut heavy_line = String::with_capacity(2_200);
    while heavy_line.len() < 2_000 {
        heavy_line.push_str(unit);
    }

    let pal = theme::palette(ThemeSpec::Dark);
    let font = FontId::monospace(14.0);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let _ = ctx.run_ui(egui::RawInput::default(), |_| {});
    let mut tok = IncrementalTokenizer::new();
    tok.set_text(&heavy_line);

    // Perform a real 1-byte insert/delete keystroke edit inside a plain text span near byte 1000
    // so IncrementalTokenizer::re_tokenize_edit exercises incremental re-tokenization rather than
    // a 0-byte no-op. Both ends are absolute byte offsets; using 0/1 as lengths used
    // to time the invalid-range fallback (full retokenization), not the actual edit.
    let edit_pos = heavy_line[1_000..]
        .find("Typeset")
        .map_or(1_000, |rel| 1_000 + rel);
    let mut inserted = false;

    c.bench_function("ui_editbox_keystroke_relayout_2000_char_typeset", |b| {
        b.iter(|| {
            if inserted {
                heavy_line.remove(edit_pos);
                tok.re_tokenize_edit(black_box(&heavy_line), edit_pos, edit_pos + 1, edit_pos);
            } else {
                heavy_line.insert(edit_pos, 'x');
                tok.re_tokenize_edit(black_box(&heavy_line), edit_pos, edit_pos, edit_pos + 1);
            }
            inserted = !inserted;
            let job = build_highlighted_layout_job(&heavy_line, tok.tokens(), &pal, &font, 640.0);
            let galley = ctx.fonts_mut(|f| f.layout_job(job));
            black_box(galley.rows.len());
        });
    });

    // Verify the incremental result against a fresh tokenization outside the timed loop.
    assert_eq!(tok.tokens(), syntax_highlight::tokenize(&heavy_line));

    // Fresh state for spell-error layout benchmark.
    let mut spell_line = String::with_capacity(2_200);
    while spell_line.len() < 2_000 {
        spell_line.push_str(unit);
    }
    let mut spell_tok = IncrementalTokenizer::new();
    spell_tok.set_text(&spell_line);
    let mut spell_errors = Vec::new();
    let mut search_from = 0usize;
    while let Some(rel) = spell_line[search_from..].find("Typeset") {
        let start = search_from + rel;
        let end = start + "Typeset".len();
        spell_errors.push(SpellErrorInfo {
            start,
            end,
            word: "Typeset".to_owned(),
            suggestions: Vec::new(),
            soft: spell_errors.len() % 3 == 0,
        });
        search_from = end;
    }

    c.bench_function("ui_editbox_layout_job_with_spell_2000_char", |b| {
        b.iter(|| {
            let job = build_highlighted_layout_job_with_spell(
                black_box(&spell_line),
                spell_tok.tokens(),
                black_box(&spell_errors),
                &pal,
                &font,
                640.0,
            );
            black_box(job.sections.len());
        });
    });
}

fn bench_edit_box_panel_frame(c: &mut Criterion) {
    let mut main_script = ScriptFile::new_default();
    let mut second_script = ScriptFile::new_default();
    {
        let main_sec = main_script.ensure_events_section_mut();
        let sec_sec = second_script.ensure_events_section_mut();
        for i in 0..200u32 {
            let start = AssTime::from_cs(i * 250);
            let end = AssTime::from_cs(i * 250 + 220);
            main_sec.insert_event(
                i as usize,
                AssEvent::dialogue(start, end, format!("Main subtitle line {i}")),
            );
            sec_sec.insert_event(
                i as usize,
                AssEvent::dialogue(
                    start,
                    end,
                    format!("Reference second subtitle line {i} for panel benchmark"),
                ),
            );
        }
    }

    let mut second_ctrl =
        SecondSubController::from_script(second_script, None, SecondSubFormat::Ass);
    second_ctrl.set_mode(SecondSubMode::Editable);
    let mut panel_state = SecondSubPanelState::new();
    let pal = theme::palette(ThemeSpec::Dark);

    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let mut warm = ctx.run_ui(egui::RawInput::default(), |ui| {
        let _ = show_second_sub_panel(
            ui,
            &main_script,
            Some(42),
            1,
            &second_ctrl,
            &mut panel_state,
            &pal,
        );
    });
    warm.textures_delta.clear();

    c.bench_function("edit_box_panel_frame", |b| {
        b.iter(|| {
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                let action = show_second_sub_panel(
                    ui,
                    black_box(&main_script),
                    Some(42),
                    1,
                    black_box(&second_ctrl),
                    &mut panel_state,
                    &pal,
                );
                black_box(action);
            });
            out.textures_delta.clear();
            black_box(out.shapes.len());
        });
    });
}

criterion_group!(benches, bench_ui_editbox, bench_edit_box_panel_frame);
criterion_main!(benches);
