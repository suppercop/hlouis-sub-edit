//! Aegisub Video Details dialog (`Video -> Show Video Details`) displaying the 9 core
//! Aegisub properties in selectable read-only boxes plus technical stream diagnostics.

use egui::{Grid, TextEdit, Ui};
use i18n_catalog::Catalog;
use script_props::YCbCrMatrix;
use std::fmt::Write as _;

/// Read-only video metadata snapshot shown in the Video Details dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoDetailsInfo {
    pub source_name: String,
    pub width: u32,
    pub height: u32,
    /// Upright, square-pixel script canvas; width/height above remain coded.
    pub display_size: Option<(u32, u32)>,
    pub frame_count: u32,
    pub duration_ms: i64,
    pub fps_label: String,
    pub keyframe_count: usize,
    pub color_space: String,
    pub ycbcr_matrix: YCbCrMatrix,
    pub actual_color_matrix: String,
    pub forced_color_matrix: String,
    pub actual_color_range: String,
    pub forced_color_range: String,
    pub decoder_name: String,
    pub codec_name: String,
    pub pixel_format: String,
    pub color_primaries_transfer: String,
    pub hdr_mode_label: String,
}

impl Default for VideoDetailsInfo {
    fn default() -> Self {
        Self {
            source_name: "Dummy Video".to_owned(),
            width: 1920,
            height: 1080,
            display_size: None,
            frame_count: 24_000,
            duration_ms: 1_001_000,
            fps_label: "23.976".to_owned(),
            keyframe_count: 1000,
            color_space: "BT.709 (TV.709)".to_owned(),
            ycbcr_matrix: YCbCrMatrix::Tv709,
            actual_color_matrix: "BT.709".to_owned(),
            forced_color_matrix: "BT.709".to_owned(),
            actual_color_range: "Limited".to_owned(),
            forced_color_range: "Limited".to_owned(),
            decoder_name: "BestSource".to_owned(),
            codec_name: "N/A".to_owned(),
            pixel_format: "N/A".to_owned(),
            color_primaries_transfer: "BT.709 / BT.709".to_owned(),
            hdr_mode_label: "Auto".to_owned(),
        }
    }
}

impl VideoDetailsInfo {
    /// An empty target means "no conversion"; the literal ASS value "None"
    /// is an explicit author choice and must not stand for missing video tags.
    #[must_use]
    pub const fn ass_matrix_target(&self) -> &'static str {
        match self.ycbcr_matrix {
            YCbCrMatrix::None => "",
            known => known.as_str(),
        }
    }

    /// Infers the standard ITU-R YCbCr matrix from video dimensions (`>= 720p` -> `TV.709`, else `TV.601`).
    #[must_use]
    pub const fn infer_matrix_from_dimensions(width: u32, height: u32) -> YCbCrMatrix {
        if width >= 1280 || height >= 720 {
            YCbCrMatrix::Tv709
        } else {
            YCbCrMatrix::Tv601
        }
    }

    /// Formats the reduced integer aspect ratio (e.g. `"16:9"`).
    #[must_use]
    pub fn short_aspect_label(&self) -> String {
        let (w, h) = self.display_size.unwrap_or((self.width, self.height));
        if w == 0 || h == 0 {
            return "N/A".to_owned();
        }
        let g = gcd(w, h).max(1);
        let rw = w / g;
        let rh = h / g;
        format!("{rw}:{rh}")
    }

    /// Formats the reduced integer aspect ratio and decimal ratio (e.g. `"16:9 (1.778)"`).
    #[must_use]
    pub fn aspect_ratio_label(&self) -> String {
        let (w, h) = self.display_size.unwrap_or((self.width, self.height));
        if w == 0 || h == 0 {
            return "N/A".to_owned();
        }
        let g = gcd(w, h).max(1);
        let rw = w / g;
        let rh = h / g;
        let dec = f64::from(w) / f64::from(h);
        format!("{rw}:{rh} ({dec:.3})")
    }

    /// Formats total duration as `HH:MM:SS.mmm`.
    #[must_use]
    pub fn duration_label(&self) -> String {
        let ms = self.duration_ms.max(0).cast_unsigned();
        let total_s = ms / 1_000;
        let rem_ms = ms % 1_000;
        let h = total_s / 3_600;
        let m = (total_s % 3_600) / 60;
        let s = total_s % 60;
        format!("{h:02}:{m:02}:{s:02}.{rem_ms:03}")
    }

    /// Formats total duration in Aegisub Video Details style (`H:MM:SS.mmm`).
    #[must_use]
    pub fn short_duration_label(&self) -> String {
        let ms = self.duration_ms.max(0).cast_unsigned();
        let total_s = ms / 1_000;
        let rem_ms = ms % 1_000;
        let h = total_s / 3_600;
        let m = (total_s % 3_600) / 60;
        let s = total_s % 60;
        format!("{h}:{m:02}:{s:02}.{rem_ms:03}")
    }
}

const fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

fn readonly_detail_row(ui: &mut Ui, label: &str, value: &str, field_w: f32) {
    let lbl = ui.label(label);
    let mut ro = value;
    ui.add(
        TextEdit::singleline(&mut ro)
            .desired_width(field_w)
            .clip_text(true),
    )
    .labelled_by(lbl.id)
    .on_hover_text(value);
    ui.end_row();
}

fn readonly_wrapped_detail_row(ui: &mut Ui, label: &str, value: &str, field_w: f32) {
    let lbl = ui.label(label);
    let mut ro = value;
    ui.add(
        TextEdit::multiline(&mut ro)
            .desired_width(field_w)
            .desired_rows(1),
    )
    .labelled_by(lbl.id)
    .on_hover_text(value);
    ui.end_row();
}

fn non_empty_or<'a>(primary: &'a str, fallback: &'a str) -> &'a str {
    if primary.is_empty() {
        fallback
    } else {
        primary
    }
}

fn format_resolution_label(info: &VideoDetailsInfo) -> String {
    let (w, h) = info.display_size.unwrap_or((info.width, info.height));
    if w == 0 || h == 0 || info.width == 0 || info.height == 0 {
        return "N/A".to_owned();
    }
    let aspect = info.short_aspect_label();
    if (w, h) == (info.width, info.height) {
        format!("{w}x{h} ({aspect})")
    } else {
        format!("{}x{} → {w}x{h} ({aspect})", info.width, info.height)
    }
}

fn format_length_label(info: &VideoDetailsInfo, catalog: &Catalog) -> String {
    let frames_str = info.frame_count.to_string();
    let dur_str = info.short_duration_label();
    let mut length_buf = String::with_capacity(40);
    if !catalog.format_into(
        "dlg-vdetails-frames-value",
        &[("frames", &frames_str), ("duration", &dur_str)],
        &mut length_buf,
    ) {
        let _ = write!(length_buf, "{frames_str} frames ({dur_str})");
    }
    length_buf
}

fn paint_video_details_core_group(
    ui: &mut Ui,
    info: &VideoDetailsInfo,
    catalog: &Catalog,
    field_w: f32,
) {
    let res_buf = format_resolution_label(info);
    let length_buf = format_length_label(info, catalog);
    let actual_matrix = non_empty_or(&info.actual_color_matrix, info.ycbcr_matrix.as_str());
    let forced_matrix = non_empty_or(&info.forced_color_matrix, actual_matrix);
    let actual_range = non_empty_or(
        &info.actual_color_range,
        catalog.get("dlg-video-color-unknown").unwrap_or("Unknown"),
    );
    let forced_range = non_empty_or(&info.forced_color_range, actual_range);
    let decoder = non_empty_or(&info.decoder_name, "N/A");

    let rows = [
        (
            "dlg-vdetails-filename",
            "File name:",
            info.source_name.as_str(),
        ),
        ("dlg-vdetails-fps", "FPS:", info.fps_label.as_str()),
        if info
            .display_size
            .is_some_and(|d| d != (info.width, info.height))
        {
            (
                "dlg-vdetails-coded-display",
                "Coded → display:",
                res_buf.as_str(),
            )
        } else {
            ("dlg-vdetails-resolution", "Resolution:", res_buf.as_str())
        },
        ("dlg-vdetails-length", "Length:", length_buf.as_str()),
        (
            "dlg-vdetails-actual-matrix",
            "Actual color matrix:",
            actual_matrix,
        ),
        (
            "dlg-vdetails-forced-matrix",
            "Forced color matrix:",
            forced_matrix,
        ),
        (
            "dlg-vdetails-actual-range",
            "Actual color range:",
            actual_range,
        ),
        (
            "dlg-vdetails-forced-range",
            "Forced color range:",
            forced_range,
        ),
        ("dlg-vdetails-decoder", "Decoder:", decoder),
    ];

    Grid::new("hlouis_video_details_core_grid")
        .num_columns(2)
        .spacing([10.0, 5.0])
        .show(ui, |ui| {
            for (idx, (key, fallback, value)) in rows.into_iter().enumerate() {
                if idx == 0 {
                    readonly_wrapped_detail_row(
                        ui,
                        catalog.get(key).unwrap_or(fallback),
                        value,
                        field_w,
                    );
                } else {
                    readonly_detail_row(ui, catalog.get(key).unwrap_or(fallback), value, field_w);
                }
            }
        });
}

fn paint_video_details_tech_group(
    ui: &mut Ui,
    info: &VideoDetailsInfo,
    catalog: &Catalog,
    field_w: f32,
) {
    let mut kf_buf = String::with_capacity(24);
    if info.keyframe_count == 0 {
        kf_buf.push_str(catalog.get("dlg-vdetails-kf-none").unwrap_or("None"));
    } else {
        let kf_str = info.keyframe_count.to_string();
        if !catalog.format_into(
            "dlg-vdetails-kf-summary",
            &[("count", &kf_str)],
            &mut kf_buf,
        ) {
            let _ = write!(kf_buf, "{kf_str} keyframes");
        }
    }
    let primaries_transfer = if info.color_primaries_transfer.is_empty() {
        info.color_space.as_str()
    } else {
        info.color_primaries_transfer.as_str()
    };
    Grid::new("hlouis_video_details_tech_grid")
        .num_columns(2)
        .spacing([10.0, 5.0])
        .show(ui, |ui| {
            let na_lbl = catalog.get("dlg-vdetails-na").unwrap_or("N/A");
            let auto_lbl = catalog.get("dlg-vdetails-auto").unwrap_or("Auto");
            readonly_detail_row(
                ui,
                catalog.get("dlg-vdetails-codec").unwrap_or("Codec:"),
                if info.codec_name.is_empty() {
                    na_lbl
                } else {
                    &info.codec_name
                },
                field_w,
            );
            readonly_detail_row(
                ui,
                catalog
                    .get("dlg-vdetails-pixel-format")
                    .unwrap_or("Pixel format:"),
                if info.pixel_format.is_empty() {
                    na_lbl
                } else {
                    &info.pixel_format
                },
                field_w,
            );
            readonly_detail_row(
                ui,
                catalog
                    .get("dlg-vdetails-color-transfer")
                    .unwrap_or("Color primaries / transfer:"),
                primaries_transfer,
                field_w,
            );
            readonly_detail_row(
                ui,
                catalog.get("dlg-vdetails-hdr").unwrap_or("HDR mode:"),
                if info.hdr_mode_label.is_empty() {
                    auto_lbl
                } else {
                    &info.hdr_mode_label
                },
                field_w,
            );
            readonly_detail_row(
                ui,
                catalog
                    .get("dlg-vdetails-keyframes")
                    .unwrap_or("Keyframes:"),
                &kf_buf,
                field_w,
            );
        });
}

/// Renders the Video Details dialog into `ui`. Returns `true` when `OK` is clicked or Escape/Enter pressed.
pub fn show_video_details(ui: &mut Ui, info: &VideoDetailsInfo, catalog: &Catalog) -> bool {
    let popup_was_open = egui::Popup::is_any_open(ui.ctx());

    let video_title = catalog.get("dlg-vdetails-group-video").unwrap_or("Video");
    crate::hud::cyber_card_visuals(ui, video_title, |ui| {
        crate::hud::cyber_well_visuals(ui, |ui| {
            let inner_field_w = (ui.available_width() - 165.0).max(140.0);
            paint_video_details_core_group(ui, info, catalog, inner_field_w);
        });
    });

    ui.add_space(6.0);
    let tech_title = catalog
        .get("dlg-vdetails-group-tech")
        .unwrap_or("Technical Details");
    crate::hud::cyber_card_visuals(ui, tech_title, |ui| {
        crate::hud::cyber_well_visuals(ui, |ui| {
            let inner_field_w = (ui.available_width() - 165.0).max(140.0);
            paint_video_details_tech_group(ui, info, catalog, inner_field_w);
        });
    });

    ui.add_space(6.0);
    let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
    let ok_clicked = ui_theme::dialog_footer_buttons(ui, [(ok_lbl, true, true)])[0];
    let key_close = !ok_clicked
        && (ui_theme::modal::consume_dialog_key(ui, popup_was_open, egui::Key::Enter)
            || ui_theme::modal::consume_dialog_key(ui, popup_was_open, egui::Key::Escape));
    ok_clicked || key_close
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;
    use i18n_catalog::Locale;

    #[test]
    fn w23_sar_details_distinguish_coded_from_display() {
        let mut info = VideoDetailsInfo {
            width: 720,
            height: 576,
            display_size: Some((1024, 576)),
            ..VideoDetailsInfo::default()
        };
        assert_eq!(format_resolution_label(&info), "720x576 → 1024x576 (16:9)");
        info.display_size = Some((576, 1024));
        assert_eq!(format_resolution_label(&info), "720x576 → 576x1024 (9:16)");
        info.display_size = None;
        assert_eq!(format_resolution_label(&info), "720x576 (5:4)");
    }

    #[test]
    fn video_details_renders_nine_aegisub_fields_and_ok_footer() {
        let info = VideoDetailsInfo {
            source_name: "sample_clip.mkv".to_owned(),
            width: 1920,
            height: 1080,
            display_size: None,
            frame_count: 35751,
            duration_ms: 1_491_073,
            fps_label: "23.976".to_owned(),
            keyframe_count: 312,
            color_space: "BT.709 (TV.709)".to_owned(),
            ycbcr_matrix: YCbCrMatrix::Tv709,
            actual_color_matrix: "BT.709".to_owned(),
            forced_color_matrix: "BT.709".to_owned(),
            actual_color_range: "Limited".to_owned(),
            forced_color_range: "Limited".to_owned(),
            decoder_name: "BestSource".to_owned(),
            codec_name: "hevc".to_owned(),
            pixel_format: "yuv420p10le".to_owned(),
            color_primaries_transfer: "BT.709 / BT.709".to_owned(),
            hdr_mode_label: "Auto".to_owned(),
        };
        let cat = Catalog::for_locale(Locale::En);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut inited = false;
        let closed = std::rc::Rc::new(std::cell::Cell::new(false));
        let closed_ui = closed.clone();
        let mut harness = Harness::builder()
            .with_size(egui::Vec2::new(500.0, 520.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                if show_video_details(ui, &info, &cat) {
                    closed_ui.set(true);
                }
            });
        harness.run();

        for expected_lbl in [
            "File name:",
            "FPS:",
            "Resolution:",
            "Length:",
            "Actual color matrix:",
            "Forced color matrix:",
            "Actual color range:",
            "Forced color range:",
            "Decoder:",
            "Technical Details",
        ] {
            assert!(
                harness.query_by_label(expected_lbl).is_some(),
                "missing Video Details field/group {expected_lbl:?}"
            );
        }
        assert!(
            harness
                .query_all_by_value("1920x1080 (16:9)")
                .next()
                .is_some()
        );
        assert!(
            harness
                .query_all_by_value("35751 frames (0:24:51.073)")
                .next()
                .is_some()
        );

        harness.get_by_label("OK").click();
        harness.run();
        assert!(closed.get());
    }

    #[test]
    fn n27_video_details_enter_and_escape_close_dialog() {
        let info = VideoDetailsInfo::default();
        let cat = Catalog::for_locale(Locale::En);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut inited = false;
        let closed = std::rc::Rc::new(std::cell::Cell::new(false));
        let closed_ui = closed.clone();
        let mut harness = Harness::builder()
            .with_size(egui::Vec2::new(500.0, 520.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                if show_video_details(ui, &info, &cat) {
                    closed_ui.set(true);
                }
            });
        harness.run();
        assert!(!closed.get());

        harness.key_press(egui::Key::Enter);
        harness.run();
        assert!(
            closed.get(),
            "N27(3): pressing Enter must close Video Details dialog"
        );

        closed.set(false);
        harness.key_press(egui::Key::Escape);
        harness.run();
        assert!(
            closed.get(),
            "N27(3): pressing Escape must close Video Details dialog"
        );
    }
}
