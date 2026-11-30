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

fn make_test_frame_u16(
    width: usize,
    height: usize,
    stride: usize,
    mul: usize,
    add: usize,
) -> Vec<u16> {
    let mut frame = vec![0u16; height * stride];
    for y in 0..height {
        for x in 0..width {
            #[allow(clippy::cast_possible_truncation)]
            {
                frame[y * stride + x] =
                    (((y * width + x).wrapping_mul(mul).wrapping_add(add) >> 2) & 0x3FF) as u16;
            }
        }
    }
    frame
}

fn bench_scene_detect_extra(c: &mut Criterion) {
    let width = 1920usize;
    let height = 1080usize;

    c.bench_function("scene_detect_1080p_u16_10bit_quarter_res", |b| {
        let f10_a = make_test_frame_u16(width, height, width, 13, 0);
        let f10_b = make_test_frame_u16(width, height, width, 29, 77);
        let mut det = SceneDetector::new(SceneDetectConfig::wwxd());
        det.push_frame_u16(&f10_a, width, height, width, 10)
            .expect("prime");
        let mut toggle = false;
        b.iter(|| {
            toggle = !toggle;
            let frame = if toggle { &f10_b } else { &f10_a };
            let metrics = det
                .push_frame_u16(black_box(frame), width, height, width, 10)
                .expect("push_frame_u16");
            black_box(metrics);
        });
    });

    c.bench_function("scene_detect_480x270_downscaled_y8", |b| {
        let dw = 480usize;
        let dh = 270usize;
        let fd_a = make_test_frame(dw, dh, dw, 13, 0);
        let fd_b = make_test_frame(dw, dh, dw, 29, 77);
        let mut det = SceneDetector::new(SceneDetectConfig::wwxd());
        det.push_downscaled_frame(&fd_a, dw, dh, dw).expect("prime");
        let mut toggle = false;
        b.iter(|| {
            toggle = !toggle;
            let frame = if toggle { &fd_b } else { &fd_a };
            let metrics = det
                .push_downscaled_frame(black_box(frame), dw, dh, dw)
                .expect("push_downscaled_frame");
            black_box(metrics);
        });
    });

    c.bench_function("scene_detect_to_aegisub_keyframes_500", |b| {
        let w = 64usize;
        let h = 64usize;
        let dark = vec![20u8; w * h];
        let bright = vec![220u8; w * h];
        let mut det = SceneDetector::new(SceneDetectConfig {
            min_scene_len: 1,
            suppress_flashes: false,
            ..SceneDetectConfig::wwxd()
        });
        for i in 0..500 {
            let frame = if i % 2 == 0 { &dark } else { &bright };
            det.push_frame(frame, w, h, w).expect("push");
        }
        let _ = det.finish();
        b.iter(|| {
            let out = det.to_aegisub_keyframes(black_box(Some(24000.0 / 1001.0)));
            black_box(out);
        });
    });
}

criterion_group!(
    benches,
    bench_scene_detect_1080p,
    bench_scene_detect_4k_and_stride,
    bench_scene_detect_extra
);
criterion_main!(benches);
