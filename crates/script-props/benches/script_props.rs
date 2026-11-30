use criterion::{Criterion, criterion_group, criterion_main};
use script_props::{ResCheckPolicy, ScriptProperties, check_resolution_mismatch};
use std::hint::black_box;

fn bench_script_props(c: &mut Criterion) {
    let mut script = ass_core::parse_ass(
        "[Script Info]\nTitle: Episode 01\nPlayResX: 1280\nPlayResY: 720\nWrapStyle: 0\nScaledBorderAndShadow: yes\nYCbCr Matrix: TV.709\n",
    )
    .value;

    c.bench_function("script_props_read_edit_apply", |b| {
        b.iter(|| {
            let mut props = ScriptProperties::from_script(black_box(&script));
            let dec = check_resolution_mismatch(&props, 1920, 1080, true, ResCheckPolicy::Ask);
            props.set_from_video(1920, 1080);
            let edit = props.build_edit(&script).expect("edit");
            edit.apply(&mut script).expect("apply");
            edit.revert(&mut script).expect("revert");
            black_box(dec);
        });
    });

    c.bench_function("script_props_untouched_noop", |b| {
        let props = ScriptProperties::from_script(&script);
        b.iter(|| {
            let edit = props.build_edit(black_box(&script)).expect("edit");
            black_box(edit);
        });
    });
}

criterion_group!(benches, bench_script_props);
criterion_main!(benches);
