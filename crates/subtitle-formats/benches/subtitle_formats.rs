use ass_core::{AssEvent, AssTime, LineEnding, ScriptFile};
use criterion::{Criterion, criterion_group, criterion_main};
use std::hint::black_box;
use subtitle_formats::{
    OpenOptions, SubtitleFormat, WriteOptions, open_subtitle_text, write_subtitle_text,
};

fn build_20k_script() -> ScriptFile {
    let mut script = ScriptFile::new_default();
    script.has_bom = false;
    script.line_ending = LineEnding::Lf;
    let sec = script.ensure_events_section_mut();
    sec.reserve_entries(20_000);
    for i in 0..20_000u32 {
        let s = AssTime::from_cs(i * 100);
        let e = AssTime::from_cs(i * 100 + 80);
        let mut ev = AssEvent::dialogue(s, e, format!("Line {i}: Xin chào こんにちは"));
        ev.set_name("Speaker");
        sec.push_event(ev);
    }
    script
}

fn bench_subtitle_formats(c: &mut Criterion) {
    let script = build_20k_script();
    let open_opts = OpenOptions::default();
    let write_opts = WriteOptions::default();

    let formats = [
        ("ass", SubtitleFormat::Ass),
        ("ssa", SubtitleFormat::Ssa),
        ("srt", SubtitleFormat::Srt),
        ("sub", SubtitleFormat::MicroDvd),
        ("txt", SubtitleFormat::PlainText),
        ("ttxt", SubtitleFormat::Ttxt),
        ("vtt", SubtitleFormat::WebVtt),
    ];

    for (label, fmt) in formats {
        let serialized =
            write_subtitle_text(&script, fmt, &write_opts).expect("serialize 20k fixture");

        c.bench_function(&format!("subtitle_formats_open_20k_{label}"), |b| {
            b.iter(|| {
                let res = open_subtitle_text(black_box(&serialized), fmt, black_box(&open_opts))
                    .expect("open 20k");
                black_box(
                    res.script
                        .events_section()
                        .map(ass_core::EventsSection::event_count),
                )
            });
        });

        c.bench_function(&format!("subtitle_formats_save_20k_{label}"), |b| {
            b.iter(|| {
                let out = write_subtitle_text(black_box(&script), fmt, black_box(&write_opts))
                    .expect("save 20k");
                black_box(out.len())
            });
        });
    }
}

criterion_group!(benches, bench_subtitle_formats);
criterion_main!(benches);
