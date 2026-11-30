use criterion::{Criterion, criterion_group, criterion_main};
use std::fmt::Write as _;
use std::hint::black_box;
use visual_tools::{Vec2, VectorClipPath};

fn build_500_point_vector_clip() -> VectorClipPath {
    let mut raw = String::with_capacity(500 * 10);
    raw.push_str("m 0 0 l");
    for i in 1..500u32 {
        let _ = write!(raw, " {} {}", i * 3, (i * 7) % 1000);
    }
    VectorClipPath::parse(&raw, false)
}

fn build_500_point_mixed_raw() -> String {
    let mut raw = String::with_capacity(500 * 14);
    raw.push_str("m 0 0");
    for i in 0..100u32 {
        let x = (i * 11) % 1920;
        let y = (i * 17) % 1080;
        match i % 3 {
            0 => {
                let _ = write!(raw, " l {x} {y}");
            }
            1 => {
                let _ = write!(
                    raw,
                    " b {} {} {} {} {x} {y}",
                    x + 10,
                    y + 20,
                    x + 30,
                    y + 10
                );
            }
            _ => {
                let _ = write!(raw, " s {x} {y} {} {} {} {} c", x + 5, y + 5, x + 15, y);
            }
        }
    }
    raw
}

fn build_fractional_bezier_clip() -> VectorClipPath {
    let mut p = VectorClipPath::default();
    p.append_line(Vec2::new(0.25, 0.75));
    for i in 1..=166u32 {
        let f = f64::from(i);
        p.append_bicubic(Vec2::new(f * 3.17, (f * 7.43) % 1000.0));
    }
    p
}

fn bench_visual_tools(c: &mut Criterion) {
    let mut path = build_500_point_vector_clip();
    assert_eq!(path.vertices.len(), 500);
    let mut tag_buf = String::with_capacity(4096);

    c.bench_function("visual_tools_hit_test_and_drag_500pt_vector_clip", |b| {
        let mut step = 0.0_f64;
        b.iter(|| {
            step = (step + 1.0) % 50.0;
            let hit = path.hit_test_vertex(black_box(Vec2::new(750.0, 750.0)), 12.0);
            let idx = hit.unwrap_or(250);
            path.drag_vertex(idx, Vec2::new(750.0 + step, 750.0 - step));
            black_box(idx);
        });
    });

    c.bench_function("visual_tools_serialize_500pt_vector_clip", |b| {
        b.iter(|| {
            path.write_tag_into(&mut tag_buf);
            black_box(tag_buf.len());
        });
    });

    let mixed_raw = build_500_point_mixed_raw();
    c.bench_function("visual_tools_parse_500pt_mixed_vector_clip", |b| {
        b.iter(|| {
            let parsed = VectorClipPath::parse(black_box(&mixed_raw), false);
            black_box(parsed.vertices.len());
        });
    });

    let frac_bezier = build_fractional_bezier_clip();
    let mut frac_buf = String::with_capacity(8192);
    c.bench_function("visual_tools_serialize_500pt_fractional_bezier", |b| {
        b.iter(|| {
            frac_bezier.write_tag_into(&mut frac_buf);
            black_box(frac_buf.len());
        });
    });

    c.bench_function("visual_tools_insert_on_nearest_segment_500pt", |b| {
        b.iter(|| {
            let mut cloned = frac_bezier.clone();
            let res = cloned.insert_on_nearest_segment(black_box(Vec2::new(250.3, 412.7)));
            black_box(res);
        });
    });

    let stroke: Vec<Vec2> = (0..1000u32)
        .map(|i| {
            let f = f64::from(i);
            Vec2::new(f * 1.5, (f * 0.08).sin() * 60.0 + 300.0)
        })
        .collect();
    c.bench_function("visual_tools_append_freehand_1000pt_smooth", |b| {
        b.iter(|| {
            let mut fh = VectorClipPath::default();
            fh.append_freehand(black_box(&stroke), 2.0, true);
            black_box(fh.vertices.len());
        });
    });
}

criterion_group!(benches, bench_visual_tools);
criterion_main!(benches);
