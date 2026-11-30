use ass_core::ScriptFile;
use criterion::{Criterion, criterion_group, criterion_main};
use frame_tools::{
    ContinuousMode, make_times_continuous, recombine_lines, snap_to_video_frames,
    snap_to_video_frames_in_place, transform_framerate, transform_framerate_in_place,
    transform_text_time_tags,
};
use keyframes::Timecodes;
use std::fmt::Write as _;
use std::hint::black_box;

fn build_20k_script() -> ScriptFile {
    let mut raw = String::with_capacity(20_000 * 96);
    raw.push_str("[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n");
    for i in 0..20_000u32 {
        let s = i * 50;
        let e = s + 45;
        if i % 5 == 0 {
            let _ = writeln!(
                raw,
                "Dialogue: 0,0:{:02}:{:02}.{:02},0:{:02}:{:02}.{:02},Default,,0,0,0,,{{\\fad(100,100)\\t(0,200,\\fs50)}}Tagged line {i}",
                (s / 6000) % 60,
                (s / 100) % 60,
                s % 100,
                (e / 6000) % 60,
                (e / 100) % 60,
                e % 100
            );
        } else {
            let _ = writeln!(
                raw,
                "Dialogue: 0,0:{:02}:{:02}.{:02},0:{:02}:{:02}.{:02},Default,,0,0,0,,Plain line {i}",
                (s / 6000) % 60,
                (s / 100) % 60,
                s % 100,
                (e / 6000) % 60,
                (e / 100) % 60,
                e % 100
            );
        }
    }
    ass_core::parse_ass(&raw).value
}

fn build_recombine_script() -> ScriptFile {
    let mut raw = String::with_capacity(2_000 * 80);
    raw.push_str("[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n");
    for i in 0..2_000u32 {
        let s = i * 50;
        let e = s + 50;
        let text = if i % 4 == 0 {
            "A\\NB"
        } else if i % 4 == 1 {
            "B\\NC"
        } else {
            "Same"
        };
        let _ = writeln!(
            raw,
            "Dialogue: 0,0:{:02}:{:02}.{:02},0:{:02}:{:02}.{:02},Default,,0,0,0,,{text}",
            (s / 6000) % 60,
            (s / 100) % 60,
            s % 100,
            (e / 6000) % 60,
            (e / 100) % 60,
            e % 100
        );
    }
    ass_core::parse_ass(&raw).value
}

fn bench_frame_tools(c: &mut Criterion) {
    let base = build_20k_script();
    let tc_in = Timecodes::from_cfr(24_000, 1001).expect("in");
    let tc_out = Timecodes::from_cfr(25, 1).expect("out");

    c.bench_function("frame_tools_transform_20k_lines_with_tags", |b| {
        b.iter_batched_ref(
            || base.clone(),
            |s| transform_framerate_in_place(black_box(s), &tc_in, &tc_out).expect("transform"),
            criterion::BatchSize::LargeInput,
        );
    });

    c.bench_function("frame_tools_transform_undoable_20k_lines", |b| {
        b.iter(|| transform_framerate(black_box(&base), &tc_in, &tc_out).expect("transform"));
    });

    c.bench_function("frame_tools_snap_20k_lines", |b| {
        b.iter_batched_ref(
            || base.clone(),
            |s| snap_to_video_frames_in_place(black_box(s), None, &tc_in).expect("snap"),
            criterion::BatchSize::LargeInput,
        );
    });

    c.bench_function("frame_tools_snap_undoable_20k_lines", |b| {
        b.iter(|| snap_to_video_frames(black_box(&base), None, &tc_in).expect("snap"));
    });

    let all_20k: Vec<usize> = (0..20_000).collect();
    c.bench_function("frame_tools_make_times_continuous_20k", |b| {
        b.iter(|| {
            black_box(
                make_times_continuous(
                    black_box(&base),
                    black_box(&all_20k),
                    ContinuousMode::ChangeEnd,
                )
                .expect("cont"),
            )
        });
    });

    let rec_script = build_recombine_script();
    let rec_indices: Vec<usize> = (0..2_000).collect();
    c.bench_function("frame_tools_recombine_lines_2k", |b| {
        b.iter(|| {
            black_box(
                recombine_lines(black_box(&rec_script), black_box(&rec_indices))
                    .expect("recombine"),
            )
        });
    });

    let tag_line = r"{\fad(100,200)\fade(255,0,255,0,100,300,500)\move(0,0,100,200,50,450)\t(0,500,\fs60)\k20}Ka{\kf30}ra{\kt80}oke";
    c.bench_function("frame_tools_tag_time_karaoke_move_fade_1k", |b| {
        b.iter(|| {
            let mut acc = 0usize;
            for _ in 0..1_000 {
                if let Some(s) = transform_text_time_tags(
                    black_box(tag_line),
                    1_000,
                    2_000,
                    960,
                    1_920,
                    &tc_in,
                    &tc_out,
                ) {
                    acc = acc.wrapping_add(s.len());
                }
            }
            black_box(acc)
        });
    });
}

criterion_group!(benches, bench_frame_tools);
criterion_main!(benches);
