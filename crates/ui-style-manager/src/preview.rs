//! Live RGBA preview rendering for the Style Editor through [`StylePreviewTarget`]
//! (implemented in `app-core` on top of `SubtitleRenderer`).

use ass_core::{AssEvent, AssStyle, AssTime, ScriptFile};
use egui::{ColorImage, TextureHandle, TextureOptions};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use style_editor::{AssColor, StyleDraft};

/// Abstraction over `app_core::media::SubtitleRenderer` so `ui-style-manager` renders live
/// previews without creating a circular dependency on `app-core`.
pub trait StylePreviewTarget {
    /// Composites subtitles for `script` at `time_ms` onto `frame_rgba` (`width * height * 4`).
    fn render_preview(
        &self,
        script: &ScriptFile,
        time_ms: i64,
        width: u32,
        height: u32,
        frame_rgba: &mut [u8],
    );
}

/// Preview backdrop style for the Style Editor preview pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PreviewBackdrop {
    /// Classic Aegisub grey/dark checkerboard to make alpha transparency obvious.
    #[default]
    Checkerboard,
    /// Steel-blue / user-tinted Aegisub checkerboard (`[r +/- 12, g +/- 12, b +/- 12]`).
    TintedCheckerboard([u8; 3]),
    /// Solid user-chosen RGB colour.
    Solid([u8; 3]),
}

/// Cached RGBA texture for the Style Editor preview pane.
///
/// Keyed by a deterministic hash of the [`StyleDraft`], backdrop, and dimensions so idle frames
/// perform zero re-renders and zero GPU texture uploads.
#[derive(Default)]
pub struct StylePreviewCache {
    last_key: Option<u64>,
    texture: Option<TextureHandle>,
    render_count: u64,
    last_rgba: Vec<u8>,
}

impl std::fmt::Debug for StylePreviewCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StylePreviewCache")
            .field("last_key", &self.last_key)
            .field("has_texture", &self.texture.is_some())
            .field("render_count", &self.render_count)
            .field("last_rgba_len", &self.last_rgba.len())
            .finish_non_exhaustive()
    }
}

impl StylePreviewCache {
    /// Number of times the preview buffer has been rasterized (useful for tests/perf checks).
    #[must_use]
    pub const fn render_count(&self) -> u64 {
        self.render_count
    }

    /// Returns the last rasterized RGBA buffer (empty before the first render).
    #[must_use]
    pub fn last_rgba(&self) -> &[u8] {
        &self.last_rgba
    }

    /// Invalidates the cached texture so the next frame re-renders.
    pub fn invalidate(&mut self) {
        self.last_key = None;
    }

    /// Ensures the preview texture is up-to-date for `(draft, backdrop, width, height)` and
    /// returns its [`egui::TextureId`].
    pub fn ensure_texture(
        &mut self,
        ctx: &egui::Context,
        draft: &StyleDraft,
        backdrop: PreviewBackdrop,
        width: u32,
        height: u32,
        target: Option<&dyn StylePreviewTarget>,
    ) -> egui::TextureId {
        let w = width.clamp(64, 1024);
        let h = height.clamp(32, 512);
        let key = compute_preview_key(draft, backdrop, w, h, target.is_some());
        if self.last_key == Some(key)
            && let Some(ref tex) = self.texture
        {
            return tex.id();
        }

        let buf_len = (w as usize).saturating_mul(h as usize).saturating_mul(4);
        self.last_rgba.resize(buf_len, 0);
        fill_backdrop(&mut self.last_rgba, w, h, backdrop);

        if let Some(renderer) = target {
            let script = build_preview_script(draft, w, h);
            renderer.render_preview(&script, 1_000, w, h, &mut self.last_rgba);
        }

        self.render_count = self.render_count.saturating_add(1);
        self.last_key = Some(key);

        let image = ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &self.last_rgba);
        if let Some(ref mut tex) = self.texture {
            tex.set(image, TextureOptions::LINEAR);
            tex.id()
        } else {
            let tex =
                ctx.load_texture("hlouis_style_editor_preview", image, TextureOptions::LINEAR);
            let id = tex.id();
            self.texture = Some(tex);
            id
        }
    }
}

/// Builds a self-contained single-line ASS script using `draft` for live preview rendering.
#[must_use]
pub fn build_preview_script(draft: &StyleDraft, width: u32, height: u32) -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let info = script.ensure_script_info_mut();
    info.set("PlayResX", width.to_string());
    info.set("PlayResY", height.to_string());

    let mut style = AssStyle::default();
    draft.write_into(&mut style);
    style.set_alignment(5);
    style.set_margin_l(0);
    style.set_margin_r(0);
    style.set_margin_v(0);
    if style.name().trim().is_empty() {
        style.set_name("Preview");
    }
    let style_name = style.name().to_owned();

    let styles = script.ensure_styles_section_mut();
    while styles.style_count() > 0 {
        styles.remove_style(0);
    }
    styles.insert_style(0, style);

    let mut ev = AssEvent::dialogue(
        AssTime::ZERO,
        AssTime::from_cs(1_000),
        draft.preview_text.as_str(),
    );
    ev.set_style(style_name);
    let events = script.ensure_events_section_mut();
    events.insert_event(0, ev);

    script
}

fn fill_checkerboard(rgba: &mut [u8], width: u32, height: u32, light: [u8; 4], dark: [u8; 4]) {
    let row_w = width as usize;
    let row_bytes = row_w.saturating_mul(4);
    if row_bytes == 0 {
        return;
    }
    for (y, row) in rgba
        .chunks_exact_mut(row_bytes)
        .take(height as usize)
        .enumerate()
    {
        let y_tile = (y >> 3) & 1;
        let (pixels, _) = row.as_chunks_mut::<4>();
        for (tile_x, tile) in pixels.chunks_mut(8).enumerate() {
            let px = if ((tile_x & 1) ^ y_tile) == 0 {
                light
            } else {
                dark
            };
            tile.fill(px);
        }
    }
}

fn fill_backdrop(rgba: &mut [u8], width: u32, height: u32, backdrop: PreviewBackdrop) {
    const LIGHT: [u8; 4] = [54, 54, 58, 255];
    const DARK: [u8; 4] = [38, 38, 42, 255];

    match backdrop {
        PreviewBackdrop::Checkerboard => {
            fill_checkerboard(rgba, width, height, LIGHT, DARK);
        }
        PreviewBackdrop::TintedCheckerboard([r, g, b]) => {
            let light = [
                r.saturating_add(12),
                g.saturating_add(12),
                b.saturating_add(12),
                255,
            ];
            let dark = [
                r.saturating_sub(12),
                g.saturating_sub(12),
                b.saturating_sub(12),
                255,
            ];
            fill_checkerboard(rgba, width, height, light, dark);
        }
        PreviewBackdrop::Solid([red, green, blue]) => {
            rgba.as_chunks_mut::<4>().0.fill([red, green, blue, 255]);
        }
    }
}

fn hash_color(c: AssColor, h: &mut DefaultHasher) {
    c.r.hash(h);
    c.g.hash(h);
    c.b.hash(h);
    c.alpha.hash(h);
}

fn compute_preview_key(
    draft: &StyleDraft,
    backdrop: PreviewBackdrop,
    width: u32,
    height: u32,
    has_renderer: bool,
) -> u64 {
    let mut h = DefaultHasher::new();
    draft.name.hash(&mut h);
    draft.fontname.hash(&mut h);
    draft.fontsize.to_bits().hash(&mut h);
    hash_color(draft.primary_color, &mut h);
    hash_color(draft.secondary_color, &mut h);
    hash_color(draft.outline_color, &mut h);
    hash_color(draft.back_color, &mut h);
    draft.bold.hash(&mut h);
    draft.italic.hash(&mut h);
    draft.underline.hash(&mut h);
    draft.strike_out.hash(&mut h);
    draft.scale_x.to_bits().hash(&mut h);
    draft.scale_y.to_bits().hash(&mut h);
    draft.spacing.to_bits().hash(&mut h);
    draft.angle.to_bits().hash(&mut h);
    (draft.border_style as i32).hash(&mut h);
    draft.outline.to_bits().hash(&mut h);
    draft.shadow.to_bits().hash(&mut h);
    draft.alignment.hash(&mut h);
    draft.margin_l.hash(&mut h);
    draft.margin_r.hash(&mut h);
    draft.margin_v.hash(&mut h);
    draft.encoding.hash(&mut h);
    draft.preview_text.hash(&mut h);
    backdrop.hash(&mut h);
    width.hash(&mut h);
    height.hash(&mut h);
    has_renderer.hash(&mut h);
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_script_centers_with_zero_margins_and_tinted_checkerboard_alternates() {
        let style = AssStyle::default();
        let draft = StyleDraft::from_style(&style);
        let script = build_preview_script(&draft, 440, 104);
        let preview_style = script.styles().next().expect("preview style");
        assert_eq!(preview_style.alignment(), 5);
        assert_eq!(preview_style.margin_l(), 0);
        assert_eq!(preview_style.margin_r(), 0);
        assert_eq!(preview_style.margin_v(), 0);
        // Draft itself must NEVER be mutated!
        assert_eq!(draft.alignment, 2);
        assert_eq!(draft.margin_l, 96);
        assert_eq!(draft.margin_r, 96);
        assert_eq!(draft.margin_v, 55);

        let mut buf = vec![0u8; 16 * 16 * 4];
        fill_backdrop(
            &mut buf,
            16,
            16,
            PreviewBackdrop::TintedCheckerboard([110, 133, 156]),
        );
        // Tile (0,0) = light (+12); tile (8,0) = dark (-12).
        assert_eq!(&buf[0..4], &[122, 145, 168, 255]);
        let off_dark = 8 * 4;
        assert_eq!(&buf[off_dark..off_dark + 4], &[98, 121, 144, 255]);
    }
}
