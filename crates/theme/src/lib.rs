//! Pure-Rust palette & Eye Comfort theme engine for `hlouis-sub-edit` (no GUI dependency).
//!
//! Provides refined classic Aegisub 3.2.2 Light and Dark palettes plus a physically grounded
//! [`ThemeSpec::EyeComfort`] mode using Bradford chromatic adaptation in linear light, luminance
//! compression, chroma capping (`C* <= 12` on large surfaces), WCAG contrast enforcement, and
//! deuteranopia/protanopia color-blind safety (`ΔE >= 20` on CPS & overlap indicators).

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod color;

use std::sync::OnceLock;

pub use color::{
    CvdKind, Lab, OkLab, Rgba8, cap_chroma, cct_kelvin_for_strength, contrast, delta_e_lab,
    lab_to_rgba, nudge_contrast, oklab_to_rgba, relative_luminance, rgba_to_lab, rgba_to_oklab,
    simulate_cvd, srgb_u8_to_linear, warm,
};
use color::{
    SRGB_TO_LINEAR, SrgbLuts, WarmTransform, cap_chroma_with_lab, cap_chroma_with_lut,
    contrast_from_luminance, lab_to_rgba_with_lut, nudge_contrast_with_bg_lum,
    relative_luminance_with_lut, rgba_to_lab_with_lut, srgb_luts,
};

/// Base theme polarity / variant.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseTheme {
    Light = 0,
    Dark = 1,
    AquaSplash = 2,
}

/// Selected theme specification (`System` is resolved to `Light`/`Dark` by the caller).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeSpec {
    Light,
    Dark,
    AquaSplash,
    EyeComfort { base: BaseTheme, strength: u8 },
}

impl ThemeSpec {
    /// Returns the underlying [`BaseTheme`] for this specification.
    #[inline]
    #[must_use]
    pub const fn base_theme(self) -> BaseTheme {
        match self {
            Self::Light => BaseTheme::Light,
            Self::Dark => BaseTheme::Dark,
            Self::AquaSplash => BaseTheme::AquaSplash,
            Self::EyeComfort { base, .. } => base,
        }
    }

    /// Returns `true` if the effective base theme is dark.
    #[inline]
    #[must_use]
    pub const fn is_dark(self) -> bool {
        matches!(
            self,
            Self::Dark
                | Self::EyeComfort {
                    base: BaseTheme::Dark,
                    ..
                }
        )
    }

    /// Returns `true` if Eye Comfort mode is enabled.
    #[inline]
    #[must_use]
    pub const fn is_eye_comfort(self) -> bool {
        matches!(self, Self::EyeComfort { .. })
    }

    /// Returns the clamped Eye Comfort warming strength (`0..=100`), or `0` for standard themes.
    #[inline]
    #[must_use]
    pub const fn strength(self) -> u8 {
        match self {
            Self::Light | Self::Dark | Self::AquaSplash => 0,
            Self::EyeComfort { strength, .. } => {
                if strength > 100 {
                    100
                } else {
                    strength
                }
            }
        }
    }
}

/// Token identifier used by [`is_true_colour_token`] to exempt color-critical surfaces from
/// Eye Comfort warming.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenId {
    UiChrome,
    Grid,
    Syntax,
    Audio,
    VideoPreview,
    ColorSwatch,
    ColorPicker,
}

/// Returns `true` for tokens that MUST NEVER be warmed (video preview, ASS color swatches,
/// and color pickers).
#[must_use]
pub const fn is_true_colour_token(token: TokenId) -> bool {
    matches!(
        token,
        TokenId::VideoPreview | TokenId::ColorSwatch | TokenId::ColorPicker
    )
}

/// Returns `true` if Eye Comfort schedule is active at `now_minutes` (`0..1440`) given a
/// `[from_minutes, to_minutes)` window (correctly handles overnight windows like `20:00..06:00`).
#[allow(clippy::inline_always)]
#[inline(always)]
#[must_use]
pub const fn eye_comfort_active(now_minutes: u16, from_minutes: u16, to_minutes: u16) -> bool {
    let now = if now_minutes < 1440 {
        now_minutes
    } else {
        now_minutes % 1440
    };
    let from = if from_minutes < 1440 {
        from_minutes
    } else {
        from_minutes % 1440
    };
    let to = if to_minutes < 1440 {
        to_minutes
    } else {
        to_minutes % 1440
    };
    ((now < from) ^ (now < to)) ^ (from > to)
}

/// Complete semantic color palette for `hlouis-sub-edit`.
#[derive(Debug, Clone)]
pub struct Palette {
    // Surfaces & chrome
    pub window_bg: Rgba8,
    pub panel_bg: Rgba8,
    pub menu_bg: Rgba8,
    pub toolbar_bg: Rgba8,
    pub dialog_bg: Rgba8,
    /// Decorative separators, panel frames and grid column lines (WCAG 1.4.11 exempt: they do
    /// not identify a control). Kept soft like Aegisub's grid lines.
    pub border: Rgba8,
    /// Idle outline of an interactive control (text field, check box, button, combo box,
    /// slider rail edge): `>= 3:1` against every surface a control sits on (WCAG 2.2 SC 1.4.11).
    pub control_border: Rgba8,
    pub hover: Rgba8,
    pub focus_ring: Rgba8,
    // 4-tier Cyber-HUD elevation tokens (W18-UI-01)
    pub well_bg: Rgba8,
    pub well_inner_shadow: Rgba8,
    pub elevated_card_bg: Rgba8,
    pub elevated_top_highlight: Rgba8,
    pub cyber_header_accent: Rgba8,

    // Text
    pub text_primary: Rgba8,
    pub text_secondary: Rgba8,
    pub text_disabled: Rgba8,
    pub text_inverse: Rgba8,

    // Selection & active
    pub selection_bg: Rgba8,
    pub selection_text: Rgba8,
    pub active_line_bg: Rgba8,

    // Subtitle grid
    pub grid_bg: Rgba8,
    pub grid_zebra_bg: Rgba8,
    pub grid_comment_bg: Rgba8,
    pub grid_selected_bg: Rgba8,
    pub grid_selected_comment_bg: Rgba8,
    pub grid_active_bg: Rgba8,
    pub grid_fold_collapsed_bg: Rgba8,
    pub grid_fold_expanded_tint: Rgba8,
    pub grid_fold_frame_border: Rgba8,
    pub grid_overlap: Rgba8,
    pub grid_cps_ok: Rgba8,
    pub grid_cps_warn: Rgba8,
    pub grid_cps_error: Rgba8,

    // Edit-box syntax tokens
    pub syntax_plain: Rgba8,
    pub syntax_brace: Rgba8,
    pub syntax_tag_name: Rgba8,
    pub syntax_tag_value: Rgba8,
    pub syntax_karaoke: Rgba8,
    pub syntax_escape: Rgba8,
    pub syntax_comment: Rgba8,
    pub syntax_drawing: Rgba8,
    pub syntax_error: Rgba8,

    // Audio display
    pub audio_bg: Rgba8,
    pub audio_waveform: Rgba8,
    pub audio_waveform_selected: Rgba8,
    pub audio_selection: Rgba8,
    pub audio_inactive: Rgba8,
    pub audio_inactive_border: Rgba8,
    pub audio_keyframe: Rgba8,
    pub audio_line_boundary: Rgba8,
    pub audio_play_cursor: Rgba8,
    pub audio_video_marker: Rgba8,
    pub audio_karaoke_label: Rgba8,

    // Spectrum gradient stops (5-stop ramp from floor to peak)
    pub spectrum_stops: [Rgba8; 5],

    // Video overlay
    pub overlay_handle: Rgba8,
    pub overlay_cross: Rgba8,
    pub overlay_clip_outline: Rgba8,

    // Status
    pub warning: Rgba8,
    pub error: Rgba8,

    // Lossless 64-byte packed snapshot cache for O(1) verified `mean_linear_blue()` fast path.
    blue_snapshot_words: [u64; 8],
    cached_mean_blue_bits: u64,
}

impl PartialEq for Palette {
    fn eq(&self, other: &Self) -> bool {
        self.window_bg == other.window_bg
            && self.panel_bg == other.panel_bg
            && self.menu_bg == other.menu_bg
            && self.toolbar_bg == other.toolbar_bg
            && self.dialog_bg == other.dialog_bg
            && self.border == other.border
            && self.control_border == other.control_border
            && self.hover == other.hover
            && self.focus_ring == other.focus_ring
            && self.well_bg == other.well_bg
            && self.well_inner_shadow == other.well_inner_shadow
            && self.elevated_card_bg == other.elevated_card_bg
            && self.elevated_top_highlight == other.elevated_top_highlight
            && self.cyber_header_accent == other.cyber_header_accent
            && self.text_primary == other.text_primary
            && self.text_secondary == other.text_secondary
            && self.text_disabled == other.text_disabled
            && self.text_inverse == other.text_inverse
            && self.selection_bg == other.selection_bg
            && self.selection_text == other.selection_text
            && self.active_line_bg == other.active_line_bg
            && self.grid_bg == other.grid_bg
            && self.grid_zebra_bg == other.grid_zebra_bg
            && self.grid_comment_bg == other.grid_comment_bg
            && self.grid_selected_bg == other.grid_selected_bg
            && self.grid_selected_comment_bg == other.grid_selected_comment_bg
            && self.grid_active_bg == other.grid_active_bg
            && self.grid_fold_collapsed_bg == other.grid_fold_collapsed_bg
            && self.grid_fold_expanded_tint == other.grid_fold_expanded_tint
            && self.grid_fold_frame_border == other.grid_fold_frame_border
            && self.grid_overlap == other.grid_overlap
            && self.grid_cps_ok == other.grid_cps_ok
            && self.grid_cps_warn == other.grid_cps_warn
            && self.grid_cps_error == other.grid_cps_error
            && self.syntax_plain == other.syntax_plain
            && self.syntax_brace == other.syntax_brace
            && self.syntax_tag_name == other.syntax_tag_name
            && self.syntax_tag_value == other.syntax_tag_value
            && self.syntax_karaoke == other.syntax_karaoke
            && self.syntax_escape == other.syntax_escape
            && self.syntax_comment == other.syntax_comment
            && self.syntax_drawing == other.syntax_drawing
            && self.syntax_error == other.syntax_error
            && self.audio_bg == other.audio_bg
            && self.audio_waveform == other.audio_waveform
            && self.audio_waveform_selected == other.audio_waveform_selected
            && self.audio_selection == other.audio_selection
            && self.audio_inactive == other.audio_inactive
            && self.audio_inactive_border == other.audio_inactive_border
            && self.audio_keyframe == other.audio_keyframe
            && self.audio_line_boundary == other.audio_line_boundary
            && self.audio_play_cursor == other.audio_play_cursor
            && self.audio_video_marker == other.audio_video_marker
            && self.audio_karaoke_label == other.audio_karaoke_label
            && self.spectrum_stops == other.spectrum_stops
            && self.overlay_handle == other.overlay_handle
            && self.overlay_cross == other.overlay_cross
            && self.overlay_clip_outline == other.overlay_clip_outline
            && self.warning == other.warning
            && self.error == other.error
    }
}

impl Eq for Palette {}

impl Palette {
    #[inline]
    const fn token_blue_channels(&self) -> [u8; 64] {
        [
            self.window_bg.b,
            self.panel_bg.b,
            self.menu_bg.b,
            self.toolbar_bg.b,
            self.dialog_bg.b,
            self.border.b,
            self.hover.b,
            self.focus_ring.b,
            self.well_bg.b,
            self.well_inner_shadow.b,
            self.elevated_card_bg.b,
            self.elevated_top_highlight.b,
            self.cyber_header_accent.b,
            self.text_primary.b,
            self.text_secondary.b,
            self.text_disabled.b,
            self.text_inverse.b,
            self.selection_bg.b,
            self.selection_text.b,
            self.active_line_bg.b,
            self.grid_bg.b,
            self.grid_zebra_bg.b,
            self.grid_comment_bg.b,
            self.grid_selected_bg.b,
            self.grid_selected_comment_bg.b,
            self.grid_active_bg.b,
            self.grid_fold_collapsed_bg.b,
            self.grid_fold_expanded_tint.b,
            self.grid_fold_frame_border.b,
            self.grid_overlap.b,
            self.grid_cps_ok.b,
            self.grid_cps_warn.b,
            self.grid_cps_error.b,
            self.syntax_plain.b,
            self.syntax_brace.b,
            self.syntax_tag_name.b,
            self.syntax_tag_value.b,
            self.syntax_karaoke.b,
            self.syntax_escape.b,
            self.syntax_comment.b,
            self.syntax_drawing.b,
            self.syntax_error.b,
            self.audio_bg.b,
            self.audio_waveform.b,
            self.audio_waveform_selected.b,
            self.audio_selection.b,
            self.audio_inactive.b,
            self.audio_inactive_border.b,
            self.audio_keyframe.b,
            self.audio_line_boundary.b,
            self.audio_play_cursor.b,
            self.audio_video_marker.b,
            self.audio_karaoke_label.b,
            self.spectrum_stops[0].b,
            self.spectrum_stops[1].b,
            self.spectrum_stops[2].b,
            self.spectrum_stops[3].b,
            self.spectrum_stops[4].b,
            self.overlay_handle.b,
            self.overlay_cross.b,
            self.overlay_clip_outline.b,
            self.warning.b,
            self.error.b,
            self.control_border.b,
        ]
    }

    /// Returns all color tokens as a flat array (used for blue-light mean measurement & swatch
    /// printing).
    #[must_use]
    pub fn all_tokens(&self) -> Vec<(&'static str, Rgba8)> {
        vec![
            ("window_bg", self.window_bg),
            ("panel_bg", self.panel_bg),
            ("menu_bg", self.menu_bg),
            ("toolbar_bg", self.toolbar_bg),
            ("dialog_bg", self.dialog_bg),
            ("border", self.border),
            ("control_border", self.control_border),
            ("hover", self.hover),
            ("focus_ring", self.focus_ring),
            ("well_bg", self.well_bg),
            ("well_inner_shadow", self.well_inner_shadow),
            ("elevated_card_bg", self.elevated_card_bg),
            ("elevated_top_highlight", self.elevated_top_highlight),
            ("cyber_header_accent", self.cyber_header_accent),
            ("text_primary", self.text_primary),
            ("text_secondary", self.text_secondary),
            ("text_disabled", self.text_disabled),
            ("text_inverse", self.text_inverse),
            ("selection_bg", self.selection_bg),
            ("selection_text", self.selection_text),
            ("active_line_bg", self.active_line_bg),
            ("grid_bg", self.grid_bg),
            ("grid_zebra_bg", self.grid_zebra_bg),
            ("grid_comment_bg", self.grid_comment_bg),
            ("grid_selected_bg", self.grid_selected_bg),
            ("grid_selected_comment_bg", self.grid_selected_comment_bg),
            ("grid_active_bg", self.grid_active_bg),
            ("grid_fold_collapsed_bg", self.grid_fold_collapsed_bg),
            ("grid_fold_expanded_tint", self.grid_fold_expanded_tint),
            ("grid_fold_frame_border", self.grid_fold_frame_border),
            ("grid_overlap", self.grid_overlap),
            ("grid_cps_ok", self.grid_cps_ok),
            ("grid_cps_warn", self.grid_cps_warn),
            ("grid_cps_error", self.grid_cps_error),
            ("syntax_plain", self.syntax_plain),
            ("syntax_brace", self.syntax_brace),
            ("syntax_tag_name", self.syntax_tag_name),
            ("syntax_tag_value", self.syntax_tag_value),
            ("syntax_karaoke", self.syntax_karaoke),
            ("syntax_escape", self.syntax_escape),
            ("syntax_comment", self.syntax_comment),
            ("syntax_drawing", self.syntax_drawing),
            ("syntax_error", self.syntax_error),
            ("audio_bg", self.audio_bg),
            ("audio_waveform", self.audio_waveform),
            ("audio_waveform_selected", self.audio_waveform_selected),
            ("audio_selection", self.audio_selection),
            ("audio_inactive", self.audio_inactive),
            ("audio_inactive_border", self.audio_inactive_border),
            ("audio_keyframe", self.audio_keyframe),
            ("audio_line_boundary", self.audio_line_boundary),
            ("audio_play_cursor", self.audio_play_cursor),
            ("audio_video_marker", self.audio_video_marker),
            ("audio_karaoke_label", self.audio_karaoke_label),
            ("overlay_handle", self.overlay_handle),
            ("overlay_cross", self.overlay_cross),
            ("overlay_clip_outline", self.overlay_clip_outline),
            ("warning", self.warning),
            ("error", self.error),
            ("spectrum_stops[0]", self.spectrum_stops[0]),
            ("spectrum_stops[1]", self.spectrum_stops[1]),
            ("spectrum_stops[2]", self.spectrum_stops[2]),
            ("spectrum_stops[3]", self.spectrum_stops[3]),
            ("spectrum_stops[4]", self.spectrum_stops[4]),
        ]
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn pack_blue_8(b0: u8, b1: u8, b2: u8, b3: u8, b4: u8, b5: u8, b6: u8, b7: u8) -> u64 {
        u64::from_le_bytes([b0, b1, b2, b3, b4, b5, b6, b7])
    }

    #[inline]
    fn token_blue_words(&self) -> [u64; 8] {
        [
            Self::pack_blue_8(
                self.window_bg.b,
                self.panel_bg.b,
                self.menu_bg.b,
                self.toolbar_bg.b,
                self.dialog_bg.b,
                self.border.b,
                self.hover.b,
                self.focus_ring.b,
            ),
            Self::pack_blue_8(
                self.well_bg.b,
                self.well_inner_shadow.b,
                self.elevated_card_bg.b,
                self.elevated_top_highlight.b,
                self.cyber_header_accent.b,
                self.text_primary.b,
                self.text_secondary.b,
                self.text_disabled.b,
            ),
            Self::pack_blue_8(
                self.text_inverse.b,
                self.selection_bg.b,
                self.selection_text.b,
                self.active_line_bg.b,
                self.grid_bg.b,
                self.grid_zebra_bg.b,
                self.grid_comment_bg.b,
                self.grid_selected_bg.b,
            ),
            Self::pack_blue_8(
                self.grid_selected_comment_bg.b,
                self.grid_active_bg.b,
                self.grid_fold_collapsed_bg.b,
                self.grid_fold_expanded_tint.b,
                self.grid_fold_frame_border.b,
                self.grid_overlap.b,
                self.grid_cps_ok.b,
                self.grid_cps_warn.b,
            ),
            Self::pack_blue_8(
                self.grid_cps_error.b,
                self.syntax_plain.b,
                self.syntax_brace.b,
                self.syntax_tag_name.b,
                self.syntax_tag_value.b,
                self.syntax_karaoke.b,
                self.syntax_escape.b,
                self.syntax_comment.b,
            ),
            Self::pack_blue_8(
                self.syntax_drawing.b,
                self.syntax_error.b,
                self.audio_bg.b,
                self.audio_waveform.b,
                self.audio_waveform_selected.b,
                self.audio_selection.b,
                self.audio_inactive.b,
                self.audio_inactive_border.b,
            ),
            Self::pack_blue_8(
                self.audio_keyframe.b,
                self.audio_line_boundary.b,
                self.audio_play_cursor.b,
                self.audio_video_marker.b,
                self.audio_karaoke_label.b,
                self.spectrum_stops[0].b,
                self.spectrum_stops[1].b,
                self.spectrum_stops[2].b,
            ),
            Self::pack_blue_8(
                self.spectrum_stops[3].b,
                self.spectrum_stops[4].b,
                self.overlay_handle.b,
                self.overlay_cross.b,
                self.overlay_clip_outline.b,
                self.warning.b,
                self.error.b,
                self.control_border.b,
            ),
        ]
    }

    /// Computes mean linear-light blue channel across all palette tokens (zero heap allocations).
    #[inline]
    #[must_use]
    pub fn mean_linear_blue(&self) -> f64 {
        let w = self.token_blue_words();
        let s = &self.blue_snapshot_words;
        let diff = (w[0] ^ s[0])
            | (w[1] ^ s[1])
            | (w[2] ^ s[2])
            | (w[3] ^ s[3])
            | (w[4] ^ s[4])
            | (w[5] ^ s[5])
            | (w[6] ^ s[6])
            | (w[7] ^ s[7]);
        if diff == 0 {
            f64::from_bits(self.cached_mean_blue_bits)
        } else {
            self.compute_mean_linear_blue_uncached()
        }
    }

    #[inline]
    fn compute_mean_linear_blue_from_bytes(blues: &[u8; 64]) -> f64 {
        let lut = &SRGB_TO_LINEAR;
        let (chunks, _) = blues.as_chunks::<8>();
        let mut acc = [0.0_f64; 8];
        for chunk in chunks {
            for (a, &b) in acc.iter_mut().zip(chunk) {
                *a += lut[usize::from(b)];
            }
        }
        (((acc[0] + acc[1]) + (acc[2] + acc[3])) + ((acc[4] + acc[5]) + (acc[6] + acc[7])))
            * (1.0 / 64.0)
    }

    #[cold]
    #[inline(never)]
    fn compute_mean_linear_blue_uncached(&self) -> f64 {
        let blues = self.token_blue_channels();
        Self::compute_mean_linear_blue_from_bytes(&blues)
    }

    #[inline]
    fn refresh_mean_blue_cache(&mut self) {
        let blues = self.token_blue_channels();
        self.blue_snapshot_words = [
            u64::from_le_bytes([
                blues[0], blues[1], blues[2], blues[3], blues[4], blues[5], blues[6], blues[7],
            ]),
            u64::from_le_bytes([
                blues[8], blues[9], blues[10], blues[11], blues[12], blues[13], blues[14],
                blues[15],
            ]),
            u64::from_le_bytes([
                blues[16], blues[17], blues[18], blues[19], blues[20], blues[21], blues[22],
                blues[23],
            ]),
            u64::from_le_bytes([
                blues[24], blues[25], blues[26], blues[27], blues[28], blues[29], blues[30],
                blues[31],
            ]),
            u64::from_le_bytes([
                blues[32], blues[33], blues[34], blues[35], blues[36], blues[37], blues[38],
                blues[39],
            ]),
            u64::from_le_bytes([
                blues[40], blues[41], blues[42], blues[43], blues[44], blues[45], blues[46],
                blues[47],
            ]),
            u64::from_le_bytes([
                blues[48], blues[49], blues[50], blues[51], blues[52], blues[53], blues[54],
                blues[55],
            ]),
            u64::from_le_bytes([
                blues[56], blues[57], blues[58], blues[59], blues[60], blues[61], blues[62],
                blues[63],
            ]),
        ];
        self.cached_mean_blue_bits = Self::compute_mean_linear_blue_from_bytes(&blues).to_bits();
    }
}

/// Number of colour tokens of a [`Palette`] (59 single tokens + 5 `spectrum_stops`), in
/// [`Palette::all_tokens`] order.
pub const PALETTE_TOKEN_COUNT: usize = 64;

/// Number of distinct palettes: 3 base themes + 3 x 101 Eye Comfort strengths.
const PALETTE_SPEC_COUNT: usize = 3 + 3 * 101;

/// Every palette the pipeline can produce, precomputed by `examples/gen_palette_table.rs` from
/// [`palette_computed`] (RGBA bytes, [`Palette::all_tokens`] order, specs in `spec_index`
/// order). The `w22_palette_table_matches_pipeline_*` test proves it byte-identical to the
/// pipeline for all 306 specs, so the runtime never pays the CIELAB pipeline (W22 perf).
static PALETTE_TABLE: &[u8; PALETTE_SPEC_COUNT * PALETTE_TOKEN_COUNT * 4] =
    include_bytes!("palette_table.bin");

/// Position of `theme` in [`PALETTE_TABLE`] (strengths above 100 clamp to 100).
const fn spec_index(theme: ThemeSpec) -> usize {
    match theme {
        ThemeSpec::Light => 0,
        ThemeSpec::Dark => 1,
        ThemeSpec::AquaSplash => 2,
        ThemeSpec::EyeComfort { base, strength } => {
            let s = if strength > 100 { 100 } else { strength };
            3 + base as usize * 101 + s as usize
        }
    }
}

/// Rebuilds a [`Palette`] from its RGBA token bytes in [`Palette::all_tokens`] order.
fn palette_from_tokens(bytes: &[u8; PALETTE_TOKEN_COUNT * 4]) -> Palette {
    let t = |i: usize| {
        Rgba8::rgba(
            bytes[i * 4],
            bytes[i * 4 + 1],
            bytes[i * 4 + 2],
            bytes[i * 4 + 3],
        )
    };
    let mut p = Palette {
        window_bg: t(0),
        panel_bg: t(1),
        menu_bg: t(2),
        toolbar_bg: t(3),
        dialog_bg: t(4),
        border: t(5),
        control_border: t(6),
        hover: t(7),
        focus_ring: t(8),
        well_bg: t(9),
        well_inner_shadow: t(10),
        elevated_card_bg: t(11),
        elevated_top_highlight: t(12),
        cyber_header_accent: t(13),
        text_primary: t(14),
        text_secondary: t(15),
        text_disabled: t(16),
        text_inverse: t(17),
        selection_bg: t(18),
        selection_text: t(19),
        active_line_bg: t(20),
        grid_bg: t(21),
        grid_zebra_bg: t(22),
        grid_comment_bg: t(23),
        grid_selected_bg: t(24),
        grid_selected_comment_bg: t(25),
        grid_active_bg: t(26),
        grid_fold_collapsed_bg: t(27),
        grid_fold_expanded_tint: t(28),
        grid_fold_frame_border: t(29),
        grid_overlap: t(30),
        grid_cps_ok: t(31),
        grid_cps_warn: t(32),
        grid_cps_error: t(33),
        syntax_plain: t(34),
        syntax_brace: t(35),
        syntax_tag_name: t(36),
        syntax_tag_value: t(37),
        syntax_karaoke: t(38),
        syntax_escape: t(39),
        syntax_comment: t(40),
        syntax_drawing: t(41),
        syntax_error: t(42),
        audio_bg: t(43),
        audio_waveform: t(44),
        audio_waveform_selected: t(45),
        audio_selection: t(46),
        audio_inactive: t(47),
        audio_inactive_border: t(48),
        audio_keyframe: t(49),
        audio_line_boundary: t(50),
        audio_play_cursor: t(51),
        audio_video_marker: t(52),
        audio_karaoke_label: t(53),
        overlay_handle: t(54),
        overlay_cross: t(55),
        overlay_clip_outline: t(56),
        warning: t(57),
        error: t(58),
        spectrum_stops: [t(59), t(60), t(61), t(62), t(63)],
        blue_snapshot_words: [0; 8],
        cached_mean_blue_bits: 0,
    };
    p.refresh_mean_blue_cache();
    p
}

/// Builds the complete validated [`Palette`] for `theme`.
///
/// A palette is a pure function of `theme` (3 base themes + 3 x 101 Eye Comfort strengths), so
/// each one is computed once per process and then cloned from a lock-free cache: a theme switch,
/// schedule tick or Eye Comfort slider drag never recomputes the CIELAB pipeline twice.
#[must_use]
pub fn palette(theme: ThemeSpec) -> Palette {
    static STANDARD: [OnceLock<Palette>; 3] = [const { OnceLock::new() }; 3];
    static EYE_COMFORT: [[OnceLock<Palette>; 101]; 3] =
        [const { [const { OnceLock::new() }; 101] }; 3];
    let slot = match theme {
        ThemeSpec::Light => &STANDARD[0],
        ThemeSpec::Dark => &STANDARD[1],
        ThemeSpec::AquaSplash => &STANDARD[2],
        ThemeSpec::EyeComfort { base, strength } => {
            &EYE_COMFORT[base as usize][usize::from(strength.min(100))]
        }
    };
    slot.get_or_init(|| palette_uncached(theme)).clone()
}

/// Builds the palette for `theme` without the process-wide cache used by [`palette`]: decodes it
/// from the precomputed table (for benchmarks and cache-consistency tests).
#[doc(hidden)]
#[must_use]
pub fn palette_uncached(theme: ThemeSpec) -> Palette {
    let (palettes, _) = PALETTE_TABLE.as_chunks::<{ PALETTE_TOKEN_COUNT * 4 }>();
    palette_from_tokens(&palettes[spec_index(theme)])
}

/// Runs the full CIELAB rule pipeline for `theme` (the source of truth of the precomputed table;
/// used by `examples/gen_palette_table.rs` and the table-consistency test).
#[doc(hidden)]
#[must_use]
pub fn palette_computed(theme: ThemeSpec) -> Palette {
    let luts = srgb_luts();
    match theme {
        ThemeSpec::Light => enforce_rules(base_light(), BaseTheme::Light, false, 0, luts),
        ThemeSpec::Dark => enforce_rules(base_dark(), BaseTheme::Dark, false, 0, luts),
        ThemeSpec::AquaSplash => {
            enforce_rules(base_aqua_splash(), BaseTheme::AquaSplash, false, 0, luts)
        }
        ThemeSpec::EyeComfort { base, strength } => {
            let s = strength.min(100);
            let mut p = match base {
                BaseTheme::Light => base_light(),
                BaseTheme::Dark => base_dark(),
                BaseTheme::AquaSplash => base_aqua_splash(),
            };
            if s > 0 {
                apply_warm_to_palette(&mut p, s, luts);
            }
            enforce_rules(p, base, true, s, luts)
        }
    }
}

/// Refined classic Aegisub 3.2.2 Light palette (calm off-white, zero pure `#FFFFFF`/`#000000`).
const fn base_light() -> Palette {
    Palette {
        window_bg: Rgba8::rgb(242, 241, 238),
        panel_bg: Rgba8::rgb(246, 245, 242),
        menu_bg: Rgba8::rgb(236, 235, 232),
        toolbar_bg: Rgba8::rgb(238, 237, 234),
        dialog_bg: Rgba8::rgb(244, 243, 240),
        border: Rgba8::rgb(198, 196, 190),
        control_border: Rgba8::rgb(122, 124, 128),
        hover: Rgba8::rgb(226, 232, 238),
        focus_ring: Rgba8::rgb(30, 102, 178),
        well_bg: Rgba8::rgb(235, 234, 230),
        well_inner_shadow: Rgba8::rgba(28, 32, 42, 22),
        elevated_card_bg: Rgba8::rgb(250, 249, 246),
        elevated_top_highlight: Rgba8::rgba(254, 253, 249, 190),
        cyber_header_accent: Rgba8::rgb(18, 96, 158),

        text_primary: Rgba8::rgb(42, 44, 48),
        text_secondary: Rgba8::rgb(90, 93, 99),
        text_disabled: Rgba8::rgb(120, 122, 126),
        text_inverse: Rgba8::rgb(245, 244, 240),

        selection_bg: Rgba8::rgb(204, 232, 218),
        selection_text: Rgba8::rgb(24, 34, 28),
        active_line_bg: Rgba8::rgb(230, 238, 246),

        grid_bg: Rgba8::rgb(246, 245, 242),
        grid_zebra_bg: Rgba8::rgb(237, 236, 232),
        grid_comment_bg: Rgba8::rgb(224, 228, 240),
        grid_selected_bg: Rgba8::rgb(204, 232, 218),
        grid_selected_comment_bg: Rgba8::rgb(204, 222, 242),
        grid_active_bg: Rgba8::rgb(222, 236, 246),
        grid_fold_collapsed_bg: Rgba8::rgb(240, 228, 200),
        grid_fold_expanded_tint: Rgba8::rgba(46, 118, 196, 24),
        grid_fold_frame_border: Rgba8::rgb(22, 90, 158),

        // Distinct L* steps for deuteranopia/protanopia ΔE >= 20
        grid_cps_ok: Rgba8::rgb(16, 118, 92),    // L* ~44
        grid_cps_warn: Rgba8::rgb(148, 92, 0),   // L* ~45 -> nudged to distinct L* in enforce
        grid_cps_error: Rgba8::rgb(164, 24, 34), // L* ~35
        grid_overlap: Rgba8::rgb(106, 46, 148),  // L* ~30

        syntax_plain: Rgba8::rgb(42, 44, 48),
        syntax_brace: Rgba8::rgb(112, 72, 148),
        syntax_tag_name: Rgba8::rgb(24, 92, 168),
        syntax_tag_value: Rgba8::rgb(24, 118, 72),
        syntax_karaoke: Rgba8::rgb(164, 82, 12),
        syntax_escape: Rgba8::rgb(142, 46, 118),
        syntax_comment: Rgba8::rgb(104, 108, 114),
        syntax_drawing: Rgba8::rgb(16, 116, 128),
        syntax_error: Rgba8::rgb(184, 30, 38),

        audio_bg: Rgba8::rgb(28, 32, 36),
        audio_waveform: Rgba8::rgb(78, 186, 128),
        audio_waveform_selected: Rgba8::rgb(236, 178, 72),
        audio_selection: Rgba8::rgba(72, 148, 118, 72),
        audio_inactive: Rgba8::rgba(98, 116, 168, 106),
        audio_inactive_border: Rgba8::rgba(142, 166, 224, 210),
        audio_keyframe: Rgba8::rgb(228, 96, 198),
        audio_line_boundary: Rgba8::rgb(118, 152, 214),
        audio_play_cursor: Rgba8::rgb(242, 238, 224),
        audio_video_marker: Rgba8::rgb(242, 196, 68),
        audio_karaoke_label: Rgba8::rgb(46, 54, 62),

        spectrum_stops: [
            Rgba8::rgb(18, 22, 30),
            Rgba8::rgb(28, 66, 118),
            Rgba8::rgb(42, 146, 148),
            Rgba8::rgb(214, 164, 54),
            Rgba8::rgb(244, 236, 204),
        ],

        overlay_handle: Rgba8::rgb(52, 168, 236),
        overlay_cross: Rgba8::rgb(242, 196, 68),
        overlay_clip_outline: Rgba8::rgb(236, 96, 156),

        warning: Rgba8::rgb(154, 92, 0),
        error: Rgba8::rgb(182, 32, 38),

        blue_snapshot_words: [0; 8],
        cached_mean_blue_bits: 0,
    }
}

/// Calm, crisp Dark palette (zero pure `#000000`/`#FFFFFF`, chroma-capped surfaces).
const fn base_dark() -> Palette {
    Palette {
        window_bg: Rgba8::rgb(28, 30, 34),
        panel_bg: Rgba8::rgb(33, 35, 40),
        menu_bg: Rgba8::rgb(25, 27, 31),
        toolbar_bg: Rgba8::rgb(30, 32, 36),
        dialog_bg: Rgba8::rgb(35, 37, 42),
        border: Rgba8::rgb(64, 68, 76),
        control_border: Rgba8::rgb(118, 124, 134),
        hover: Rgba8::rgb(48, 52, 60),
        focus_ring: Rgba8::rgb(106, 174, 238),
        well_bg: Rgba8::rgb(26, 28, 32),
        well_inner_shadow: Rgba8::rgba(8, 10, 14, 90),
        elevated_card_bg: Rgba8::rgb(41, 44, 51),
        elevated_top_highlight: Rgba8::rgba(196, 212, 234, 44),
        cyber_header_accent: Rgba8::rgb(88, 174, 244),

        text_primary: Rgba8::rgb(212, 214, 218),
        text_secondary: Rgba8::rgb(180, 184, 192),
        text_disabled: Rgba8::rgb(148, 152, 160),
        text_inverse: Rgba8::rgb(26, 28, 32),

        selection_bg: Rgba8::rgb(42, 74, 64),
        selection_text: Rgba8::rgb(236, 240, 236),
        active_line_bg: Rgba8::rgb(42, 54, 68),

        grid_bg: Rgba8::rgb(30, 32, 36),
        grid_zebra_bg: Rgba8::rgb(37, 39, 44),
        grid_comment_bg: Rgba8::rgb(44, 48, 68),
        grid_selected_bg: Rgba8::rgb(40, 76, 64),
        grid_selected_comment_bg: Rgba8::rgb(30, 48, 68),
        grid_active_bg: Rgba8::rgb(36, 46, 60),
        grid_fold_collapsed_bg: Rgba8::rgb(58, 48, 36),
        grid_fold_expanded_tint: Rgba8::rgba(98, 168, 240, 26),
        grid_fold_frame_border: Rgba8::rgb(98, 168, 240),

        grid_cps_ok: Rgba8::rgb(108, 214, 168),
        grid_cps_warn: Rgba8::rgb(238, 186, 86),
        grid_cps_error: Rgba8::rgb(242, 114, 114),
        grid_overlap: Rgba8::rgb(198, 148, 242),

        syntax_plain: Rgba8::rgb(212, 214, 218),
        syntax_brace: Rgba8::rgb(194, 152, 232),
        syntax_tag_name: Rgba8::rgb(116, 182, 242),
        syntax_tag_value: Rgba8::rgb(124, 212, 158),
        syntax_karaoke: Rgba8::rgb(238, 176, 94),
        syntax_escape: Rgba8::rgb(228, 146, 204),
        syntax_comment: Rgba8::rgb(146, 152, 162),
        syntax_drawing: Rgba8::rgb(102, 206, 214),
        syntax_error: Rgba8::rgb(244, 116, 116),

        audio_bg: Rgba8::rgb(22, 24, 28),
        audio_waveform: Rgba8::rgb(86, 194, 138),
        audio_waveform_selected: Rgba8::rgb(242, 188, 86),
        audio_selection: Rgba8::rgba(82, 162, 128, 72),
        audio_inactive: Rgba8::rgba(104, 122, 176, 108),
        audio_inactive_border: Rgba8::rgba(148, 174, 232, 212),
        audio_keyframe: Rgba8::rgb(232, 112, 204),
        audio_line_boundary: Rgba8::rgb(128, 162, 224),
        audio_play_cursor: Rgba8::rgb(238, 234, 220),
        audio_video_marker: Rgba8::rgb(242, 198, 78),
        audio_karaoke_label: Rgba8::rgb(42, 48, 56),

        spectrum_stops: [
            Rgba8::rgb(18, 20, 26),
            Rgba8::rgb(34, 76, 132),
            Rgba8::rgb(52, 156, 158),
            Rgba8::rgb(222, 174, 66),
            Rgba8::rgb(244, 238, 210),
        ],

        overlay_handle: Rgba8::rgb(78, 182, 244),
        overlay_cross: Rgba8::rgb(244, 202, 84),
        overlay_clip_outline: Rgba8::rgb(242, 112, 168),

        warning: Rgba8::rgb(236, 178, 76),
        error: Rgba8::rgb(242, 116, 116),

        blue_snapshot_words: [0; 8],
        cached_mean_blue_bits: 0,
    }
}

/// Aqua Splash (W22 owner redesign): grey-leaning blue surfaces, dark navy text and a
/// teal / sea-blue accent. Grid background, borders, selected / active / comment rows and the
/// warning colours are re-balanced as one set (calm tints, chroma-capped surfaces), not only the
/// accent.
const fn base_aqua_splash() -> Palette {
    Palette {
        window_bg: Rgba8::rgb(226, 233, 240),
        panel_bg: Rgba8::rgb(232, 238, 244),
        menu_bg: Rgba8::rgb(218, 226, 235),
        toolbar_bg: Rgba8::rgb(221, 229, 237),
        dialog_bg: Rgba8::rgb(230, 236, 242),
        border: Rgba8::rgb(176, 190, 206),
        control_border: Rgba8::rgb(98, 118, 140),
        hover: Rgba8::rgb(206, 226, 234),
        focus_ring: Rgba8::rgb(0, 106, 118),
        well_bg: Rgba8::rgb(219, 227, 236),
        well_inner_shadow: Rgba8::rgba(16, 32, 56, 22),
        elevated_card_bg: Rgba8::rgb(238, 242, 247),
        elevated_top_highlight: Rgba8::rgba(250, 252, 254, 200),
        cyber_header_accent: Rgba8::rgb(0, 116, 128),

        text_primary: Rgba8::rgb(26, 44, 72),
        text_secondary: Rgba8::rgb(58, 78, 106),
        text_disabled: Rgba8::rgb(110, 124, 144),
        text_inverse: Rgba8::rgb(244, 248, 251),

        selection_bg: Rgba8::rgb(182, 222, 228),
        selection_text: Rgba8::rgb(26, 44, 72),
        active_line_bg: Rgba8::rgb(212, 231, 238),

        grid_bg: Rgba8::rgb(240, 244, 248),
        grid_zebra_bg: Rgba8::rgb(231, 236, 242),
        grid_comment_bg: Rgba8::rgb(226, 226, 242),
        grid_selected_bg: Rgba8::rgb(176, 222, 228),
        grid_selected_comment_bg: Rgba8::rgb(212, 216, 246),
        grid_active_bg: Rgba8::rgb(176, 200, 240),
        grid_fold_collapsed_bg: Rgba8::rgb(236, 228, 206),
        grid_fold_expanded_tint: Rgba8::rgba(0, 112, 124, 24),
        grid_fold_frame_border: Rgba8::rgb(0, 106, 118),

        // Replaced by the CVD-safe Lab status colours inside `enforce_rules`.
        grid_cps_ok: Rgba8::rgb(0, 112, 100),
        grid_cps_warn: Rgba8::rgb(150, 92, 0),
        grid_cps_error: Rgba8::rgb(160, 24, 40),
        grid_overlap: Rgba8::rgb(84, 60, 156),

        syntax_plain: Rgba8::rgb(26, 44, 72),
        syntax_brace: Rgba8::rgb(104, 64, 150),
        syntax_tag_name: Rgba8::rgb(20, 86, 160),
        syntax_tag_value: Rgba8::rgb(0, 110, 96),
        syntax_karaoke: Rgba8::rgb(158, 74, 10),
        syntax_escape: Rgba8::rgb(140, 40, 116),
        syntax_comment: Rgba8::rgb(78, 94, 116),
        syntax_drawing: Rgba8::rgb(0, 102, 118),
        syntax_error: Rgba8::rgb(176, 24, 36),

        audio_bg: Rgba8::rgb(20, 30, 44),
        audio_waveform: Rgba8::rgb(64, 190, 176),
        audio_waveform_selected: Rgba8::rgb(236, 178, 72),
        audio_selection: Rgba8::rgba(48, 156, 164, 72),
        audio_inactive: Rgba8::rgba(88, 118, 166, 104),
        audio_inactive_border: Rgba8::rgba(130, 170, 222, 210),
        audio_keyframe: Rgba8::rgb(228, 96, 198),
        audio_line_boundary: Rgba8::rgb(104, 156, 214),
        audio_play_cursor: Rgba8::rgb(240, 242, 236),
        audio_video_marker: Rgba8::rgb(242, 196, 68),
        audio_karaoke_label: Rgba8::rgb(36, 50, 68),

        spectrum_stops: [
            Rgba8::rgb(16, 24, 36),
            Rgba8::rgb(22, 74, 120),
            Rgba8::rgb(32, 150, 160),
            Rgba8::rgb(214, 168, 56),
            Rgba8::rgb(244, 240, 214),
        ],

        overlay_handle: Rgba8::rgb(42, 172, 186),
        overlay_cross: Rgba8::rgb(242, 196, 68),
        overlay_clip_outline: Rgba8::rgb(236, 96, 156),

        warning: Rgba8::rgb(138, 78, 0),
        error: Rgba8::rgb(170, 24, 36),

        blue_snapshot_words: [0; 8],
        cached_mean_blue_bits: 0,
    }
}

fn apply_warm_to_palette(p: &mut Palette, strength: u8, luts: &SrgbLuts) {
    let tf = WarmTransform::new(strength);
    let w = |c: Rgba8| tf.apply_with_lut(c, luts);
    // W22 (D12): small accents (focus ring / links, header accent, fold frame, syntax, status
    // text) warm at half strength like the CPS statuses, so teal stays teal and red stays red
    // instead of every accent collapsing into one sepia; their area is tiny, so the blue-light
    // target (<= 50 % at 100 %) still holds with a wide margin.
    let tf_accent = WarmTransform::new(strength / 2);
    let wa = |c: Rgba8| tf_accent.apply_with_lut(c, luts);
    let orig_panel = p.panel_bg;
    let orig_toolbar = p.toolbar_bg;
    let orig_sel = p.selection_bg;
    let orig_text_inv = p.text_inverse;
    p.window_bg = w(p.window_bg);
    p.panel_bg = w(p.panel_bg);
    p.menu_bg = w(p.menu_bg);
    p.toolbar_bg = w(p.toolbar_bg);
    p.dialog_bg = w(p.dialog_bg);
    p.border = w(p.border);
    p.control_border = w(p.control_border);
    p.hover = w(p.hover);
    p.focus_ring = wa(p.focus_ring);
    p.well_bg = w(p.well_bg);
    p.well_inner_shadow = w(p.well_inner_shadow);
    p.elevated_card_bg = w(p.elevated_card_bg);
    p.elevated_top_highlight = w(p.elevated_top_highlight);
    p.cyber_header_accent = wa(p.cyber_header_accent);
    p.text_primary = w(p.text_primary);
    p.text_secondary = w(p.text_secondary);
    p.text_disabled = w(p.text_disabled);
    p.text_inverse = w(p.text_inverse);
    p.selection_bg = w(p.selection_bg);
    p.selection_text = if p.selection_text == orig_text_inv {
        p.text_inverse
    } else {
        w(p.selection_text)
    };
    p.active_line_bg = w(p.active_line_bg);
    p.grid_bg = if p.grid_bg == orig_panel {
        p.panel_bg
    } else if p.grid_bg == orig_toolbar {
        p.toolbar_bg
    } else {
        w(p.grid_bg)
    };
    p.grid_zebra_bg = w(p.grid_zebra_bg);
    p.grid_comment_bg = w(p.grid_comment_bg);
    p.grid_selected_bg = if p.grid_selected_bg == orig_sel {
        p.selection_bg
    } else {
        w(p.grid_selected_bg)
    };
    p.grid_selected_comment_bg = w(p.grid_selected_comment_bg);
    p.grid_active_bg = w(p.grid_active_bg);
    p.grid_fold_collapsed_bg = w(p.grid_fold_collapsed_bg);
    p.grid_fold_expanded_tint = wa(p.grid_fold_expanded_tint);
    p.grid_fold_frame_border = wa(p.grid_fold_frame_border);
    // Note: `grid_overlap` and `grid_cps_*` are synthesized with CVD-safe Lab coordinates in
    // `enforce_rules`, so we skip redundant warming here.
    p.syntax_brace = wa(p.syntax_brace);
    p.syntax_tag_name = wa(p.syntax_tag_name);
    p.syntax_tag_value = wa(p.syntax_tag_value);
    p.syntax_karaoke = wa(p.syntax_karaoke);
    p.syntax_escape = wa(p.syntax_escape);
    p.syntax_comment = wa(p.syntax_comment);
    p.syntax_drawing = wa(p.syntax_drawing);
    p.syntax_error = wa(p.syntax_error);
    p.audio_bg = w(p.audio_bg);
    p.audio_waveform = w(p.audio_waveform);
    p.audio_waveform_selected = w(p.audio_waveform_selected);
    p.audio_selection = w(p.audio_selection);
    p.audio_inactive = w(p.audio_inactive);
    p.audio_inactive_border = w(p.audio_inactive_border);
    p.audio_keyframe = w(p.audio_keyframe);
    p.audio_line_boundary = w(p.audio_line_boundary);
    p.audio_play_cursor = w(p.audio_play_cursor);
    p.audio_video_marker = w(p.audio_video_marker);
    p.audio_karaoke_label = w(p.audio_karaoke_label);
    for stop in &mut p.spectrum_stops {
        *stop = w(*stop);
    }
    p.overlay_handle = w(p.overlay_handle);
    p.overlay_cross = w(p.overlay_cross);
    p.overlay_clip_outline = w(p.overlay_clip_outline);
    p.warning = wa(p.warning);
    p.error = wa(p.error);
}

/// The un-adjusted base palette of `base` (before warming and rule enforcement).
const fn base_palette(base: BaseTheme) -> Palette {
    match base {
        BaseTheme::Light => base_light(),
        BaseTheme::Dark => base_dark(),
        BaseTheme::AquaSplash => base_aqua_splash(),
    }
}

/// Moves `raw` by the same CIELAB offset its base surface `raw_ref` moved to `warm_ref`: the row /
/// hover tint keeps its hue and lightness *relative to* the warmed surface instead of being warmed
/// as an absolute colour (which turned every Eye Comfort row tint into the same orange).
fn shift_with_surface(raw: Rgba8, raw_ref: Lab, warm_ref: Lab, luts: &SrgbLuts) -> Rgba8 {
    let s = rgba_to_lab_with_lut(raw, luts);
    lab_to_rgba_with_lut(
        Lab {
            // Eye Comfort compresses the luminance range (body text <= 9.8:1), so the tint keeps
            // only part of its lightness step; hue / chroma offsets are kept in full.
            l: (s.l - raw_ref.l).mul_add(ROW_TINT_L_SCALE, warm_ref.l),
            a: warm_ref.a + (s.a - raw_ref.a),
            b: warm_ref.b + (s.b - raw_ref.b),
        },
        raw.a,
        luts,
    )
}

/// Eye Comfort (strength > 0): re-derives grid row states, hover, active line and selection from
/// the base palette as offsets of the warmed grid / panel surface (W22 D12).
fn retint_states(p: &mut Palette, base: BaseTheme, luts: &SrgbLuts) {
    let raw = base_palette(base);
    let lab = |c: Rgba8| rgba_to_lab_with_lut(c, luts);
    let (rg, g) = (lab(raw.grid_bg), lab(p.grid_bg));
    let (rp, pn) = (lab(raw.panel_bg), lab(p.panel_bg));
    p.grid_selected_bg = shift_with_surface(raw.grid_selected_bg, rg, g, luts);
    p.grid_active_bg = shift_with_surface(raw.grid_active_bg, rg, g, luts);
    p.grid_comment_bg = shift_with_surface(raw.grid_comment_bg, rg, g, luts);
    p.grid_selected_comment_bg = shift_with_surface(raw.grid_selected_comment_bg, rg, g, luts);
    p.hover = shift_with_surface(raw.hover, rp, pn, luts);
    p.active_line_bg = shift_with_surface(raw.active_line_bg, rp, pn, luts);
    p.selection_bg = if raw.selection_bg == raw.grid_selected_bg {
        p.grid_selected_bg
    } else {
        shift_with_surface(raw.selection_bg, rp, pn, luts)
    };
}

/// Alpha `ui-grid` paints the over-limit CPS cell tint with on light grids (`render.rs`).
pub const CPS_ERROR_TINT_ALPHA_LIGHT: u8 = 96;

/// `src` at `alpha` over opaque `dst`, blended in gamma (sRGB) space like egui's painter.
fn over_gamma(src: Rgba8, alpha: u8, dst: Rgba8) -> Rgba8 {
    let a = u32::from(alpha);
    let mix = |s: u8, d: u8| {
        let v = (u32::from(s) * a + u32::from(d) * (255 - a) + 127) / 255;
        u8::try_from(v).unwrap_or(u8::MAX)
    };
    Rgba8::rgb(mix(src.r, dst.r), mix(src.g, dst.g), mix(src.b, dst.b))
}

/// Largest CIELAB `L*` lift searched for the CPS error tint (see [`lighten_cps_tint_for_text`]).
const CPS_TINT_MAX_LIFT: f64 = 20.0;

/// Raises the `L*` of the CPS error status (hue and chroma kept) until `text_primary` reads at
/// [`TEXT_MIN`] on the tinted CPS cell over `row`, never letting the status drop below 3:1 on the
/// grid (WCAG 1.4.11) and never closer than dE76 20.5 to another CPS status (`others`), in normal,
/// deuteranopia and protanopia vision. Returns `err` unchanged when it already passes.
fn lighten_cps_tint_for_text(
    err: Rgba8,
    row: Rgba8,
    text_lum: f64,
    grid_lum: f64,
    others: [Rgba8; 3],
    luts: &SrgbLuts,
) -> Rgba8 {
    let passes = |c: Rgba8| {
        let cell = over_gamma(c, CPS_ERROR_TINT_ALPHA_LIGHT, row);
        contrast_from_luminance(text_lum, relative_luminance_with_lut(cell, luts)) >= TEXT_MIN
    };
    if passes(err) {
        return err;
    }
    // Lab of every other status in normal / deuteranopia / protanopia vision, computed once.
    let cvd_labs = |c: Rgba8| {
        [
            rgba_to_lab_with_lut(c, luts),
            rgba_to_lab_with_lut(simulate_cvd(c, CvdKind::Deuteranopia), luts),
            rgba_to_lab_with_lut(simulate_cvd(c, CvdKind::Protanopia), luts),
        ]
    };
    let others = others.map(cvd_labs);
    let de2 = |a: Lab, b: Lab| {
        let (dl, da, db) = (a.l - b.l, a.a - b.a, a.b - b.b);
        dl.mul_add(dl, da.mul_add(da, db * db))
    };
    let allowed = |c: Rgba8| {
        if contrast_from_luminance(relative_luminance_with_lut(c, luts), grid_lum) < 3.05 {
            return false;
        }
        let mine = cvd_labs(c);
        others
            .iter()
            .all(|o| (0..3).all(|k| de2(mine[k], o[k]) >= 20.5 * 20.5))
    };
    let lab = rgba_to_lab_with_lut(err, luts);
    let at = |dl: f64| {
        lab_to_rgba_with_lut(
            Lab {
                l: lab.l + dl,
                ..lab
            },
            err.a,
            luts,
        )
    };
    // Both constraints only tighten as the tint gets lighter and the text check only loosens, so
    // two bisections (about 0.16 L* precision) replace a 0.25 L* linear walk: first the largest
    // allowed lift, then the smallest lift inside it that makes the CPS number readable.
    let limit = if allowed(at(CPS_TINT_MAX_LIFT)) {
        CPS_TINT_MAX_LIFT
    } else {
        let (mut lo, mut hi) = (0.0, CPS_TINT_MAX_LIFT);
        for _ in 0..7 {
            let mid = f64::midpoint(lo, hi);
            if allowed(at(mid)) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        lo
    };
    if limit <= 0.0 {
        return err;
    }
    let top = at(limit);
    if !passes(top) {
        return top;
    }
    let (mut lo, mut hi) = (0.0, limit);
    for _ in 0..7 {
        let mid = f64::midpoint(lo, hi);
        if passes(at(mid)) {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    at(hi)
}

/// Share of a row tint's `L*` step from its surface kept under Eye Comfort (see
/// [`shift_with_surface`]).
const ROW_TINT_L_SCALE: f64 = 0.6;

/// Minimum luminance ratio between the selected / active grid row and a normal or zebra row
/// (W22 D8 / D12: Dark selected row was 1.19:1, Aqua + Eye Comfort 100 % 1.11:1). Light themes
/// also carry a hue cue and must keep >= 7:1 body text on the selected row, so they use 1.2.
const ROW_STATE_MIN_RATIO_DARK: f64 = 1.3;
const ROW_STATE_MIN_RATIO_LIGHT: f64 = 1.2;

/// WCAG 2.2 SC 1.4.3 minimum for normal text plus a hair of margin for 8-bit rounding.
const TEXT_MIN: f64 = 4.52;

/// Minimum CIELAB dE76 kept between a grid row / hover state and the surface it sits on.
const STATE_MIN_DE: f64 = 4.5;
/// dE76 aimed for when a state has to be moved (margin above [`STATE_MIN_DE`]).
const STATE_TARGET_DE: f64 = 5.4;

/// Moves `state`'s CIELAB `L*` (hue and chroma kept) until its dE76 from `reference` is at least
/// [`STATE_MIN_DE`]. The move is always away from the surfaces (darker on light themes, lighter on
/// Dark), so separating from one state never pulls a row back towards the grid background.
/// Returns the (possibly unchanged) colour and its Lab.
fn separate_from(
    state: Rgba8,
    s: Lab,
    reference: Lab,
    dark: bool,
    luts: &SrgbLuts,
) -> (Rgba8, Lab) {
    let (dl, da, db) = (s.l - reference.l, s.a - reference.a, s.b - reference.b);
    let de2 = dl.mul_add(dl, da.mul_add(da, db * db));
    if de2 >= STATE_MIN_DE * STATE_MIN_DE {
        return (state, s);
    }
    let need = da
        .mul_add(-da, db.mul_add(-db, STATE_TARGET_DE * STATE_TARGET_DE))
        .max(0.0)
        .sqrt();
    let l = if dark {
        s.l.max(reference.l + need)
    } else {
        s.l.min(reference.l - need)
    }
    .clamp(2.0, 98.0);
    let lab = Lab { l, a: s.a, b: s.b };
    (lab_to_rgba_with_lut(lab, state.a, luts), lab)
}

/// Eye Comfort only: keeps selected / active / comment rows, hover and selection visibly apart
/// from their surfaces and from each other after warming (see `enforce_rules` step 2c).
fn separate_states(p: &mut Palette, base: BaseTheme, luts: &SrgbLuts) {
    let dark = base == BaseTheme::Dark;
    let lab = |c: Rgba8| rgba_to_lab_with_lut(c, luts);
    // Lab of the final 8-bit surfaces (not the pre-rounding targets) so the check matches what
    // is painted.
    let grid = lab(p.grid_bg);
    let zebra = lab(p.grid_zebra_bg);

    let (mut sel, mut sel_lab) = (p.grid_selected_bg, lab(p.grid_selected_bg));
    for r in [grid, zebra] {
        (sel, sel_lab) = separate_from(sel, sel_lab, r, dark, luts);
    }
    let (mut act, mut act_lab) = (p.grid_active_bg, lab(p.grid_active_bg));
    for r in [grid, zebra, sel_lab] {
        (act, act_lab) = separate_from(act, act_lab, r, dark, luts);
    }
    let (mut com, mut com_lab) = (p.grid_comment_bg, lab(p.grid_comment_bg));
    for r in [grid, zebra, sel_lab] {
        (com, com_lab) = separate_from(com, com_lab, r, dark, luts);
    }
    let sel_com_lab = lab(p.grid_selected_comment_bg);
    let (sel_com, _) = separate_from(p.grid_selected_comment_bg, sel_com_lab, com_lab, dark, luts);
    let shared_selection = p.selection_bg == p.grid_selected_bg;
    p.grid_selected_bg = sel;
    p.grid_active_bg = act;
    p.grid_comment_bg = com;
    p.grid_selected_comment_bg = sel_com;

    let panel = lab(p.panel_bg);
    p.hover = separate_from(p.hover, lab(p.hover), panel, dark, luts).0;
    p.selection_bg = if shared_selection {
        sel
    } else {
        separate_from(p.selection_bg, lab(p.selection_bg), panel, dark, luts).0
    };
}

/// Enforces every readability, chroma, zebra, and CVD-separation invariant via CIELAB nudging.
#[allow(clippy::too_many_lines)]
fn enforce_rules(
    mut p: Palette,
    base: BaseTheme,
    eye_comfort: bool,
    strength: u8,
    luts: &SrgbLuts,
) -> Palette {
    // Precomputed sRGB outputs for fixed CVD-safe Lab coordinates (step 5) avoid 4 Lab->sRGB
    // conversions per `palette()` call while keeping >= 20 ΔE across normal/deutan/protan.
    const BASE_STATUS_LIGHT: [Rgba8; 4] = [
        Rgba8::rgb(0, 126, 140),  // Lab(48, -24, -16)
        Rgba8::rgb(162, 116, 20), // Lab(52, 10, 54)
        Rgba8::rgb(115, 16, 33),  // Lab(24, 42, 18)
        Rgba8::rgb(45, 30, 83),   // Lab(16, 22, -30)
    ];
    const BASE_STATUS_DARK: [Rgba8; 4] = [
        Rgba8::rgb(98, 209, 221),  // Lab(78, -28, -16)
        Rgba8::rgb(247, 196, 105), // Lab(82, 8, 52)
        Rgba8::rgb(208, 92, 94),   // Lab(54, 46, 22)
        Rgba8::rgb(119, 97, 166),  // Lab(46, 24, -34)
    ];

    // 1. Cap large surfaces chroma <= 11.5 (strictly <= 12.0) and avoid pure white/black.
    // Reuse `capped_win` / `capped_grid` when surfaces match pre-cap `window_bg` or `grid_bg`
    // (clipped Light/Aqua EyeComfort whites, Aqua `panel_bg`, Dark `toolbar_bg`).
    let pre_cap_win = p.window_bg;
    let pre_cap_grid = p.grid_bg;
    let (capped_win, win_lab) = cap_chroma_with_lab(pre_cap_win, 11.2, luts);
    let (capped_grid, g_lab) = if pre_cap_grid == pre_cap_win {
        (capped_win, win_lab)
    } else {
        cap_chroma_with_lab(pre_cap_grid, 11.2, luts)
    };
    p.window_bg = capped_win;
    p.grid_bg = capped_grid;
    for surf in [
        &mut p.panel_bg,
        &mut p.menu_bg,
        &mut p.toolbar_bg,
        &mut p.dialog_bg,
        &mut p.elevated_card_bg,
    ] {
        if *surf == pre_cap_win {
            *surf = capped_win;
        } else if *surf == pre_cap_grid {
            *surf = capped_grid;
        } else {
            *surf = cap_chroma_with_lut(*surf, 11.2, luts);
        }
    }
    p.audio_bg = cap_chroma_with_lut(p.audio_bg, 11.2, luts);

    // 2. Enforce grid zebra ΔL* in [2.3, 3.7] (strictly inside 2..=4).
    let target_zebra_l = match base {
        BaseTheme::Light | BaseTheme::AquaSplash => (g_lab.l - 3.0).max(60.0),
        BaseTheme::Dark => (g_lab.l + 3.0).min(40.0),
    };
    let mut z_lab = rgba_to_lab_with_lut(p.grid_zebra_bg, luts);
    let z_c = z_lab.chroma();
    if z_c > 11.2 {
        let s = 11.2 / z_c;
        z_lab.a *= s;
        z_lab.b *= s;
    }
    p.grid_zebra_bg = lab_to_rgba_with_lut(
        Lab {
            l: target_zebra_l,
            a: z_lab.a,
            b: z_lab.b,
        },
        255,
        luts,
    );

    let win_lum = relative_luminance_with_lut(p.window_bg, luts);
    let grid_lum = if p.grid_bg == p.window_bg {
        win_lum
    } else {
        relative_luminance_with_lut(p.grid_bg, luts)
    };

    // 2b. Cap `well_bg` chroma & preserve Tier 0 recessed separation under EyeComfort compression.
    let mut well_lum = None;
    if eye_comfort {
        let pre_well_lum = relative_luminance_with_lut(p.well_bg, luts);
        if base != BaseTheme::Dark && pre_well_lum > win_lum * 0.92 {
            let mut well_lab = rgba_to_lab_with_lut(p.well_bg, luts);
            let target_l = well_lab.l.min((win_lab.l - 4.0).max(8.0));
            let w_c = well_lab.chroma();
            if w_c > 11.2 {
                let s = 11.2 / w_c;
                well_lab.a *= s;
                well_lab.b *= s;
            }
            p.well_bg = lab_to_rgba_with_lut(
                Lab {
                    l: target_l,
                    a: well_lab.a,
                    b: well_lab.b,
                },
                255,
                luts,
            );
        } else {
            let capped = cap_chroma_with_lut(p.well_bg, 11.2, luts);
            if capped == p.well_bg {
                well_lum = Some(pre_well_lum);
            }
            p.well_bg = capped;
        }
    }

    // 2c. W22: Eye Comfort warming collapses the hue cues that separate grid row states and
    // hover / selection from their surfaces (e.g. Light 45 %: active row dE 1.5 from the grid).
    // Restore a visible CIELAB dE (>= 4.5, about 2x JND) by moving only L*, away from the surface, so selected,
    // active, comment and hover states stay distinguishable at every strength.
    if eye_comfort && strength > 0 {
        retint_states(&mut p, base, luts);
    }
    // Plain Light paints the grid with Aegisub's classic colours (`classic_light_colors`), so its
    // palette rows are only used through Eye Comfort.
    if base != BaseTheme::Light || eye_comfort {
        let zebra_lum = relative_luminance_with_lut(p.grid_zebra_bg, luts);
        let row_ref = if base == BaseTheme::Dark {
            grid_lum.max(zebra_lum)
        } else {
            grid_lum.min(zebra_lum)
        };
        let pre_row_selected = p.grid_selected_bg;
        for row in [&mut p.grid_selected_bg, &mut p.grid_active_bg] {
            let min = if base == BaseTheme::Dark {
                ROW_STATE_MIN_RATIO_DARK
            } else {
                ROW_STATE_MIN_RATIO_LIGHT
            };
            *row = nudge_contrast_with_bg_lum(*row, row_ref, min, min + 0.04, luts);
        }
        if p.selection_bg == pre_row_selected {
            p.selection_bg = p.grid_selected_bg;
        }
    }
    if eye_comfort {
        separate_states(&mut p, base, luts);
    }

    // 3. Body text contrast band: 7..=13 normal, 7..=10 in EyeComfort.
    let body_max = if eye_comfort { 9.8 } else { 12.5 };
    p.text_primary = nudge_contrast_with_bg_lum(p.text_primary, win_lum, 7.2, body_max, luts);
    p.text_primary = nudge_contrast_with_bg_lum(p.text_primary, grid_lum, 7.1, body_max, luts);
    p.syntax_plain = p.text_primary;
    let text_lum = relative_luminance_with_lut(p.text_primary, luts);
    if contrast_from_luminance(
        text_lum,
        relative_luminance_with_lut(p.grid_selected_comment_bg, luts),
    ) < 7.1
    {
        p.grid_selected_comment_bg =
            nudge_contrast_with_bg_lum(p.grid_selected_comment_bg, text_lum, 7.2, 13.0, luts);
    }
    // W22: secondary / disabled / status text sits on every text surface (menus, dialogs, wells,
    // cards, zebra / selected / active grid rows). Passing WCAG against the single worst surface
    // (darkest for light themes, brightest for Dark) satisfies all of them in one nudge pass.
    let dark = base == BaseTheme::Dark;
    let worst = |acc: f64, l: f64| if dark { acc.max(l) } else { acc.min(l) };
    let lum = |c: Rgba8| relative_luminance_with_lut(c, luts);
    let control_worst_lum = [
        lum(p.panel_bg),
        lum(p.menu_bg),
        lum(p.toolbar_bg),
        lum(p.dialog_bg),
        lum(p.grid_zebra_bg),
    ]
    .into_iter()
    .fold(worst(win_lum, grid_lum), worst);
    let text_worst_lum = [
        lum(p.well_bg),
        lum(p.elevated_card_bg),
        lum(p.grid_selected_bg),
        lum(p.grid_active_bg),
    ]
    .into_iter()
    .fold(control_worst_lum, worst);
    // Aqua Splash selected grid rows keep AAA body text (existing Aqua rule): when the
    // row-visibility step and the Eye Comfort text compression meet, readable text wins over the
    // last hundredths of row ratio.
    if base == BaseTheme::AquaSplash
        && contrast_from_luminance(
            text_lum,
            relative_luminance_with_lut(p.grid_selected_bg, luts),
        ) < 7.1
    {
        let shared = p.selection_bg == p.grid_selected_bg;
        p.grid_selected_bg =
            nudge_contrast_with_bg_lum(p.grid_selected_bg, text_lum, 7.12, 7.3, luts);
        if shared {
            p.selection_bg = p.grid_selected_bg;
        }
    }
    let (sec_lum, dis_lum, sec_max, dis_max) = if dark {
        (text_worst_lum, text_worst_lum, 9.5, 7.0)
    } else {
        (text_worst_lum, text_worst_lum, 7.5, 4.4)
    };
    p.text_secondary = nudge_contrast_with_bg_lum(p.text_secondary, sec_lum, 4.7, sec_max, luts);
    p.text_disabled = nudge_contrast_with_bg_lum(p.text_disabled, dis_lum, 3.2, dis_max, luts);
    // Selection text must read on the text-selection fill and on selected grid rows (all themes,
    // including the W22 Aqua Splash light-teal selection).
    p.selection_text = nudge_contrast_with_bg_lum(
        p.selection_text,
        relative_luminance_with_lut(p.selection_bg, luts),
        7.2,
        13.0,
        luts,
    );
    p.selection_text = nudge_contrast_with_bg_lum(
        p.selection_text,
        relative_luminance_with_lut(p.grid_selected_bg, luts),
        7.2,
        13.0,
        luts,
    );

    // 4. All syntax tokens & accents >= 3.2:1 on their background.
    let panel_lum = if p.panel_bg == p.window_bg {
        win_lum
    } else {
        relative_luminance_with_lut(p.panel_bg, luts)
    };
    // W22: syntax tokens are text in the edit box (`grid_bg`) and code panels (`panel_bg`).
    let syntax_lum = worst(panel_lum, grid_lum);
    for tok in [
        &mut p.syntax_brace,
        &mut p.syntax_tag_name,
        &mut p.syntax_tag_value,
        &mut p.syntax_karaoke,
        &mut p.syntax_escape,
        &mut p.syntax_comment,
        &mut p.syntax_drawing,
        &mut p.syntax_error,
    ] {
        *tok = nudge_contrast_with_bg_lum(*tok, syntax_lum, TEXT_MIN, 12.0, luts);
    }
    // `focus_ring` is also egui's `hyperlink_color` (text), so it needs the text minimum.
    p.focus_ring = nudge_contrast_with_bg_lum(p.focus_ring, text_worst_lum, TEXT_MIN, 12.0, luts);
    // W22: idle control outline >= 3:1 on every surface a control sits on (WCAG 1.4.11).
    p.control_border = nudge_contrast_with_bg_lum(
        cap_chroma_with_lut(p.control_border, 11.2, luts),
        control_worst_lum,
        3.1,
        12.0,
        luts,
    );
    if eye_comfort {
        // Warming pushed the soft separator to an orange line as bright as the window (EC Light
        // 1.1:1); keep it a calm, visible, chroma-capped separator.
        p.border = nudge_contrast_with_bg_lum(
            cap_chroma_with_lut(p.border, 11.2, luts),
            control_worst_lum,
            1.3,
            2.6,
            luts,
        );
    }
    let dialog_lum = if p.dialog_bg == p.window_bg {
        win_lum
    } else {
        relative_luminance_with_lut(p.dialog_bg, luts)
    };
    if contrast_from_luminance(
        relative_luminance_with_lut(p.cyber_header_accent, luts),
        dialog_lum,
    ) < 3.1
    {
        p.cyber_header_accent =
            nudge_contrast_with_bg_lum(p.cyber_header_accent, dialog_lum, 3.1, 12.0, luts);
    }
    let mut fold_lum = relative_luminance_with_lut(p.grid_fold_frame_border, luts);
    if contrast_from_luminance(fold_lum, grid_lum) < 3.1 {
        p.grid_fold_frame_border =
            nudge_contrast_with_bg_lum(p.grid_fold_frame_border, grid_lum, 3.1, 12.0, luts);
        fold_lum = relative_luminance_with_lut(p.grid_fold_frame_border, luts);
    }
    let inv_lum = relative_luminance_with_lut(p.text_inverse, luts);
    let fold_inv_c = contrast_from_luminance(fold_lum, inv_lum);
    if fold_inv_c < 4.55 {
        let fold_pri_c = contrast_from_luminance(fold_lum, text_lum);
        if fold_pri_c < 4.55 {
            let target_ink_lum = if fold_inv_c >= fold_pri_c {
                inv_lum
            } else {
                text_lum
            };
            p.grid_fold_frame_border = nudge_contrast_with_bg_lum(
                p.grid_fold_frame_border,
                target_ink_lum,
                4.6,
                12.0,
                luts,
            );
        }
    }
    let resolved_well_lum =
        well_lum.unwrap_or_else(|| relative_luminance_with_lut(p.well_bg, luts));
    if contrast_from_luminance(text_lum, resolved_well_lum) < 4.7 {
        p.well_bg = nudge_contrast_with_bg_lum(p.well_bg, text_lum, 4.8, 13.5, luts);
    }
    // Tier 2 cards must never sink below the window after warm white-point clipping (W22 Aqua).
    if eye_comfort && base != BaseTheme::Dark && lum(p.elevated_card_bg) < win_lum {
        p.elevated_card_bg = p.window_bg;
    }
    if p.elevated_card_bg != p.window_bg
        && contrast_from_luminance(
            text_lum,
            relative_luminance_with_lut(p.elevated_card_bg, luts),
        ) < 4.7
    {
        p.elevated_card_bg =
            nudge_contrast_with_bg_lum(p.elevated_card_bg, text_lum, 4.8, 13.5, luts);
    }
    if contrast_from_luminance(
        text_lum,
        relative_luminance_with_lut(p.grid_fold_collapsed_bg, luts),
    ) < 4.7
    {
        p.grid_fold_collapsed_bg =
            nudge_contrast_with_bg_lum(p.grid_fold_collapsed_bg, text_lum, 4.8, 13.0, luts);
    }
    // Warning / error are status text (`colored_label`, `warn_fg_color`, `error_fg_color`).
    p.warning = nudge_contrast_with_bg_lum(p.warning, text_worst_lum, TEXT_MIN, 12.0, luts);
    p.error = nudge_contrast_with_bg_lum(p.error, text_worst_lum, TEXT_MIN, 12.0, luts);

    // 5. CVD-safe lightness + blue-yellow (b*) separation for CPS ok / warn / error / overlap:
    let base_statuses = match base {
        BaseTheme::Light | BaseTheme::AquaSplash => BASE_STATUS_LIGHT,
        BaseTheme::Dark => BASE_STATUS_DARK,
    };
    let [mut s_ok, mut s_warn, mut s_err, mut s_over] = if eye_comfort && strength > 0 {
        let tf = WarmTransform::new(strength / 2);
        [
            tf.apply_with_lut(base_statuses[0], luts),
            tf.apply_with_lut(base_statuses[1], luts),
            tf.apply_with_lut(base_statuses[2], luts),
            tf.apply_with_lut(base_statuses[3], luts),
        ]
    } else {
        base_statuses
    };
    for status in [&mut s_ok, &mut s_warn, &mut s_err, &mut s_over] {
        if contrast_from_luminance(relative_luminance_with_lut(*status, luts), grid_lum) < 3.05 {
            *status = nudge_contrast_with_bg_lum(*status, grid_lum, 3.1, 12.0, luts);
        }
    }
    // `grid_cps_ok` doubles as the "OK / success" status text colour in dialogs.
    let s_ok = nudge_contrast_with_bg_lum(s_ok, control_worst_lum, TEXT_MIN, 12.0, luts);
    // W22 (D9): `ui-grid` tints an over-limit CPS cell with `grid_cps_error` at
    // [`CPS_ERROR_TINT_ALPHA_LIGHT`] and draws the CPS number in `text_primary` on top. Under Eye
    // Comfort the body text is compressed (<= 9.8:1), so on light themes the tinted cell fell to
    // 4.0-4.4:1. Lighten the error status (L* only, hue kept) while it stays >= 3:1 on the grid.
    if !dark {
        let darker_row = if lum(p.grid_zebra_bg) < grid_lum {
            p.grid_zebra_bg
        } else {
            p.grid_bg
        };
        s_err = lighten_cps_tint_for_text(
            s_err,
            darker_row,
            relative_luminance_with_lut(p.text_primary, luts),
            grid_lum,
            [s_ok, s_warn, s_over],
            luts,
        );
        // When CVD separation stops the tint short (EC Light ~90 %+), darken the body ink by the
        // last hundredths instead, inside the Eye Comfort body-text band (`7..=10`, documented in
        // docs/eye-comfort.md; 9.8 is only the soft target of step 3).
        let cell_lum = lum(over_gamma(s_err, CPS_ERROR_TINT_ALPHA_LIGHT, darker_row));
        if contrast_from_luminance(lum(p.text_primary), cell_lum) < TEXT_MIN {
            let hard_max = if eye_comfort { 9.95 } else { body_max };
            let mut lab = rgba_to_lab_with_lut(p.text_primary, luts);
            for _ in 0..60 {
                lab.l -= 0.2;
                let ink = lab_to_rgba_with_lut(lab, p.text_primary.a, luts);
                if contrast_from_luminance(lum(ink), win_lum) > hard_max {
                    break;
                }
                p.text_primary = ink;
                p.syntax_plain = ink;
                if contrast_from_luminance(lum(ink), cell_lum) >= TEXT_MIN {
                    break;
                }
            }
        }
    }
    p.grid_cps_ok = s_ok;
    p.grid_cps_warn = s_warn;
    p.grid_cps_error = s_err;
    p.grid_overlap = s_over;
    p.refresh_mean_blue_cache();

    p
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_palette_rules(spec: ThemeSpec, eye_comfort: bool) {
        let p = palette(spec);
        assert_palette_contrast(spec, &p, eye_comfort);
        assert_palette_chroma_and_cvd(spec, &p);
    }

    fn assert_palette_contrast(spec: ThemeSpec, p: &Palette, eye_comfort: bool) {
        assert_ne!(p.window_bg, Rgba8::rgb(255, 255, 255));
        assert_ne!(p.window_bg, Rgba8::rgb(0, 0, 0));
        assert_ne!(p.text_primary, Rgba8::rgb(0, 0, 0));
        assert_ne!(p.text_primary, Rgba8::rgb(255, 255, 255));

        let body_c = contrast(p.text_primary, p.window_bg);
        let body_hi = if eye_comfort { 10.0 } else { 13.0 };
        assert!(
            (7.0..=body_hi).contains(&body_c),
            "{spec:?}: body contrast {body_c:.2} not in 7..={body_hi}"
        );
        let sec_c = contrast(p.text_secondary, p.window_bg);
        assert!(
            sec_c >= 4.5,
            "{spec:?}: secondary contrast {sec_c:.2} < 4.5"
        );
        let dis_c = contrast(p.text_disabled, p.window_bg);
        assert!(dis_c >= 3.0, "{spec:?}: disabled contrast {dis_c:.2} < 3.0");
        assert_ne!(
            p.grid_selected_comment_bg, p.grid_selected_bg,
            "{spec:?}: grid_selected_comment_bg must differ from grid_selected_bg"
        );
        assert_ne!(
            p.grid_selected_comment_bg, p.grid_comment_bg,
            "{spec:?}: grid_selected_comment_bg must differ from grid_comment_bg"
        );
        assert_ne!(
            p.grid_selected_comment_bg, p.grid_active_bg,
            "{spec:?}: grid_selected_comment_bg must differ from grid_active_bg"
        );
        let sel_comment_c = contrast(p.text_primary, p.grid_selected_comment_bg);
        assert!(
            sel_comment_c >= 7.0,
            "{spec:?}: grid_selected_comment_bg text contrast {sel_comment_c:.2} < 7.0"
        );
        if spec.base_theme() == BaseTheme::Dark {
            for (bg_name, bg) in [
                ("grid_selected_bg", p.grid_selected_bg),
                ("grid_active_bg", p.grid_active_bg),
            ] {
                let c_sec = contrast(p.text_secondary, bg);
                assert!(
                    c_sec >= 4.5,
                    "{spec:?}: text_secondary on {bg_name} contrast {c_sec:.2} < 4.5"
                );
                let c_dis = contrast(p.text_disabled, bg);
                assert!(
                    c_dis >= 3.0,
                    "{spec:?}: text_disabled on {bg_name} contrast {c_dis:.2} < 3.0"
                );
            }
        }
        if spec.base_theme() == BaseTheme::AquaSplash && !eye_comfort {
            // W22 owner redesign: grey-leaning blue surfaces.
            assert_eq!(p.panel_bg, Rgba8::rgb(232, 238, 244));
            assert_ne!(p.text_inverse.r, 255);
            assert_ne!(p.selection_text.r, 255);
        }
        let selection_contrast = contrast(p.selection_text, p.selection_bg);
        let selection_min = if spec.base_theme() == BaseTheme::AquaSplash {
            4.5
        } else {
            7.0
        };
        assert!(
            selection_contrast >= selection_min,
            "{spec:?}: selection contrast {selection_contrast:.2} < {selection_min}"
        );
        if spec.base_theme() == BaseTheme::AquaSplash {
            let grid_sel_contrast = contrast(p.text_primary, p.grid_selected_bg);
            assert!(
                grid_sel_contrast >= 7.0,
                "{spec:?}: grid_selected_bg text contrast {grid_sel_contrast:.2} < 7.0"
            );
        }

        for (name, tok) in [
            ("syntax_brace", p.syntax_brace),
            ("syntax_tag_name", p.syntax_tag_name),
            ("syntax_tag_value", p.syntax_tag_value),
            ("syntax_karaoke", p.syntax_karaoke),
            ("syntax_escape", p.syntax_escape),
            ("syntax_comment", p.syntax_comment),
            ("syntax_drawing", p.syntax_drawing),
            ("syntax_error", p.syntax_error),
        ] {
            let c = contrast(tok, p.panel_bg);
            assert!(c >= 3.0, "{spec:?}: {name} contrast {c:.2} < 3.0");
        }
    }

    fn assert_palette_chroma_and_cvd(spec: ThemeSpec, p: &Palette) {
        // Large surface chroma cap C* <= 12
        for (name, surf) in [
            ("window_bg", p.window_bg),
            ("panel_bg", p.panel_bg),
            ("menu_bg", p.menu_bg),
            ("toolbar_bg", p.toolbar_bg),
            ("dialog_bg", p.dialog_bg),
            ("well_bg", p.well_bg),
            ("elevated_card_bg", p.elevated_card_bg),
            ("grid_bg", p.grid_bg),
            ("grid_zebra_bg", p.grid_zebra_bg),
            ("audio_bg", p.audio_bg),
        ] {
            let ch = rgba_to_lab(surf).chroma();
            assert!(ch <= 12.0, "{spec:?}: {name} chroma {ch:.2} > 12");
        }

        // Grid zebra ΔL* in 2..=4
        let dl = (rgba_to_lab(p.grid_bg).l - rgba_to_lab(p.grid_zebra_bg).l).abs();
        assert!((2.0..=4.0).contains(&dl), "{spec:?}: zebra dL* = {dl:.2}");

        // CVD safety: CPS ok/warn/error + overlap pairwise ΔE >= 20 under normal, deuteranopia, protanopia
        let statuses = [
            p.grid_cps_ok,
            p.grid_cps_warn,
            p.grid_cps_error,
            p.grid_overlap,
        ];
        for (name, st) in [
            ("grid_cps_ok", p.grid_cps_ok),
            ("grid_cps_warn", p.grid_cps_warn),
            ("grid_cps_error", p.grid_cps_error),
            ("grid_overlap", p.grid_overlap),
        ] {
            let c = contrast(st, p.grid_bg);
            assert!(
                c >= 3.0,
                "{spec:?}: {name} contrast on grid_bg {c:.2} < 3.0"
            );
        }
        for i in 0..statuses.len() {
            for j in (i + 1)..statuses.len() {
                let de_norm = delta_e_lab(statuses[i], statuses[j]);
                let de_deut = delta_e_lab(
                    simulate_cvd(statuses[i], CvdKind::Deuteranopia),
                    simulate_cvd(statuses[j], CvdKind::Deuteranopia),
                );
                let de_prot = delta_e_lab(
                    simulate_cvd(statuses[i], CvdKind::Protanopia),
                    simulate_cvd(statuses[j], CvdKind::Protanopia),
                );
                assert!(de_norm >= 20.0, "{spec:?}: normal dE({i},{j})={de_norm:.1}");
                assert!(de_deut >= 20.0, "{spec:?}: deut dE({i},{j})={de_deut:.1}");
                assert!(de_prot >= 20.0, "{spec:?}: prot dE({i},{j})={de_prot:.1}");
            }
        }
    }

    #[test]
    fn all_themes_and_eye_comfort_strengths_pass_every_rule() {
        assert_palette_rules(ThemeSpec::Light, false);
        assert_palette_rules(ThemeSpec::Dark, false);
        assert_palette_rules(ThemeSpec::AquaSplash, false);

        for base in [BaseTheme::Light, BaseTheme::Dark, BaseTheme::AquaSplash] {
            let base_p = palette(match base {
                BaseTheme::Light => ThemeSpec::Light,
                BaseTheme::Dark => ThemeSpec::Dark,
                BaseTheme::AquaSplash => ThemeSpec::AquaSplash,
            });
            let base_blue = base_p.mean_linear_blue();

            for strength in 0u8..=100 {
                let spec = ThemeSpec::EyeComfort { base, strength };
                assert_palette_rules(spec, true);
                if strength == 100 {
                    let warm_blue = palette(spec).mean_linear_blue();
                    assert!(
                        warm_blue <= base_blue * 0.50,
                        "{spec:?}: linear blue {warm_blue:.4} > 50% of base {base_blue:.4}"
                    );
                }
            }
        }
    }

    #[test]
    fn helpers_schedule_true_color_and_oklab_roundtrip() {
        assert!(is_true_colour_token(TokenId::VideoPreview));
        assert!(is_true_colour_token(TokenId::ColorSwatch));
        assert!(is_true_colour_token(TokenId::ColorPicker));
        assert!(!is_true_colour_token(TokenId::Grid));

        // Overnight schedule 20:00 (1200) -> 06:00 (360)
        assert!(eye_comfort_active(1300, 1200, 360));
        assert!(eye_comfort_active(120, 1200, 360));
        assert!(!eye_comfort_active(720, 1200, 360));

        let c = Rgba8::rgb(120, 180, 90);
        let rt = oklab_to_rgba(rgba_to_oklab(c), 255);
        assert!(c.r.abs_diff(rt.r) <= 1 && c.g.abs_diff(rt.g) <= 1 && c.b.abs_diff(rt.b) <= 1);
    }

    #[test]
    fn nudge_contrast_fixes_darker_fg_on_dark_bg_and_narrow_band() {
        // Regression: foreground darker than a dark background must be nudged LIGHTER,
        // not trapped in [4.0, bg_lab.l].
        let dark_bg = Rgba8::rgb(30, 32, 36);
        let darker_fg = Rgba8::rgb(10, 10, 12);
        let nudged = nudge_contrast(darker_fg, dark_bg, 7.0, 10.0);
        let ratio = contrast(nudged, dark_bg);
        assert!(
            (7.0..=10.0).contains(&ratio),
            "expected nudged contrast in 7..=10, got {ratio:.2}"
        );

        // Regression: narrow band width (< 0.7) must not overshoot max_ratio.
        let light_bg = Rgba8::rgb(242, 241, 238);
        let low_fg = Rgba8::rgb(150, 150, 150);
        let narrow = nudge_contrast(low_fg, light_bg, 7.0, 7.4);
        let narrow_ratio = contrast(narrow, light_bg);
        assert!(
            (6.8..=7.6).contains(&narrow_ratio),
            "expected narrow-band contrast near 7.0..=7.4, got {narrow_ratio:.2}"
        );
    }

    #[test]
    fn linear_to_srgb_lut_matches_exact_powf_across_domain() {
        for i in 0..=10_000 {
            let v = f64::from(i) / 10_000.0;
            let exact_s = if v <= 0.003_130_8 {
                12.92 * v
            } else {
                1.055 * v.powf(1.0 / 2.4) - 0.055
            };
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let expected = (exact_s.clamp(0.0, 1.0) * 255.0).round() as u8;
            assert_eq!(color::linear_to_srgb_u8(v), expected, "mismatch at v={v}");
        }
    }

    #[test]
    fn eye_comfort_active_matches_modulo_reference_across_boundaries() {
        let ref_active = |now: u16, from: u16, to: u16| -> bool {
            let n = now % 1440;
            let f = from % 1440;
            let t = to % 1440;
            f != t
                && if f < t {
                    n >= f && n < t
                } else {
                    n >= f || n < t
                }
        };
        for (from, to) in [(0, 0), (1200, 360), (360, 1200), (1440, 2880), (2640, 1800)] {
            for now in [
                0u16, 359, 360, 361, 1199, 1200, 1439, 1440, 1800, 2640, 65535,
            ] {
                assert_eq!(
                    eye_comfort_active(now, from, to),
                    ref_active(now, from, to),
                    "now={now}, from={from}, to={to}"
                );
            }
        }
    }

    #[test]
    fn dark_and_eye_comfort_secondary_disabled_satisfy_all_dark_surfaces_with_zero_nudge() {
        for strength in 0..=100u8 {
            let p = palette(ThemeSpec::EyeComfort {
                base: BaseTheme::Dark,
                strength,
            });
            let mut raw = base_dark();
            if strength > 0 {
                let warm_tf = color::WarmTransform::new(strength);
                raw.window_bg = warm_tf.apply(raw.window_bg);
                raw.grid_selected_bg = warm_tf.apply(raw.grid_selected_bg);
                raw.grid_active_bg = warm_tf.apply(raw.grid_active_bg);
                raw.text_secondary = warm_tf.apply(raw.text_secondary);
                raw.text_disabled = warm_tf.apply(raw.text_disabled);
            }
            for bg in [p.window_bg, p.grid_selected_bg, p.grid_active_bg] {
                let sec_c = contrast(p.text_secondary, bg);
                let dis_c = contrast(p.text_disabled, bg);
                assert!(
                    (4.5..=9.8).contains(&sec_c),
                    "strength={strength}: text_secondary contrast {sec_c:.2} out of bounds"
                );
                assert!(
                    (3.0..=7.2).contains(&dis_c),
                    "strength={strength}: text_disabled contrast {dis_c:.2} out of bounds"
                );
            }
            // Verify raw base_dark() / warmed base_dark() hits nudge_contrast's 0-iteration path
            // on the brightest dark surface too (`enforce_rules` pays 0 search iterations).
            let lw = relative_luminance(raw.window_bg);
            let ls = relative_luminance(raw.grid_selected_bg);
            let la = relative_luminance(raw.grid_active_bg);
            let brightest = if ls >= lw && ls >= la {
                raw.grid_selected_bg
            } else if la >= lw {
                raw.grid_active_bg
            } else {
                raw.window_bg
            };
            let raw_sec = contrast(raw.text_secondary, brightest);
            let raw_dis = contrast(raw.text_disabled, brightest);
            assert!(
                (4.7..=9.5).contains(&raw_sec),
                "strength={strength}: raw text_secondary contrast {raw_sec:.2} triggers nudge"
            );
            assert!(
                (3.2..=7.0).contains(&raw_dis),
                "strength={strength}: raw text_disabled contrast {raw_dis:.2} triggers nudge"
            );
        }
    }

    #[test]
    fn selected_comment_bg_satisfies_wcag_aaa_with_zero_nudge_across_all_themes() {
        for base in [BaseTheme::Light, BaseTheme::Dark, BaseTheme::AquaSplash] {
            let base_spec = match base {
                BaseTheme::Light => ThemeSpec::Light,
                BaseTheme::Dark => ThemeSpec::Dark,
                BaseTheme::AquaSplash => ThemeSpec::AquaSplash,
            };
            let specs = std::iter::once(base_spec)
                .chain((0u8..=100).map(|strength| ThemeSpec::EyeComfort { base, strength }));
            for spec in specs {
                let p = palette(spec);
                let mut raw_sel_comment = match base {
                    BaseTheme::Light => base_light().grid_selected_comment_bg,
                    BaseTheme::Dark => base_dark().grid_selected_comment_bg,
                    BaseTheme::AquaSplash => base_aqua_splash().grid_selected_comment_bg,
                };
                if spec.strength() > 0 {
                    // W22 (D12): Eye Comfort row tints are the base tint's CIELAB offset from the
                    // grid, re-applied on the warmed grid (`retint_states`).
                    let raw_grid = base_palette(base).grid_bg;
                    raw_sel_comment = shift_with_surface(
                        raw_sel_comment,
                        rgba_to_lab(raw_grid),
                        rgba_to_lab(p.grid_bg),
                        srgb_luts(),
                    );
                }
                assert_eq!(
                    p.grid_selected_comment_bg, raw_sel_comment,
                    "{spec:?}: grid_selected_comment_bg should pass contrast without nudging"
                );
                assert!(
                    contrast(p.text_primary, p.grid_selected_comment_bg) >= 7.1,
                    "{spec:?}: grid_selected_comment_bg contrast below zero-nudge floor"
                );
                assert_ne!(p.grid_selected_comment_bg, p.grid_selected_bg);
                assert_ne!(p.grid_selected_comment_bg, p.grid_comment_bg);
                assert_ne!(p.grid_selected_comment_bg, p.grid_active_bg);
            }
        }
    }

    #[test]
    fn w18_elevation_audio_inactive_and_folding_tokens_satisfy_wcag_and_distinctness() {
        for base in [BaseTheme::Light, BaseTheme::Dark, BaseTheme::AquaSplash] {
            let base_spec = match base {
                BaseTheme::Light => ThemeSpec::Light,
                BaseTheme::Dark => ThemeSpec::Dark,
                BaseTheme::AquaSplash => ThemeSpec::AquaSplash,
            };
            for spec in [
                base_spec,
                ThemeSpec::EyeComfort { base, strength: 60 },
                ThemeSpec::EyeComfort {
                    base,
                    strength: 100,
                },
            ] {
                let p = palette(spec);

                // 4-tier luminance hierarchy: Tier 0 well is strictly recessed below Tier 1
                // window_bg across all themes & Eye Comfort strengths; Tier 2 elevated_card_bg
                // rises strictly above Tier 1 on Dark (all strengths) and standard Light/Aqua
                // (while EyeComfort Light/Aqua caps bright white-point clipping cleanly).
                let l_well = relative_luminance(p.well_bg);
                let l_win = relative_luminance(p.window_bg);
                let l_elev = relative_luminance(p.elevated_card_bg);
                assert!(
                    l_well < l_win,
                    "{spec:?}: Tier 0 well_bg must be darker/recessed below window_bg: well={l_well:.4}, win={l_win:.4}"
                );
                if base == BaseTheme::Dark || !spec.is_eye_comfort() {
                    assert!(
                        l_win < l_elev,
                        "{spec:?}: Tier 2 elevated_card_bg must rise above window_bg: win={l_win:.4}, elev={l_elev:.4}"
                    );
                } else {
                    assert!(
                        l_win <= l_elev,
                        "{spec:?}: Tier 2 elevated_card_bg must not sink below window_bg: win={l_win:.4}, elev={l_elev:.4}"
                    );
                }
                assert!(
                    contrast(p.text_primary, p.well_bg) >= 4.5,
                    "{spec:?}: text_primary on well_bg below WCAG AA"
                );
                assert!(
                    contrast(p.text_primary, p.elevated_card_bg) >= 4.5,
                    "{spec:?}: text_primary on elevated_card_bg below WCAG AA"
                );
                assert!(
                    contrast(p.cyber_header_accent, p.dialog_bg) >= 3.0,
                    "{spec:?}: cyber_header_accent below 3.0:1 on dialog_bg"
                );

                // W18-UI-10: audio inactive wash alpha in 96..=118 + crisp border.
                assert!(
                    (96..=118).contains(&p.audio_inactive.a),
                    "{spec:?}: audio_inactive alpha {} not in 96..=118",
                    p.audio_inactive.a
                );
                assert!(
                    p.audio_inactive_border.a >= 180,
                    "{spec:?}: audio_inactive_border alpha {} too faint",
                    p.audio_inactive_border.a
                );

                // W18-UI-17: folding tokens contrast & distinctness.
                assert!(
                    contrast(p.text_primary, p.grid_fold_collapsed_bg) >= 4.5,
                    "{spec:?}: text_primary on grid_fold_collapsed_bg below WCAG AA"
                );
                assert!(
                    contrast(p.grid_fold_frame_border, p.grid_bg) >= 3.0,
                    "{spec:?}: grid_fold_frame_border below 3.0:1 on grid_bg"
                );
                assert_ne!(p.grid_fold_collapsed_bg, p.grid_bg);
                assert_ne!(p.grid_fold_collapsed_bg, p.grid_zebra_bg);
                assert_ne!(p.grid_fold_collapsed_bg, p.grid_comment_bg);
                assert_ne!(p.grid_fold_collapsed_bg, p.grid_selected_bg);
                assert_ne!(p.grid_fold_collapsed_bg, p.grid_active_bg);
            }
        }
    }

    #[test]
    fn mean_linear_blue_matches_token_array_across_themes() {
        for spec in [
            ThemeSpec::Light,
            ThemeSpec::Dark,
            ThemeSpec::AquaSplash,
            ThemeSpec::EyeComfort {
                base: BaseTheme::Light,
                strength: 100,
            },
            ThemeSpec::EyeComfort {
                base: BaseTheme::Dark,
                strength: 100,
            },
        ] {
            let p = palette(spec);
            let blues = p.token_blue_channels();
            let exact_mean: f64 =
                blues.iter().map(|&b| srgb_u8_to_linear(b)).sum::<f64>() / (blues.len() as f64);
            assert!((p.mean_linear_blue() - exact_mean).abs() < 1e-14);
        }
    }

    #[test]
    fn uniform_byte_palettes_mean_linear_blue_matches_exact_formula() {
        for byte in 0..=255u8 {
            let c = Rgba8::rgba(byte, byte, byte, 255);
            let p = Palette {
                window_bg: c,
                panel_bg: c,
                menu_bg: c,
                toolbar_bg: c,
                dialog_bg: c,
                border: c,
                control_border: c,
                hover: c,
                focus_ring: c,
                well_bg: c,
                well_inner_shadow: c,
                elevated_card_bg: c,
                elevated_top_highlight: c,
                cyber_header_accent: c,
                text_primary: c,
                text_secondary: c,
                text_disabled: c,
                text_inverse: c,
                selection_bg: c,
                selection_text: c,
                active_line_bg: c,
                grid_bg: c,
                grid_zebra_bg: c,
                grid_comment_bg: c,
                grid_selected_bg: c,
                grid_selected_comment_bg: c,
                grid_active_bg: c,
                grid_fold_collapsed_bg: c,
                grid_fold_expanded_tint: c,
                grid_fold_frame_border: c,
                grid_overlap: c,
                grid_cps_ok: c,
                grid_cps_warn: c,
                grid_cps_error: c,
                syntax_plain: c,
                syntax_brace: c,
                syntax_tag_name: c,
                syntax_tag_value: c,
                syntax_karaoke: c,
                syntax_escape: c,
                syntax_comment: c,
                syntax_drawing: c,
                syntax_error: c,
                audio_bg: c,
                audio_waveform: c,
                audio_waveform_selected: c,
                audio_selection: c,
                audio_inactive: c,
                audio_inactive_border: c,
                audio_keyframe: c,
                audio_line_boundary: c,
                audio_play_cursor: c,
                audio_video_marker: c,
                audio_karaoke_label: c,
                overlay_handle: c,
                overlay_cross: c,
                overlay_clip_outline: c,
                warning: c,
                error: c,
                spectrum_stops: [c; 5],
                blue_snapshot_words: [0; 8],
                cached_mean_blue_bits: 0,
            };
            let expected = srgb_u8_to_linear(byte);
            assert!(
                (p.mean_linear_blue() - expected).abs() < 1e-14,
                "byte {byte}: got {} vs {expected}",
                p.mean_linear_blue()
            );
        }
    }

    #[test]
    fn mutating_any_public_palette_field_recomputes_mean_linear_blue_and_preserves_eq() {
        let base = palette(ThemeSpec::Light);
        let mut p = base.clone();
        p.window_bg.b = p.window_bg.b.wrapping_add(37);
        p.error.b = p.error.b.wrapping_add(91);

        let blues = p.token_blue_channels();
        let exact_mean: f64 =
            blues.iter().map(|&b| srgb_u8_to_linear(b)).sum::<f64>() / (blues.len() as f64);
        assert!(
            (p.mean_linear_blue() - exact_mean).abs() < 1e-14,
            "mutated palette mean mismatch: got {} vs {exact_mean}",
            p.mean_linear_blue()
        );

        let mut p_refreshed = p.clone();
        p_refreshed.refresh_mean_blue_cache();
        assert_eq!(p, p_refreshed);

        let mut p_stale_cache = base.clone();
        p_stale_cache.blue_snapshot_words[0] ^= 1;
        p_stale_cache.cached_mean_blue_bits ^= 1;
        assert_eq!(base, p_stale_cache);
        assert!((p_stale_cache.mean_linear_blue() - base.mean_linear_blue()).abs() < 1e-14);

        let expected_words: [u64; 8] = [
            u64::from_le_bytes(blues[0..8].try_into().unwrap_or([0; 8])),
            u64::from_le_bytes(blues[8..16].try_into().unwrap_or([0; 8])),
            u64::from_le_bytes(blues[16..24].try_into().unwrap_or([0; 8])),
            u64::from_le_bytes(blues[24..32].try_into().unwrap_or([0; 8])),
            u64::from_le_bytes(blues[32..40].try_into().unwrap_or([0; 8])),
            u64::from_le_bytes(blues[40..48].try_into().unwrap_or([0; 8])),
            u64::from_le_bytes(blues[48..56].try_into().unwrap_or([0; 8])),
            u64::from_le_bytes([
                blues[56], blues[57], blues[58], blues[59], blues[60], blues[61], blues[62],
                blues[63],
            ]),
        ];
        assert_eq!(p.token_blue_words(), expected_words);
    }

    #[test]
    fn n15_spectrum_stops_included_in_all_tokens_snapshot_and_mean_linear_blue() {
        let base = palette(ThemeSpec::Light);
        assert_eq!(
            base.all_tokens().len(),
            64,
            "all_tokens must include 59 single tokens + 5 spectrum_stops"
        );
        let base_words = base.token_blue_words();
        let base_mean = base.mean_linear_blue();
        for i in 0..5 {
            let mut p = base.clone();
            p.spectrum_stops[i].b = p.spectrum_stops[i].b.wrapping_add(73);
            assert_ne!(
                p.token_blue_words(),
                base_words,
                "spectrum_stops[{i}].b mutation must change token_blue_words"
            );
            assert!(
                (p.mean_linear_blue() - base_mean).abs() > 1e-9,
                "spectrum_stops[{i}].b mutation must change mean_linear_blue"
            );
        }
    }

    #[test]
    fn n16_grid_fold_frame_border_has_wcag_aa_contrast_with_ink_across_all_themes() {
        let mut specs = vec![ThemeSpec::Light, ThemeSpec::Dark, ThemeSpec::AquaSplash];
        for base in [BaseTheme::Light, BaseTheme::Dark, BaseTheme::AquaSplash] {
            for strength in 0..=100 {
                specs.push(ThemeSpec::EyeComfort { base, strength });
            }
        }
        for spec in specs {
            let p = palette(spec);
            let bg_c = contrast(p.grid_fold_frame_border, p.grid_bg);
            assert!(
                bg_c >= 3.0,
                "{spec:?}: grid_fold_frame_border vs grid_bg = {bg_c:.2} < 3.0"
            );
            let best_ink_c = contrast(p.grid_fold_frame_border, p.text_primary)
                .max(contrast(p.grid_fold_frame_border, p.text_inverse));
            assert!(
                best_ink_c >= 4.5,
                "{spec:?}: grid_fold_frame_border vs ink = {best_ink_c:.2} < 4.5"
            );
        }
    }
}
