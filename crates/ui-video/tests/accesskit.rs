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
