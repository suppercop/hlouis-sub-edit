use criterion::{Criterion, criterion_group, criterion_main};
use scene_detect::{DetectionMode, SceneDetectConfig, SceneDetector};
use std::hint::black_box;

fn make_test_frame(width: usize, height: usize, stride: usize, mul: usize, add: usize) -> Vec<u8> {
    let mut frame = vec![0u8; height * stride];
    for y in 0..height {
        for x in 0..width {
            #[allow(clippy::cast_possible_truncation)]
            {
                frame[y * stride + x] =
                    (((y * width + x).wrapping_mul(mul).wrapping_add(add) >> 4) & 0xFF) as u8;
            }
        }
    }
    frame
}

fn bench_scene_detect_1080p(c: &mut Criterion) {
    let width = 1920usize;
    let height = 1080usize;
    let stride = 1920usize;
    let frame_a = make_test_frame(width, height, stride, 13, 0);
    let frame_b = make_test_frame(width, height, stride, 29, 77);

    c.bench_function("scene_detect_1080p_quarter_res_per_frame", |b| {
        let mut det = SceneDetector::new(SceneDetectConfig {
            quarter_res: true,
            ..SceneDetectConfig::default()
        });
        det.push_frame(&frame_a, width, height, stride)
            .expect("prime");
        let mut toggle = false;
        b.iter(|| {
            toggle = !toggle;
            let frame = if toggle { &frame_b } else { &frame_a };
            let metrics = det
                .push_frame(black_box(frame), width, height, stride)
                .expect("push_frame");
            black_box(metrics);
        });
    });

    c.bench_function("scene_detect_1080p_quarter_res_steady_scene", |b| {
        let mut det = SceneDetector::new(SceneDetectConfig {
            quarter_res: true,
            ..SceneDetectConfig::default()
        });
        det.push_frame(&frame_a, width, height, stride)
            .expect("prime");
        b.iter(|| {
            let metrics = det
                .push_frame(black_box(&frame_a), width, height, stride)
                .expect("push_frame");
            black_box(metrics);
        });
    });

    c.bench_function("scene_detect_1080p_full_res", |b| {
        let mut det = SceneDetector::new(SceneDetectConfig {
            quarter_res: false,
            ..SceneDetectConfig::default()
        });
        det.push_frame(&frame_a, width, height, stride)
            .expect("prime");
        let mut toggle = false;
        b.iter(|| {
            toggle = !toggle;
            let frame = if toggle { &frame_b } else { &frame_a };
            let metrics = det
                .push_frame(black_box(frame), width, height, stride)
                .expect("push_frame");
            black_box(metrics);
        });
    });

    c.bench_function("scene_detect_1080p_scxvid_quarter_res", |b| {
        let mut det = SceneDetector::new(SceneDetectConfig {
            mode: DetectionMode::ScxvidBlockSad,
            quarter_res: true,
            suppress_flashes: false,
            ..SceneDetectConfig::default()
        });
        det.push_frame(&frame_a, width, height, stride)
            .expect("prime");
        let mut toggle = false;
        b.iter(|| {
            toggle = !toggle;
            let frame = if toggle { &frame_b } else { &frame_a };
            let metrics = det
                .push_frame(black_box(frame), width, height, stride)
                .expect("push_frame");
            black_box(metrics);
        });
    });
}

fn bench_scene_detect_4k_and_stride(c: &mut Criterion) {
    let width = 1920usize;
    let height = 1080usize;

    c.bench_function("scene_detect_4k_quarter_res", |b| {
        let w4k = 3840usize;
        let h4k = 2160usize;
        let f4k_a = make_test_frame(w4k, h4k, w4k, 13, 0);
        let f4k_b = make_test_frame(w4k, h4k, w4k, 29, 77);
        let mut det = SceneDetector::new(SceneDetectConfig {
            quarter_res: true,
            ..SceneDetectConfig::default()
        });
        det.push_frame(&f4k_a, w4k, h4k, w4k).expect("prime");
        let mut toggle = false;
        b.iter(|| {
            toggle = !toggle;
            let frame = if toggle { &f4k_b } else { &f4k_a };
            let metrics = det
                .push_frame(black_box(frame), w4k, h4k, w4k)
                .expect("push_frame");
            black_box(metrics);
        });
    });

    c.bench_function("scene_detect_1080p_padded_stride", |b| {
        let padded_stride = 2048usize;
        let fp_a = make_test_frame(width, height, padded_stride, 13, 0);
        let fp_b = make_test_frame(width, height, padded_stride, 29, 77);
        let mut det = SceneDetector::new(SceneDetectConfig {
            quarter_res: true,
            ..SceneDetectConfig::default()
        });
        det.push_frame(&fp_a, width, height, padded_stride)
            .expect("prime");
        let mut toggle = false;
        b.iter(|| {
            toggle = !toggle;
            let frame = if toggle { &fp_b } else { &fp_a };
            let metrics = det
                .push_frame(black_box(frame), width, height, padded_stride)
                .expect("push_frame");
            black_box(metrics);
        });
    });
}

criterion_group!(
    benches,
    bench_scene_detect_1080p,
    bench_scene_detect_4k_and_stride
);
criterion_main!(benches);
