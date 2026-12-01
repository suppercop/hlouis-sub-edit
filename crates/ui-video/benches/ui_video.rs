use criterion::{Criterion, criterion_group, criterion_main};
use egui::{Pos2, Rect, Vec2};
use std::hint::black_box;
use theme::ThemeSpec;
use ui_video::{
    ActiveVisualTool, VideoPanelState, drag_vector_clip_vertex_step, paint_visual_overlay,
};
use visual_tools::Vec2 as V2;

fn bench_ui_video(c: &mut Criterion) {
    let mut state = VideoPanelState::new(1920, 1080);
    state.active_tool = ActiveVisualTool::VectorClip;
    for i in 0..500u32 {
        let x = f64::from(i) * 3.5;
        let y = 540.0 + (x * 0.02).sin() * 200.0;
        state.vclip_path.append_line(V2::new(x, y));
    }
    let pal = theme::palette(ThemeSpec::Dark);
    let ctx = egui::Context::default();
    let raw_input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 500.0))),
        ..Default::default()
    };
    let vr = Rect::from_min_size(Pos2::new(40.0, 20.0), Vec2::new(640.0, 360.0));

    c.bench_function("ui_video_overlay_500_point_clip", |b| {
        b.iter(|| {
            let out = ctx.run_ui(raw_input.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let painter = ui.painter_at(vr);
                    paint_visual_overlay(&painter, vr, 1920.0, 1080.0, &mut state, &pal, 1.0);
                });
            });
            black_box(out.shapes.len());
        });
    });

    // Dragging a vertex on a 500-point vector clip (hit/update + tag serialize + paint <= 1 ms).
    state.dragging_vertex = Some(250);
    let mut tick = 0u32;
    c.bench_function("ui_video_drag_500_point_vector_clip", |b| {
        b.iter(|| {
            tick = tick.wrapping_add(1);
            let px = vr.left() + 120.0 + (f32::from((tick % 200) as u16) * 1.5);
            let py = vr.top() + 140.0 + ((f32::from((tick % 100) as u16) * 0.06).sin() * 40.0);
            let moved = drag_vector_clip_vertex_step(&mut state, vr, Pos2::new(px, py));
            black_box(moved);
            black_box(state.overlay.vclip_tag_scratch.len());
            let out = ctx.run_ui(raw_input.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let painter = ui.painter_at(vr);
                    paint_visual_overlay(&painter, vr, 1920.0, 1080.0, &mut state, &pal, 1.0);
                });
            });
            black_box(out.shapes.len());
        });
    });
}

fn bench_ui_video_rotated_scaled(c: &mut Criterion) {
    let pal = theme::palette(ThemeSpec::Dark);
    let ctx = egui::Context::default();
    let raw_input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 500.0))),
        ..Default::default()
    };
    let vr = Rect::from_min_size(Pos2::new(40.0, 20.0), Vec2::new(360.0, 640.0));

    let mut rot_state = VideoPanelState::new(1920, 1080);
    rot_state.active_tool = ActiveVisualTool::VectorClip;
    rot_state.display.rotation = video_geometry::Rotation::Deg90;
    rot_state.display.flip_h = true;
    rot_state.vclip_path.scale = 3;
    for i in 0..500u32 {
        let x = f64::from(i) * 14.0;
        let y = 2160.0 + (x * 0.005).sin() * 800.0;
        rot_state.vclip_path.append_line(V2::new(x, y));
    }
    c.bench_function("ui_video_overlay_500_point_clip_rotated_scaled", |b| {
        b.iter(|| {
            let out = ctx.run_ui(raw_input.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let painter = ui.painter_at(vr);
                    paint_visual_overlay(&painter, vr, 1920.0, 1080.0, &mut rot_state, &pal, 1.0);
                });
            });
            black_box(out.shapes.len());
        });
    });
}

fn bench_ui_video_toolbar(c: &mut Criterion) {
    struct BenchSupplier {
        rgba: Vec<u8>,
        keyframes: Vec<u32>,
    }
    impl ui_video::VideoFrameSupplier for BenchSupplier {
        fn total_frames(&self) -> u32 {
            24_000
        }
        fn is_keyframe(&self, frame: u32) -> bool {
            frame.is_multiple_of(120)
        }
        fn keyframes(&self) -> Option<&[u32]> {
            Some(&self.keyframes)
        }
        fn frame_revision(&self, _frame: u32) -> u64 {
            1
        }
        fn frame_rgba(&self, _frame: u32) -> Option<ui_video::RgbaFrameRef<'_>> {
            Some(ui_video::RgbaFrameRef {
                width: 64,
                height: 36,
                rgba: &self.rgba,
            })
        }
    }
    struct BenchClock;
    impl playback::Clock for BenchClock {
        fn now_ns(&self) -> u64 {
            0
        }
    }

    let Ok(tc) = keyframes::Timecodes::from_cfr(24_000, 1_001) else {
        return;
    };
    let pal = theme::palette(ThemeSpec::Dark);
    let ctx = egui::Context::default();
    let raw_input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 500.0))),
        ..Default::default()
    };
    let mut panel_state = VideoPanelState::new(1920, 1080);
    panel_state.playback_speed = 1.5;
    panel_state.show_overscan = true;
    let sup = BenchSupplier {
        rgba: vec![48; 64 * 36 * 4],
        keyframes: (0..24_000u32).step_by(120).collect(),
    };
    let mut pb = playback::PlaybackController::new(
        tc,
        24_000,
        sup.keyframes.clone(),
        playback::PlaybackConfig::default(),
    );
    let cat = i18n_catalog::Catalog::for_locale(i18n_catalog::Locale::En);
    let mut warm_out = ctx.run_ui(raw_input.clone(), |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = ui_video::show_video_panel(
                ui,
                &mut panel_state,
                &sup,
                &mut pb,
                &BenchClock,
                &pal,
                &cat,
            );
        });
    });
    warm_out.textures_delta.clear();
    c.bench_function("ui_video_panel_toolbar_frame", |b| {
        b.iter(|| {
            let out = ctx.run_ui(raw_input.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let act = ui_video::show_video_panel(
                        ui,
                        &mut panel_state,
                        &sup,
                        &mut pb,
                        &BenchClock,
                        &pal,
                        &cat,
                    );
                    black_box(act);
                });
            });
            black_box(out.shapes.len());
        });
    });
}

criterion_group!(
    benches,
    bench_ui_video,
    bench_ui_video_rotated_scaled,
    bench_ui_video_toolbar
);
criterion_main!(benches);
