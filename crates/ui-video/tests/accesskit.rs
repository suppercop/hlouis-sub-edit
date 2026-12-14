//! Zero-cost AccessKit accessibility tests for `ui-video` visual tools and transport controls.

use egui::Vec2;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable as _;
use i18n_catalog::{Catalog, Locale};
use keyframes::Timecodes;
use playback::{Clock, PlaybackConfig, PlaybackController};
use theme::ThemeSpec;
use ui_video::{RgbaFrameRef, VideoFrameSupplier, VideoPanelState, show_video_panel};

struct DummySupplier {
    rgba: Vec<u8>,
}

impl VideoFrameSupplier for DummySupplier {
    fn total_frames(&self) -> u32 {
        240
    }
    fn is_keyframe(&self, frame: u32) -> bool {
        frame.is_multiple_of(24)
    }
    fn frame_revision(&self, _frame: u32) -> u64 {
        1
    }
    fn frame_rgba(&self, _frame: u32) -> Option<RgbaFrameRef<'_>> {
        Some(RgbaFrameRef {
            width: 64,
            height: 36,
            rgba: &self.rgba,
        })
    }
}

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

#[test]
fn video_panel_exposes_accesskit_labels_for_tools_and_transport() {
    let mut state = VideoPanelState::new(1280, 720);
    let sup = DummySupplier {
        rgba: vec![40; 64 * 36 * 4],
    };
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    let mut pb = PlaybackController::new(tc, 240, vec![0, 24, 48], PlaybackConfig::default());
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let cat_for_check = cat.clone();

    let mut harness = Harness::builder()
        .with_size(Vec2::new(720.0, 420.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
        });
    harness.run();

    for (key, fallback) in [
        ("tb-vis-standard", "Standard mode"),
        ("tb-vis-drag", "Drag subtitles (\\pos)"),
        ("tb-vis-rotate-z", "Rotate on Z axis (\\frz)"),
        ("tb-vis-rotate-xy", "Rotate on X/Y axes (\\frx/\\fry)"),
        ("tb-vis-scale", "Scale subtitles (\\fscx/\\fscy)"),
        ("tb-vis-clip", "Rectangular clip (\\clip)"),
        ("tb-vis-vector-clip", "Vector clip (\\clip)"),
    ] {
        let label = cat_for_check.get(key).unwrap_or(fallback);
        let _ = harness.get_by_role_and_label(egui::accesskit::Role::Button, label);
    }

    for button_label in [
        "Perspective Quad (\\frx/\\fry/\\frz/\\fax/\\fscx/\\fscy/\\org)",
        "Color Eyedropper (I)",
        "Toggle Typesetting Guides (G)",
        "Toggle Visual Typesetting Tool Help",
        "Play video",
        "Play current line",
        "Pause / Stop video",
        "Autoscroll video to active line",
    ] {
        let _ = harness.get_by_role_and_label(egui::accesskit::Role::Button, button_label);
    }

    let _ = harness.get_by_role_and_label(egui::accesskit::Role::Slider, "Video seek bar");
    let _ = harness.get_by_role_and_label(
        egui::accesskit::Role::TextInput,
        "Video position and frame number",
    );
    let _ = harness.get_by_role_and_label(
        egui::accesskit::Role::TextInput,
        "Time of this frame relative to start and end of current subs",
    );
    let _ = harness.get_by_role_and_label(egui::accesskit::Role::ComboBox, "Video zoom");
}

#[test]
fn w22_video_transport_fits_narrow_panes_without_clipping_readouts() {
    for (width, scale, locale, second) in [
        (265.0, 2.0, Locale::Vi, false),
        (265.0, 2.0, Locale::Vi, true),
        (160.0, 1.5, Locale::Vi, true),
        (240.0, 1.5, Locale::En, true),
        (294.0, 1.25, Locale::Vi, false),
        (337.0, 1.5, Locale::Vi, true),
        (553.0, 1.25, Locale::Vi, false),
        (596.0, 1.5, Locale::Vi, true),
        (760.0, 1.0, Locale::En, true),
    ] {
        check_transport(width, scale, locale, second);
    }
}

fn check_transport(width: f32, scale: f32, locale: Locale, second: bool) {
    use egui::accesskit::Role;
    use std::cell::Cell;
    use std::rc::Rc;

    let mut st = VideoPanelState::new(1920, 1080);
    st.second_sub_switch_visible = second;
    st.active_line_start_ms = 1_803_456;
    st.active_line_end_ms = 1_811_567;
    st.request_seek_focus = true;
    st.zoom_mode = ui_video::ZoomMode::Fixed;
    st.zoom_tenths = 375;
    let sup = DummySupplier {
        rgba: vec![40; 64 * 36 * 4],
    };
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    let mut pb = PlaybackController::new(tc, 240, vec![0, 24], PlaybackConfig::default());
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(locale);
    let labels = cat.clone();
    let pane = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(width, 278.0));
    let transport = Rc::new(Cell::new(egui::Rect::NOTHING));
    let bar = Rc::clone(&transport);
    let frame = Rc::new(Cell::new(0));
    let current = Rc::clone(&frame);
    let mut init = false;
    let mut h = Harness::builder()
        .with_size(pane.size())
        .with_pixels_per_point(scale)
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let fonts = ui_theme::FontConfig::default();
            if !init {
                ui.ctx().set_fonts(ui_theme::build_font_definitions(&fonts));
                init = true;
            }
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(pane));
            child.set_clip_rect(pane);
            child.set_style(ui_theme::build_style(&pal, true, &fonts));
            let _ = show_video_panel(&mut child, &mut st, &sup, &mut pb, &ZeroClock, &pal, &cat);
            bar.set(st.seek_transport_rect.expect("transport"));
            current.set(pb.current_frame());
        });
    h.run_steps(3);
    let rect = |role, key| {
        h.get_by_role_and_label(role, labels.get(key).expect("label"))
            .rect()
    };
    let time = rect(Role::TextInput, "vid-pos-frame-tip");
    let offset = rect(Role::TextInput, "vid-offset-subs-tip");
    let zoom = rect(Role::ComboBox, "vid-zoom-tip");
    let speed = rect(Role::ComboBox, "menu-playback-speed");
    let play = rect(Role::Button, "vid-play-tip");
    assert_readouts_fit(&h, time, offset, width, scale);
    for r in [time, offset, zoom, speed, play] {
        assert!(
            pane.expand(0.5).contains_rect(r) && transport.get().expand(0.5).contains_rect(r),
            "{width}pt {scale}x: {r:?} outside {:?}",
            transport.get()
        );
    }
    assert!(!time.intersects(offset) && !zoom.intersects(speed));
    if width > 700.0 {
        assert!(
            (play.center().y - zoom.center().y).abs() < 0.6
                && (time.center().y - speed.center().y).abs() < 0.6
        );
    }
    h.key_press(egui::Key::ArrowRight);
    h.run_steps(2);
    assert_eq!(frame.get(), 1, "keyboard seek");
    if second {
        h.get_by_label(labels.get("vid-second-sub-main").expect("Main"))
            .click();
        h.run_steps(2);
        let switched = h
            .get_by_label(labels.get("vid-second-sub-second").expect("2nd"))
            .rect();
        assert!(pane.expand(0.5).contains_rect(switched));
    }
    assert_eq!(
        h.get_by_role_and_label(Role::ComboBox, labels.get("vid-zoom-tip").expect("Zoom"))
            .rect(),
        zoom,
        "transport moved"
    );
}

fn assert_readouts_fit(h: &Harness, time: egui::Rect, offset: egui::Rect, width: f32, scale: f32) {
    let text_width = |s: &str| {
        h.ctx.fonts_mut(|f| {
            f.layout_no_wrap(
                s.to_owned(),
                egui::FontId::proportional(11.0),
                egui::Color32::WHITE,
            )
            .size()
            .x
        })
    };
    let offset_padding = if offset.width() < 168.0 { 4.0 } else { 12.0 };
    for (field, sample, padding) in [
        (time, "0:00:00.000 - 0", 12.0),
        (time, "1:59:59.999 - ~123456", 12.0),
        (offset, "-1803456ms; -1811567ms", offset_padding),
        (offset, "+1803456ms; +1811567ms", offset_padding),
    ] {
        assert!(
            field.width() >= text_width(sample) + padding,
            "{width}pt {scale}x: {sample} needs {}pt, got {field:?}",
            text_width(sample) + padding
        );
    }
}
