use align_to_video::{
    AlignOptions, AlignScratch, ColorMetric, align_to_video, build_align_edit_command,
};
use ass_core::{AssEvent, AssTime};
use criterion::{Criterion, criterion_group, criterion_main};
use std::hint::black_box;

#[allow(clippy::too_many_lines)]
fn bench_align_to_video(c: &mut Criterion) {
    let width = 1920usize;
    let height = 1080usize;
    let stride = width * 4;
    let mut frame = vec![20u8; width * height * 4];
    // 300x200 target sign box inside 1080p frame
    for y in 400..600 {
        for x in 800..1100 {
            let off = y * stride + x * 4;
            frame[off] = 230;
            frame[off + 1] = 232;
            frame[off + 2] = 228;
            frame[off + 3] = 255;
        }
    }

    let opts = AlignOptions::default();
    let mut scratch = AlignScratch::new();

    c.bench_function("align_to_video_1080p_300x200_region", |b| {
        b.iter(|| {
            let res = align_to_video(
                black_box(&frame),
                width,
                height,
                stride,
                950,
                500,
                opts,
                &mut scratch,
            )
            .expect("align");
            black_box(res);
        });
    });

    c.bench_function("align_to_video_1080p_300x200_manhattan", |b| {
        let man_opts = AlignOptions {
            metric: ColorMetric::Manhattan,
            ..opts
        };
        b.iter(|| {
            let res = align_to_video(
                black_box(&frame),
                width,
                height,
                stride,
                950,
                500,
                man_opts,
                &mut scratch,
            )
            .expect("align");
            black_box(res);
        });
    });

    c.bench_function("align_to_video_1080p_300x200_euclidean", |b| {
        let euc_opts = AlignOptions {
            metric: ColorMetric::Euclidean,
            ..opts
        };
        b.iter(|| {
            let res = align_to_video(
                black_box(&frame),
                width,
                height,
                stride,
                950,
                500,
                euc_opts,
                &mut scratch,
            )
            .expect("align");
            black_box(res);
        });
    });

    let full_frame = vec![230u8; width * height * 4];
    c.bench_function("align_to_video_1080p_full_frame", |b| {
        b.iter(|| {
            let res = align_to_video(
                black_box(&full_frame),
                width,
                height,
                stride,
                960,
                540,
                opts,
                &mut scratch,
            )
            .expect("align");
            black_box(res);
        });
    });

    // Concave checkerboard/comb pattern in 512x512
    let cw = 512usize;
    let ch = 512usize;
    let mut concave = vec![0u8; cw * ch * 4];
    for y in 0..ch {
        for x in 0..cw {
            let is_bridge = y == 0 || y == ch - 1;
            let is_tooth = (x % 4) != 0;
            if is_bridge || is_tooth {
                let off = (y * cw + x) * 4;
                concave[off] = 220;
                concave[off + 1] = 220;
                concave[off + 2] = 220;
                concave[off + 3] = 255;
            }
        }
    }
    c.bench_function("align_to_video_512_concave_comb", |b| {
        b.iter(|| {
            let res = align_to_video(
                black_box(&concave),
                cw,
                ch,
                cw * 4,
                1,
                0,
                opts,
                &mut scratch,
            )
            .expect("align");
            black_box(res);
        });
    });

    let sample_res = align_to_video(&frame, width, height, stride, 950, 500, opts, &mut scratch)
        .expect("sample");
    let ev = AssEvent::dialogue(
        AssTime::from_cs(0),
        AssTime::from_cs(100),
        r"{\b1\an2\pos(100,200)}Sign{\pos(300,400)}Text",
    );
    c.bench_function("align_to_video_build_edit_command", |b| {
        b.iter(|| {
            let cmd = build_align_edit_command(0, black_box(&ev), sample_res, Some(5));
            black_box(cmd);
        });
    });
}

criterion_group!(benches, bench_align_to_video);
criterion_main!(benches);
