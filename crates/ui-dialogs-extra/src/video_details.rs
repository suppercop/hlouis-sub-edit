//! Aegisub Video Details dialog (`Video -> Video Details...`) displaying resolution, aspect
//! ratio, frame count, duration, FPS/VFR status, keyframes, and YCbCr colour space.

use egui::{Grid, RichText, Ui};
use i18n_catalog::Catalog;
use script_props::YCbCrMatrix;

/// Read-only video metadata snapshot shown in the Video Details dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoDetailsInfo {
    pub source_name: String,
    pub width: u32,
    pub height: u32,
    pub frame_count: u32,
    pub duration_ms: i64,
    pub fps_label: String,
    pub keyframe_count: usize,
    pub color_space: String,
    pub ycbcr_matrix: YCbCrMatrix,
}

impl Default for VideoDetailsInfo {
    fn default() -> Self {
        Self {
            source_name: "Dummy Video".to_owned(),
            width: 1920,
            height: 1080,
            frame_count: 24_000,
            duration_ms: 1_001_000,
            fps_label: "23.976 fps (CFR 24000/1001)".to_owned(),
            keyframe_count: 1000,
            color_space: "BT.709 (TV.709)".to_owned(),
            ycbcr_matrix: YCbCrMatrix::Tv709,
        }
    }
}

impl VideoDetailsInfo {
    /// Infers the standard ITU-R YCbCr matrix from video dimensions (`>= 720p` -> `TV.709`, else `TV.601`).
    #[must_use]
    pub const fn infer_matrix_from_dimensions(width: u32, height: u32) -> YCbCrMatrix {
        if width >= 1280 || height >= 720 {
            YCbCrMatrix::Tv709
        } else {
            YCbCrMatrix::Tv601
        }
    }

    /// Formats the reduced integer aspect ratio and decimal ratio (e.g. `"16:9 (1.778)"`).
    #[must_use]
    pub fn aspect_ratio_label(&self) -> String {
        if self.width == 0 || self.height == 0 {
            return "N/A".to_owned();
        }
        let g = gcd(self.width, self.height).max(1);
        let rw = self.width / g;
        let rh = self.height / g;
        let dec = f64::from(self.width) / f64::from(self.height);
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
}

const fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

/// Renders the Video Details dialog into `ui`. Returns `true` when Close is clicked.
pub fn show_video_details(ui: &mut Ui, info: &VideoDetailsInfo, catalog: &Catalog) -> bool {
    ui.label(
        RichText::new(
            catalog
                .get("dlg-vdetails-heading")
                .unwrap_or("Loaded Video Properties"),
        )
        .strong(),
    );
    ui.separator();

    Grid::new("hlouis_video_details_grid")
        .num_columns(2)
        .spacing([14.0, 6.0])
        .striped(true)
        .show(ui, |ui| {
            ui.label(
                RichText::new(catalog.get("dlg-vdetails-source").unwrap_or("Source:")).strong(),
            );
            ui.label(&info.source_name);
            ui.end_row();

            ui.label(
                RichText::new(
                    catalog
                        .get("dlg-vdetails-resolution")
                        .unwrap_or("Resolution:"),
                )
                .strong(),
            );
            ui.label(format!("{} x {}", info.width, info.height));
            ui.end_row();

            ui.label(
                RichText::new(
                    catalog
                        .get("dlg-vdetails-aspect-ratio")
                        .unwrap_or("Aspect Ratio:"),
                )
                .strong(),
            );
            ui.label(info.aspect_ratio_label());
            ui.end_row();

            ui.label(
                RichText::new(
                    catalog
                        .get("dlg-vdetails-framerate")
                        .unwrap_or("Frame Rate:"),
                )
                .strong(),
            );
            ui.label(&info.fps_label);
            ui.end_row();

            ui.label(
                RichText::new(
                    catalog
                        .get("dlg-vdetails-frames-duration")
                        .unwrap_or("Frames / Duration:"),
                )
                .strong(),
            );
            let frames_str = info.frame_count.to_string();
            let dur_str = info.duration_label();
            let mut frames_line = String::new();
            if !catalog.format_into(
                "dlg-vdetails-frames-value",
                &[("frames", &frames_str), ("duration", &dur_str)],
                &mut frames_line,
            ) {
                frames_line = format!("{frames_str} frames ({dur_str})");
            }
            ui.label(frames_line);
            ui.end_row();

            ui.label(
                RichText::new(
                    catalog
                        .get("dlg-vdetails-keyframes")
                        .unwrap_or("Keyframes:"),
                )
                .strong(),
            );
            ui.label(format!("{}", info.keyframe_count));
            ui.end_row();

            ui.label(
                RichText::new(
                    catalog
                        .get("dlg-vdetails-color-space")
                        .unwrap_or("Colour Space:"),
                )
                .strong(),
            );
            ui.label(&info.color_space);
            ui.end_row();

            ui.label(
                RichText::new(catalog.get("dlg-vdetails-ycbcr").unwrap_or("YCbCr Matrix:"))
                    .strong(),
            );
            ui.label(info.ycbcr_matrix.as_str());
            ui.end_row();
        });

    let close_lbl = catalog.get("btn-close").unwrap_or("Close");
    ui_theme::dialog_footer_buttons(ui, [(close_lbl, true, true)])[0]
}
