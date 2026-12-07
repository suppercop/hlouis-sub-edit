//! Futuristic Sci-Fi / Cyber-HUD duotone vector icon set for the 14 File menu items (and
//! matching main toolbar file buttons), rasterized via [`crate::icon_atlas::IconAtlasBuilder`]
//! strictly from [`theme::Palette`] tokens (zero hard-coded colors).

use crate::icon_atlas::{IconAtlasBuilder, IconSlot, slot_uv};
use crate::rgba;
use egui::{Color32, ColorImage, Rect};
use std::f32::consts::{FRAC_PI_2, FRAC_PI_4, PI, TAU};
use theme::{Palette, Rgba8};

/// Number of icons in [`FileMenuIcon`].
pub const FILE_MENU_ICON_COUNT: usize = 14;

/// Vector icon identifiers covering all 14 File menu items in Aegisub 3.5.1 order.
#[repr(usize)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileMenuIcon {
    NewSubtitles = 0,
    OpenSubtitles = 1,
    OpenWithCharset = 2,
    OpenFromVideo = 3,
    OpenAutosaved = 4,
    SaveSubtitles = 5,
    SaveSubtitlesAs = 6,
    ExportSubtitles = 7,
    Recent = 8,
    Properties = 9,
    Attachments = 10,
    FontsCollector = 11,
    NewWindow = 12,
    Exit = 13,
}

impl FileMenuIcon {
    /// All 14 File menu icons in atlas slot order.
    pub const ALL: [Self; FILE_MENU_ICON_COUNT] = [
        Self::NewSubtitles,
        Self::OpenSubtitles,
        Self::OpenWithCharset,
        Self::OpenFromVideo,
        Self::OpenAutosaved,
        Self::SaveSubtitles,
        Self::SaveSubtitlesAs,
        Self::ExportSubtitles,
        Self::Recent,
        Self::Properties,
        Self::Attachments,
        Self::FontsCollector,
        Self::NewWindow,
        Self::Exit,
    ];

    /// Atlas slot index (`0..FILE_MENU_ICON_COUNT`).
    #[inline]
    #[must_use]
    pub const fn slot_index(self) -> usize {
        self as usize
    }

    /// UV rectangle for this icon in the horizontal atlas produced by
    /// [`build_file_menu_icon_atlas`].
    #[inline]
    #[must_use]
    pub fn uv(self) -> Rect {
        slot_uv(self.slot_index(), FILE_MENU_ICON_COUNT)
    }
}

#[inline]
pub(crate) fn tint(c: Rgba8, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r, c.g, c.b, alpha)
}

#[inline]
fn mix_rgba(a: Rgba8, b: Rgba8, num: u16, den: u16) -> Rgba8 {
    let inv = den.saturating_sub(num);
    let blend = |x: u8, y: u8| -> u8 {
        u8::try_from((u16::from(x) * inv + u16::from(y) * num) / den.max(1)).unwrap_or(255)
    };
    Rgba8 {
        r: blend(a.r, b.r),
        g: blend(a.g, b.g),
        b: blend(a.b, b.b),
        a: 255,
    }
}

pub(crate) struct IconColors {
    pub(crate) fg: Color32,
    pub(crate) muted: Color32,
    pub(crate) panel_fill: Color32,
    pub(crate) cyber: Color32,
    pub(crate) cyber_fill: Color32,
    pub(crate) warn: Color32,
    pub(crate) warn_fill: Color32,
    pub(crate) err: Color32,
    pub(crate) err_fill: Color32,
}

impl IconColors {
    #[inline]
    pub(crate) fn from_palette(palette: &Palette) -> Self {
        let is_dark_surface = u16::from(palette.menu_bg.r)
            + u16::from(palette.menu_bg.g)
            + u16::from(palette.menu_bg.b)
            < 384;
        // Blend focus_ring with grid_cps_ok (cyan-emerald spectrum) strictly from Palette tokens
        // for a high-contrast Sci-Fi / Cyber-HUD highlight on both Light and Dark surfaces.
        let base_cyan = mix_rgba(palette.focus_ring, palette.grid_cps_ok, 1, 3);
        let cyber_rgba = if is_dark_surface {
            mix_rgba(base_cyan, palette.text_primary, 1, 5)
        } else {
            // Pull light-mode accent towards text_primary so graphical contrast stays >= 3.0:1
            // on light/warm Eye Comfort menu and toolbar backgrounds.
            mix_rgba(
                palette.focus_ring,
                mix_rgba(base_cyan, palette.text_primary, 2, 5),
                1,
                2,
            )
        };
        let mut fg_rgba = palette.text_primary;
        if is_dark_surface {
            fg_rgba = mix_rgba(palette.text_primary, palette.focus_ring, 1, 10);
        }
        Self {
            fg: rgba(fg_rgba),
            muted: rgba(palette.text_secondary),
            panel_fill: tint(palette.text_primary, if is_dark_surface { 26 } else { 18 }),
            cyber: rgba(cyber_rgba),
            cyber_fill: tint(cyber_rgba, if is_dark_surface { 58 } else { 44 }),
            warn: rgba(palette.warning),
            warn_fill: tint(palette.warning, 56),
            err: rgba(palette.error),
            err_fill: tint(palette.error, 54),
        }
    }
}

/// Builds a horizontal sprite-atlas [`egui::ColorImage`] containing all 14 [`FileMenuIcon`]
/// glyphs at `slot_px × slot_px` resolution (crisp at 16px / 100%, 24px / 150%, and 32px / 200%
/// DPI) themed from `palette`.
#[must_use]
pub fn build_file_menu_icon_atlas(slot_px: usize, palette: &Palette) -> ColorImage {
    let mut atlas = IconAtlasBuilder::new(FILE_MENU_ICON_COUNT, slot_px);
    for icon in FileMenuIcon::ALL {
        let mut slot = atlas.slot(icon.slot_index());
        draw_modern_toolbar_file_icon(&mut slot, icon, palette);
    }
    atlas.into_color_image()
}

/// Draws one futuristic Cyber-HUD [`FileMenuIcon`] into `slot` using only `palette` tokens.
/// Shared by both the File menu atlas and `ui-shell` main toolbar buttons.
pub fn draw_modern_toolbar_file_icon(
    slot: &mut IconSlot<'_>,
    icon: FileMenuIcon,
    palette: &Palette,
) {
    let c = IconColors::from_palette(palette);
    match icon {
        FileMenuIcon::NewSubtitles => draw_new_subtitles(slot, &c),
        FileMenuIcon::OpenSubtitles => draw_open_subtitles(slot, &c),
        FileMenuIcon::OpenWithCharset => draw_open_with_charset(slot, &c),
        FileMenuIcon::OpenFromVideo => draw_open_from_video(slot, &c),
        FileMenuIcon::OpenAutosaved => draw_open_autosaved(slot, &c),
        FileMenuIcon::SaveSubtitles => draw_save_subtitles(slot, &c),
        FileMenuIcon::SaveSubtitlesAs => draw_save_subtitles_as(slot, &c),
        FileMenuIcon::ExportSubtitles => draw_export_subtitles(slot, &c),
        FileMenuIcon::Recent => draw_recent(slot, &c),
        FileMenuIcon::Properties => draw_properties(slot, &c),
        FileMenuIcon::Attachments => draw_attachments(slot, &c),
        FileMenuIcon::FontsCollector => draw_fonts_collector(slot, &c),
        FileMenuIcon::NewWindow => draw_new_window(slot, &c),
        FileMenuIcon::Exit => draw_exit(slot, &c),
    }
}

/// Draws a chamfered HUD sheet with top-right 45-deg bevel cut (Cyber-HUD datapad silhouette).
pub(crate) fn draw_chamfer_sheet(
    s: &mut IconSlot<'_>,
    rect: [f32; 4],
    fold: f32,
    fill: Color32,
    stroke_col: Color32,
    bevel_col: Color32,
) {
    let [x0, y0, x1, y1] = rect;
    s.fill_rect(x0, y0, x1 - fold, y1, 0.4, fill);
    s.fill_rect(x1 - fold, y0 + fold, x1, y1, 0.4, fill);
    // Top / left / bottom / right / chamfer perimeter
    s.line(x0, y0, x1 - fold, y0, 1.1, stroke_col);
    s.line(x0, y0, x0, y1, 1.1, stroke_col);
    s.line(x0, y1, x1, y1, 1.1, stroke_col);
    s.line(x1, y0 + fold, x1, y1, 1.1, stroke_col);
    s.fill_tri(
        [x1 - fold, y0],
        [x1 - fold, y0 + fold],
        [x1, y0 + fold],
        bevel_col,
    );
    s.line(x1 - fold, y0, x1, y0 + fold, 1.05, stroke_col);
}

/// Draws corner HUD target brackets around `[x0..x1, y0..y1]`.
pub(crate) fn draw_hud_brackets(
    s: &mut IconSlot<'_>,
    rect: [f32; 4],
    arm: f32,
    w: f32,
    color: Color32,
) {
    let [x0, y0, x1, y1] = rect;
    s.line(x0, y0, x0 + arm, y0, w, color);
    s.line(x0, y0, x0, y0 + arm, w, color);
    s.line(x1 - arm, y0, x1, y0, w, color);
    s.line(x1, y0, x1, y0 + arm, w, color);
    s.line(x0, y1, x0 + arm, y1, w, color);
    s.line(x0, y1 - arm, x0, y1, w, color);
    s.line(x1 - arm, y1, x1, y1, w, color);
    s.line(x1, y1 - arm, x1, y1, w, color);
}

fn draw_new_subtitles(s: &mut IconSlot<'_>, c: &IconColors) {
    draw_chamfer_sheet(
        s,
        [2.4, 1.6, 12.6, 14.2],
        3.0,
        c.panel_fill,
        c.fg,
        c.cyber_fill,
    );
    // Data lines inside holo sheet
    s.line(4.4, 5.4, 9.2, 5.4, 1.0, c.muted);
    s.line(4.4, 7.8, 8.2, 7.8, 1.0, c.muted);
    // Glowing cyan crosshair '+' node on lower-right
    s.fill_circle(11.6, 11.4, 2.9, c.cyber_fill);
    s.stroke_circle(11.6, 11.4, 2.8, 1.0, c.cyber);
    s.line(11.6, 9.8, 11.6, 13.0, 1.15, c.cyber);
    s.line(10.0, 11.4, 13.2, 11.4, 1.15, c.cyber);
}

fn draw_open_subtitles(s: &mut IconSlot<'_>, c: &IconColors) {
    // Chamfered cyber folder back + stepped tab
    s.fill_rect(1.8, 3.4, 6.8, 5.2, 0.6, c.cyber_fill);
    s.line(1.8, 3.4, 6.2, 3.4, 1.1, c.fg);
    s.line(6.2, 3.4, 7.6, 5.0, 1.1, c.fg);
    s.line(7.6, 5.0, 13.8, 5.0, 1.1, c.fg);
    s.line(1.8, 3.4, 1.8, 13.2, 1.1, c.fg);
    // Angled HUD front bay
    s.fill_rect(3.2, 6.8, 13.6, 13.0, 0.8, c.cyber_fill);
    s.stroke_rect(3.2, 6.8, 13.8, 13.0, 0.8, 1.1, c.cyber);
    // Upward laser indicator arrow inside bay
    s.line(8.5, 11.2, 8.5, 8.2, 1.15, c.cyber);
    s.fill_tri([8.5, 7.2], [6.6, 9.3], [10.4, 9.3], c.cyber);
}

fn draw_open_with_charset(s: &mut IconSlot<'_>, c: &IconColors) {
    // Cyber data frame + orbital wireframe encoding reticle
    draw_chamfer_sheet(
        s,
        [2.0, 1.8, 10.6, 13.0],
        2.4,
        c.panel_fill,
        c.fg,
        c.cyber_fill,
    );
    s.line(3.8, 5.2, 7.4, 5.2, 1.0, c.muted);
    s.line(3.8, 7.6, 6.4, 7.6, 1.0, c.muted);
    // Precision wireframe globe / encoding node bottom-right
    s.fill_circle(11.0, 10.8, 3.8, c.cyber_fill);
    s.stroke_circle(11.0, 10.8, 3.7, 1.1, c.cyber);
    s.stroke_ellipse(11.0, 10.8, 1.8, 3.7, 0.9, c.cyber);
    s.line(7.4, 10.8, 14.6, 10.8, 0.9, c.cyber);
}

fn draw_open_from_video(s: &mut IconSlot<'_>, c: &IconColors) {
    // Sleek cyber cinema viewport with HUD corner ticks + bottom cyan sub bar
    s.fill_rect(1.8, 2.6, 14.2, 11.4, 0.9, c.panel_fill);
    s.stroke_rect(1.8, 2.6, 14.2, 11.4, 0.9, 1.1, c.fg);
    // Corner viewfinder ticks
    s.line(3.0, 4.0, 4.6, 4.0, 0.95, c.cyber);
    s.line(11.4, 4.0, 13.0, 4.0, 0.95, c.cyber);
    // Crisp triangular play core
    s.fill_tri([6.4, 4.8], [6.4, 9.2], [10.4, 7.0], c.cyber);
    // Twin subtitle track rails underneath
    s.fill_rect(2.4, 12.6, 13.6, 14.4, 0.5, c.cyber_fill);
    s.line(2.8, 13.5, 13.2, 13.5, 1.25, c.cyber);
}

fn draw_open_autosaved(s: &mut IconSlot<'_>, c: &IconColors) {
    draw_chamfer_sheet(
        s,
        [3.4, 1.8, 13.8, 13.6],
        2.8,
        c.panel_fill,
        c.fg,
        c.warn_fill,
    );
    s.line(6.2, 6.2, 11.4, 6.2, 1.0, c.muted);
    s.line(6.2, 8.8, 10.2, 8.8, 1.0, c.muted);
    // Glowing amber/cyan temporal rewind ring on left
    s.arc(4.8, 10.2, 3.0, 3.0, PI * 0.35, TAU - 0.5, 1.15, c.warn);
    s.fill_tri([1.4, 9.6], [3.6, 8.4], [3.4, 11.0], c.warn);
    s.fill_circle(4.8, 10.2, 1.0, c.cyber);
}

fn draw_save_subtitles(s: &mut IconSlot<'_>, c: &IconColors) {
    // Futuristic solid-state cartridge with chamfered top-right corner
    draw_chamfer_sheet(
        s,
        [2.0, 1.8, 14.0, 14.2],
        2.8,
        c.panel_fill,
        c.fg,
        c.cyber_fill,
    );
    // Top metal shutter bay
    s.fill_rect(4.4, 2.0, 10.4, 5.8, 0.4, c.cyber_fill);
    s.stroke_rect(4.4, 2.0, 10.4, 5.8, 0.4, 0.95, c.fg);
    s.line(8.8, 2.6, 8.8, 5.0, 1.0, c.cyber);
    // Lower status core
    s.fill_rect(4.2, 8.6, 11.8, 13.8, 0.5, c.cyber_fill);
    s.stroke_rect(4.2, 8.6, 11.8, 13.8, 0.5, 1.0, c.cyber);
    s.fill_circle(8.0, 11.2, 1.1, c.cyber);
}

fn draw_save_subtitles_as(s: &mut IconSlot<'_>, c: &IconColors) {
    // Back offset cartridge
    s.stroke_rect(4.2, 1.6, 14.0, 11.4, 0.8, 1.0, c.muted);
    // Front chamfered data cartridge
    draw_chamfer_sheet(
        s,
        [1.8, 4.2, 12.0, 14.4],
        2.4,
        c.panel_fill,
        c.fg,
        c.cyber_fill,
    );
    s.fill_rect(4.0, 4.5, 8.8, 7.6, 0.3, c.cyber_fill);
    s.stroke_rect(4.0, 4.5, 8.8, 7.6, 0.3, 0.9, c.fg);
    // Glowing telemetry pip + target stripe
    s.line(4.0, 11.0, 9.6, 11.0, 1.25, c.cyber);
    s.fill_circle(12.2, 12.2, 1.8, c.cyber);
}

fn draw_export_subtitles(s: &mut IconSlot<'_>, c: &IconColors) {
    // Docked base tray with open top portal
    s.fill_rect(2.2, 5.0, 11.4, 13.8, 0.9, c.panel_fill);
    s.line(2.2, 5.0, 7.2, 5.0, 1.1, c.fg);
    s.line(2.2, 5.0, 2.2, 13.8, 1.1, c.fg);
    s.line(2.2, 13.8, 11.4, 13.8, 1.1, c.fg);
    s.line(11.4, 9.4, 11.4, 13.8, 1.1, c.fg);
    // Diagonal cyber uplink vector beam
    s.line(6.8, 10.2, 13.6, 3.0, 1.35, c.cyber);
    s.fill_tri([14.4, 2.2], [10.4, 2.8], [13.8, 6.2], c.cyber);
    s.fill_circle(6.8, 10.2, 1.15, c.cyber);
}

fn draw_recent(s: &mut IconSlot<'_>, c: &IconColors) {
    // Precision HUD chrono ring + 4 cardinal ticks + cyan sweep hands
    s.fill_circle(8.0, 8.0, 5.6, c.panel_fill);
    s.stroke_circle(8.0, 8.0, 5.6, 1.15, c.fg);
    s.arc(8.0, 8.0, 4.1, 4.1, -FRAC_PI_2, PI * 0.75, 1.0, c.cyber);
    // Cardinal HUD pips
    s.line(8.0, 2.8, 8.0, 3.8, 1.0, c.cyber);
    s.line(12.2, 8.0, 13.2, 8.0, 1.0, c.muted);
    s.line(8.0, 12.2, 8.0, 13.2, 1.0, c.muted);
    // Hands + core dot
    s.line(8.0, 8.0, 8.0, 4.8, 1.2, c.fg);
    s.line(8.0, 8.0, 10.8, 9.6, 1.2, c.cyber);
    s.fill_circle(8.0, 8.0, 1.15, c.cyber);
}

fn draw_properties(s: &mut IconSlot<'_>, c: &IconColors) {
    // Cyber-HUD framed telemetry equalizer / property matrix
    draw_hud_brackets(s, [1.8, 2.0, 14.2, 14.0], 2.4, 1.05, c.muted);
    for (y, kx) in [(4.6_f32, 6.2_f32), (8.0, 10.6), (11.4, 5.4)] {
        s.line(3.6, y, 12.4, y, 1.05, c.fg);
        s.fill_circle(kx, y, 1.5, c.cyber);
    }
}

fn draw_attachments(s: &mut IconSlot<'_>, c: &IconColors) {
    // Futuristic geometric magnetic docking loop + glowing cargo core
    let d = 1.8_f32;
    let r = 2.7_f32;
    s.arc(10.0 - d, 6.0 + d, r, r, PI * 0.75, PI * 1.75, 1.25, c.fg);
    s.arc(
        10.0 + d,
        6.0 - d,
        r,
        r,
        -FRAC_PI_4,
        FRAC_PI_4 * 3.0,
        1.25,
        c.fg,
    );
    s.line(5.2, 8.6, 9.6, 4.2, 1.25, c.fg);
    s.line(8.2, 11.4, 12.6, 7.0, 1.25, c.cyber);
    s.line(6.4, 9.8, 10.4, 5.8, 1.2, c.cyber);
    s.fill_circle(5.6, 11.0, 1.35, c.cyber);
}

fn draw_fonts_collector(s: &mut IconSlot<'_>, c: &IconColors) {
    // Target brackets framing geometric 'A' glyph + cyan cross-bar node
    draw_hud_brackets(s, [2.0, 2.2, 14.0, 13.8], 2.4, 1.0, c.cyber);
    s.line(4.4, 12.4, 8.0, 3.4, 1.35, c.fg);
    s.line(11.6, 12.4, 8.0, 3.4, 1.35, c.fg);
    s.line(5.4, 9.4, 10.6, 9.4, 1.25, c.cyber);
    s.fill_circle(8.0, 3.4, 1.15, c.cyber);
}

fn draw_new_window(s: &mut IconSlot<'_>, c: &IconColors) {
    // Twin layered cyber viewports with bright title header + '+' node
    s.fill_rect(1.8, 2.2, 11.4, 10.6, 0.9, c.panel_fill);
    s.stroke_rect(1.8, 2.2, 11.4, 10.6, 0.9, 1.05, c.muted);
    s.fill_rect(4.6, 5.0, 14.2, 13.8, 0.9, c.cyber_fill);
    s.stroke_rect(4.6, 5.0, 14.2, 13.8, 0.9, 1.1, c.fg);
    s.line(4.8, 7.2, 14.0, 7.2, 1.2, c.cyber);
    s.line(9.4, 8.8, 9.4, 12.2, 1.15, c.cyber);
    s.line(7.7, 10.5, 11.1, 10.5, 1.15, c.cyber);
}

fn draw_exit(s: &mut IconSlot<'_>, c: &IconColors) {
    // Airlock portal frame + crimson egress vector arrow
    s.fill_rect(2.2, 2.2, 9.0, 13.8, 0.8, c.err_fill);
    s.line(2.2, 2.2, 9.0, 2.2, 1.15, c.fg);
    s.line(2.2, 2.2, 2.2, 13.8, 1.15, c.fg);
    s.line(2.2, 13.8, 9.0, 13.8, 1.15, c.fg);
    s.line(9.0, 2.2, 9.0, 4.6, 1.1, c.fg);
    s.line(9.0, 11.4, 9.0, 13.8, 1.1, c.fg);
    s.line(6.6, 8.0, 13.4, 8.0, 1.4, c.err);
    s.line(10.8, 5.3, 13.8, 8.0, 1.35, c.err);
    s.line(10.8, 10.7, 13.8, 8.0, 1.35, c.err);
    s.fill_circle(5.6, 8.0, 1.0, c.err);
    let _ = TAU;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use theme::{BaseTheme, ThemeSpec};

    fn extract_slot_pixels(img: &ColorImage, slot: usize, slot_px: usize) -> Vec<Color32> {
        let atlas_w = img.size[0];
        let mut out = Vec::with_capacity(slot_px * slot_px);
        let x0 = slot * slot_px;
        for y in 0..slot_px {
            let row = y * atlas_w + x0;
            out.extend_from_slice(&img.pixels[row..row + slot_px]);
        }
        out
    }

    #[test]
    fn all_14_file_menu_icons_render_distinct_non_empty_pixels_across_dpi_and_themes() {
        let themes = [
            ThemeSpec::Light,
            ThemeSpec::Dark,
            ThemeSpec::EyeComfort {
                base: BaseTheme::Light,
                strength: 50,
            },
            ThemeSpec::EyeComfort {
                base: BaseTheme::Dark,
                strength: 60,
            },
        ];
        let dpis = [16usize, 24, 32];

        for spec in themes {
            let pal = theme::palette(spec);
            for slot_px in dpis {
                let atlas = build_file_menu_icon_atlas(slot_px, &pal);
                assert_eq!(atlas.size, [slot_px * FILE_MENU_ICON_COUNT, slot_px]);

                let mut seen: HashSet<Vec<Color32>> = HashSet::with_capacity(FILE_MENU_ICON_COUNT);
                for icon in FileMenuIcon::ALL {
                    let pixels = extract_slot_pixels(&atlas, icon.slot_index(), slot_px);
                    let non_transparent = pixels.iter().filter(|p| p.a() > 0).count();
                    assert!(
                        non_transparent >= (slot_px * slot_px) / 16,
                        "icon {icon:?} at {slot_px}px ({spec:?}) looks empty ({non_transparent} px)"
                    );
                    assert!(
                        seen.insert(pixels),
                        "icon {icon:?} at {slot_px}px ({spec:?}) duplicated another icon"
                    );
                }
                assert_eq!(seen.len(), FILE_MENU_ICON_COUNT);
            }
        }
    }

    #[test]
    fn toolbar_helper_matches_atlas_slot_pixels_exactly() {
        let pal = theme::palette(ThemeSpec::Dark);
        let slot_px = 24;
        let full_atlas = build_file_menu_icon_atlas(slot_px, &pal);

        for icon in FileMenuIcon::ALL {
            let mut single = IconAtlasBuilder::new(1, slot_px);
            {
                let mut slot = single.slot(0);
                draw_modern_toolbar_file_icon(&mut slot, icon, &pal);
            }
            let single_img = single.into_color_image();
            let atlas_slot = extract_slot_pixels(&full_atlas, icon.slot_index(), slot_px);
            assert_eq!(
                single_img.pixels, atlas_slot,
                "toolbar helper diverged from atlas for {icon:?}"
            );
        }
    }

    #[test]
    fn icon_colors_meet_graphical_contrast_on_all_themes() {
        fn rel_lum(c: theme::Rgba8) -> f64 {
            let chan = |v: u8| {
                let s = f64::from(v) / 255.0;
                if s <= 0.04045 {
                    s / 12.92
                } else {
                    ((s + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * chan(c.r) + 0.7152 * chan(c.g) + 0.0722 * chan(c.b)
        }
        fn contrast_ratio(a: theme::Rgba8, b: theme::Rgba8) -> f64 {
            let (l1, l2) = (rel_lum(a), rel_lum(b));
            let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
            (hi + 0.05) / (lo + 0.05)
        }
        let themes = [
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
                base: BaseTheme::AquaSplash,
                strength: 65,
            },
        ];
        for spec in themes {
            let pal = theme::palette(spec);
            let colors = IconColors::from_palette(&pal);
            let cyber = theme::Rgba8::rgb(colors.cyber.r(), colors.cyber.g(), colors.cyber.b());
            let fg = theme::Rgba8::rgb(colors.fg.r(), colors.fg.g(), colors.fg.b());
            for (bg_name, bg) in [
                ("menu_bg", pal.menu_bg),
                ("panel_bg", pal.panel_bg),
                ("toolbar_bg", pal.toolbar_bg),
            ] {
                let c_cyber = contrast_ratio(cyber, bg);
                assert!(
                    c_cyber >= 3.0,
                    "{spec:?} icon cyber accent contrast on {bg_name} below 3.0:1: {c_cyber:.2}:1"
                );
                let c_fg = contrast_ratio(fg, bg);
                assert!(
                    c_fg >= 4.5,
                    "{spec:?} icon fg contrast on {bg_name} below 4.5:1: {c_fg:.2}:1"
                );
            }
        }
    }
}
