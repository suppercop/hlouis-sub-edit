use ass_core::{AssEvent, AssTime, ScriptFile};
use criterion::{Criterion, criterion_group, criterion_main};
use line_class::{LineClassIndex, classify_script};
use std::hint::black_box;

fn make_200k_mixed_script() -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..200_000u32 {
        let start = AssTime::from_cs(i * 10);
        let end = AssTime::from_cs(i * 10 + 80);
        let mut ev = match i % 20 {
            0 => {
                let mut e =
                    AssEvent::dialogue(start, end, r"{\k30}Ka{\kf40}ra{\ko20}oke".to_owned());
                e.set_style("OP-Romaji".to_owned());
                e
            }
            1 => {
                let mut e = AssEvent::dialogue(start, end, "Opening translation".to_owned());
                e.set_style("OP-TL".to_owned());
                e
            }
            2 => {
                let mut e = AssEvent::dialogue(start, end, r"{\pos(500,100)}FX".to_owned());
                e.set_style("OP-Romaji".to_owned());
                e.set_effect("fx".to_owned());
                e
            }
            _ => AssEvent::dialogue(
                start,
                end,
                r"{\fad(0,500)\an8\pos(970,845)}Regular dialogue line".to_owned(),
            ),
        };
        if i == 0 {
            ev.set_effect("template line".to_owned());
        }
        sec.push_event(ev);
    }
    script
}

fn bench_line_class(c: &mut Criterion) {
    let script = make_200k_mixed_script();

    c.bench_function("classify_200k", |b| {
        b.iter(|| {
            let classes = classify_script(black_box(&script));
            black_box(classes.len());
        });
    });

    let mut idx = LineClassIndex::from_script(&script);
    let plain_ev = AssEvent::dialogue(
        AssTime::from_cs(1_000_000),
        AssTime::from_cs(1_000_080),
        r"{\fad(0,500)\an8}Edited dialogue line".to_owned(),
    );
    let mut kara_ev = AssEvent::dialogue(
        AssTime::from_cs(1_000_000),
        AssTime::from_cs(1_000_080),
        r"{\k30}Edited karaoke line".to_owned(),
    );
    kara_ev.set_style("OP-Romaji".to_owned());

    c.bench_function("edit_reclassify", |b| {
        let mut toggle = false;
        b.iter(|| {
            toggle = !toggle;
            if toggle {
                black_box(idx.update_line(100_003, black_box(&plain_ev)));
            } else {
                black_box(idx.update_line(100_000, black_box(&kara_ev)));
            }
        });
    });
}

criterion_group!(benches, bench_line_class);
criterion_main!(benches);
