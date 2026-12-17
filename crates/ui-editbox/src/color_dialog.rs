//! Non-overlapping Aegisub 3.5.1 floating `Select Color` dialog for `EditBox`
//! (4 `AB` channel buttons `\c`/`\2c`/`\3c`/`\4c` and `"edit/color/*"`).

use crate::{a11y, compute_non_overlapping_pos, parse_ass_colour_rgb};
use ass_core::AssStyle;
use document::DocumentController;
use edit_box_ops::{
    TextSelection, effective_state_at, is_r_reset_tag, set_alpha, set_color_with_styles,
};
use egui::{
    Color32, ColorImage, CornerRadius, Key, Pos2, Rect, RichText, Sense, Stroke, TextEdit,
    TextureHandle, TextureOptions, Ui, Vec2,
};
use i18n_catalog::Catalog;
use std::fmt::Write as _;
use theme::Palette;
use ui_theme::rgba;

/// Fixed logical dimensions of the floating `Select Color` dialog (`568 x 385 px`).
pub const COLOR_DIALOG_SIZE: Vec2 = Vec2::new(568.0, 385.0);

const SPECTRUM_2D_SIZE: usize = 210;
const BAR_1D_HEIGHT: usize = 210;
const BAR_WIDTH: f32 = 16.0;
const ALPHA_BAR_WIDTH: usize = 16;

/// Default 32-slot palette grid seeded cleanly (16 recent/custom slots + 16 ASS classic swatches).
pub const DEFAULT_RECENT_COLOR_PALETTE: [Color32; 32] = [
    Color32::from_rgb(255, 255, 255),
    Color32::from_rgb(0, 0, 0),
    Color32::from_rgb(255, 0, 0),
    Color32::from_rgb(255, 255, 0),
    Color32::from_rgb(0, 255, 0),
    Color32::from_rgb(0, 255, 255),
    Color32::from_rgb(0, 0, 255),
    Color32::from_rgb(255, 0, 255),
    Color32::from_rgb(192, 192, 192),
    Color32::from_rgb(128, 128, 128),
    Color32::from_rgb(128, 0, 0),
    Color32::from_rgb(128, 128, 0),
    Color32::from_rgb(0, 128, 0),
    Color32::from_rgb(0, 128, 128),
    Color32::from_rgb(0, 0, 128),
    Color32::from_rgb(128, 0, 128),
    Color32::from_rgb(255, 224, 128),
    Color32::from_rgb(255, 192, 203),
    Color32::from_rgb(255, 165, 0),
    Color32::from_rgb(173, 216, 230),
    Color32::from_rgb(144, 238, 144),
    Color32::from_rgb(221, 160, 221),
    Color32::from_rgb(245, 222, 179),
    Color32::from_rgb(240, 230, 140),
    Color32::from_rgb(64, 64, 64),
    Color32::from_rgb(96, 96, 96),
    Color32::from_rgb(160, 82, 45),
    Color32::from_rgb(70, 130, 180),
    Color32::from_rgb(46, 139, 87),
    Color32::from_rgb(218, 112, 214),
    Color32::from_rgb(255, 99, 71),
    Color32::from_rgb(30, 144, 255),
];

/// Aegisub 3.5.1 `Select Color` 2D spectrum / 1D bar coordinate modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SpectrumMode {
    #[default]
    HsvH,
    HsvS,
    HsvV,
    RgbR,
    RgbG,
    RgbB,
    HslL,
}

impl SpectrumMode {
    pub const ALL: [Self; 7] = [
        Self::HsvH,
        Self::HsvS,
        Self::HsvV,
        Self::RgbR,
        Self::RgbG,
        Self::RgbB,
        Self::HslL,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::HsvH => "HSV/H",
            Self::HsvS => "HSV/S",
            Self::HsvV => "HSV/V",
            Self::RgbR => "RGB/R",
            Self::RgbG => "RGB/G",
            Self::RgbB => "RGB/B",
            Self::HslL => "HSL/L",
        }
    }
}

/// Outcome produced by rendering [`ColorDialogState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ColorDialogOutcome {
    None,
    LivePreview {
        line_idx: usize,
        new_text: String,
        selection: TextSelection,
    },
    Committed {
        line_idx: usize,
        doc_slot: u8,
        rgb: [u8; 3],
        alpha: u8,
    },
    Cancelled {
        line_idx: usize,
        doc_slot: u8,
        rollback_text: String,
        rollback_sel: TextSelection,
    },
    HelpRequested,
}

#[cfg(windows)]
#[derive(Default)]
struct DesktopSamplerCell(Option<win_colour_picker::ScreenSampler>);

#[cfg(windows)]
impl Clone for DesktopSamplerCell {
    fn clone(&self) -> Self {
        Self(None)
    }
}

/// Self-contained state for the floating Aegisub-style `Select Color` window.
#[derive(Clone)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct ColorDialogState {
    pub open: bool,
    pub open_gen: u64,
    pub doc_instance_id: u64,
    pub base_commit_id: u64,
    pub last_preview_commit_id: Option<u64>,
    pub line_idx: Option<usize>,
    pub doc_slot: u8,
    pub channel: u8,
    pub spectrum_mode: SpectrumMode,
    pub eyedropper_active: bool,
    pub stale_rollback: bool,

    user_dragged: bool,
    drag_pos: Option<Pos2>,
    last_auto_pos: Option<Pos2>,
    pub last_dlg_rect: Option<Rect>,

    pub initial_rgb: [u8; 3],
    pub initial_alpha: u8,
    pub rollback_text: String,
    pub rollback_sel: TextSelection,

    /// Canonical floating-point representations (`rgb` 0..1, `hsv` h 0..360 s/v 0..1, `hsl` h 0..360 s/l 0..1).
    rgb_f: [f64; 3],
    hsv_f: [f64; 3],
    hsl_f: [f64; 3],
    pub rgb_u8: [u8; 3],
    pub alpha: u8,

    red_buf: String,
    green_buf: String,
    blue_buf: String,
    alpha_buf: String,
    ass_buf: String,
    html_buf: String,
    hsl_h_buf: String,
    hsl_s_buf: String,
    hsl_l_buf: String,
    hsv_h_buf: String,
    hsv_s_buf: String,
    hsv_v_buf: String,

    focus_mask: u16,

    spec_2d_image: ColorImage,
    spec_2d_tex: Option<TextureHandle>,
    spec_2d_key: Option<(SpectrumMode, u32)>,

    spec_1d_image: ColorImage,
    spec_1d_tex: Option<TextureHandle>,
    spec_1d_key: Option<(SpectrumMode, u64)>,

    alpha_image: ColorImage,
    alpha_tex: Option<TextureHandle>,
    alpha_key: Option<[u8; 3]>,
    #[cfg(windows)]
    desktop_sampler: DesktopSamplerCell,
}

const FOCUS_RED: u16 = 1 << 0;
const FOCUS_GREEN: u16 = 1 << 1;
const FOCUS_BLUE: u16 = 1 << 2;
const FOCUS_ALPHA: u16 = 1 << 3;
const FOCUS_ASS: u16 = 1 << 4;
const FOCUS_HTML: u16 = 1 << 5;
const FOCUS_HSL_H: u16 = 1 << 6;
const FOCUS_HSL_S: u16 = 1 << 7;
const FOCUS_HSL_L: u16 = 1 << 8;
const FOCUS_HSV_H: u16 = 1 << 9;
const FOCUS_HSV_S: u16 = 1 << 10;
const FOCUS_HSV_V: u16 = 1 << 11;

impl std::fmt::Debug for ColorDialogState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ColorDialogState")
            .field("open", &self.open)
            .field("line_idx", &self.line_idx)
            .field("channel", &self.channel)
            .field("rgb_u8", &self.rgb_u8)
            .field("alpha", &self.alpha)
            .finish_non_exhaustive()
    }
}

impl Default for ColorDialogState {
    fn default() -> Self {
        Self {
            open: false,
            open_gen: 0,
            doc_instance_id: 0,
            base_commit_id: 0,
            last_preview_commit_id: None,
            line_idx: None,
            doc_slot: 0,
            channel: 1,
            spectrum_mode: SpectrumMode::HsvH,
            eyedropper_active: false,
            stale_rollback: false,
            user_dragged: false,
            drag_pos: None,
            last_auto_pos: None,
            last_dlg_rect: None,
            initial_rgb: [255, 255, 255],
            initial_alpha: 0,
            rollback_text: String::new(),
            rollback_sel: TextSelection::caret(0),
            rgb_f: [1.0, 1.0, 1.0],
            hsv_f: [0.0, 0.0, 1.0],
            hsl_f: [0.0, 0.0, 1.0],
            rgb_u8: [255, 255, 255],
            alpha: 0,
            red_buf: String::from("255"),
            green_buf: String::from("255"),
            blue_buf: String::from("255"),
            alpha_buf: String::from("0"),
            ass_buf: String::from("&HFFFFFF&"),
            html_buf: String::from("#FFFFFF"),
            hsl_h_buf: String::from("0"),
            hsl_s_buf: String::from("0"),
            hsl_l_buf: String::from("255"),
            hsv_h_buf: String::from("0"),
            hsv_s_buf: String::from("0"),
            hsv_v_buf: String::from("255"),
            focus_mask: 0,
            spec_2d_image: ColorImage::filled([0, 0], Color32::TRANSPARENT),
            spec_2d_tex: None,
            spec_2d_key: None,
            spec_1d_image: ColorImage::filled([0, 0], Color32::TRANSPARENT),
            spec_1d_tex: None,
            spec_1d_key: None,
            alpha_image: ColorImage::filled([0, 0], Color32::TRANSPARENT),
            alpha_tex: None,
            alpha_key: None,
            #[cfg(windows)]
            desktop_sampler: DesktopSamplerCell::default(),
        }
    }
}

// ── Color Conversion & ASS Tag Parsing Helpers ──────────────────────────────────────────────────

#[inline]
#[must_use]
pub fn rgb_f64_to_u8(rgb: [f64; 3]) -> [u8; 3] {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let q = |x: f64| -> u8 { (x.clamp(0.0, 1.0) * 255.0).round() as u8 };
    [q(rgb[0]), q(rgb[1]), q(rgb[2])]
}

#[must_use]
pub fn rgb_to_hsv_f64(rgb: [f64; 3], fallback_hue: f64) -> [f64; 3] {
    let red = rgb[0].clamp(0.0, 1.0);
    let green = rgb[1].clamp(0.0, 1.0);
    let blue = rgb[2].clamp(0.0, 1.0);
    let max_c = red.max(green).max(blue);
    let min_c = red.min(green).min(blue);
    let delta = max_c - min_c;
    let sat = if max_c <= 1e-12 { 0.0 } else { delta / max_c };
    let hue = if delta <= 1e-12 {
        fallback_hue.rem_euclid(360.0)
    } else if (max_c - red).abs() <= 1e-12 {
        (60.0 * ((green - blue) / delta)).rem_euclid(360.0)
    } else if (max_c - green).abs() <= 1e-12 {
        60.0 * (((blue - red) / delta) + 2.0)
    } else {
        60.0 * (((red - green) / delta) + 4.0)
    };
    [hue.rem_euclid(360.0), sat, max_c]
}

#[must_use]
pub fn hsv_to_rgb_f64(hsv: [f64; 3]) -> [f64; 3] {
    let sector = hsv[0].rem_euclid(360.0) / 60.0;
    let sat = hsv[1].clamp(0.0, 1.0);
    let val = hsv[2].clamp(0.0, 1.0);
    let chroma = val * sat;
    let x_comp = chroma * (1.0 - ((sector % 2.0) - 1.0).abs());
    let match_off = val - chroma;
    let (r1, g1, b1) = if sector < 1.0 {
        (chroma, x_comp, 0.0)
    } else if sector < 2.0 {
        (x_comp, chroma, 0.0)
    } else if sector < 3.0 {
        (0.0, chroma, x_comp)
    } else if sector < 4.0 {
        (0.0, x_comp, chroma)
    } else if sector < 5.0 {
        (x_comp, 0.0, chroma)
    } else {
        (chroma, 0.0, x_comp)
    };
    [
        (r1 + match_off).clamp(0.0, 1.0),
        (g1 + match_off).clamp(0.0, 1.0),
        (b1 + match_off).clamp(0.0, 1.0),
    ]
}

#[must_use]
pub fn rgb_to_hsl_f64(rgb: [f64; 3], fallback_hue: f64) -> [f64; 3] {
    let red = rgb[0].clamp(0.0, 1.0);
    let green = rgb[1].clamp(0.0, 1.0);
    let blue = rgb[2].clamp(0.0, 1.0);
    let max_c = red.max(green).max(blue);
    let min_c = red.min(green).min(blue);
    let delta = max_c - min_c;
    let lum = f64::midpoint(max_c, min_c);
    let sat = if delta <= 1e-12 {
        0.0
    } else {
        delta / (1.0 - (2.0 * lum - 1.0).abs()).max(1e-12)
    };
    let hue = if delta <= 1e-12 {
        fallback_hue.rem_euclid(360.0)
    } else if (max_c - red).abs() <= 1e-12 {
        (60.0 * ((green - blue) / delta)).rem_euclid(360.0)
    } else if (max_c - green).abs() <= 1e-12 {
        60.0 * (((blue - red) / delta) + 2.0)
    } else {
        60.0 * (((red - green) / delta) + 4.0)
    };
    [
        hue.rem_euclid(360.0),
        sat.clamp(0.0, 1.0),
        lum.clamp(0.0, 1.0),
    ]
}

#[must_use]
pub fn hsl_to_rgb_f64(hsl: [f64; 3]) -> [f64; 3] {
    let sector = hsl[0].rem_euclid(360.0) / 60.0;
    let sat = hsl[1].clamp(0.0, 1.0);
    let lum = hsl[2].clamp(0.0, 1.0);
    let chroma = (1.0 - (2.0 * lum - 1.0).abs()) * sat;
    let x_comp = chroma * (1.0 - ((sector % 2.0) - 1.0).abs());
    let match_off = lum - 0.5 * chroma;
    let (r1, g1, b1) = if sector < 1.0 {
        (chroma, x_comp, 0.0)
    } else if sector < 2.0 {
        (x_comp, chroma, 0.0)
    } else if sector < 3.0 {
        (0.0, chroma, x_comp)
    } else if sector < 4.0 {
        (0.0, x_comp, chroma)
    } else if sector < 5.0 {
        (x_comp, 0.0, chroma)
    } else {
        (chroma, 0.0, x_comp)
    };
    [
        (r1 + match_off).clamp(0.0, 1.0),
        (g1 + match_off).clamp(0.0, 1.0),
        (b1 + match_off).clamp(0.0, 1.0),
    ]
}

/// Converts Aegisub `[h, s, v_or_l]` (`0..=255` scale) -> canonical `[deg, 0..=1, 0..=1]`.
#[inline]
#[must_use]
pub fn aegisub_255_to_f64(vals: [u8; 3]) -> [f64; 3] {
    [
        f64::from(vals[0]) * (360.0 / 255.0),
        f64::from(vals[1]) / 255.0,
        f64::from(vals[2]) / 255.0,
    ]
}

/// Converts canonical `[deg, 0..=1, 0..=1]` -> Aegisub `[h, s, v_or_l]` (`0..=255` scale).
#[inline]
#[must_use]
pub fn f64_to_aegisub_255(vals: [f64; 3]) -> [u8; 3] {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let h = ((vals[0].rem_euclid(360.0) / 360.0) * 255.0)
        .round()
        .clamp(0.0, 255.0) as u8;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let s = (vals[1].clamp(0.0, 1.0) * 255.0).round() as u8;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let x = (vals[2].clamp(0.0, 1.0) * 255.0).round() as u8;
    [h, s, x]
}

/// Formats `[r, g, b]` as ASS `&HBBGGRR&`.
#[inline]
pub fn format_ass_bgr_into(rgb: [u8; 3], out: &mut String) {
    out.clear();
    let _ = write!(out, "&H{:02X}{:02X}{:02X}&", rgb[2], rgb[1], rgb[0]);
}

/// Formats `[r, g, b]` as HTML `#RRGGBB`.
#[inline]
pub fn format_html_rgb_into(rgb: [u8; 3], out: &mut String) {
    out.clear();
    let _ = write!(out, "#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2]);
}

/// Parses ASS hex color (`&HBBGGRR&`, `&HAABBGGRR`, or 6 hex chars `BBGGRR`) -> `[r, g, b]`.
#[must_use]
pub fn parse_ass_bgr_input(raw: &str) -> Option<[u8; 3]> {
    let trimmed = raw
        .trim()
        .trim_start_matches('&')
        .trim_start_matches(['H', 'h'])
        .trim_end_matches('&');
    if trimmed.is_empty() || trimmed.len() > 8 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let val = u32::from_str_radix(trimmed, 16).ok()?;
    let b = ((val >> 16) & 0xFF) as u8;
    let g = ((val >> 8) & 0xFF) as u8;
    let r = (val & 0xFF) as u8;
    Some([r, g, b])
}

/// Parses HTML `#RRGGBB` or `RRGGBB` -> `[r, g, b]`.
#[must_use]
pub fn parse_html_rgb_input(raw: &str) -> Option<[u8; 3]> {
    let hex = raw.trim().trim_start_matches('#');
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b])
}

fn parse_ass_style_alpha(raw: &str) -> u8 {
    let trimmed = raw
        .trim()
        .trim_start_matches('&')
        .trim_start_matches(['H', 'h'])
        .trim_end_matches('&');
    if trimmed.len() <= 6 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return 0;
    }
    let alpha_len = trimmed.len().saturating_sub(6);
    u8::from_str_radix(&trimmed[..alpha_len], 16).unwrap_or(0)
}

fn parse_ass_alpha_tag_arg(raw: &str) -> Option<u8> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped = trimmed
        .trim_start_matches('&')
        .trim_start_matches(['H', 'h'])
        .trim_end_matches('&');
    if trimmed.starts_with('&') || trimmed.starts_with(['H', 'h']) {
        let v = u32::from_str_radix(stripped, 16).ok()?;
        #[allow(clippy::cast_possible_truncation)]
        return Some((v & 0xFF) as u8);
    }
    let v: i64 = trimmed.parse().ok()?;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some(v.clamp(0, 255) as u8)
}

fn style_color_and_alpha(style: Option<&AssStyle>, channel: u8) -> ([u8; 3], u8) {
    let raw = match (style, channel) {
        (Some(st), 1) => st.primary_colour(),
        (Some(st), 2) => st.secondary_colour(),
        (Some(st), 3) => st.outline_colour(),
        (Some(st), 4) => st.back_colour(),
        (None, 2) => "&H000000FF",
        (None, 3 | 4) => "&H00000000",
        _ => "&H00FFFFFF",
    };
    let rgb = parse_ass_colour_rgb(raw).map_or([255, 255, 255], |c| [c.r(), c.g(), c.b()]);
    let alpha = parse_ass_style_alpha(raw);
    (rgb, alpha)
}

fn scan_alpha_tags(
    block: &str,
    channel: u8,
    base_alpha: u8,
    styles: &[AssStyle],
    current: &mut u8,
) {
    let bytes = block.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }
        i += 1;
        if i >= len {
            break;
        }
        if bytes[i] == b'r' {
            let arg_start = i + 1;
            let mut j = arg_start;
            while j < len && bytes[j] != b'\\' {
                j += 1;
            }
            if is_r_reset_tag(&bytes[i..j], styles) {
                let target = block[arg_start..j].trim();
                *current = if target.is_empty() {
                    base_alpha
                } else {
                    let st = styles
                        .iter()
                        .find(|s| s.name().eq_ignore_ascii_case(target));
                    style_color_and_alpha(st, channel).1
                };
                i = j;
                continue;
            }
        }
        if i + 4 <= len && block[i..].starts_with("alpha") {
            let arg_start = i + 5;
            let mut j = arg_start;
            while j < len && bytes[j] != b'\\' {
                j += 1;
            }
            let val = &block[arg_start..j];
            if val.trim().is_empty() {
                *current = base_alpha;
            } else if let Some(a) = parse_ass_alpha_tag_arg(val) {
                *current = a;
            }
            i = j;
            continue;
        }
        if i + 2 <= len && bytes[i] == (b'0' + channel) && bytes[i + 1] == b'a' {
            let arg_start = i + 2;
            let mut j = arg_start;
            while j < len && bytes[j] != b'\\' {
                j += 1;
            }
            let val = &block[arg_start..j];
            if val.trim().is_empty() {
                *current = base_alpha;
            } else if let Some(a) = parse_ass_alpha_tag_arg(val) {
                *current = a;
            }
            i = j;
            continue;
        }
        let mut depth = 0u32;
        while i < len {
            match bytes[i] {
                b'(' => depth = depth.saturating_add(1),
                b')' => depth = depth.saturating_sub(1),
                b'\\' if depth == 0 => break,
                _ => {}
            }
            i += 1;
        }
    }
}

/// Resolves effective `(r, g, b)` and `alpha` (`0..=255`) for `channel` (`1..=4`) at `cursor_byte`,
/// parsing `\c`/`\1c`..`\4c`, `\alpha`, `\1a`..`\4a`, and `\r` resets with `AssStyle` fallback.
#[must_use]
pub fn effective_channel_color_and_alpha(
    text: &str,
    style_name: &str,
    styles: &[AssStyle],
    cursor_byte: usize,
    channel: u8,
) -> ([u8; 3], u8) {
    let eff = effective_state_at(text, style_name, styles, cursor_byte);
    let col_str = match channel {
        2 => eff.secondary_color.as_str(),
        3 => eff.outline_color.as_str(),
        4 => eff.back_color.as_str(),
        _ => eff.primary_color.as_str(),
    };
    let style_opt = styles
        .iter()
        .find(|s| s.name().eq_ignore_ascii_case(style_name))
        .or_else(|| styles.first());
    let (style_rgb, base_alpha) = style_color_and_alpha(style_opt, channel);
    let rgb = parse_ass_colour_rgb(col_str).map_or(style_rgb, |c| [c.r(), c.g(), c.b()]);

    let mut current_alpha = base_alpha;
    let mut limit = cursor_byte.min(text.len());
    while limit > 0 && !text.is_char_boundary(limit) {
        limit -= 1;
    }
    let mut pos = 0usize;
    while pos < limit {
        let Some(rel_open) = text[pos..limit].find('{') else {
            break;
        };
        let block_start = pos + rel_open + 1;
        let Some(rel_close) = text[block_start..].find('}') else {
            scan_alpha_tags(
                &text[block_start..limit],
                channel,
                base_alpha,
                styles,
                &mut current_alpha,
            );
            break;
        };
        let block_end = block_start + rel_close;
        if block_end <= limit {
            scan_alpha_tags(
                &text[block_start..block_end],
                channel,
                base_alpha,
                styles,
                &mut current_alpha,
            );
            pos = block_end + 1;
        } else {
            scan_alpha_tags(
                &text[block_start..limit],
                channel,
                base_alpha,
                styles,
                &mut current_alpha,
            );
            break;
        }
    }
    (rgb, current_alpha)
}

// ── State Updates & Preview Generation ──────────────────────────────────────────────────────────

impl ColorDialogState {
    fn ensure_image_buffers(&mut self) {
        if self.spec_2d_image.resolution() != [SPECTRUM_2D_SIZE, SPECTRUM_2D_SIZE] {
            self.spec_2d_image =
                ColorImage::filled([SPECTRUM_2D_SIZE, SPECTRUM_2D_SIZE], Color32::BLACK);
            self.spec_2d_key = None;
        }
        if self.spec_1d_image.resolution() != [1, BAR_1D_HEIGHT] {
            self.spec_1d_image = ColorImage::filled([1, BAR_1D_HEIGHT], Color32::BLACK);
            self.spec_1d_key = None;
        }
        if self.alpha_image.resolution() != [ALPHA_BAR_WIDTH, BAR_1D_HEIGHT] {
            self.alpha_image = ColorImage::filled([ALPHA_BAR_WIDTH, BAR_1D_HEIGHT], Color32::BLACK);
            self.alpha_key = None;
        }
    }

    pub fn open_for_line(
        &mut self,
        styles: &[AssStyle],
        (doc_instance_id, base_commit_id, line_idx, doc_slot, channel): (u64, u64, usize, u8, u8),
        text: &str,
        style_name: &str,
        sel: TextSelection,
    ) {
        let ch = channel.clamp(1, 4);
        let clamped_sel = TextSelection::clamped(sel.start, sel.end, text);
        let (init_rgb, init_alpha) =
            effective_channel_color_and_alpha(text, style_name, styles, clamped_sel.start, ch);

        self.ensure_image_buffers();
        self.doc_instance_id = doc_instance_id;
        self.base_commit_id = base_commit_id;
        self.last_preview_commit_id = Some(base_commit_id);
        self.line_idx = Some(line_idx);
        self.doc_slot = doc_slot;
        self.channel = ch;
        self.eyedropper_active = false;
        self.stale_rollback = false;
        self.initial_rgb = init_rgb;
        self.initial_alpha = init_alpha;
        self.rollback_text.clear();
        self.rollback_text.push_str(text);
        self.rollback_sel = clamped_sel;
        self.alpha = init_alpha;
        self.focus_mask = 0;

        self.set_from_rgb_u8(init_rgb, 0);

        self.open = true;
        self.open_gen = self.open_gen.wrapping_add(1);
        self.user_dragged = false;
        self.drag_pos = None;
        self.last_auto_pos = None;
        self.last_dlg_rect = None;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.eyedropper_active = false;
        self.stale_rollback = false;
        self.doc_instance_id = 0;
        self.base_commit_id = 0;
        self.last_preview_commit_id = None;
        self.line_idx = None;
        self.focus_mask = 0;
        self.drag_pos = None;
    }

    /// Re-synchronizes `rollback_text` after a deliberate user `EditBox` mutation on the active
    /// line so Cancel or subsequent slider drags never clobber the user's newer typing.
    pub fn sync_base_after_editbox_mutation(
        &mut self,
        doc_instance_id: u64,
        commit_id: u64,
        text: &str,
        sel: TextSelection,
    ) {
        if !self.open || self.doc_instance_id != doc_instance_id {
            return;
        }
        self.rollback_text.clear();
        self.rollback_text.push_str(text);
        self.rollback_sel = TextSelection::clamped(sel.start, sel.end, text);
        self.base_commit_id = commit_id;
        self.last_preview_commit_id = Some(commit_id);
        self.stale_rollback = false;
    }

    pub fn set_from_rgb_u8(&mut self, rgb: [u8; 3], skip_focus_mask: u16) {
        self.rgb_u8 = rgb;
        self.rgb_f = [
            f64::from(rgb[0]) / 255.0,
            f64::from(rgb[1]) / 255.0,
            f64::from(rgb[2]) / 255.0,
        ];
        self.hsv_f = rgb_to_hsv_f64(self.rgb_f, self.hsv_f[0]);
        self.hsl_f = rgb_to_hsl_f64(self.rgb_f, self.hsl_f[0]);
        self.sync_buffers(skip_focus_mask);
    }

    fn set_from_rgb_f64(&mut self, rgb: [f64; 3], skip_focus_mask: u16) {
        self.rgb_f = [
            rgb[0].clamp(0.0, 1.0),
            rgb[1].clamp(0.0, 1.0),
            rgb[2].clamp(0.0, 1.0),
        ];
        self.rgb_u8 = rgb_f64_to_u8(self.rgb_f);
        self.hsv_f = rgb_to_hsv_f64(self.rgb_f, self.hsv_f[0]);
        self.hsl_f = rgb_to_hsl_f64(self.rgb_f, self.hsl_f[0]);
        self.sync_buffers(skip_focus_mask);
    }

    fn set_from_hsv_f64(&mut self, hsv: [f64; 3], skip_focus_mask: u16) {
        self.hsv_f = [
            hsv[0].rem_euclid(360.0),
            hsv[1].clamp(0.0, 1.0),
            hsv[2].clamp(0.0, 1.0),
        ];
        self.rgb_f = hsv_to_rgb_f64(self.hsv_f);
        self.rgb_u8 = rgb_f64_to_u8(self.rgb_f);
        self.hsl_f = rgb_to_hsl_f64(self.rgb_f, self.hsv_f[0]);
        self.sync_buffers(skip_focus_mask);
    }

    fn set_from_hsl_f64(&mut self, hsl: [f64; 3], skip_focus_mask: u16) {
        self.hsl_f = [
            hsl[0].rem_euclid(360.0),
            hsl[1].clamp(0.0, 1.0),
            hsl[2].clamp(0.0, 1.0),
        ];
        self.rgb_f = hsl_to_rgb_f64(self.hsl_f);
        self.rgb_u8 = rgb_f64_to_u8(self.rgb_f);
        self.hsv_f = rgb_to_hsv_f64(self.rgb_f, self.hsl_f[0]);
        self.sync_buffers(skip_focus_mask);
    }

    fn sync_buffers(&mut self, skip_focus_mask: u16) {
        if (skip_focus_mask & FOCUS_RED) == 0 {
            sync_u8_buf(&mut self.red_buf, self.rgb_u8[0]);
        }
        if (skip_focus_mask & FOCUS_GREEN) == 0 {
            sync_u8_buf(&mut self.green_buf, self.rgb_u8[1]);
        }
        if (skip_focus_mask & FOCUS_BLUE) == 0 {
            sync_u8_buf(&mut self.blue_buf, self.rgb_u8[2]);
        }
        if (skip_focus_mask & FOCUS_ALPHA) == 0 {
            sync_u8_buf(&mut self.alpha_buf, self.alpha);
        }
        if (skip_focus_mask & FOCUS_ASS) == 0 {
            format_ass_bgr_into(self.rgb_u8, &mut self.ass_buf);
        }
        if (skip_focus_mask & FOCUS_HTML) == 0 {
            format_html_rgb_into(self.rgb_u8, &mut self.html_buf);
        }
        let hsl_vals = f64_to_aegisub_255(self.hsl_f);
        if (skip_focus_mask & FOCUS_HSL_H) == 0 {
            sync_u8_buf(&mut self.hsl_h_buf, hsl_vals[0]);
        }
        if (skip_focus_mask & FOCUS_HSL_S) == 0 {
            sync_u8_buf(&mut self.hsl_s_buf, hsl_vals[1]);
        }
        if (skip_focus_mask & FOCUS_HSL_L) == 0 {
            sync_u8_buf(&mut self.hsl_l_buf, hsl_vals[2]);
        }
        let val_hsv = f64_to_aegisub_255(self.hsv_f);
        if (skip_focus_mask & FOCUS_HSV_H) == 0 {
            sync_u8_buf(&mut self.hsv_h_buf, val_hsv[0]);
        }
        if (skip_focus_mask & FOCUS_HSV_S) == 0 {
            sync_u8_buf(&mut self.hsv_s_buf, val_hsv[1]);
        }
        if (skip_focus_mask & FOCUS_HSV_V) == 0 {
            sync_u8_buf(&mut self.hsv_v_buf, val_hsv[2]);
        }
    }

    /// Builds the live-preview ASS string starting from the pre-dialog `rollback_text` & `rollback_sel`.
    /// Emits `\1a`..`\4a` ONLY when `self.alpha != self.initial_alpha`.
    #[must_use]
    pub fn build_preview_text(&self, styles: &[AssStyle]) -> Option<(String, TextSelection)> {
        let mut res = set_color_with_styles(
            &self.rollback_text,
            self.rollback_sel,
            self.channel,
            self.rgb_u8[0],
            self.rgb_u8[1],
            self.rgb_u8[2],
            styles,
        )
        .ok()?;
        if self.alpha != self.initial_alpha {
            res = set_alpha(&res.text, res.selection, self.channel, self.alpha).ok()?;
        }
        Some((res.text, res.selection))
    }

    /// Current `(x, y)` 2D cursor and `z` 1D slider normalized to `0.0..=1.0` in the active [`SpectrumMode`].
    #[must_use]
    fn spectrum_coords(&self) -> (f64, f64, f64) {
        match self.spectrum_mode {
            SpectrumMode::HsvH => (self.hsv_f[1], self.hsv_f[2], self.hsv_f[0] / 360.0),
            SpectrumMode::HsvS => (self.hsv_f[0] / 360.0, self.hsv_f[2], self.hsv_f[1]),
            SpectrumMode::HsvV => (self.hsv_f[0] / 360.0, self.hsv_f[1], self.hsv_f[2]),
            SpectrumMode::RgbR => (self.rgb_f[2], self.rgb_f[1], self.rgb_f[0]),
            SpectrumMode::RgbG => (self.rgb_f[2], self.rgb_f[0], self.rgb_f[1]),
            SpectrumMode::RgbB => (self.rgb_f[0], self.rgb_f[1], self.rgb_f[2]),
            SpectrumMode::HslL => (self.hsl_f[0] / 360.0, self.hsl_f[1], self.hsl_f[2]),
        }
    }

    fn set_2d_coords(&mut self, x: f64, y: f64) {
        let xc = x.clamp(0.0, 1.0);
        let yc = y.clamp(0.0, 1.0);
        match self.spectrum_mode {
            SpectrumMode::HsvH => self.set_from_hsv_f64([self.hsv_f[0], xc, yc], 0),
            SpectrumMode::HsvS => self.set_from_hsv_f64([xc * 360.0, self.hsv_f[1], yc], 0),
            SpectrumMode::HsvV => self.set_from_hsv_f64([xc * 360.0, yc, self.hsv_f[2]], 0),
            SpectrumMode::RgbR => self.set_from_rgb_f64([self.rgb_f[0], yc, xc], 0),
            SpectrumMode::RgbG => self.set_from_rgb_f64([yc, self.rgb_f[1], xc], 0),
            SpectrumMode::RgbB => self.set_from_rgb_f64([xc, yc, self.rgb_f[2]], 0),
            SpectrumMode::HslL => self.set_from_hsl_f64([xc * 360.0, yc, self.hsl_f[2]], 0),
        }
    }

    fn set_1d_coord(&mut self, z: f64) {
        let zc = z.clamp(0.0, 1.0);
        match self.spectrum_mode {
            SpectrumMode::HsvH => {
                // Keep exact hue even at 360->0 wrap slightly below 360 so red bottom stops cleanly.
                let deg = (zc * 359.999).clamp(0.0, 359.999);
                self.set_from_hsv_f64([deg, self.hsv_f[1], self.hsv_f[2]], 0);
            }
            SpectrumMode::HsvS => self.set_from_hsv_f64([self.hsv_f[0], zc, self.hsv_f[2]], 0),
            SpectrumMode::HsvV => self.set_from_hsv_f64([self.hsv_f[0], self.hsv_f[1], zc], 0),
            SpectrumMode::RgbR => self.set_from_rgb_f64([zc, self.rgb_f[1], self.rgb_f[2]], 0),
            SpectrumMode::RgbG => self.set_from_rgb_f64([self.rgb_f[0], zc, self.rgb_f[2]], 0),
            SpectrumMode::RgbB => self.set_from_rgb_f64([self.rgb_f[0], self.rgb_f[1], zc], 0),
            SpectrumMode::HslL => self.set_from_hsl_f64([self.hsl_f[0], self.hsl_f[1], zc], 0),
        }
    }

    fn sample_spectrum_rgb(&self, x: f64, y: f64, fixed_z: f64) -> Color32 {
        let rgb = match self.spectrum_mode {
            SpectrumMode::HsvH => hsv_to_rgb_f64([fixed_z * 360.0, x, y]),
            SpectrumMode::HsvS => hsv_to_rgb_f64([x * 360.0, fixed_z, y]),
            SpectrumMode::HsvV => hsv_to_rgb_f64([x * 360.0, y, fixed_z]),
            SpectrumMode::RgbR => [fixed_z, y, x],
            SpectrumMode::RgbG => [y, fixed_z, x],
            SpectrumMode::RgbB => [x, y, fixed_z],
            SpectrumMode::HslL => hsl_to_rgb_f64([x * 360.0, y, fixed_z]),
        };
        let u = rgb_f64_to_u8(rgb);
        Color32::from_rgb(u[0], u[1], u[2])
    }

    fn ensure_2d_spectrum_tex(&mut self, ctx: &egui::Context, cz: f64) -> egui::TextureId {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let key_2d = (
            self.spectrum_mode,
            (cz.clamp(0.0, 1.0) * 4096.0).round() as u32,
        );
        if self.spec_2d_key != Some(key_2d) || self.spec_2d_tex.is_none() {
            let denom = (SPECTRUM_2D_SIZE - 1) as f64;
            for py in 0..SPECTRUM_2D_SIZE {
                let y = py as f64 / denom;
                let row_off = py * SPECTRUM_2D_SIZE;
                for px in 0..SPECTRUM_2D_SIZE {
                    let x = px as f64 / denom;
                    let col = self.sample_spectrum_rgb(x, y, cz);
                    self.spec_2d_image.pixels_mut()[row_off + px] = col;
                }
            }
            if let Some(ref mut tex) = self.spec_2d_tex {
                tex.set(self.spec_2d_image.clone(), TextureOptions::LINEAR);
            } else {
                self.spec_2d_tex = Some(ctx.load_texture(
                    "editbox_color_spec_2d",
                    self.spec_2d_image.clone(),
                    TextureOptions::LINEAR,
                ));
            }
            self.spec_2d_key = Some(key_2d);
        }
        self.spec_2d_tex
            .as_ref()
            .map_or(egui::TextureId::default(), TextureHandle::id)
    }

    fn ensure_1d_slider_tex(&mut self, ctx: &egui::Context, cx: f64, cy: f64) -> egui::TextureId {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let key_1d_coords = if self.spectrum_mode == SpectrumMode::HsvH {
            0u64
        } else {
            let xq = u64::from((cx.clamp(0.0, 1.0) * 1024.0).round() as u32);
            let yq = u64::from((cy.clamp(0.0, 1.0) * 1024.0).round() as u32);
            (xq << 16) | yq
        };
        let key_1d = (self.spectrum_mode, key_1d_coords);
        if self.spec_1d_key != Some(key_1d) || self.spec_1d_tex.is_none() {
            let denom = (BAR_1D_HEIGHT - 1) as f64;
            for py in 0..BAR_1D_HEIGHT {
                let z = py as f64 / denom;
                let col = match self.spectrum_mode {
                    SpectrumMode::HsvH => self.sample_spectrum_rgb(1.0, 1.0, z),
                    _ => self.sample_spectrum_rgb(cx, cy, z),
                };
                self.spec_1d_image.pixels_mut()[py] = col;
            }
            if let Some(ref mut tex) = self.spec_1d_tex {
                tex.set(self.spec_1d_image.clone(), TextureOptions::LINEAR);
            } else {
                self.spec_1d_tex = Some(ctx.load_texture(
                    "editbox_color_spec_1d",
                    self.spec_1d_image.clone(),
                    TextureOptions::LINEAR,
                ));
            }
            self.spec_1d_key = Some(key_1d);
        }
        self.spec_1d_tex
            .as_ref()
            .map_or(egui::TextureId::default(), TextureHandle::id)
    }

    fn ensure_alpha_bar_tex(&mut self, ctx: &egui::Context) -> egui::TextureId {
        if self.alpha_key != Some(self.rgb_u8) || self.alpha_tex.is_none() {
            let denom = (BAR_1D_HEIGHT - 1) as f64;
            let [rr, gg, bb] = self.rgb_u8;
            for py in 0..BAR_1D_HEIGHT {
                // Top = alpha 0 (opaque color); Bottom = alpha 255 (transparent checkerboard).
                let transp = py as f64 / denom;
                let opq = 1.0 - transp;
                let row_off = py * ALPHA_BAR_WIDTH;
                for px in 0..ALPHA_BAR_WIDTH {
                    let dark = ((px / 4) + (py / 4)) & 1 == 1;
                    let chk = if dark { 154.0 } else { 236.0 };
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let mix = |c: u8| -> u8 {
                        (f64::from(c) * opq + chk * transp)
                            .round()
                            .clamp(0.0, 255.0) as u8
                    };
                    self.alpha_image.pixels_mut()[row_off + px] =
                        Color32::from_rgb(mix(rr), mix(gg), mix(bb));
                }
            }
            if let Some(ref mut tex) = self.alpha_tex {
                tex.set(self.alpha_image.clone(), TextureOptions::NEAREST);
            } else {
                self.alpha_tex = Some(ctx.load_texture(
                    "editbox_color_alpha_bar",
                    self.alpha_image.clone(),
                    TextureOptions::NEAREST,
                ));
            }
            self.alpha_key = Some(self.rgb_u8);
        }
        self.alpha_tex
            .as_ref()
            .map_or(egui::TextureId::default(), TextureHandle::id)
    }

    fn ensure_textures(
        &mut self,
        ctx: &egui::Context,
    ) -> (egui::TextureId, egui::TextureId, egui::TextureId) {
        self.ensure_image_buffers();
        let (cx, cy, cz) = self.spectrum_coords();
        let id_2d = self.ensure_2d_spectrum_tex(ctx, cz);
        let id_1d = self.ensure_1d_slider_tex(ctx, cx, cy);
        let id_a = self.ensure_alpha_bar_tex(ctx);
        (id_2d, id_1d, id_a)
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    pub(crate) fn show(
        &mut self,
        ctx: &egui::Context,
        doc: &mut DocumentController,
        styles: &[AssStyle],
        recent_palette: &mut [Color32; 32],
        [panel_rect, text_rect]: [Rect; 2],
        (palette, catalog): (&Palette, &Catalog),
        external_help_open: bool,
    ) -> ColorDialogOutcome {
        if !self.open {
            return ColorDialogOutcome::None;
        }
        let Some(line_idx) = self.line_idx else {
            self.close();
            return ColorDialogOutcome::None;
        };
        if doc.instance_id() != self.doc_instance_id {
            self.close();
            return ColorDialogOutcome::None;
        }

        let viewport = ctx.input(egui::InputState::viewport_rect);
        let auto_pos =
            compute_non_overlapping_pos(viewport, panel_rect, text_rect, COLOR_DIALOG_SIZE);
        if !self.user_dragged && self.last_auto_pos != Some(auto_pos) {
            self.last_auto_pos = Some(auto_pos);
            self.drag_pos = None;
        }
        let raw_pos = if self.user_dragged {
            self.drag_pos.unwrap_or(auto_pos)
        } else {
            auto_pos
        };
        let max_x = (viewport.right() - COLOR_DIALOG_SIZE.x).max(viewport.left());
        let max_y = (viewport.bottom() - COLOR_DIALOG_SIZE.y).max(viewport.top());
        let win_pos = Pos2::new(
            raw_pos.x.clamp(viewport.left(), max_x),
            raw_pos.y.clamp(viewport.top(), max_y),
        );

        let popup_was_open = egui::Popup::is_any_open(ctx);
        let (tex_2d, tex_1d, tex_alpha) = self.ensure_textures(ctx);

        let mut win_open = true;
        let mut accept_ok = false;
        let mut cancel_req = false;
        let mut help_req = false;
        let mut color_changed = false;
        let mut eyedropper_toggled = false;
        let mut hex_enter_applied = false;

        let title = catalog
            .get("editbox-color-dlg-title")
            .unwrap_or("Select Color");
        let close_label = catalog.get("dlg-close-window").unwrap_or("Close window");
        let a11y_enabled = ctx.has_accesskit_node(egui::accesskit_root_id());
        let border_col = rgba(palette.border);
        let frame_stroke = Stroke::new(1.0, Color32::BLACK);

        let dlg_id = egui::Id::unique(("editbox_color_dlg", self.doc_slot, self.open_gen));
        let open_t = ui_theme::eval_modal_open_spring(ctx, dlg_id, true);
        let ppp = ctx.pixels_per_point();
        let slide_y = ui_theme::snap_px((1.0 - open_t) * 6.0, ppp);
        let anim_pos = Pos2::new(
            ui_theme::snap_px(win_pos.x, ppp),
            ui_theme::snap_px((win_pos.y + slide_y).clamp(viewport.top(), max_y), ppp),
        );
        let win = egui::Window::new(title)
            .id(dlg_id)
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .movable(false)
            .current_pos(anim_pos)
            .default_size(COLOR_DIALOG_SIZE)
            .min_size(COLOR_DIALOG_SIZE)
            .max_size(COLOR_DIALOG_SIZE)
            .constrain_to(viewport)
            .frame(ui_theme::cyber_dialog_frame(palette));

        let win_resp = win.show(ctx, |ui| {
            if open_t < 0.999 {
                ui.set_opacity(0.65 + 0.35 * open_t);
            }
            ui.visuals_mut().extreme_bg_color = rgba(palette.grid_bg);
            let inner_w = ui.available_width().max(COLOR_DIALOG_SIZE.x - 4.0);
            ui.set_max_width(inner_w);
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            let (closed_x, drag_delta) =
                crate::show_floating_caption_bar(ui, dlg_id, title, close_label, inner_w, palette);
            if closed_x {
                win_open = false;
            }
            if drag_delta != Vec2::ZERO {
                self.user_dragged = true;
                self.drag_pos = Some(win_pos + drag_delta);
            }

            egui::Frame::NONE
                .inner_margin(egui::Margin::same(10))
                .show(ui, |ui| {
                    let content_w = inner_w - 20.0;
                    ui.set_width(content_w);
                    ui.set_max_width(content_w);
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 5.0);

                    ui.horizontal_top(|ui| {
                        // ── Left Group: Color spectrum ─────────────────────────────────────────
                        let spec_inner_w = 250.0;
                        crate::cyber_group_card(
                            ui,
                            palette,
                            catalog
                                .get("editbox-color-spectrum-group")
                                .unwrap_or("Color spectrum"),
                            spec_inner_w,
                            |ui| {
                                ui.vertical(|ui| {
                                    ui.set_width(spec_inner_w);
                                    ui.set_max_width(spec_inner_w);
                                    ui.horizontal(|ui| {
                                        let mode_lbl = ui.label(
                                            catalog
                                                .get("editbox-color-spectrum-mode")
                                                .unwrap_or("Spectrum mode:"),
                                        );
                                        let mode_resp = egui::ComboBox::from_id_salt((
                                            "color_spec_mode",
                                            self.open_gen,
                                        ))
                                        .width(74.0)
                                        .selected_text(self.spectrum_mode.label())
                                        .show_ui(ui, |ui| {
                                            for mode in SpectrumMode::ALL {
                                                ui.selectable_value(
                                                    &mut self.spectrum_mode,
                                                    mode,
                                                    mode.label(),
                                                );
                                            }
                                        })
                                        .response;
                                        let _ = mode_resp.labelled_by(mode_lbl.id);
                                        let (sw_rect, _) = ui.allocate_exact_size(
                                            Vec2::new(34.0, 20.0),
                                            Sense::hover(),
                                        );
                                        ui.painter().rect_filled(
                                            sw_rect,
                                            0.0,
                                            Color32::from_rgb(
                                                self.rgb_u8[0],
                                                self.rgb_u8[1],
                                                self.rgb_u8[2],
                                            ),
                                        );
                                        ui.painter().rect_stroke(
                                            sw_rect,
                                            0.0,
                                            Stroke::new(1.0, border_col),
                                            egui::StrokeKind::Inside,
                                        );
                                    });

                                    ui.add_space(4.0);
                                    ui.horizontal_top(|ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0;

                                        // 210x210 interactive 2D spectrum
                                        let (r2d, resp2d) = ui.allocate_exact_size(
                                            Vec2::splat(SPECTRUM_2D_SIZE as f32),
                                            Sense::click_and_drag(),
                                        );
                                        if a11y_enabled {
                                            a11y::emit_readout(
                                                ui.ctx(),
                                                resp2d.id,
                                                catalog
                                                    .get("editbox-color-spectrum-a11y")
                                                    .unwrap_or("2D color spectrum"),
                                                self.ass_buf.as_str(),
                                                r2d,
                                            );
                                        }
                                        ui.painter().image(
                                            tex_2d,
                                            r2d,
                                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                            Color32::WHITE,
                                        );
                                        ui.painter().rect_stroke(
                                            r2d,
                                            0.0,
                                            frame_stroke,
                                            egui::StrokeKind::Inside,
                                        );

                                        if (resp2d.clicked() || resp2d.dragged())
                                            && let Some(pos) = resp2d.interact_pointer_pos()
                                        {
                                            let nx = f64::from((pos.x - r2d.left()) / r2d.width())
                                                .clamp(0.0, 1.0);
                                            let ny = f64::from((pos.y - r2d.top()) / r2d.height())
                                                .clamp(0.0, 1.0);
                                            self.set_2d_coords(nx, ny);
                                            color_changed = true;
                                        }

                                        let (cx, cy, cz) = self.spectrum_coords();
                                        #[allow(clippy::cast_possible_truncation)]
                                        let mark_pos = Pos2::new(
                                            r2d.left() + (cx as f32) * r2d.width(),
                                            r2d.top() + (cy as f32) * r2d.height(),
                                        );
                                        paint_crosshair(ui.painter(), r2d, mark_pos);

                                        // 16x210 1D channel slider bar
                                        let (r1d, resp1d) = ui.allocate_exact_size(
                                            Vec2::new(BAR_WIDTH, BAR_1D_HEIGHT as f32),
                                            Sense::click_and_drag(),
                                        );
                                        if a11y_enabled {
                                            a11y::emit_readout(
                                                ui.ctx(),
                                                resp1d.id,
                                                catalog
                                                    .get("editbox-color-slider-a11y")
                                                    .unwrap_or("1D color channel slider"),
                                                self.spectrum_mode.label(),
                                                r1d,
                                            );
                                        }
                                        ui.painter().image(
                                            tex_1d,
                                            r1d,
                                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                            Color32::WHITE,
                                        );
                                        ui.painter().rect_stroke(
                                            r1d,
                                            0.0,
                                            frame_stroke,
                                            egui::StrokeKind::Inside,
                                        );
                                        if (resp1d.clicked() || resp1d.dragged())
                                            && let Some(pos) = resp1d.interact_pointer_pos()
                                        {
                                            let nz = f64::from((pos.y - r1d.top()) / r1d.height())
                                                .clamp(0.0, 1.0);
                                            self.set_1d_coord(nz);
                                            color_changed = true;
                                        }
                                        #[allow(clippy::cast_possible_truncation)]
                                        paint_bar_cursor(ui.painter(), r1d, cz as f32);

                                        // 16x210 checkerboard Alpha slider bar
                                        let (ra, respa) = ui.allocate_exact_size(
                                            Vec2::new(BAR_WIDTH, BAR_1D_HEIGHT as f32),
                                            Sense::click_and_drag(),
                                        );
                                        if a11y_enabled {
                                            a11y::emit_readout(
                                                ui.ctx(),
                                                respa.id,
                                                catalog
                                                    .get("editbox-color-alpha-slider-a11y")
                                                    .unwrap_or("Alpha transparency slider"),
                                                self.alpha_buf.as_str(),
                                                ra,
                                            );
                                        }
                                        ui.painter().image(
                                            tex_alpha,
                                            ra,
                                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                            Color32::WHITE,
                                        );
                                        ui.painter().rect_stroke(
                                            ra,
                                            0.0,
                                            frame_stroke,
                                            egui::StrokeKind::Inside,
                                        );
                                        if (respa.clicked() || respa.dragged())
                                            && let Some(pos) = respa.interact_pointer_pos()
                                        {
                                            let na =
                                                ((pos.y - ra.top()) / ra.height()).clamp(0.0, 1.0);
                                            #[allow(
                                                clippy::cast_possible_truncation,
                                                clippy::cast_sign_loss
                                            )]
                                            let new_alpha = (na * 255.0).round() as u8;
                                            if new_alpha != self.alpha {
                                                self.alpha = new_alpha;
                                                sync_u8_buf(&mut self.alpha_buf, new_alpha);
                                                color_changed = true;
                                            }
                                        }
                                        paint_bar_cursor(
                                            ui.painter(),
                                            ra,
                                            f32::from(self.alpha) / 255.0,
                                        );
                                    });
                                });
                            },
                        );

                        // ── Right Column: RGB color, HSL/HSV color, Eyedropper + 32 Swatches ──
                        ui.vertical(|ui| {
                            let right_w = 272.0;
                            ui.set_width(right_w);
                            ui.set_max_width(right_w);

                            // RGB color group
                            crate::cyber_group_card(
                                ui,
                                palette,
                                catalog
                                    .get("editbox-color-rgb-group")
                                    .unwrap_or("RGB color"),
                                right_w - 16.0,
                                |ui| {
                                    ui.set_width(right_w - 16.0);
                                    ui.set_max_width(right_w - 16.0);
                                    ui.horizontal_top(|ui| {
                                        ui.vertical(|ui| {
                                            ui.set_width(96.0);
                                            ui.set_max_width(96.0);
                                            let r_lbl =
                                                catalog.get("editbox-color-red").unwrap_or("Red:");
                                            let g_lbl = catalog
                                                .get("editbox-color-green")
                                                .unwrap_or("Green:");
                                            let b_lbl = catalog
                                                .get("editbox-color-blue")
                                                .unwrap_or("Blue:");
                                            if let Some(nr) = u8_spin_row(
                                                ui,
                                                SpinSpec {
                                                    id_salt: ("c_red", self.open_gen),
                                                    label: r_lbl,
                                                    cur_val: self.rgb_u8[0],
                                                    mask_bit: FOCUS_RED,
                                                    palette,
                                                    a11y_enabled,
                                                },
                                                &mut self.red_buf,
                                                &mut self.focus_mask,
                                            ) {
                                                let mut next = self.rgb_u8;
                                                next[0] = nr;
                                                self.set_from_rgb_u8(next, self.focus_mask);
                                                color_changed = true;
                                            }
                                            if let Some(ng) = u8_spin_row(
                                                ui,
                                                SpinSpec {
                                                    id_salt: ("c_green", self.open_gen),
                                                    label: g_lbl,
                                                    cur_val: self.rgb_u8[1],
                                                    mask_bit: FOCUS_GREEN,
                                                    palette,
                                                    a11y_enabled,
                                                },
                                                &mut self.green_buf,
                                                &mut self.focus_mask,
                                            ) {
                                                let mut next = self.rgb_u8;
                                                next[1] = ng;
                                                self.set_from_rgb_u8(next, self.focus_mask);
                                                color_changed = true;
                                            }
                                            if let Some(nb) = u8_spin_row(
                                                ui,
                                                SpinSpec {
                                                    id_salt: ("c_blue", self.open_gen),
                                                    label: b_lbl,
                                                    cur_val: self.rgb_u8[2],
                                                    mask_bit: FOCUS_BLUE,
                                                    palette,
                                                    a11y_enabled,
                                                },
                                                &mut self.blue_buf,
                                                &mut self.focus_mask,
                                            ) {
                                                let mut next = self.rgb_u8;
                                                next[2] = nb;
                                                self.set_from_rgb_u8(next, self.focus_mask);
                                                color_changed = true;
                                            }
                                        });

                                        ui.vertical(|ui| {
                                            ui.set_width(138.0);
                                            ui.set_max_width(138.0);
                                            let ass_lbl =
                                                catalog.get("editbox-color-ass").unwrap_or("ASS:");
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 4.0;
                                                let lbl_w = 40.0;
                                                let lbl_resp = ui.add_sized(
                                                    Vec2::new(lbl_w, 18.0),
                                                    egui::Label::new(ass_lbl),
                                                );
                                                let resp = ui.add_sized(
                                                    Vec2::new(92.0, 20.0),
                                                    TextEdit::singleline(&mut self.ass_buf)
                                                        .id_salt(("c_ass", self.open_gen))
                                                        .desired_width(88.0),
                                                );
                                                let resp = resp.labelled_by(lbl_resp.id);
                                                if a11y_enabled {
                                                    a11y::set_label_and_value(
                                                        ui.ctx(),
                                                        resp.id,
                                                        ass_lbl,
                                                        &self.ass_buf,
                                                    );
                                                }
                                                if resp.has_focus() {
                                                    self.focus_mask |= FOCUS_ASS;
                                                } else {
                                                    self.focus_mask &= !FOCUS_ASS;
                                                }
                                                let submitted_enter = resp.lost_focus()
                                                    && ui.input(|i| i.key_pressed(Key::Enter));
                                                if (resp.changed() || submitted_enter)
                                                    && let Some(parsed) =
                                                        parse_ass_bgr_input(&self.ass_buf)
                                                {
                                                    let mask = if submitted_enter {
                                                        0
                                                    } else {
                                                        self.focus_mask
                                                    };
                                                    self.set_from_rgb_u8(parsed, mask);
                                                    color_changed = true;
                                                }
                                                if submitted_enter {
                                                    hex_enter_applied = true;
                                                }
                                                if resp.lost_focus() {
                                                    format_ass_bgr_into(
                                                        self.rgb_u8,
                                                        &mut self.ass_buf,
                                                    );
                                                }
                                            });

                                            let html_lbl = catalog
                                                .get("editbox-color-html")
                                                .unwrap_or("HTML:");
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 4.0;
                                                let lbl_w = 40.0;
                                                let lbl_resp = ui.add_sized(
                                                    Vec2::new(lbl_w, 18.0),
                                                    egui::Label::new(html_lbl),
                                                );
                                                let resp = ui.add_sized(
                                                    Vec2::new(92.0, 20.0),
                                                    TextEdit::singleline(&mut self.html_buf)
                                                        .id_salt(("c_html", self.open_gen))
                                                        .desired_width(88.0),
                                                );
                                                let resp = resp.labelled_by(lbl_resp.id);
                                                if a11y_enabled {
                                                    a11y::set_label_and_value(
                                                        ui.ctx(),
                                                        resp.id,
                                                        html_lbl,
                                                        &self.html_buf,
                                                    );
                                                }
                                                if resp.has_focus() {
                                                    self.focus_mask |= FOCUS_HTML;
                                                } else {
                                                    self.focus_mask &= !FOCUS_HTML;
                                                }
                                                let submitted_enter = resp.lost_focus()
                                                    && ui.input(|i| i.key_pressed(Key::Enter));
                                                if (resp.changed() || submitted_enter)
                                                    && let Some(parsed) =
                                                        parse_html_rgb_input(&self.html_buf)
                                                {
                                                    let mask = if submitted_enter {
                                                        0
                                                    } else {
                                                        self.focus_mask
                                                    };
                                                    self.set_from_rgb_u8(parsed, mask);
                                                    color_changed = true;
                                                }
                                                if submitted_enter {
                                                    hex_enter_applied = true;
                                                }
                                                if resp.lost_focus() {
                                                    format_html_rgb_into(
                                                        self.rgb_u8,
                                                        &mut self.html_buf,
                                                    );
                                                }
                                            });

                                            let alpha_lbl = catalog
                                                .get("editbox-color-alpha")
                                                .unwrap_or("Alpha:");
                                            if let Some(na) = u8_spin_row(
                                                ui,
                                                SpinSpec {
                                                    id_salt: ("c_alpha", self.open_gen),
                                                    label: alpha_lbl,
                                                    cur_val: self.alpha,
                                                    mask_bit: FOCUS_ALPHA,
                                                    palette,
                                                    a11y_enabled,
                                                },
                                                &mut self.alpha_buf,
                                                &mut self.focus_mask,
                                            ) {
                                                self.alpha = na;
                                                sync_u8_buf(&mut self.alpha_buf, na);
                                                color_changed = true;
                                            }
                                        });
                                    });
                                },
                            );

                            // HSL color + HSV color side-by-side
                            ui.horizontal_top(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                let half_w = (right_w - 6.0) * 0.5;
                                let hue_lbl = catalog.get("editbox-color-hue").unwrap_or("Hue:");
                                let sat_lbl = catalog.get("editbox-color-sat").unwrap_or("Sat.:");
                                let lum_lbl = catalog.get("editbox-color-lum").unwrap_or("Lum.:");
                                let val_lbl =
                                    catalog.get("editbox-color-value").unwrap_or("Value:");

                                crate::cyber_group_card(
                                    ui,
                                    palette,
                                    catalog
                                        .get("editbox-color-hsl-group")
                                        .unwrap_or("HSL color"),
                                    half_w - 16.0,
                                    |ui| {
                                        ui.vertical(|ui| {
                                            ui.set_width(half_w - 16.0);
                                            ui.set_max_width(half_w - 16.0);
                                            let cur_hsl = f64_to_aegisub_255(self.hsl_f);
                                            if let Some(nh) = u8_spin_row(
                                                ui,
                                                SpinSpec {
                                                    id_salt: ("c_hsl_h", self.open_gen),
                                                    label: hue_lbl,
                                                    cur_val: cur_hsl[0],
                                                    mask_bit: FOCUS_HSL_H,
                                                    palette,
                                                    a11y_enabled,
                                                },
                                                &mut self.hsl_h_buf,
                                                &mut self.focus_mask,
                                            ) {
                                                let f = aegisub_255_to_f64([
                                                    nh, cur_hsl[1], cur_hsl[2],
                                                ]);
                                                self.set_from_hsl_f64(
                                                    [f[0], self.hsl_f[1], self.hsl_f[2]],
                                                    self.focus_mask,
                                                );
                                                color_changed = true;
                                            }
                                            if let Some(ns) = u8_spin_row(
                                                ui,
                                                SpinSpec {
                                                    id_salt: ("c_hsl_s", self.open_gen),
                                                    label: sat_lbl,
                                                    cur_val: cur_hsl[1],
                                                    mask_bit: FOCUS_HSL_S,
                                                    palette,
                                                    a11y_enabled,
                                                },
                                                &mut self.hsl_s_buf,
                                                &mut self.focus_mask,
                                            ) {
                                                let f = aegisub_255_to_f64([
                                                    cur_hsl[0], ns, cur_hsl[2],
                                                ]);
                                                self.set_from_hsl_f64(
                                                    [self.hsl_f[0], f[1], self.hsl_f[2]],
                                                    self.focus_mask,
                                                );
                                                color_changed = true;
                                            }
                                            if let Some(nl) = u8_spin_row(
                                                ui,
                                                SpinSpec {
                                                    id_salt: ("c_hsl_l", self.open_gen),
                                                    label: lum_lbl,
                                                    cur_val: cur_hsl[2],
                                                    mask_bit: FOCUS_HSL_L,
                                                    palette,
                                                    a11y_enabled,
                                                },
                                                &mut self.hsl_l_buf,
                                                &mut self.focus_mask,
                                            ) {
                                                let f = aegisub_255_to_f64([
                                                    cur_hsl[0], cur_hsl[1], nl,
                                                ]);
                                                self.set_from_hsl_f64(
                                                    [self.hsl_f[0], self.hsl_f[1], f[2]],
                                                    self.focus_mask,
                                                );
                                                color_changed = true;
                                            }
                                        });
                                    },
                                );

                                crate::cyber_group_card(
                                    ui,
                                    palette,
                                    catalog
                                        .get("editbox-color-hsv-group")
                                        .unwrap_or("HSV color"),
                                    half_w - 16.0,
                                    |ui| {
                                        ui.vertical(|ui| {
                                            ui.set_width(half_w - 16.0);
                                            ui.set_max_width(half_w - 16.0);
                                            let cur_hsv = f64_to_aegisub_255(self.hsv_f);
                                            if let Some(nh) = u8_spin_row(
                                                ui,
                                                SpinSpec {
                                                    id_salt: ("c_hsv_h", self.open_gen),
                                                    label: hue_lbl,
                                                    cur_val: cur_hsv[0],
                                                    mask_bit: FOCUS_HSV_H,
                                                    palette,
                                                    a11y_enabled,
                                                },
                                                &mut self.hsv_h_buf,
                                                &mut self.focus_mask,
                                            ) {
                                                let f = aegisub_255_to_f64([
                                                    nh, cur_hsv[1], cur_hsv[2],
                                                ]);
                                                self.set_from_hsv_f64(
                                                    [f[0], self.hsv_f[1], self.hsv_f[2]],
                                                    self.focus_mask,
                                                );
                                                color_changed = true;
                                            }
                                            if let Some(ns) = u8_spin_row(
                                                ui,
                                                SpinSpec {
                                                    id_salt: ("c_hsv_s", self.open_gen),
                                                    label: sat_lbl,
                                                    cur_val: cur_hsv[1],
                                                    mask_bit: FOCUS_HSV_S,
                                                    palette,
                                                    a11y_enabled,
                                                },
                                                &mut self.hsv_s_buf,
                                                &mut self.focus_mask,
                                            ) {
                                                let f = aegisub_255_to_f64([
                                                    cur_hsv[0], ns, cur_hsv[2],
                                                ]);
                                                self.set_from_hsv_f64(
                                                    [self.hsv_f[0], f[1], self.hsv_f[2]],
                                                    self.focus_mask,
                                                );
                                                color_changed = true;
                                            }
                                            if let Some(nv) = u8_spin_row(
                                                ui,
                                                SpinSpec {
                                                    id_salt: ("c_hsv_v", self.open_gen),
                                                    label: val_lbl,
                                                    cur_val: cur_hsv[2],
                                                    mask_bit: FOCUS_HSV_V,
                                                    palette,
                                                    a11y_enabled,
                                                },
                                                &mut self.hsv_v_buf,
                                                &mut self.focus_mask,
                                            ) {
                                                let f = aegisub_255_to_f64([
                                                    cur_hsv[0], cur_hsv[1], nv,
                                                ]);
                                                self.set_from_hsv_f64(
                                                    [self.hsv_f[0], self.hsv_f[1], f[2]],
                                                    self.focus_mask,
                                                );
                                                color_changed = true;
                                            }
                                        });
                                    },
                                );
                            });

                            // Eyedropper + 38x38 split swatch + 2x16 32-slot Palette grid
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                let drop_tip = catalog
                                    .get("editbox-color-eyedropper-tip")
                                    .unwrap_or("Pick color from video");
                                let drop_a11y = catalog
                                    .get("editbox-color-eyedropper-a11y")
                                    .unwrap_or("Pick color from video");
                                if paint_eyedropper_button(
                                    ui,
                                    self.eyedropper_active,
                                    palette,
                                    drop_tip,
                                    drop_a11y,
                                    a11y_enabled,
                                ) {
                                    self.eyedropper_active = !self.eyedropper_active;
                                    eyedropper_toggled = true;
                                    #[cfg(windows)]
                                    if self.eyedropper_active {
                                        let sampler = self.desktop_sampler.0.get_or_insert_with(
                                            win_colour_picker::ScreenSampler::new,
                                        );
                                        sampler.refresh_monitors();
                                    }
                                }

                                // 38x38 active/initial split swatch
                                let (sw_rect, sw_resp) =
                                    ui.allocate_exact_size(Vec2::splat(38.0), Sense::hover());
                                if a11y_enabled {
                                    a11y::emit_readout(
                                        ui.ctx(),
                                        sw_resp.id,
                                        catalog
                                            .get("editbox-color-swatch-a11y")
                                            .unwrap_or("Active color preview"),
                                        self.ass_buf.as_str(),
                                        sw_rect,
                                    );
                                }
                                let new_col = Color32::from_rgb(
                                    self.rgb_u8[0],
                                    self.rgb_u8[1],
                                    self.rgb_u8[2],
                                );
                                let old_col = Color32::from_rgb(
                                    self.initial_rgb[0],
                                    self.initial_rgb[1],
                                    self.initial_rgb[2],
                                );
                                let half_y = sw_rect.center().y;
                                ui.painter().rect_filled(
                                    Rect::from_min_max(
                                        sw_rect.min,
                                        Pos2::new(sw_rect.max.x, half_y),
                                    ),
                                    0.0,
                                    new_col,
                                );
                                ui.painter().rect_filled(
                                    Rect::from_min_max(
                                        Pos2::new(sw_rect.min.x, half_y),
                                        sw_rect.max,
                                    ),
                                    0.0,
                                    old_col,
                                );
                                ui.painter().rect_stroke(
                                    sw_rect,
                                    0.0,
                                    Stroke::new(1.0, border_col),
                                    egui::StrokeKind::Inside,
                                );

                                // 2x16 32-slot Palette grid (zero extra allocation loop)
                                let cell_w = 10.0;
                                let cell_h = 19.0;
                                let grid_w = cell_w * 16.0;
                                let item_gap = ui.spacing().item_spacing.x;
                                let pal_spacer =
                                    (ui.available_width() - grid_w - item_gap).max(0.0);
                                if pal_spacer > 0.0 {
                                    ui.add_space(pal_spacer);
                                }
                                let pal_a11y = catalog
                                    .get("editbox-color-palette-swatch-a11y")
                                    .unwrap_or("Palette swatch");
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 0.0;
                                    for row in 0..2 {
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 0.0;
                                            for col in 0..16 {
                                                let slot_idx = row * 16 + col;
                                                let col32 = recent_palette[slot_idx];
                                                let (cell_r, cell_resp) = ui.allocate_exact_size(
                                                    Vec2::new(cell_w, cell_h),
                                                    Sense::click(),
                                                );
                                                if a11y_enabled {
                                                    a11y::emit_button(
                                                        ui.ctx(),
                                                        cell_resp.id,
                                                        pal_a11y,
                                                        cell_r,
                                                    );
                                                }
                                                ui.painter().rect_filled(cell_r, 0.0, col32);
                                                let stroke = if cell_resp.hovered() {
                                                    Stroke::new(1.5, rgba(palette.focus_ring))
                                                } else {
                                                    Stroke::new(0.75, Color32::BLACK)
                                                };
                                                ui.painter().rect_stroke(
                                                    cell_r,
                                                    0.0,
                                                    stroke,
                                                    egui::StrokeKind::Inside,
                                                );
                                                if cell_resp.clicked() {
                                                    self.set_from_rgb_u8(
                                                        [col32.r(), col32.g(), col32.b()],
                                                        0,
                                                    );
                                                    color_changed = true;
                                                }
                                            }
                                        });
                                    }
                                });
                            });
                        });
                    });

                    let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
                    let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
                    let help_lbl = catalog.get("btn-help").unwrap_or("Help");
                    let footer = ui_theme::dialog_footer_buttons(
                        ui,
                        [
                            (ok_lbl, true, true),
                            (cancel_lbl, true, false),
                            (help_lbl, true, false),
                        ],
                    );
                    if footer[0] {
                        accept_ok = true;
                    }
                    if footer[1] {
                        cancel_req = true;
                    }
                    if footer[2] {
                        help_req = true;
                    }
                });
        });

        if let Some(ref inner) = win_resp {
            self.last_dlg_rect = Some(inner.response.rect);
        }

        #[cfg(windows)]
        if self.eyedropper_active && !eyedropper_toggled {
            let sampler = self
                .desktop_sampler
                .0
                .get_or_insert_with(win_colour_picker::ScreenSampler::new);
            let clicked_outside = ctx.input(|i| i.pointer.primary_clicked())
                && ctx
                    .input(|i| i.pointer.interact_pos())
                    .is_none_or(|p| self.last_dlg_rect.is_none_or(|r| !r.contains(p)));
            if let Ok((_, Some(rgb))) = sampler.pick_under_cursor_into() {
                if clicked_outside {
                    self.set_from_rgb_u8([rgb.r, rgb.g, rgb.b], 0);
                    self.eyedropper_active = false;
                    color_changed = true;
                } else if let Some(ptr) = ctx.input(|i| i.pointer.latest_pos())
                    && self.last_dlg_rect.is_none_or(|r| !r.contains(ptr))
                {
                    let picked_color = Color32::from_rgb(rgb.r, rgb.g, rgb.b);
                    let chip_pos = ptr + Vec2::new(14.0, 14.0);
                    egui::Area::new(dlg_id.with("desktop_dropper_preview"))
                        .order(egui::Order::Tooltip)
                        .interactable(false)
                        .fixed_pos(chip_pos)
                        .show(ctx, |ui| {
                            egui::Frame::popup(ui.style())
                                .fill(rgba(palette.panel_bg))
                                .stroke(Stroke::new(1.0, rgba(palette.border)))
                                .inner_margin(egui::Margin::same(3))
                                .show(ui, |ui| {
                                    let (sw_r, _) =
                                        ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                                    ui.painter().rect_filled(sw_r, 2.0, picked_color);
                                });
                        });
                    ctx.request_repaint();
                }
            }
        }
        #[cfg(not(windows))]
        let _ = eyedropper_toggled;

        if !win_open {
            cancel_req = true;
        }
        if !external_help_open && !popup_was_open {
            let (esc, ent) = ctx.input(|i| (i.key_pressed(Key::Escape), i.key_pressed(Key::Enter)));
            if esc {
                cancel_req = true;
            } else if ent && !cancel_req && !hex_enter_applied {
                accept_ok = true;
            }
        }

        if cancel_req {
            let rollback_text = self.rollback_text.clone();
            let rollback_sel = self.rollback_sel;
            let doc_slot = self.doc_slot;
            let can_rollback = !self.stale_rollback && doc.instance_id() == self.doc_instance_id;
            if can_rollback {
                if doc
                    .amended_text_line()
                    .is_some_and(|(idx, _)| idx == line_idx)
                    && doc.undo_description() == Some("colour_pick")
                {
                    let _ = doc.discard_amend();
                } else if doc.effective_event_text(line_idx) != Some(rollback_text.as_str()) {
                    let _ = doc.amend_text(line_idx, "colour_pick", &rollback_text);
                    let _ = doc.commit_colour_preview();
                }
            }
            self.close();
            if can_rollback {
                return ColorDialogOutcome::Cancelled {
                    line_idx,
                    doc_slot,
                    rollback_text,
                    rollback_sel,
                };
            }
            let cur_text = doc
                .effective_event_text(line_idx)
                .map_or(rollback_text, str::to_owned);
            let clamped = TextSelection::clamped(rollback_sel.start, rollback_sel.end, &cur_text);
            return ColorDialogOutcome::Cancelled {
                line_idx,
                doc_slot,
                rollback_text: cur_text,
                rollback_sel: clamped,
            };
        }

        if accept_ok {
            // Re-parse any focused hex buffer before committing just in case user edited + pressed Enter.
            if (self.focus_mask & FOCUS_ASS) != 0
                && let Some(parsed) = parse_ass_bgr_input(&self.ass_buf)
            {
                self.set_from_rgb_u8(parsed, 0);
            } else if (self.focus_mask & FOCUS_HTML) != 0
                && let Some(parsed) = parse_html_rgb_input(&self.html_buf)
            {
                self.set_from_rgb_u8(parsed, 0);
            }
            if let Some((preview_text, _)) = self.build_preview_text(styles) {
                let _ = doc.amend_text(line_idx, "colour_pick", &preview_text);
            }
            let _ = doc.commit_colour_preview();

            let rgb = self.rgb_u8;
            let alpha = self.alpha;
            let doc_slot = self.doc_slot;
            push_recent_palette_swatch(recent_palette, Color32::from_rgb(rgb[0], rgb[1], rgb[2]));
            self.close();
            return ColorDialogOutcome::Committed {
                line_idx,
                doc_slot,
                rgb,
                alpha,
            };
        }

        if color_changed && let Some((new_text, selection)) = self.build_preview_text(styles) {
            if let Ok(cid) = doc.amend_text(line_idx, "colour_pick", &new_text) {
                self.last_preview_commit_id = Some(cid);
            }
            if help_req {
                return ColorDialogOutcome::HelpRequested;
            }
            return ColorDialogOutcome::LivePreview {
                line_idx,
                new_text,
                selection,
            };
        }

        if help_req {
            return ColorDialogOutcome::HelpRequested;
        }

        ColorDialogOutcome::None
    }
}

/// Inserts `chosen` into `recent_palette[0]` as MRU (moving any duplicate to front).
pub fn push_recent_palette_swatch(recent_palette: &mut [Color32; 32], chosen: Color32) {
    if let Some(pos) = recent_palette.iter().position(|&c| c == chosen) {
        if pos > 0 {
            recent_palette[..=pos].rotate_right(1);
        }
    } else {
        recent_palette.rotate_right(1);
        recent_palette[0] = chosen;
    }
}

fn sync_u8_buf(buf: &mut String, val: u8) {
    buf.clear();
    let _ = write!(buf, "{val}");
}

#[derive(Clone, Copy)]
struct SpinSpec<'a> {
    id_salt: (&'a str, u64),
    label: &'a str,
    cur_val: u8,
    mask_bit: u16,
    palette: &'a Palette,
    a11y_enabled: bool,
}

fn u8_spin_row(
    ui: &mut Ui,
    spec: SpinSpec<'_>,
    buf: &mut String,
    focus_mask: &mut u16,
) -> Option<u8> {
    let mut updated = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        let lbl_resp = ui.add_sized(
            Vec2::new(44.0, 19.0),
            egui::Label::new(RichText::new(spec.label).size(11.5)),
        );
        let resp = ui.add_sized(
            Vec2::new(34.0, 19.0),
            TextEdit::singleline(buf)
                .id_salt(spec.id_salt)
                .desired_width(30.0)
                .margin(egui::Margin::symmetric(3, 1)),
        );
        let resp = resp.labelled_by(lbl_resp.id);
        if spec.a11y_enabled {
            a11y::set_label_and_value(ui.ctx(), resp.id, spec.label, buf.as_str());
        }
        if resp.has_focus() {
            *focus_mask |= spec.mask_bit;
        } else {
            *focus_mask &= !spec.mask_bit;
        }
        if resp.changed()
            && let Ok(v) = buf.trim().parse::<u16>()
            && v <= 255
        {
            #[allow(clippy::cast_possible_truncation)]
            let vu8 = v as u8;
            if vu8 != spec.cur_val {
                updated = Some(vu8);
            }
        }
        if resp.lost_focus() {
            sync_u8_buf(buf, spec.cur_val);
        }

        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let (up_r, up_resp) = ui.allocate_exact_size(Vec2::new(11.0, 9.5), Sense::click());
            let (dn_r, dn_resp) = ui.allocate_exact_size(Vec2::new(11.0, 9.5), Sense::click());
            crate::paint_spin_arrow_btn(ui, up_r, up_resp.hovered(), true, spec.palette);
            crate::paint_spin_arrow_btn(ui, dn_r, dn_resp.hovered(), false, spec.palette);
            if up_resp.clicked() && spec.cur_val < 255 {
                let next = spec.cur_val.saturating_add(1);
                sync_u8_buf(buf, next);
                updated = Some(next);
            }
            if dn_resp.clicked() && spec.cur_val > 0 {
                let next = spec.cur_val.saturating_sub(1);
                sync_u8_buf(buf, next);
                updated = Some(next);
            }
        });
    });
    updated
}

fn paint_crosshair(painter: &egui::Painter, bounds: Rect, pos: Pos2) {
    let p = Pos2::new(
        pos.x.clamp(bounds.left(), bounds.right()),
        pos.y.clamp(bounds.top(), bounds.bottom()),
    );
    let r_out = Stroke::new(1.5, Color32::BLACK);
    let r_in = Stroke::new(1.0, Color32::WHITE);
    let arm = 5.0;
    for st in [r_out, r_in] {
        painter.line_segment(
            [
                Pos2::new((p.x - arm).max(bounds.left()), p.y),
                Pos2::new((p.x + arm).min(bounds.right()), p.y),
            ],
            st,
        );
        painter.line_segment(
            [
                Pos2::new(p.x, (p.y - arm).max(bounds.top())),
                Pos2::new(p.x, (p.y + arm).min(bounds.bottom())),
            ],
            st,
        );
    }
}

fn paint_bar_cursor(painter: &egui::Painter, bar: Rect, norm_y: f32) {
    let y = bar.top() + norm_y.clamp(0.0, 1.0) * bar.height();
    painter.line_segment(
        [Pos2::new(bar.left(), y), Pos2::new(bar.right(), y)],
        Stroke::new(2.0, Color32::BLACK),
    );
    painter.line_segment(
        [Pos2::new(bar.left(), y), Pos2::new(bar.right(), y)],
        Stroke::new(1.0, Color32::WHITE),
    );
}

fn paint_eyedropper_button(
    ui: &mut Ui,
    active: bool,
    palette: &Palette,
    tip: &str,
    a11y_label: &str,
    a11y_enabled: bool,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(32.0, 38.0), Sense::click());
    if a11y_enabled {
        a11y::emit_button(ui.ctx(), resp.id, a11y_label, rect);
    }
    let bg = if active {
        rgba(palette.active_line_bg)
    } else if resp.hovered() {
        rgba(palette.hover)
    } else {
        rgba(palette.toolbar_bg)
    };
    let border = if active {
        Stroke::new(1.5, rgba(palette.focus_ring))
    } else {
        Stroke::new(1.0, rgba(palette.border))
    };
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(2), bg);
    p.rect_stroke(
        rect,
        CornerRadius::same(2),
        border,
        egui::StrokeKind::Inside,
    );

    // Crisp vector pipette / eyedropper icon centered inside the button.
    let c = rect.center();
    let fg = rgba(palette.text_primary);
    let st = Stroke::new(1.5, fg);
    // Pipette body & tip diagonal from bottom-left to top-right
    p.line_segment(
        [
            Pos2::new(c.x - 6.0, c.y + 6.0),
            Pos2::new(c.x + 2.0, c.y - 2.0),
        ],
        st,
    );
    p.line_segment(
        [
            Pos2::new(c.x - 3.0, c.y - 1.0),
            Pos2::new(c.x + 1.0, c.y + 3.0),
        ],
        st,
    );
    p.circle_filled(Pos2::new(c.x + 4.5, c.y - 4.5), 3.0, fg);

    resp.on_hover_text(tip).clicked()
}
