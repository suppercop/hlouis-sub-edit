//! Modern geometric duotone vector icon set for the 14 File menu items (and matching main toolbar
//! file buttons), rasterized via [`crate::icon_atlas::IconAtlasBuilder`] strictly from
//! [`theme::Palette`] tokens (zero hard-coded colors).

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
fn tint(c: Rgba8, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r, c.g, c.b, alpha)
}

struct IconColors {
    fg: Color32,
    muted: Color32,
    accent: Color32,
    accent_fill: Color32,
    warn: Color32,
    warn_fill: Color32,
    err: Color32,
    err_fill: Color32,
}

impl IconColors {
    #[inline]
    fn from_palette(palette: &Palette) -> Self {
        Self {
            fg: rgba(palette.text_primary),
            muted: rgba(palette.text_secondary),
            accent: rgba(palette.focus_ring),
            accent_fill: tint(palette.focus_ring, 56),
            warn: rgba(palette.warning),
            warn_fill: tint(palette.warning, 56),
            err: rgba(palette.error),
            err_fill: tint(palette.error, 52),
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

/// Draws one modern geometric duotone [`FileMenuIcon`] into `slot` using only `palette` tokens.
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

fn draw_new_subtitles(s: &mut IconSlot<'_>, c: &IconColors) {
    // Soft duotone page body
    s.fill_rect(3.0, 2.0, 12.4, 14.0, 1.5, c.accent_fill);
    s.stroke_rect(3.0, 2.0, 12.4, 14.0, 1.5, 1.25, c.fg);
    // Subtle subtitle text lines
    s.line(5.2, 6.2, 10.2, 6.2, 1.1, c.muted);
    s.line(5.2, 9.0, 8.6, 9.0, 1.1, c.muted);
    // Crisp accent plus badge at bottom-right
    s.fill_circle(12.2, 12.2, 2.8, c.accent_fill);
    s.line(12.2, 10.3, 12.2, 14.1, 1.35, c.accent);
    s.line(10.3, 12.2, 14.1, 12.2, 1.35, c.accent);
}

fn draw_open_subtitles(s: &mut IconSlot<'_>, c: &IconColors) {
    // Folder tab
    s.fill_rect(2.0, 2.6, 7.2, 5.2, 1.0, c.warn_fill);
    s.stroke_rect(2.0, 2.6, 7.2, 5.2, 1.0, 1.2, c.fg);
    // Main open folder pocket
    s.fill_rect(2.0, 4.8, 14.0, 13.4, 1.5, c.warn_fill);
    s.stroke_rect(2.0, 4.8, 14.0, 13.4, 1.5, 1.25, c.fg);
    // Crisp front lip accent
    s.line(3.6, 8.2, 12.4, 8.2, 1.15, c.warn);
}

fn draw_open_with_charset(s: &mut IconSlot<'_>, c: &IconColors) {
    // Compact folder back
    s.fill_rect(1.8, 2.4, 6.2, 4.6, 0.9, c.accent_fill);
    s.stroke_rect(1.8, 2.4, 6.2, 4.6, 0.9, 1.15, c.fg);
    s.fill_rect(1.8, 4.2, 12.4, 11.4, 1.4, c.accent_fill);
    s.stroke_rect(1.8, 4.2, 12.4, 11.4, 1.4, 1.2, c.fg);
    // Encoding / charset globe badge at bottom-right
    s.fill_circle(11.6, 11.6, 3.3, c.warn_fill);
    s.stroke_circle(11.6, 11.6, 3.3, 1.2, c.accent);
    s.line(8.6, 11.6, 14.6, 11.6, 0.95, c.accent);
    s.stroke_ellipse(11.6, 11.6, 1.5, 3.2, 0.95, c.accent);
}

fn draw_open_from_video(s: &mut IconSlot<'_>, c: &IconColors) {
    // Film frame with soft duotone tint
    s.fill_rect(1.8, 2.8, 14.2, 13.2, 1.6, c.accent_fill);
    s.stroke_rect(1.8, 2.8, 14.2, 13.2, 1.6, 1.25, c.fg);
    // Top & bottom sprocket ticks
    s.line(4.5, 3.0, 4.5, 5.0, 1.1, c.muted);
    s.line(11.5, 3.0, 11.5, 5.0, 1.1, c.muted);
    s.line(4.5, 11.0, 4.5, 13.0, 1.1, c.muted);
    s.line(11.5, 11.0, 11.5, 13.0, 1.1, c.muted);
    // Play triangle in accent
    s.fill_tri([6.4, 5.6], [6.4, 10.4], [10.8, 8.0], c.accent);
}

fn draw_open_autosaved(s: &mut IconSlot<'_>, c: &IconColors) {
    // Soft circular recovery tint
    s.fill_circle(8.2, 8.2, 5.4, c.accent_fill);
    // Counter-clockwise recovery arc (from ~-140 deg around to +160 deg)
    s.arc(8.2, 8.2, 5.4, 5.4, -0.75 * PI, 0.85 * PI, 1.3, c.fg);
    // Arrowhead pointing counter-clockwise at top-left
    s.fill_tri([2.2, 4.6], [5.8, 3.6], [4.2, 7.0], c.accent);
    // Clock hands inside
    s.line(8.2, 8.2, 8.2, 5.2, 1.2, c.accent);
    s.line(8.2, 8.2, 10.6, 9.6, 1.2, c.fg);
    s.fill_circle(8.2, 8.2, 0.9, c.accent);
}

fn draw_save_subtitles(s: &mut IconSlot<'_>, c: &IconColors) {
    // Floppy body
    s.fill_rect(2.2, 2.2, 13.8, 13.8, 1.6, c.accent_fill);
    s.stroke_rect(2.2, 2.2, 13.8, 13.8, 1.6, 1.25, c.fg);
    // Top shutter slot
    s.fill_rect(4.8, 2.4, 10.6, 6.2, 0.6, c.accent_fill);
    s.stroke_rect(4.8, 2.4, 10.6, 6.2, 0.6, 1.1, c.muted);
    s.line(8.8, 3.4, 8.8, 5.2, 1.1, c.fg);
    // Bottom label card
    s.stroke_rect(4.2, 8.8, 11.8, 13.6, 0.8, 1.1, c.fg);
    s.line(5.8, 11.2, 10.2, 11.2, 1.2, c.accent);
}

fn draw_save_subtitles_as(s: &mut IconSlot<'_>, c: &IconColors) {
    // Floppy silhouette slightly shifted up-left
    s.fill_rect(1.8, 1.8, 12.2, 12.2, 1.4, c.accent_fill);
    s.stroke_rect(1.8, 1.8, 12.2, 12.2, 1.4, 1.2, c.fg);
    s.stroke_rect(4.0, 2.0, 9.2, 5.4, 0.5, 1.0, c.muted);
    s.stroke_rect(3.6, 7.6, 9.6, 12.0, 0.7, 1.0, c.muted);
    // Diagonal edit/pencil badge in bottom-right
    s.line(9.6, 13.6, 14.0, 9.2, 1.8, c.accent);
    s.fill_tri([8.4, 14.6], [10.4, 14.0], [9.0, 12.6], c.warn);
}

fn draw_export_subtitles(s: &mut IconSlot<'_>, c: &IconColors) {
    // Source document tray on bottom-left
    s.fill_rect(2.2, 4.4, 11.2, 13.8, 1.5, c.accent_fill);
    s.stroke_rect(2.2, 4.4, 11.2, 13.8, 1.5, 1.25, c.fg);
    s.line(4.4, 9.6, 8.4, 9.6, 1.05, c.muted);
    s.line(4.4, 11.8, 7.6, 11.8, 1.05, c.muted);
    // Outgoing diagonal export arrow to top-right
    s.line(7.6, 8.4, 13.6, 2.4, 1.4, c.accent);
    s.line(9.6, 2.4, 13.6, 2.4, 1.35, c.accent);
    s.line(13.6, 2.4, 13.6, 6.4, 1.35, c.accent);
}

fn draw_recent(s: &mut IconSlot<'_>, c: &IconColors) {
    // Clean modern clock dial
    s.fill_circle(8.0, 8.0, 5.8, c.accent_fill);
    s.stroke_circle(8.0, 8.0, 5.8, 1.25, c.fg);
    // Cardinal ticks
    s.line(8.0, 3.2, 8.0, 4.2, 1.0, c.muted);
    s.line(8.0, 11.8, 8.0, 12.8, 1.0, c.muted);
    s.line(3.2, 8.0, 4.2, 8.0, 1.0, c.muted);
    s.line(11.8, 8.0, 12.8, 8.0, 1.0, c.muted);
    // Clock hands
    s.line(8.0, 8.0, 8.0, 4.8, 1.3, c.accent);
    s.line(8.0, 8.0, 10.6, 9.2, 1.25, c.fg);
    s.fill_circle(8.0, 8.0, 0.95, c.accent);
}

fn draw_properties(s: &mut IconSlot<'_>, c: &IconColors) {
    // Clipboard / inspector card
    s.fill_rect(2.8, 2.6, 13.2, 14.2, 1.5, c.accent_fill);
    s.stroke_rect(2.8, 2.6, 13.2, 14.2, 1.5, 1.25, c.fg);
    // Top clip pill
    s.fill_rect(5.6, 1.4, 10.4, 3.6, 0.9, c.accent);
    // Three property rows (accent bullet + value line)
    for y in [6.4_f32, 9.1, 11.8] {
        s.fill_circle(5.2, y, 0.85, c.accent);
        s.line(7.2, y, 11.2, y, 1.15, c.fg);
    }
}

fn draw_attachments(s: &mut IconSlot<'_>, c: &IconColors) {
    // Diagonal duotone pill halo behind paperclip
    s.line(5.4, 10.6, 10.6, 5.4, 4.2, c.accent_fill);
    // Crisp geometric diagonal paperclip
    s.line(4.6, 9.6, 9.6, 4.6, 1.3, c.fg);
    s.arc(11.1, 6.1, 2.1, 2.1, -0.75 * PI, FRAC_PI_4, 1.3, c.fg);
    s.line(12.6, 7.6, 6.8, 13.4, 1.3, c.fg);
    s.arc(5.5, 12.1, 1.85, 1.85, FRAC_PI_4, 1.25 * PI, 1.3, c.accent);
    s.line(4.2, 10.8, 9.4, 5.6, 1.2, c.accent);
}

fn draw_fonts_collector(s: &mut IconSlot<'_>, c: &IconColors) {
    // Rounded typography tile
    s.fill_rect(2.2, 2.2, 13.8, 13.8, 1.8, c.accent_fill);
    s.stroke_rect(2.2, 2.2, 13.8, 13.8, 1.8, 1.25, c.fg);
    // Crisp geometric "T" glyph
    s.line(4.6, 5.0, 11.4, 5.0, 1.4, c.fg);
    s.line(8.0, 5.0, 8.0, 11.8, 1.4, c.fg);
    s.line(6.4, 11.8, 9.6, 11.8, 1.2, c.fg);
    // Serif drop accents & collector dot
    s.line(4.6, 5.0, 4.6, 6.2, 1.1, c.accent);
    s.line(11.4, 5.0, 11.4, 6.2, 1.1, c.accent);
    s.fill_circle(12.0, 11.6, 1.4, c.accent);
}

fn draw_new_window(s: &mut IconSlot<'_>, c: &IconColors) {
    // Window frame
    s.fill_rect(1.8, 2.4, 14.2, 13.6, 1.6, c.accent_fill);
    s.stroke_rect(1.8, 2.4, 14.2, 13.6, 1.6, 1.25, c.fg);
    // Titlebar separator & traffic dots
    s.line(2.2, 5.6, 13.8, 5.6, 1.15, c.fg);
    s.fill_circle(4.0, 4.0, 0.7, c.accent);
    s.fill_circle(6.2, 4.0, 0.7, c.muted);
    // Centered plus sign in window body
    s.line(8.0, 7.6, 8.0, 11.8, 1.35, c.accent);
    s.line(5.9, 9.7, 10.1, 9.7, 1.35, c.accent);
}

fn draw_exit(s: &mut IconSlot<'_>, c: &IconColors) {
    // Doorway tint
    s.fill_rect(2.4, 2.4, 9.0, 13.6, 1.4, c.err_fill);
    // Open doorway bracket on the left
    s.line(8.6, 2.6, 3.6, 2.6, 1.3, c.fg);
    s.line(3.6, 2.6, 3.6, 13.4, 1.3, c.fg);
    s.line(3.6, 13.4, 8.6, 13.4, 1.3, c.fg);
    // Rounded doorway corner hints
    s.arc(4.2, 3.2, 0.6, 0.6, PI, 1.5 * PI, 1.2, c.fg);
    s.arc(4.2, 12.8, 0.6, 0.6, FRAC_PI_2, PI, 1.2, c.fg);
    // Bold exit arrow in error token
    s.line(6.8, 8.0, 13.4, 8.0, 1.4, c.err);
    s.line(10.8, 5.4, 13.6, 8.0, 1.35, c.err);
    s.line(10.8, 10.6, 13.6, 8.0, 1.35, c.err);
    let _ = TAU; // keep TAU import available if future arcs need full turns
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
}
