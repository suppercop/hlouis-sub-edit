//! `theme::Palette` → `egui::Visuals` / `egui::Style` mapping, font fallback setup (Windows UI
//! and monospace edit-box + CJK/Vietnamese chain), DPI pixel-snapping helpers, and Aegisub 3.2.2
//! compact density for `hlouis-sub-edit`.
//!
//! All colours come strictly from [`theme::Palette`] (never hard-coded). Caret blink is off by
//! default; animations are capped at `<= 150 ms` (`0.12 s`) and triggered only by user actions.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod color_picker;
pub mod file_icons;
pub mod icon_atlas;
pub mod menu_icons;
pub mod modal;

pub use color_picker::{
    exact_color_edit_button_srgb, exact_color_edit_button_srgb_localized, hsv_to_srgb,
    hue_pointer_to_h, srgb_to_hsv, sv_pointer_to_srgb,
};
pub use file_icons::{
    FILE_MENU_ICON_COUNT, FileMenuIcon, build_file_menu_icon_atlas, draw_modern_toolbar_file_icon,
};
pub use menu_icons::{MENU_ICON_COUNT, MenuIcon, build_menu_icon_atlas, draw_menu_icon};
pub use modal::{
    clamp_window_pos, dialog_button, dialog_button_enabled, dialog_footer_buttons,
    dialog_footer_right, fast_dialog_button, fast_dialog_footer_buttons_a11y,
    fast_dialog_footer_right, fast_titled_group_box, fast_titled_group_box_a11y,
    paint_titled_group_frame, show_modal_dialog_window, show_modal_dialog_window_with_min,
    show_submodal_dialog_window, sunken_list_frame, titled_group_box,
};

use egui::style::{Selection, WidgetVisuals, Widgets};
use egui::{
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Stroke, Style,
    TextStyle, Vec2, Visuals,
};
use settings::{AppearancePrefs, ThemeMode};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use theme::{BaseTheme, Palette, Rgba8, ThemeSpec, eye_comfort_active};

/// Maximum animation duration (seconds) allowed across the UI (`<= 150 ms`).
pub const MAX_ANIMATION_SECS: f32 = 0.12;

/// Font family entry name for the bundled `HLouis Sans` UI font (full Vietnamese + Latin coverage).
pub const BUNDLED_UI_FONT_NAME: &str = "hlouis_sans";

/// Bundled `HLouis Sans` Regular (`SIL OFL 1.1`, recorded in `licenses/OFL-1.1-HLouisFonts.txt`).
pub const BUNDLED_UI_FONT_BYTES: &[u8] =
    include_bytes!("../../../assets/fonts/HLouisSans-Regular.ttf");

/// Font family entry name for the bundled `HLouis Mono` edit-box/syntax font.
pub const BUNDLED_MONO_FONT_NAME: &str = "hlouis_mono";

/// Bundled `HLouis Mono` Regular (`SIL OFL 1.1`, recorded in `licenses/OFL-1.1-HLouisFonts.txt`).
pub const BUNDLED_MONO_FONT_BYTES: &[u8] =
    include_bytes!("../../../assets/fonts/HLouisMono-Regular.ttf");

/// Converts [`theme::Rgba8`] into [`egui::Color32`] with zero allocations.
#[inline]
#[must_use]
pub fn rgba(c: Rgba8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r, c.g, c.b, c.a)
}

#[inline]
fn sanitize_ppp(pixels_per_point: f32) -> f32 {
    if pixels_per_point.is_finite() {
        pixels_per_point.clamp(0.5, 16.0)
    } else {
        1.0
    }
}

/// Snaps a logical coordinate to the nearest physical pixel center for crisp 1-px lines at any DPI.
#[inline]
#[must_use]
pub fn snap_px(coord: f32, pixels_per_point: f32) -> f32 {
    if !coord.is_finite() {
        return 0.0;
    }
    let ppp = sanitize_ppp(pixels_per_point);
    (coord * ppp).round() / ppp
}

/// Returns a crisp 1-physical-pixel [`Stroke`] at `pixels_per_point`.
#[inline]
#[must_use]
pub fn one_px_stroke(color: Rgba8, pixels_per_point: f32) -> Stroke {
    let ppp = sanitize_ppp(pixels_per_point);
    Stroke::new(1.0 / ppp, rgba(color))
}

/// Configurable UI, grid, and edit-box font sizes plus optional system font search paths.
#[derive(Debug, Clone, PartialEq)]
pub struct FontConfig {
    pub ui_size: f32,
    pub grid_size: f32,
    pub edit_box_size: f32,
    pub small_size: f32,
    pub heading_size: f32,
    /// Optional explicit font files to load (UI proportional, monospace, CJK/Vietnamese fallback).
    pub proportional_paths: Vec<PathBuf>,
    pub monospace_paths: Vec<PathBuf>,
    pub fallback_paths: Vec<PathBuf>,
}

impl Default for FontConfig {
    fn default() -> Self {
        Self {
            ui_size: 12.0,
            grid_size: 12.0,
            edit_box_size: 13.0,
            small_size: 10.5,
            heading_size: 14.0,
            proportional_paths: default_windows_ui_font_candidates(),
            monospace_paths: default_windows_mono_font_candidates(),
            fallback_paths: default_cjk_vi_fallback_candidates(),
        }
    }
}

/// Default Windows 10/11 proportional UI font search order (cleanly skipped on non-Windows).
#[must_use]
pub fn default_windows_ui_font_candidates() -> Vec<PathBuf> {
    vec![
        PathBuf::from(r"C:\Windows\Fonts\segoeui.ttf"),
        PathBuf::from("/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf"),
        PathBuf::from("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"),
    ]
}

/// Default Windows 10/11 monospace edit-box font search order.
#[must_use]
pub fn default_windows_mono_font_candidates() -> Vec<PathBuf> {
    vec![
        PathBuf::from(r"C:\Windows\Fonts\CascadiaMono.ttf"),
        PathBuf::from(r"C:\Windows\Fonts\consola.ttf"),
        PathBuf::from("/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf"),
    ]
}

/// Default CJK + Vietnamese fallback font chain.
#[must_use]
pub fn default_cjk_vi_fallback_candidates() -> Vec<PathBuf> {
    vec![
        PathBuf::from(r"C:\Windows\Fonts\meiryo.ttc"),
        PathBuf::from(r"C:\Windows\Fonts\YuGothR.ttc"),
        PathBuf::from(r"C:\Windows\Fonts\malgun.ttf"),
        PathBuf::from(r"C:\Windows\Fonts\arial.ttf"),
        PathBuf::from("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc"),
        PathBuf::from("/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf"),
    ]
}

fn insert_first_available_font(
    defs: &mut FontDefinitions,
    name: &str,
    paths: &[PathBuf],
    families: &[FontFamily],
    front: bool,
) {
    for p in paths {
        if let Ok(bytes) = std::fs::read(p) {
            defs.font_data
                .insert(name.to_owned(), Arc::new(FontData::from_owned(bytes)));
            for family in families {
                if let Some(list) = defs.families.get_mut(family) {
                    if front {
                        list.insert(0, name.to_owned());
                    } else {
                        list.push(name.to_owned());
                    }
                }
            }
            break;
        }
    }
}

/// Builds startup-only [`FontDefinitions`] using exclusively the statically bundled `HLouis Sans`
/// and `HLouis Mono` fonts (zero disk I/O), so Frame 1 renders immediately with full ASCII,
/// monospace syntax, and Vietnamese coverage.
#[must_use]
pub fn build_fast_font_definitions() -> FontDefinitions {
    let mut defs = FontDefinitions::default();

    // Always install bundled HLouis Sans as primary proportional UI font and HLouis Mono as
    // primary monospace font (with HLouis Sans fallback for Vietnamese/UI symbols).
    defs.font_data.insert(
        BUNDLED_UI_FONT_NAME.to_owned(),
        Arc::new(FontData::from_static(BUNDLED_UI_FONT_BYTES)),
    );
    defs.font_data.insert(
        BUNDLED_MONO_FONT_NAME.to_owned(),
        Arc::new(FontData::from_static(BUNDLED_MONO_FONT_BYTES)),
    );
    if let Some(list) = defs.families.get_mut(&FontFamily::Proportional) {
        list.insert(0, BUNDLED_UI_FONT_NAME.to_owned());
    }
    if let Some(list) = defs.families.get_mut(&FontFamily::Monospace) {
        list.insert(0, BUNDLED_MONO_FONT_NAME.to_owned());
        let fallback_idx = list.len().min(1);
        list.insert(fallback_idx, BUNDLED_UI_FONT_NAME.to_owned());
    }
    defs
}

/// Spawns a low-overhead background thread to read optional system/CJK fallback fonts into
/// [`FontDefinitions`] without stalling Frame-1 startup.
#[must_use]
pub fn spawn_background_font_loader(cfg: FontConfig) -> std::sync::mpsc::Receiver<FontDefinitions> {
    let (tx, rx) = std::sync::mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("hlouis-fonts".to_owned())
        .spawn(move || {
            let defs = build_font_definitions(&cfg);
            let _ = tx.send(defs);
        });
    rx
}

/// Builds [`FontDefinitions`] with bundled `HLouis Sans` (`Proportional` #1) and `HLouis Mono`
/// (`Monospace` #1), optional proportional/monospace system fallback fonts, and a shared CJK
/// fallback chain (read once from disk and shared between proportional and monospace families).
#[must_use]
pub fn build_font_definitions(cfg: &FontConfig) -> FontDefinitions {
    let mut defs = build_fast_font_definitions();

    insert_first_available_font(
        &mut defs,
        "hlouis_ui_fallback",
        &cfg.proportional_paths,
        &[FontFamily::Proportional],
        false,
    );
    insert_first_available_font(
        &mut defs,
        "hlouis_mono_fallback",
        &cfg.monospace_paths,
        &[FontFamily::Monospace],
        false,
    );
    insert_first_available_font(
        &mut defs,
        "hlouis_cjk_vi",
        &cfg.fallback_paths,
        &[FontFamily::Proportional, FontFamily::Monospace],
        false,
    );
    defs
}

/// Resolves [`AppearancePrefs`] + system polarity + current minute-of-day (`0..1440`) into a
/// concrete [`ThemeSpec`] (zero allocations).
#[allow(clippy::inline_always)]
#[inline(always)]
#[must_use]
pub const fn resolve_theme_spec(
    prefs: &AppearancePrefs,
    system_is_dark: bool,
    now_minutes: u16,
) -> ThemeSpec {
    let sys_base = if system_is_dark {
        BaseTheme::Dark
    } else {
        BaseTheme::Light
    };
    let (base, forced_eye) = match prefs.theme_mode {
        ThemeMode::System => (sys_base, false),
        ThemeMode::Light => (BaseTheme::Light, false),
        ThemeMode::Dark => (BaseTheme::Dark, false),
        ThemeMode::AquaSplash => (BaseTheme::AquaSplash, false),
        ThemeMode::EyeComfortLight => (BaseTheme::Light, true),
        ThemeMode::EyeComfortDark => (BaseTheme::Dark, true),
        ThemeMode::EyeComfortAquaSplash => (BaseTheme::AquaSplash, true),
    };
    let eye_on = forced_eye
        | (prefs.eye_comfort_schedule_enabled
            & eye_comfort_active(
                now_minutes,
                prefs.eye_comfort_from_min,
                prefs.eye_comfort_to_min,
            ));
    if eye_on {
        ThemeSpec::EyeComfort {
            base,
            strength: prefs.eye_comfort_strength,
        }
    } else {
        match base {
            BaseTheme::Light => ThemeSpec::Light,
            BaseTheme::Dark => ThemeSpec::Dark,
            BaseTheme::AquaSplash => ThemeSpec::AquaSplash,
        }
    }
}

/// Returns `true` if `spec` is a dark polarity theme.
#[inline]
#[must_use]
pub const fn is_dark_spec(spec: ThemeSpec) -> bool {
    spec.is_dark()
}

const DEFAULT_UI_SIZE: f32 = 12.0;
const DEFAULT_SMALL_SIZE: f32 = 10.5;
const DEFAULT_HEADING_SIZE: f32 = 14.0;
const DEFAULT_EDIT_BOX_SIZE: f32 = 13.0;
const CTRL_ROUNDING: CornerRadius = CornerRadius::same(3);

/// Branchless integer RGB blend (`num / den`, power-of-2 `den` preferred) staying in `Palette`'s
/// colour space (so Eye Comfort warmth and Aqua Splash accents are never polluted by raw blue).
#[inline]
#[allow(clippy::cast_possible_truncation)]
const fn mix_rgb_color(a: Rgba8, b: Rgba8, num: u16, den: u16) -> Color32 {
    let inv = den - num;
    Color32::from_rgb(
        ((a.r as u16 * inv + b.r as u16 * num) / den) as u8,
        ((a.g as u16 * inv + b.g as u16 * num) / den) as u8,
        ((a.b as u16 * inv + b.b as u16 * num) / den) as u8,
    )
}

#[inline]
fn apply_palette_to_visuals(v: &mut Visuals, pal: &Palette) {
    let border_stroke = Stroke::new(1.0, rgba(pal.border));
    let focus_stroke = Stroke::new(1.0, rgba(pal.focus_ring));
    let active_stroke = Stroke::new(1.2, rgba(pal.focus_ring));
    let text_primary_stroke = Stroke::new(1.0, rgba(pal.text_primary));
    let selection_text_stroke = Stroke::new(1.0, rgba(pal.selection_text));
    let rounding = CornerRadius::same(2);

    let panel_bg = rgba(pal.panel_bg);
    let toolbar_bg = rgba(pal.toolbar_bg);
    let selection_bg = rgba(pal.selection_bg);
    let menu_bg = rgba(pal.menu_bg);

    v.panel_fill = panel_bg;
    v.window_fill = rgba(pal.dialog_bg);
    v.faint_bg_color = rgba(pal.grid_zebra_bg);
    v.extreme_bg_color = rgba(pal.grid_bg);
    v.code_bg_color = panel_bg;
    v.hyperlink_color = rgba(pal.focus_ring);
    v.window_stroke = border_stroke;
    v.window_corner_radius = CTRL_ROUNDING;
    v.menu_corner_radius = rounding;
    v.warn_fg_color = rgba(pal.warning);
    v.error_fg_color = rgba(pal.error);
    v.override_text_color = Some(rgba(pal.text_primary));

    v.selection = Selection {
        bg_fill: selection_bg,
        stroke: selection_text_stroke,
    };

    v.text_cursor.stroke = Stroke::new(1.5, rgba(pal.focus_ring));
    v.text_cursor.preview = false;
    v.text_cursor.blink = false; // Caret blink OFF by default per UI spec

    let inactive_fill = mix_rgb_color(pal.grid_bg, pal.panel_bg, 1, 2);
    let hovered_fill = mix_rgb_color(pal.hover, pal.selection_bg, 1, 4);
    let active_fill = mix_rgb_color(pal.hover, pal.selection_bg, 3, 8);

    let inactive_ctrl = WidgetVisuals {
        bg_fill: inactive_fill,
        weak_bg_fill: inactive_fill,
        bg_stroke: border_stroke,
        corner_radius: CTRL_ROUNDING,
        fg_stroke: text_primary_stroke,
        expansion: 0.0,
    };
    let hovered_ctrl = WidgetVisuals {
        bg_fill: hovered_fill,
        weak_bg_fill: hovered_fill,
        bg_stroke: focus_stroke,
        corner_radius: CTRL_ROUNDING,
        fg_stroke: text_primary_stroke,
        expansion: 0.0,
    };
    let active_ctrl = WidgetVisuals {
        bg_fill: active_fill,
        weak_bg_fill: active_fill,
        bg_stroke: active_stroke,
        corner_radius: CTRL_ROUNDING,
        fg_stroke: text_primary_stroke,
        expansion: 0.0,
    };

    v.widgets = Widgets {
        noninteractive: WidgetVisuals {
            bg_fill: panel_bg,
            weak_bg_fill: toolbar_bg,
            bg_stroke: border_stroke,
            corner_radius: rounding,
            fg_stroke: text_primary_stroke,
            expansion: 0.0,
        },
        inactive: inactive_ctrl,
        hovered: hovered_ctrl,
        active: active_ctrl,
        open: WidgetVisuals {
            bg_fill: menu_bg,
            weak_bg_fill: menu_bg,
            bg_stroke: focus_stroke,
            corner_radius: CTRL_ROUNDING,
            fg_stroke: text_primary_stroke,
            expansion: 0.0,
        },
    };
}

fn init_base_style(dark: bool) -> Style {
    let mut style = Style {
        visuals: if dark {
            Visuals::dark()
        } else {
            Visuals::light()
        },
        animation_time: MAX_ANIMATION_SECS,
        ..Style::default()
    };

    // Classic Aegisub 3.2.2 compact spacing & density.
    style.spacing.item_spacing = Vec2::new(3.0, 2.0);
    style.spacing.button_padding = Vec2::new(4.0, 1.5);
    style.spacing.window_margin = Margin::same(6);
    style.spacing.menu_margin = Margin::same(4);
    style.spacing.indent = 12.0;
    style.spacing.interact_size = Vec2::new(24.0, 17.0);
    style.spacing.scroll.bar_width = 10.0;

    for (text_style, font_id) in &mut style.text_styles {
        match text_style {
            TextStyle::Body | TextStyle::Button => {
                *font_id = FontId::proportional(DEFAULT_UI_SIZE);
            }
            TextStyle::Small => {
                *font_id = FontId::proportional(DEFAULT_SMALL_SIZE);
            }
            TextStyle::Heading => {
                *font_id = FontId::proportional(DEFAULT_HEADING_SIZE);
            }
            TextStyle::Monospace => {
                *font_id = FontId::monospace(DEFAULT_EDIT_BOX_SIZE);
            }
            TextStyle::Name(_) => {}
        }
    }

    style
}

fn base_style_template(dark: bool) -> &'static Style {
    static DARK: OnceLock<Style> = OnceLock::new();
    static LIGHT: OnceLock<Style> = OnceLock::new();
    if dark {
        DARK.get_or_init(|| init_base_style(true))
    } else {
        LIGHT.get_or_init(|| init_base_style(false))
    }
}

/// Maps [`Palette`] + [`FontConfig`] into a full [`egui::Style`] matching Aegisub 3.2.2 density.
#[must_use]
pub fn build_style(pal: &Palette, dark: bool, fonts: &FontConfig) -> Style {
    let mut style = base_style_template(dark).clone();
    apply_palette_to_visuals(&mut style.visuals, pal);

    if fonts.ui_size.to_bits() != DEFAULT_UI_SIZE.to_bits()
        || fonts.small_size.to_bits() != DEFAULT_SMALL_SIZE.to_bits()
        || fonts.heading_size.to_bits() != DEFAULT_HEADING_SIZE.to_bits()
        || fonts.edit_box_size.to_bits() != DEFAULT_EDIT_BOX_SIZE.to_bits()
    {
        for (text_style, font_id) in &mut style.text_styles {
            match text_style {
                TextStyle::Body | TextStyle::Button => {
                    *font_id = FontId::proportional(fonts.ui_size);
                }
                TextStyle::Small => {
                    *font_id = FontId::proportional(fonts.small_size);
                }
                TextStyle::Heading => {
                    *font_id = FontId::proportional(fonts.heading_size);
                }
                TextStyle::Monospace => {
                    *font_id = FontId::monospace(fonts.edit_box_size);
                }
                TextStyle::Name(_) => {}
            }
        }
    }

    style
}

/// Live theme state controller caching the resolved [`ThemeSpec`] and [`Palette`] so egui style
/// is only re-applied when the spec or font sizes actually change.
#[derive(Debug, Clone)]
pub struct ThemeController {
    spec: ThemeSpec,
    palette: Palette,
    fonts: FontConfig,
    revision: u64,
}

impl Default for ThemeController {
    fn default() -> Self {
        Self::new(ThemeSpec::Light, FontConfig::default())
    }
}

impl ThemeController {
    /// Creates a new controller initialized to `spec`.
    #[must_use]
    pub fn new(spec: ThemeSpec, fonts: FontConfig) -> Self {
        let palette = theme::palette(spec);
        Self {
            spec,
            palette,
            fonts,
            revision: 1,
        }
    }

    #[inline]
    #[must_use]
    pub const fn spec(&self) -> ThemeSpec {
        self.spec
    }

    #[inline]
    #[must_use]
    pub const fn palette(&self) -> &Palette {
        &self.palette
    }

    #[inline]
    #[must_use]
    pub const fn fonts(&self) -> &FontConfig {
        &self.fonts
    }

    #[inline]
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Updates the theme specification if changed, recomputing the palette. Returns `true` if
    /// the palette changed.
    pub fn set_spec(&mut self, spec: ThemeSpec) -> bool {
        if self.spec == spec {
            return false;
        }
        self.spec = spec;
        self.palette = theme::palette(spec);
        self.revision += 1;
        true
    }

    /// Updates the font configuration if changed. Returns `true` if the config changed.
    pub fn set_fonts(&mut self, fonts: FontConfig) -> bool {
        if self.fonts == fonts {
            return false;
        }
        self.fonts = fonts;
        self.revision += 1;
        true
    }

    /// Evaluates [`AppearancePrefs`] + system polarity + time of day, updating live if needed.
    pub fn sync_from_prefs(
        &mut self,
        prefs: &AppearancePrefs,
        system_is_dark: bool,
        now_minutes: u16,
    ) -> bool {
        let next = resolve_theme_spec(prefs, system_is_dark, now_minutes);
        self.set_spec(next)
    }

    /// Applies the current theme style to `ctx`.
    pub fn apply_style(&self, ctx: &egui::Context) {
        let style = build_style(&self.palette, is_dark_spec(self.spec), &self.fonts);
        ctx.set_global_style(style);
    }

    /// Installs fonts into `ctx` (call once at startup or when font config changes).
    pub fn install_fonts(&self, ctx: &egui::Context) {
        ctx.set_fonts(build_font_definitions(&self.fonts));
    }

    /// Installs bundled `HLouis Sans` and `HLouis Mono` synchronously for instant Frame-1 rendering
    /// and loads optional disk fallback fonts on a background thread.
    #[must_use]
    pub fn install_fast_startup_fonts(
        &self,
        ctx: &egui::Context,
    ) -> std::sync::mpsc::Receiver<FontDefinitions> {
        ctx.set_fonts(build_fast_font_definitions());
        spawn_background_font_loader(self.fonts.clone())
    }
}

/// Renders a representative sample panel showing surfaces, buttons, grid rows, CPS badges, and
/// syntax-coloured text for visual inspection and snapshot testing.
pub fn show_theme_sample_panel(ui: &mut egui::Ui, pal: &Palette) {
    ui.vertical(|ui| {
        ui.heading("HLouis Sub Edit — Theme Preview");
        ui.horizontal(|ui| {
            let _ = ui.button("Open");
            let _ = ui.button("Save");
            let _ = ui.selectable_label(true, "Active Tool");
            ui.colored_label(rgba(pal.grid_cps_ok), "CPS 14");
            ui.colored_label(rgba(pal.grid_cps_warn), "CPS 21");
            ui.colored_label(rgba(pal.grid_cps_error), "CPS 29");
        });
        ui.separator();
        ui.horizontal(|ui| {
            ui.colored_label(rgba(pal.syntax_brace), "{");
            ui.colored_label(rgba(pal.syntax_tag_name), r"\pos");
            ui.colored_label(rgba(pal.syntax_tag_value), "(960,540)");
            ui.colored_label(rgba(pal.syntax_brace), "}");
            ui.colored_label(rgba(pal.syntax_plain), "Xin chào thế giới");
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::Harness;

    #[test]
    fn renders_sample_panel_in_light_dark_and_eye_comfort() {
        let specs = [
            ThemeSpec::Light,
            ThemeSpec::Dark,
            ThemeSpec::AquaSplash,
            ThemeSpec::EyeComfort {
                base: BaseTheme::Dark,
                strength: 60,
            },
            ThemeSpec::EyeComfort {
                base: BaseTheme::Light,
                strength: 50,
            },
            ThemeSpec::EyeComfort {
                base: BaseTheme::AquaSplash,
                strength: 60,
            },
        ];

        for spec in specs {
            let ctrl = ThemeController::new(spec, FontConfig::default());
            let pal = ctrl.palette().clone();
            let style = build_style(&pal, is_dark_spec(spec), ctrl.fonts());
            assert!(!style.visuals.text_cursor.blink);
            assert!(style.animation_time <= 0.15);
            assert_eq!(style.visuals.hyperlink_color, rgba(pal.focus_ring));
            assert_eq!(
                style.text_styles.get(&TextStyle::Body),
                Some(&FontId::proportional(ctrl.fonts().ui_size))
            );
            assert_eq!(
                style.text_styles.get(&TextStyle::Monospace),
                Some(&FontId::monospace(ctrl.fonts().edit_box_size))
            );

            let fonts_defs = build_font_definitions(ctrl.fonts());
            let mut inited = false;
            let mut harness = Harness::new_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts_defs.clone());
                    ui.ctx().set_global_style(style.clone());
                    inited = true;
                }
                show_theme_sample_panel(ui, &pal);
            });
            harness.run();
        }
    }

    #[test]
    fn titled_group_box_renders_in_light_dark_and_eye_comfort() {
        for spec in [
            ThemeSpec::Light,
            ThemeSpec::Dark,
            ThemeSpec::AquaSplash,
            ThemeSpec::EyeComfort {
                base: BaseTheme::Dark,
                strength: 60,
            },
        ] {
            let ctrl = ThemeController::new(spec, FontConfig::default());
            let style = build_style(ctrl.palette(), is_dark_spec(spec), ctrl.fonts());
            let mut inited = false;
            let mut harness = Harness::new_ui(move |ui| {
                if !inited {
                    ui.ctx().set_global_style(style.clone());
                    inited = true;
                }
                let inner_val = titled_group_box(ui, "Group Title", |ui| {
                    ui.label("Inside group");
                    42usize
                });
                assert_eq!(inner_val, 42);
            });
            harness.run();
        }
    }

    #[test]
    fn bundled_hlouis_fonts_are_primary_proportional_and_mono() {
        // Both bundled font payloads must be non-empty TrueType SFNT files (0x00010000).
        assert!(BUNDLED_UI_FONT_BYTES.starts_with(&[0x00, 0x01, 0x00, 0x00]));
        assert!(BUNDLED_MONO_FONT_BYTES.starts_with(&[0x00, 0x01, 0x00, 0x00]));

        let defs = build_font_definitions(&FontConfig::default());
        assert!(defs.font_data.contains_key(BUNDLED_UI_FONT_NAME));
        assert!(defs.font_data.contains_key(BUNDLED_MONO_FONT_NAME));
        assert!(
            !defs.font_data.contains_key("hlouis_cjk_vi_p"),
            "fallback font must not be loaded twice"
        );
        let prop = defs
            .families
            .get(&FontFamily::Proportional)
            .expect("proportional family");
        assert_eq!(prop.first().map(String::as_str), Some(BUNDLED_UI_FONT_NAME));
        let mono = defs
            .families
            .get(&FontFamily::Monospace)
            .expect("monospace family");
        assert_eq!(
            mono.first().map(String::as_str),
            Some(BUNDLED_MONO_FONT_NAME)
        );
        assert!(mono.iter().any(|name| name == BUNDLED_UI_FONT_NAME));

        // Verify egui actually parses and shapes both custom TTFs (ASCII, timecodes, Vietnamese).
        let ctx = egui::Context::default();
        ctx.set_fonts(defs);
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.fonts_mut(|f| {
                let g_sans = f.layout_no_wrap(
                    "0:01:50.50 Xin chào thế giới".to_owned(),
                    FontId::proportional(12.0),
                    Color32::WHITE,
                );
                assert!(g_sans.rect.width() > 10.0);
                let g_mono = f.layout_no_wrap(
                    "{\\pos(960,540)}0:00:01.00".to_owned(),
                    FontId::monospace(13.0),
                    Color32::WHITE,
                );
                assert!(g_mono.rect.width() > 10.0);
            });
        });
        out.textures_delta.clear();
    }

    #[test]
    fn theme_controller_set_fonts_bumps_revision_only_on_change() {
        let mut ctrl = ThemeController::default();
        let rev0 = ctrl.revision();
        assert!(!ctrl.set_fonts(FontConfig::default()));
        assert_eq!(ctrl.revision(), rev0);

        let updated = FontConfig {
            ui_size: 13.0,
            ..FontConfig::default()
        };
        assert!(ctrl.set_fonts(updated));
        assert_eq!(ctrl.revision(), rev0 + 1);
    }

    #[test]
    fn snap_px_and_one_px_stroke_guard_nan_inf_and_zero_dpi() {
        for bad_ppp in [0.0_f32, -2.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let s = snap_px(12.3, bad_ppp);
            assert!(
                s.is_finite(),
                "snap_px returned non-finite for ppp={bad_ppp}"
            );
            let st = one_px_stroke(Rgba8::rgb(200, 180, 160), bad_ppp);
            assert!(
                st.width.is_finite() && st.width > 0.0,
                "one_px_stroke width invalid for ppp={bad_ppp}: {}",
                st.width
            );
        }
        assert_eq!(snap_px(f32::NAN, 1.5), 0.0);
        assert_eq!(snap_px(f32::INFINITY, 1.5), 0.0);
        assert_eq!(snap_px(f32::NEG_INFINITY, 1.5), 0.0);
    }

    #[test]
    fn visuals_have_distinct_hover_and_active_feedback_in_all_themes() {
        for spec in [
            ThemeSpec::Light,
            ThemeSpec::Dark,
            ThemeSpec::AquaSplash,
            ThemeSpec::EyeComfort {
                base: BaseTheme::Light,
                strength: 50,
            },
            ThemeSpec::EyeComfort {
                base: BaseTheme::Dark,
                strength: 50,
            },
            ThemeSpec::EyeComfort {
                base: BaseTheme::AquaSplash,
                strength: 50,
            },
        ] {
            let pal = theme::palette(spec);
            let mut visuals = egui::Visuals::default();
            apply_palette_to_visuals(&mut visuals, &pal);
            assert_ne!(
                visuals.widgets.hovered.weak_bg_fill, visuals.widgets.inactive.weak_bg_fill,
                "hovered fill must differ from idle for {spec:?}"
            );
            assert_ne!(
                visuals.widgets.active.weak_bg_fill, visuals.widgets.hovered.weak_bg_fill,
                "active press fill must differ from hovered for {spec:?}"
            );
            assert_ne!(
                visuals.widgets.hovered.bg_stroke, visuals.widgets.inactive.bg_stroke,
                "hovered border must differ from idle for {spec:?}"
            );
        }
    }

    #[test]
    fn resolve_aqua_splash_and_light_default_controller() {
        assert_eq!(ThemeController::default().spec(), ThemeSpec::Light);
        let mut prefs = AppearancePrefs::default();
        assert_eq!(prefs.theme_mode, ThemeMode::Light);
        assert_eq!(resolve_theme_spec(&prefs, true, 12 * 60), ThemeSpec::Light);

        prefs.theme_mode = ThemeMode::AquaSplash;
        assert_eq!(
            resolve_theme_spec(&prefs, true, 12 * 60),
            ThemeSpec::AquaSplash
        );
        prefs.eye_comfort_schedule_enabled = true;
        assert_eq!(
            resolve_theme_spec(&prefs, true, 22 * 60),
            ThemeSpec::EyeComfort {
                base: BaseTheme::AquaSplash,
                strength: prefs.eye_comfort_strength,
            }
        );

        prefs.eye_comfort_schedule_enabled = false;
        prefs.theme_mode = ThemeMode::EyeComfortAquaSplash;
        assert_eq!(
            resolve_theme_spec(&prefs, false, 12 * 60),
            ThemeSpec::EyeComfort {
                base: BaseTheme::AquaSplash,
                strength: prefs.eye_comfort_strength,
            }
        );

        // Forced EyeComfort variants ignore schedule disabled and preserve BaseTheme.
        for (mode, sys_dark, expected_base) in [
            (ThemeMode::EyeComfortLight, true, BaseTheme::Light),
            (ThemeMode::EyeComfortDark, false, BaseTheme::Dark),
            (ThemeMode::EyeComfortAquaSplash, true, BaseTheme::AquaSplash),
            (ThemeMode::System, true, BaseTheme::Dark),
            (ThemeMode::System, false, BaseTheme::Light),
        ] {
            prefs.theme_mode = mode;
            let got = resolve_theme_spec(&prefs, sys_dark, 12 * 60);
            assert_eq!(got.base_theme(), expected_base);
            assert_eq!(got.is_eye_comfort(), mode != ThemeMode::System);
        }
    }

    #[test]
    fn widget_visuals_meet_contrast_and_eye_comfort_bounds_across_all_themes() {
        fn rel_lum(c: Color32) -> f64 {
            let chan = |v: u8| {
                let s = f64::from(v) / 255.0;
                if s <= 0.04045 {
                    s / 12.92
                } else {
                    ((s + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * chan(c.r()) + 0.7152 * chan(c.g()) + 0.0722 * chan(c.b())
        }
        let ratio = |fg: Color32, bg: Color32| {
            let l1 = rel_lum(fg);
            let l2 = rel_lum(bg);
            let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
            (hi + 0.05) / (lo + 0.05)
        };
        for spec in [
            ThemeSpec::Light,
            ThemeSpec::Dark,
            ThemeSpec::AquaSplash,
            ThemeSpec::EyeComfort {
                base: BaseTheme::Light,
                strength: 50,
            },
            ThemeSpec::EyeComfort {
                base: BaseTheme::Light,
                strength: 100,
            },
            ThemeSpec::EyeComfort {
                base: BaseTheme::Dark,
                strength: 50,
            },
            ThemeSpec::EyeComfort {
                base: BaseTheme::Dark,
                strength: 100,
            },
            ThemeSpec::EyeComfort {
                base: BaseTheme::AquaSplash,
                strength: 65,
            },
        ] {
            let pal = theme::palette(spec);
            let mut visuals = egui::Visuals::default();
            apply_palette_to_visuals(&mut visuals, &pal);
            for (name, wv) in [
                ("noninteractive", visuals.widgets.noninteractive),
                ("inactive", visuals.widgets.inactive),
                ("hovered", visuals.widgets.hovered),
                ("active", visuals.widgets.active),
                ("open", visuals.widgets.open),
            ] {
                let c = ratio(wv.fg_stroke.color, wv.bg_fill);
                assert!(
                    c >= 4.5,
                    "{spec:?} {name} contrast too low: {c:.2}:1 (fg={:?}, bg={:?})",
                    wv.fg_stroke.color,
                    wv.bg_fill
                );
                if spec.is_eye_comfort() && spec.base_theme() != BaseTheme::AquaSplash {
                    assert!(
                        c <= 10.0,
                        "{spec:?} {name} contrast exceeds Eye Comfort ceiling: {c:.2}:1"
                    );
                }
            }
        }
    }

    #[test]
    fn modal_window_closes_on_first_x_click_blocks_backdrop_and_aligns_footer() {
        use egui_kittest::kittest::Queryable;
        use std::cell::Cell;
        use std::rc::Rc;

        for ppp in [1.0_f32, 2.0_f32] {
            let pal = theme::palette(ThemeSpec::Light);
            let open = Rc::new(Cell::new(true));
            let bg_clicked = Rc::new(Cell::new(false));
            let ok_clicked = Rc::new(Cell::new(false));

            let open_ui = Rc::clone(&open);
            let bg_ui = Rc::clone(&bg_clicked);
            let ok_ui = Rc::clone(&ok_clicked);
            let pal_c = pal.clone();

            let mut harness = Harness::builder()
                .with_size(Vec2::new(640.0, 480.0))
                .with_pixels_per_point(ppp)
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if ui.button("Background Button").clicked() {
                        bg_ui.set(true);
                    }
                    if open_ui.get() {
                        let (_, closed_x) = show_modal_dialog_window(
                            ui.ctx(),
                            egui::Id::unique("test_modal_win"),
                            "Test Modal",
                            "Đóng cửa sổ",
                            Vec2::new(360.0, 180.0),
                            false,
                            &pal_c,
                            |ui| {
                                ui.label("Modal body");
                                let [ok_c, _, _] = dialog_footer_buttons(
                                    ui,
                                    [
                                        ("OK", true, true),
                                        ("Cancel", true, false),
                                        ("Help", true, false),
                                    ],
                                );
                                if ok_c {
                                    ok_ui.set(true);
                                }
                            },
                        );
                        if closed_x {
                            open_ui.set(false);
                        }
                    }
                });
            harness.run_steps(2);

            let ok_r = harness.get_by_label("OK").rect();
            let cancel_r = harness.get_by_label("Cancel").rect();
            let help_r = harness.get_by_label("Help").rect();
            assert!(
                ok_r.width() >= 77.5 && ok_r.height() >= 24.5,
                "ok_r={ok_r:?}"
            );
            assert!(
                ok_r.min.x < cancel_r.min.x && cancel_r.min.x < help_r.min.x,
                "left-to-right footer order broken: ok={ok_r:?}, cancel={cancel_r:?}, help={help_r:?}"
            );
            assert!(
                help_r.max.x >= 480.0 && ok_r.min.x >= 230.0,
                "footer must be right-aligned inside centered 360px modal on 640px screen: ok={ok_r:?}, help={help_r:?}"
            );

            // Clicking OK inside modal registers on first click without passing to backdrop.
            harness.get_by_label("OK").click();
            harness.run();
            assert!(ok_clicked.get());
            assert!(!bg_clicked.get());

            // Clicking custom [X] closes modal on first click.
            harness.get_by_label("Đóng cửa sổ").click();
            harness.run();
            assert!(!open.get());
        }
    }

    #[test]
    fn fast_startup_fonts_load_bundled_hlouis_fonts_without_disk_paths() {
        let fast = build_fast_font_definitions();
        assert!(fast.font_data.contains_key(BUNDLED_UI_FONT_NAME));
        assert!(fast.font_data.contains_key(BUNDLED_MONO_FONT_NAME));
        assert!(!fast.font_data.contains_key("hlouis_ui_fallback"));
        assert!(!fast.font_data.contains_key("hlouis_mono_fallback"));
        assert!(!fast.font_data.contains_key("hlouis_cjk_vi"));
        assert_eq!(
            fast.families
                .get(&FontFamily::Proportional)
                .and_then(|v| v.first())
                .map(String::as_str),
            Some(BUNDLED_UI_FONT_NAME)
        );
        assert_eq!(
            fast.families
                .get(&FontFamily::Monospace)
                .and_then(|v| v.first())
                .map(String::as_str),
            Some(BUNDLED_MONO_FONT_NAME)
        );
        assert!(
            fast.families
                .get(&FontFamily::Monospace)
                .is_some_and(|v| v.iter().any(|name| name == BUNDLED_UI_FONT_NAME))
        );

        let controller = ThemeController::new(
            ThemeSpec::Dark,
            FontConfig {
                proportional_paths: Vec::new(),
                monospace_paths: Vec::new(),
                fallback_paths: Vec::new(),
                ..FontConfig::default()
            },
        );
        let ctx = egui::Context::default();
        let rx = controller.install_fast_startup_fonts(&ctx);
        let full = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("background font loader must deliver FontDefinitions");
        assert!(full.font_data.contains_key(BUNDLED_UI_FONT_NAME));
        assert!(full.font_data.contains_key(BUNDLED_MONO_FONT_NAME));
        assert_eq!(
            build_font_definitions(&controller.fonts).families,
            full.families
        );
    }

    #[test]
    fn resizable_modal_respects_default_width_on_1080p_and_remains_resizable() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use std::cell::Cell;
        use std::rc::Rc;

        let pal = theme::palette(ThemeSpec::Dark);
        let pal_c = pal.clone();
        let win_id = egui::Id::unique("test_resizable_1080p_modal");
        let win_rect = Rc::new(Cell::new(egui::Rect::NOTHING));
        let win_rect_ui = Rc::clone(&win_rect);

        let mut harness = Harness::builder()
            .with_size(Vec2::new(1920.0, 1080.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let (_, _) = show_modal_dialog_window(
                    ui.ctx(),
                    win_id,
                    "Styles Manager",
                    "Close window",
                    Vec2::new(740.0, 475.0),
                    true,
                    &pal_c,
                    |ui| {
                        let avail_w = ui.available_width().max(260.0);
                        ui.set_min_width(avail_w);
                        ui.label("Resizable body");
                        ui.add_space(180.0);
                        let _ = dialog_footer_buttons(ui, [("Close", true, true)]);
                    },
                );
                if let Some(r) = ui.ctx().memory(|m| m.area_rect(win_id)) {
                    win_rect_ui.set(r);
                }
            });
        harness.run_steps(3);

        let r0 = win_rect.get();
        assert!(
            r0.width() >= 720.0 && r0.width() <= 764.0,
            "resizable modal must keep default width (~740 px) on 1080p viewport, got {r0:?}"
        );
        let close_r = harness.get_by_label("Close").rect();
        assert!(
            close_r.max.x <= r0.max.x + 1.0 && close_r.min.x >= r0.min.x,
            "footer must stay inside modal bounds: close={close_r:?}, win={r0:?}"
        );

        // Resizable corner on bottom-right expands window cleanly on Frame 2+.
        let corner = egui::pos2(r0.max.x - 2.0, r0.max.y - 2.0);
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(corner));
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: corner,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        harness.run();
        let moved = egui::pos2(corner.x + 120.0, corner.y + 40.0);
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(moved));
        harness.run();
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: moved,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        harness.run_steps(2);
        let r1 = win_rect.get();
        assert!(
            r1.width() > r0.width() + 50.0,
            "resizable modal failed to resize on drag: before={r0:?}, after={r1:?}"
        );
    }
}

/// Detects when egui invalidated every cached text layout, so widgets may keep `Arc<Galley>`
/// across frames safely.
///
/// A galley embeds font-atlas UVs and the pixels-per-point it was laid out at. egui clears its
/// whole galley cache exactly when those become invalid (atlas reset at 80% fill, new text
/// options or pixels-per-point, new fonts or glyph rasterizers). A sentinel galley laid out every
/// frame is served from that cache, so as long as it is the same `Arc` as last frame nothing was
/// invalidated; a different `Arc` means a reset and [`GalleyEpoch::sync`] bumps the generation.
/// Widgets store the generation next to every cached galley and treat a mismatch as a miss.
#[derive(Clone, Default)]
pub struct GalleyEpoch {
    sentinel: Option<std::sync::Arc<egui::Galley>>,
    generation: u64,
}

impl std::fmt::Debug for GalleyEpoch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GalleyEpoch")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl GalleyEpoch {
    /// Call once per frame before using cached galleys; returns the current generation.
    pub fn sync(&mut self, ctx: &egui::Context) -> u64 {
        let fresh = ctx.fonts_mut(|f| {
            f.layout_no_wrap(
                String::new(),
                egui::FontId::proportional(10.0),
                egui::Color32::WHITE,
            )
        });
        let same = self
            .sentinel
            .as_ref()
            .is_some_and(|s| std::sync::Arc::ptr_eq(s, &fresh));
        if !same {
            self.generation += 1;
            self.sentinel = Some(fresh);
        }
        self.generation
    }
}

/// Helpers for tests that guard against stale `Arc<Galley>` values (galleys embed font-atlas
/// UVs and the pixels-per-point they were laid out at, so keeping one across frames breaks
/// as soon as egui grows or rebuilds its font atlas).
pub mod galley_check {
    use egui::epaint::{ClippedShape, Shape};
    use egui::{Context, Galley};
    use std::sync::Arc;

    fn collect(shape: &Shape, out: &mut Vec<Arc<Galley>>) {
        match shape {
            Shape::Text(t) => out.push(Arc::clone(&t.galley)),
            Shape::Vec(v) => {
                for s in v {
                    collect(s, out);
                }
            }
            _ => {}
        }
    }

    /// Every text galley painted by `shapes`.
    #[must_use]
    pub fn text_galleys(shapes: &[ClippedShape]) -> Vec<Arc<Galley>> {
        let mut out = Vec::new();
        for cs in shapes {
            collect(&cs.shape, &mut out);
        }
        out
    }

    fn uvs(g: &Galley) -> Vec<[u32; 2]> {
        g.rows
            .iter()
            .flat_map(|r| r.row.visuals.mesh.vertices.iter())
            .map(|v| [v.uv.x.to_bits(), v.uv.y.to_bits()])
            .collect()
    }

    /// Number of painted galleys that differ from a fresh layout of the same job at the
    /// current pixels-per-point (wrong scale or stale atlas UVs). Must be `0`.
    #[must_use]
    pub fn count_stale(ctx: &Context, shapes: &[ClippedShape]) -> usize {
        let ppp = ctx.pixels_per_point();
        text_galleys(shapes)
            .iter()
            .filter(|g| {
                if (g.pixels_per_point - ppp).abs() > f32::EPSILON {
                    return true;
                }
                let fresh = ctx.fonts_mut(|f| f.layout_job((*g.job).clone()));
                !Arc::ptr_eq(g, &fresh) && uvs(g) != uvs(&fresh)
            })
            .count()
    }
}
