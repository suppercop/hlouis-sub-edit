//! Aegisub "Use Dummy Video" configuration dialog.

use egui::{Color32, ComboBox, CornerRadius, DragValue, Margin, Rect, StrokeKind, Ui, Vec2};
use i18n_catalog::Catalog;

/// Configuration produced by [`show_dummy_video_dialog`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DummyVideoConfig {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub frame_count: u32,
    pub color_rgb: [u8; 3],
    pub checkerboard: bool,
}

impl Default for DummyVideoConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps: 24_000.0 / 1_001.0,
            frame_count: 4_000,
            color_rgb: [47, 165, 254],
            checkerboard: true,
        }
    }
}

impl DummyVideoConfig {
    /// Returns a clamped copy with valid resolution, FPS, and frame count bounds.
    #[must_use]
    pub fn clamped(self) -> Self {
        let fps = if self.fps.is_finite() {
            self.fps.clamp(1.0, 240.0)
        } else {
            24_000.0 / 1_001.0
        };
        Self {
            width: self.width.clamp(64, 7680),
            height: self.height.clamp(64, 4320),
            fps,
            frame_count: self.frame_count.clamp(1, 1_000_000),
            color_rgb: self.color_rgb,
            checkerboard: self.checkerboard,
        }
    }

    /// Formats the resulting video duration (`frame_count / fps`) as `H:MM:SS.cs`.
    #[must_use]
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub fn resulting_hms(self) -> String {
        let clamped = self.clamped();
        let total_cs = ((f64::from(clamped.frame_count) / clamped.fps) * 100.0)
            .round()
            .clamp(0.0, f64::from(u32::MAX)) as u64;
        let cs = total_cs % 100;
        let all_secs = total_cs / 100;
        let s = all_secs % 60;
        let all_mins = all_secs / 60;
        let m = all_mins % 60;
        let h = all_mins / 60;
        format!("{h}:{m:02}:{s:02}.{cs:02}")
    }

    /// Alternate shade used for odd checkerboard tiles while keeping hue legible.
    #[must_use]
    pub const fn checker_alt_rgb(rgb: [u8; 3]) -> [u8; 3] {
        let luma = (rgb[0] as u16 + rgb[1] as u16 + rgb[2] as u16) / 3;
        if luma > 128 {
            [
                rgb[0].saturating_sub(28),
                rgb[1].saturating_sub(28),
                rgb[2].saturating_sub(28),
            ]
        } else {
            [
                rgb[0].saturating_add(28),
                rgb[1].saturating_add(28),
                rgb[2].saturating_add(28),
            ]
        }
    }
}

/// Persistent UI state for the Dummy Video dialog.
#[derive(Debug, Clone, Default)]
pub struct DummyVideoDialogState {
    pub config: DummyVideoConfig,
    res_key: Option<(u32, u32, i18n_catalog::Locale)>,
    res_label_buf: String,
    fps_key: Option<u64>,
    fps_label_buf: String,
    dur_key: Option<(u32, u64, i18n_catalog::Locale)>,
    dur_hms_buf: String,
    dur_msg_buf: String,
}

impl PartialEq for DummyVideoDialogState {
    fn eq(&self, other: &Self) -> bool {
        self.config == other.config
    }
}

/// Outcome emitted by [`show_dummy_video_dialog`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DummyVideoAction {
    None,
    Apply(DummyVideoConfig),
    Cancel,
}

const RES_PRESETS: &[(u32, u32, &str, &str)] = &[
    (
        640,
        480,
        "dlg-dummy-preset-sd-full",
        "640×480 (SD fullscreen)",
    ),
    (
        704,
        480,
        "dlg-dummy-preset-sd-ana",
        "704×480 (SD anamorphic)",
    ),
    (
        640,
        360,
        "dlg-dummy-preset-sd-wide360",
        "640×360 (SD widescreen)",
    ),
    (
        704,
        396,
        "dlg-dummy-preset-sd-wide396",
        "704×396 (SD widescreen)",
    ),
    (
        640,
        352,
        "dlg-dummy-preset-sd-mod352",
        "640×352 (SD widescreen MOD16)",
    ),
    (
        704,
        400,
        "dlg-dummy-preset-sd-mod400",
        "704×400 (SD widescreen MOD16)",
    ),
    (
        1024,
        576,
        "dlg-dummy-preset-superpal",
        "1024×576 (SuperPAL widescreen)",
    ),
    (1280, 720, "dlg-dummy-preset-720p", "1280×720 (HD 720p)"),
    (
        1920,
        1080,
        "dlg-dummy-preset-1080p",
        "1920×1080 (FHD 1080p)",
    ),
    (
        2560,
        1440,
        "dlg-dummy-preset-1440p",
        "2560×1440 (QHD 1440p)",
    ),
    (
        3840,
        2160,
        "dlg-dummy-preset-4k",
        "3840×2160 (4K UHD 2160p)",
    ),
    (
        1080,
        1920,
        "dlg-dummy-preset-vertical",
        "1080×1920 (FHD vertical)",
    ),
];

const FPS_PRESETS: &[(f64, &str)] = &[
    (24_000.0 / 1_001.0, "23.976"),
    (24.0, "24.000"),
    (25.0, "25.000"),
    (30_000.0 / 1_001.0, "29.970"),
    (30.0, "30.000"),
    (60_000.0 / 1_001.0, "59.940"),
    (60.0, "60.000"),
];

fn fill_res_preset_label(cfg: DummyVideoConfig, catalog: &Catalog, out: &mut String) {
    use std::fmt::Write as _;
    out.clear();
    for &(w, h, key, fallback) in RES_PRESETS {
        if cfg.width == w && cfg.height == h {
            out.push_str(catalog.get(key).unwrap_or(fallback));
            return;
        }
    }
    let _ = write!(out, "{}x{}", cfg.width, cfg.height);
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn paint_preview_swatch(ui: &mut Ui, cfg: DummyVideoConfig) {
    let clamped = cfg.clamped();
    let aspect = (f64::from(clamped.width) / f64::from(clamped.height)) as f32;
    let max_w = 104.0_f32;
    let max_h = 58.0_f32;
    let (pw, ph) = if aspect >= max_w / max_h {
        (max_w, (max_w / aspect).max(20.0))
    } else {
        ((max_h * aspect).max(28.0), max_h)
    };
    let (rect, _) = ui.allocate_exact_size(Vec2::new(max_w, max_h), egui::Sense::hover());
    let ppp = ui.ctx().pixels_per_point();
    let box_rect = ui_theme::snap_rect_px(
        Rect::from_center_size(rect.center(), Vec2::new(pw, ph)),
        ppp,
    );
    if !ui.is_rect_visible(box_rect) {
        return;
    }
    let painter = ui.painter();
    let base = Color32::from_rgb(
        clamped.color_rgb[0],
        clamped.color_rgb[1],
        clamped.color_rgb[2],
    );
    painter.rect_filled(box_rect, CornerRadius::same(2), base);
    if clamped.checkerboard {
        let alt_rgb = DummyVideoConfig::checker_alt_rgb(clamped.color_rgb);
        let alt = Color32::from_rgb(alt_rgb[0], alt_rgb[1], alt_rgb[2]);
        let cell = 8.0_f32;
        let cols = (pw / cell).ceil() as usize;
        let rows = (ph / cell).ceil() as usize;
        let clipped = painter.with_clip_rect(ui.painter().clip_rect().intersect(box_rect));
        for r in 0..rows {
            for c in 0..cols {
                if (r + c) % 2 == 1 {
                    let x0 = box_rect.left() + c as f32 * cell;
                    let y0 = box_rect.top() + r as f32 * cell;
                    let tile = Rect::from_min_max(
                        egui::pos2(x0, y0),
                        egui::pos2(
                            (x0 + cell).min(box_rect.right()),
                            (y0 + cell).min(box_rect.bottom()),
                        ),
                    );
                    clipped.rect_filled(tile, CornerRadius::ZERO, alt);
                }
            }
        }
    }
    painter.rect_stroke(
        box_rect,
        CornerRadius::same(2),
        ui.visuals().widgets.noninteractive.bg_stroke,
        StrokeKind::Inside,
    );
    let hud_colors = crate::hud::hud_colors_from_visuals(ui.visuals());
    crate::hud::paint_visuals_elevation_edges(painter, box_rect, &hud_colors, 0, 2.0);
}

fn render_dummy_res_and_fps(ui: &mut Ui, state: &mut DummyVideoDialogState, catalog: &Catalog) {
    let config = &mut state.config;
    let res_lbl = catalog.get("dlg-dummy-resolution").unwrap_or("Resolution:");
    let fps_lbl = catalog.get("dlg-dummy-fps").unwrap_or("Frame rate (fps):");

    let res_lbl_r = ui.label(res_lbl);
    let rkey = (config.width, config.height, catalog.locale());
    if state.res_key != Some(rkey) {
        fill_res_preset_label(*config, catalog, &mut state.res_label_buf);
        state.res_key = Some(rkey);
    }
    ui.horizontal(|ui| {
        ComboBox::from_id_salt("dummy_res_preset")
            .width(245.0)
            .selected_text(state.res_label_buf.as_str())
            .show_ui(ui, |ui| {
                for &(w, h, key, fallback) in RES_PRESETS {
                    let lbl = catalog.get(key).unwrap_or(fallback);
                    let selected = config.width == w && config.height == h;
                    if ui.selectable_label(selected, lbl).clicked() {
                        config.width = w;
                        config.height = h;
                    }
                }
            })
            .response
            .labelled_by(res_lbl_r.id);
        ui.add(
            DragValue::new(&mut config.width)
                .range(64..=7680)
                .speed(4.0),
        )
        .labelled_by(res_lbl_r.id);
        ui.label("×");
        ui.add(
            DragValue::new(&mut config.height)
                .range(64..=4320)
                .speed(4.0),
        )
        .labelled_by(res_lbl_r.id);
    });
    ui.end_row();

    let fps_lbl_r = ui.label(fps_lbl);
    let fkey = config.fps.to_bits();
    if state.fps_key != Some(fkey) {
        use std::fmt::Write as _;
        state.fps_label_buf.clear();
        let _ = write!(state.fps_label_buf, "{:.3}", config.fps);
        state.fps_key = Some(fkey);
    }
    ui.horizontal(|ui| {
        ComboBox::from_id_salt("dummy_fps_preset")
            .width(92.0)
            .selected_text(state.fps_label_buf.as_str())
            .show_ui(ui, |ui| {
                for &(fps_val, fps_txt) in FPS_PRESETS {
                    let selected = (config.fps - fps_val).abs() < 0.002;
                    if ui.selectable_label(selected, fps_txt).clicked() {
                        config.fps = fps_val;
                    }
                }
            })
            .response
            .labelled_by(fps_lbl_r.id);
        ui.add(
            DragValue::new(&mut config.fps)
                .range(1.0..=240.0)
                .speed(0.05)
                .fixed_decimals(3),
        )
        .labelled_by(fps_lbl_r.id);
    });
    ui.end_row();
}

fn render_dummy_video_grid(ui: &mut Ui, state: &mut DummyVideoDialogState, catalog: &Catalog) {
    let dur_lbl = catalog
        .get("dlg-dummy-duration")
        .unwrap_or("Duration (frames):");
    let color_lbl = catalog.get("dlg-dummy-color").unwrap_or("Color:");
    let chk_lbl = catalog
        .get("dlg-dummy-checkerboard")
        .unwrap_or("Checkerboard pattern");
    let preview_lbl = catalog.get("dlg-dummy-preview").unwrap_or("Preview:");

    egui::Grid::new("dummy_video_form_grid")
        .num_columns(2)
        .spacing([10.0, 7.0])
        .show(ui, |ui| {
            render_dummy_res_and_fps(ui, state, catalog);

            let dur_lbl_r = ui.label(dur_lbl);
            ui.vertical(|ui| {
                ui.add(
                    DragValue::new(&mut state.config.frame_count)
                        .range(1..=1_000_000)
                        .speed(10.0),
                )
                .labelled_by(dur_lbl_r.id);
                let dkey = (
                    state.config.frame_count,
                    state.config.fps.to_bits(),
                    catalog.locale(),
                );
                if state.dur_key != Some(dkey) {
                    use std::fmt::Write as _;
                    let clamped = state.config.clamped();
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let total_cs = ((f64::from(clamped.frame_count) / clamped.fps) * 100.0)
                        .round()
                        .clamp(0.0, f64::from(u32::MAX)) as u64;
                    let cs = total_cs % 100;
                    let all_secs = total_cs / 100;
                    let s = all_secs % 60;
                    let all_mins = all_secs / 60;
                    let m = all_mins % 60;
                    let h = all_mins / 60;
                    state.dur_hms_buf.clear();
                    let _ = write!(state.dur_hms_buf, "{h}:{m:02}:{s:02}.{cs:02}");
                    state.dur_msg_buf.clear();
                    if !catalog.format_into(
                        "dlg-dummy-duration-hms",
                        &[("hms", state.dur_hms_buf.as_str())],
                        &mut state.dur_msg_buf,
                    ) {
                        state.dur_msg_buf.clear();
                        let _ = write!(
                            state.dur_msg_buf,
                            "Resulting duration: {}",
                            state.dur_hms_buf
                        );
                    }
                    state.dur_key = Some(dkey);
                }
                ui.small(state.dur_msg_buf.as_str());
            });
            ui.end_row();

            ui.label(color_lbl);
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    let color_resp = ui_theme::exact_color_edit_button_srgb_localized(
                        ui,
                        "dummy_vid_color",
                        &mut state.config.color_rgb,
                        catalog,
                    );
                    let a11y_lbl = catalog
                        .get("dlg-dummy-color-a11y")
                        .unwrap_or("Dummy video color");
                    let [cr, cg, cb] = state.config.color_rgb;
                    color_resp.widget_info(|| {
                        let mut info = egui::WidgetInfo::labeled(
                            egui::Role::ColorWell,
                            ui.is_enabled(),
                            a11y_lbl,
                        );
                        info.current_text_value = Some(format!("#{cr:02x}{cg:02x}{cb:02x}ff"));
                        info
                    });
                    ui.add_space(4.0);
                    ui.checkbox(&mut state.config.checkerboard, chk_lbl);
                });
                ui.add_space(12.0);
                ui.vertical(|ui| {
                    ui.small(preview_lbl);
                    paint_preview_swatch(ui, state.config);
                });
            });
            ui.end_row();
        });
}

/// Renders the Dummy Video options dialog into `ui`.
pub fn show_dummy_video_dialog(
    ui: &mut Ui,
    state: &mut DummyVideoDialogState,
    catalog: &Catalog,
) -> DummyVideoAction {
    let mut action = DummyVideoAction::None;

    egui::Frame::NONE
        .inner_margin(Margin::symmetric(2, 2))
        .show(ui, |ui| {
            crate::hud::cyber_card_visuals(ui, "", |ui| {
                render_dummy_video_grid(ui, state, catalog);
            });

            ui.add_space(6.0);

            let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
            let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
            let [ok_c, cancel_c] = ui_theme::dialog_footer_buttons(
                ui,
                [(ok_lbl, true, true), (cancel_lbl, true, false)],
            );
            if ok_c {
                state.config = state.config.clamped();
                action = DummyVideoAction::Apply(state.config);
            } else if cancel_c {
                action = DummyVideoAction::Cancel;
            }
        });

    action
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p1_6_dummy_video_label_caches_populate_and_partial_eq_ignores_caches() {
        let mut state = DummyVideoDialogState::default();
        let reference = state.clone();
        let catalog = i18n_catalog::Catalog::for_locale(i18n_catalog::Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(440.0, 320.0));
        for _ in 0..2 {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    let _ = show_dummy_video_dialog(ui, &mut state, &catalog);
                },
            );
            out.textures_delta.clear();
        }
        assert!(state.res_key.is_some());
        assert!(state.fps_key.is_some());
        assert!(state.dur_key.is_some());
        assert_ne!(state.res_label_buf, "");
        assert_ne!(state.fps_label_buf, "");
        assert_ne!(state.dur_msg_buf, "");
        assert_eq!(state, reference);
    }

    #[test]
    fn dummy_video_defaults_to_1080p_and_exposes_all_12_aegisub_presets() {
        let cfg = DummyVideoConfig::default();
        assert_eq!((cfg.width, cfg.height), (1920, 1080));
        assert_eq!(RES_PRESETS.len(), 12);
        assert_eq!((RES_PRESETS[0].0, RES_PRESETS[0].1), (640, 480));
        assert_eq!((RES_PRESETS[11].0, RES_PRESETS[11].1), (1080, 1920));

        let catalog = i18n_catalog::Catalog::for_locale(i18n_catalog::Locale::En);
        let mut buf = String::new();
        for &(w, h, key, fallback) in RES_PRESETS {
            let dummy = DummyVideoConfig {
                width: w,
                height: h,
                ..DummyVideoConfig::default()
            };
            fill_res_preset_label(dummy, &catalog, &mut buf);
            assert_eq!(buf, catalog.get(key).unwrap_or(fallback));
        }
    }
}
