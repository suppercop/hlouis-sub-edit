//! Live RGBA preview rendering for the Style Editor through [`StylePreviewTarget`]
//! (implemented in `app-core` on top of `SubtitleRenderer`).

use ass_core::{AssEvent, AssStyle, AssTime, ScriptFile, Section};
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

    /// Ensures the preview texture is up-to-date for `(draft, backdrop, width, height)` using
    /// `1080` as the fallback script `PlayResY`, returning its [`egui::TextureId`].
    pub fn ensure_texture(
        &mut self,
        ctx: &egui::Context,
        draft: &StyleDraft,
        backdrop: PreviewBackdrop,
        width: u32,
        height: u32,
        target: Option<&dyn StylePreviewTarget>,
    ) -> egui::TextureId {
        self.ensure_texture_for_res(ctx, draft, backdrop, width, height, 1080, target)
    }

    /// Ensures the preview texture is up-to-date for `(draft, backdrop, width, height, script_play_res_y)`
    /// and returns its [`egui::TextureId`].
    #[allow(clippy::too_many_arguments)]
    pub fn ensure_texture_for_res(
        &mut self,
        ctx: &egui::Context,
        draft: &StyleDraft,
        backdrop: PreviewBackdrop,
        width: u32,
        height: u32,
        script_play_res_y: u32,
        target: Option<&dyn StylePreviewTarget>,
    ) -> egui::TextureId {
        self.ensure_texture_with_script(
            ctx,
            draft,
            backdrop,
            width,
            height,
            script_play_res_y,
            None,
            target,
        )
    }

    /// Ensures the preview texture is up-to-date using embedded `[Fonts]` sections from
    /// `source_script` when provided (`H10B-01`), returning its [`egui::TextureId`].
    #[allow(clippy::too_many_arguments)]
    pub fn ensure_texture_with_script(
        &mut self,
        ctx: &egui::Context,
        draft: &StyleDraft,
        backdrop: PreviewBackdrop,
        width: u32,
        height: u32,
        script_play_res_y: u32,
        source_script: Option<&ScriptFile>,
        target: Option<&dyn StylePreviewTarget>,
    ) -> egui::TextureId {
        let w = width.clamp(64, 1536);
        let h = height.clamp(32, 512);
        let key = compute_preview_key(
            draft,
            backdrop,
            w,
            h,
            script_play_res_y,
            source_script,
            target.is_some(),
        );
        if self.last_key == Some(key)
            && let Some(ref tex) = self.texture
        {
            return tex.id();
        }

        let buf_len = (w as usize).saturating_mul(h as usize).saturating_mul(4);
        self.last_rgba.resize(buf_len, 0);
        fill_backdrop(&mut self.last_rgba, w, h, backdrop);

        if let Some(renderer) = target {
            let script =
                build_preview_script_with_fonts(draft, w, h, script_play_res_y, source_script);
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

/// Builds a self-contained single-line ASS script using `draft` and fallback `PlayResY = 1080`
/// for live preview rendering.
#[must_use]
pub fn build_preview_script(draft: &StyleDraft, width: u32, height: u32) -> ScriptFile {
    build_preview_script_for_res(draft, width, height, 1080)
}

/// Builds a self-contained single-line ASS script using `draft` scaled to `script_play_res_y`
/// with a square `1:1` aspect matching `width : height` so the preview never clips or stretches.
#[must_use]
pub fn build_preview_script_for_res(
    draft: &StyleDraft,
    width: u32,
    height: u32,
    script_play_res_y: u32,
) -> ScriptFile {
    build_preview_script_with_fonts(draft, width, height, script_play_res_y, None)
}

/// Variant of [`build_preview_script_for_res`] that copies any `[Fonts]` embedded font sections
/// from `source_script` into the generated preview script (`H10B-01`).
#[must_use]
pub fn build_preview_script_with_fonts(
    draft: &StyleDraft,
    width: u32,
    height: u32,
    script_play_res_y: u32,
    source_script: Option<&ScriptFile>,
) -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let info = script.ensure_script_info_mut();

    let base_res_y = f64::from(script_play_res_y.max(200)) * 0.32;
    let lines = (1
        + draft.preview_text.matches("\\N").count()
        + draft.preview_text.matches("\\n").count()
        + draft.preview_text.matches('\n').count())
    .clamp(1, 6);
    let needed_res_y = (lines as f64
        * draft.fontsize.abs().max(1.0)
        * (draft.scale_y.abs().max(10.0) / 100.0)
        * 1.42)
        + 2.0 * (draft.outline.max(0.0) + draft.shadow.max(0.0))
        + 20.0;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let play_res_y = base_res_y.max(needed_res_y).round().clamp(64.0, 4320.0) as u32;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let play_res_x = ((f64::from(play_res_y) * f64::from(width.max(1))) / f64::from(height.max(1)))
        .round()
        .clamp(64.0, 7680.0) as u32;

    info.set("PlayResX", play_res_x.to_string());
    info.set("PlayResY", play_res_y.to_string());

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

    if let Some(src) = source_script {
        for sec in &src.sections {
            if matches!(sec, Section::Fonts(_)) {
                script.sections.push(sec.clone());
            }
        }
    }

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
    script_play_res_y: u32,
    source_script: Option<&ScriptFile>,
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
    script_play_res_y.hash(&mut h);
    if let Some(src) = source_script {
        for sec in &src.sections {
            if let Section::Fonts(raw) = sec {
                raw.lines.len().hash(&mut h);
                for line in &raw.lines {
                    if line.trim_start().starts_with("fontname:") {
                        line.hash(&mut h);
                    }
                }
            }
        }
    }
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

    #[test]
    fn w16b_preview_script_scales_res_without_vertical_clip_or_stretch_and_caches_idle() {
        struct DummyTarget;
        impl StylePreviewTarget for DummyTarget {
            fn render_preview(
                &self,
                _script: &ScriptFile,
                _time_ms: i64,
                _width: u32,
                _height: u32,
                _frame_rgba: &mut [u8],
            ) {
            }
        }

        let style = AssStyle::default();
        let mut draft = StyleDraft::from_style(&style);
        draft.fontsize = 70.0;
        draft.preview_text = "HLouisSub\\N0123 日本語".to_owned();

        let script = build_preview_script_for_res(&draft, 1040, 192, 1080);
        let info = script.script_info().expect("Script Info");
        let res_x: u32 = info
            .get("PlayResX")
            .and_then(|v| v.parse().ok())
            .expect("PlayResX");
        let res_y: u32 = info
            .get("PlayResY")
            .and_then(|v| v.parse().ok())
            .expect("PlayResY");
        assert!(
            res_y >= 320,
            "PlayResY must be >= 320 for 70pt 2-line preview, got {res_y}"
        );
        let aspect_diff = (f64::from(res_x) / f64::from(res_y)) - (1040.0 / 192.0);
        assert!(
            aspect_diff.abs() < 0.05,
            "PlayRes aspect must match preview pixel aspect: {res_x}x{res_y} vs 1040x192 (diff={aspect_diff})"
        );

        let ctx = egui::Context::default();
        let mut cache = StylePreviewCache::default();
        let target = DummyTarget;
        let _ = cache.ensure_texture_for_res(
            &ctx,
            &draft,
            PreviewBackdrop::Checkerboard,
            1040,
            192,
            1080,
            Some(&target),
        );
        let _ = cache.ensure_texture_for_res(
            &ctx,
            &draft,
            PreviewBackdrop::Checkerboard,
            1040,
            192,
            1080,
            Some(&target),
        );
        assert_eq!(
            cache.render_count(),
            1,
            "idle 2nd frame must reuse cached preview"
        );
    }

    #[test]
    fn preview_script_with_fonts_retains_embedded_fonts_section() {
        let src = ass_core::parse_ass(
            "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Default,MyAttachedFont,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
             [Fonts]\nfontname: MyAttachedFont.ttf\n!!##\n",
        )
        .value;
        let draft = StyleDraft::from_style(src.styles().next().expect("style"));
        let preview = build_preview_script_with_fonts(&draft, 440, 104, 1080, Some(&src));
        assert!(
            preview
                .sections
                .iter()
                .any(|s| matches!(s, Section::Fonts(r) if r.lines.iter().any(|l| l.contains("MyAttachedFont.ttf")))),
            "preview script must retain [Fonts] attachments from source script"
        );
    }
}
