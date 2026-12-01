use ass_core::{AssEvent, AssTime, ScriptFile};
use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use second_sub::{LineClassIndex, MatchGroup, SecondSubController, SecondSubFormat};
use std::hint::black_box;

fn make_200k_script() -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..200_000u32 {
        sec.insert_event(
            i as usize,
            AssEvent::dialogue(
                AssTime::from_cs(i * 5),
                AssTime::from_cs(i * 5 + 120),
                format!("Second subtitle line #{i}"),
            ),
        );
    }
    script
}

fn make_200k_mixed_script() -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..200_000u32 {
        let start = AssTime::from_cs(i * 5);
        let end = AssTime::from_cs(i * 5 + 120);
        let mut ev = match i % 20 {
            0 => {
                let mut e = AssEvent::dialogue(start, end, format!(r"{{\k30}}Ka{{\k40}}ra #{i}"));
                e.set_style("OP-Romaji".to_owned());
                e
            }
            1 => {
                let mut e = AssEvent::dialogue(start, end, format!("OP translation #{i}"));
                e.set_style("OP-TL".to_owned());
                e
            }
            2 => {
                let mut e = AssEvent::dialogue(start, end, format!("FX line #{i}"));
                e.set_style("OP-Romaji".to_owned());
                e.set_effect("fx".to_owned());
                e
            }
            _ => AssEvent::dialogue(start, end, format!("Dialogue line #{i}")),
        };
        if i == 0 {
            ev.set_style("OP-Romaji".to_owned());
        }
        sec.insert_event(i as usize, ev);
    }
    script
}

fn bench_second_sub(c: &mut Criterion) {
    let script_200k = make_200k_script();

    c.bench_function("second_sub_open_200k", |b| {
        b.iter(|| {
            let ctrl =
                SecondSubController::from_script(script_200k.clone(), None, SecondSubFormat::Ass);
            black_box(ctrl.index.len());
        });
    });

    let ctrl = SecondSubController::from_script(script_200k, None, SecondSubFormat::Ass);
    let mut hits = Vec::with_capacity(32);
    let mut query_idx = 0u32;

    c.bench_function("match_lookup", |b| {
        b.iter(|| {
            query_idx = (query_idx + 1_337) % 199_000;
            let start_cs = query_idx * 5;
            let end_cs = start_cs + 120;
            ctrl.index.query_overlaps_into(
                black_box(start_cs),
                black_box(end_cs),
                MatchGroup::Dialogue,
                &mut hits,
            );
            black_box(hits.len());
        });
    });

    // Appended new benchmarks with fresh state (existing benches above untouched).
    let mixed_200k = make_200k_mixed_script();
    c.bench_function("second_sub_open_200k_classified", |b| {
        b.iter(|| {
            let classified = SecondSubController::from_script_classified(
                mixed_200k.clone(),
                None,
                SecondSubFormat::Ass,
            );
            black_box(classified.index.len());
        });
    });

    let main_mixed_cls = LineClassIndex::from_script(&mixed_200k);
    let mut classified_ctrl =
        SecondSubController::from_script_classified(mixed_200k.clone(), None, SecondSubFormat::Ass);
    classified_ctrl.sync_main_classes_from(&main_mixed_cls);
    let mut classified_hits = Vec::with_capacity(32);
    let mut cls_query_idx = 0usize;
    let main_events = mixed_200k.events_section();

    c.bench_function("match_lookup_classified", |b| {
        b.iter(|| {
            cls_query_idx = (cls_query_idx + 1_337) % 199_000;
            if let Some(ev) = main_events.and_then(|s| s.get_event(cls_query_idx)) {
                classified_ctrl.match_for_main_event_into(
                    black_box(cls_query_idx),
                    black_box(ev),
                    &mut classified_hits,
                );
                black_box(classified_hits.len());
            }
        });
    });
}

fn bench_second_sub_no_clone(c: &mut Criterion) {
    let script_200k = make_200k_script();
    c.bench_function("second_sub_open_200k_no_clone", |b| {
        b.iter_batched(
            || script_200k.clone(),
            |script| {
                let ctrl = SecondSubController::from_script(script, None, SecondSubFormat::Ass);
                black_box(ctrl.index.len());
            },
            BatchSize::LargeInput,
        );
    });
}

criterion_group!(benches, bench_second_sub, bench_second_sub_no_clone);
criterion_main!(benches);
