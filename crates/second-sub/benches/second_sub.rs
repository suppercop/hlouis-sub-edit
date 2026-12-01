use ass_core::{AssEvent, AssTime, ScriptFile};
use criterion::{Criterion, criterion_group, criterion_main};
use second_sub::{MatchGroup, SecondSubController, SecondSubFormat};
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
}

criterion_group!(benches, bench_second_sub);
criterion_main!(benches);
