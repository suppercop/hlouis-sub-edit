use criterion::{Criterion, criterion_group, criterion_main};
use std::hint::black_box;
use video_geometry::{DummyVideoConfig, Rotation, VideoDisplayState, render_dummy_frame_rgba};
use visual_tools::Vec2;

fn bench_video_geometry(c: &mut Criterion) {
    let mut state = VideoDisplayState::new(1920.0, 1080.0, 1280.0, 800.0);
    state.fit_to_viewport();

    c.bench_function("video_geometry_transform_per_frame", |b| {
        b.iter(|| {
            let lay = state.layout();
            let tf = state.to_visual_coord_transform(1920.0, 1080.0);
            let pt = tf.screen_to_script(black_box(Vec2::new(640.0, 400.0)));
            black_box((lay.video_rect.w, pt));
        });
    });

    c.bench_function("video_geometry_zoom_around_point", |b| {
        let mut st = state;
        b.iter(|| {
            st.zoom_around_point(black_box(2.0), black_box(Vec2::new(640.0, 400.0)));
            st.zoom_around_point(black_box(1.0), black_box(Vec2::new(640.0, 400.0)));
            black_box(st.pan);
        });
    });

    let mut rot_state = state;
    rot_state.rotation = Rotation::Deg270;
    rot_state.flip_h = true;
    rot_state.flip_v = true;
    c.bench_function("video_geometry_screen_to_video_rotated_flipped", |b| {
        b.iter(|| {
            let v = rot_state.screen_to_video(black_box(Vec2::new(512.0, 333.0)));
            black_box(v);
        });
    });

    let cfg_checker = DummyVideoConfig {
        fps: 24000.0 / 1001.0,
        frames: 1000,
        width: 1920,
        height: 1080,
        red: 47,
        green: 163,
        blue: 254,
        checkerboard: true,
    };
    let mut rgba = vec![0u8; cfg_checker.rgba_byte_len()];

    c.bench_function("video_geometry_dummy_1080p_checkerboard_fill", |b| {
        b.iter(|| {
            render_dummy_frame_rgba(black_box(&cfg_checker), 0, black_box(&mut rgba))
                .expect("render");
            black_box(rgba[0]);
        });
    });

    let cfg_solid = DummyVideoConfig {
        checkerboard: false,
        ..cfg_checker
    };
    c.bench_function("video_geometry_dummy_1080p_solid_fill", |b| {
        b.iter(|| {
            render_dummy_frame_rgba(black_box(&cfg_solid), 0, black_box(&mut rgba))
                .expect("render");
            black_box(rgba[0]);
        });
    });

    let uri = "?dummy:23.976000:40000:1920:1080:47:163:254:c";
    c.bench_function("video_geometry_dummy_uri_parse_roundtrip", |b| {
        b.iter(|| {
            let parsed = DummyVideoConfig::parse_uri(black_box(uri)).expect("parse");
            black_box(parsed.to_uri());
        });
    });
}

criterion_group!(benches, bench_video_geometry);
criterion_main!(benches);
