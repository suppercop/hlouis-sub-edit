//! Bridge connecting `app-core`'s [`SubtitleRenderer`] and [`FontProvider`] traits to
//! `ui-style-manager` without circular dependencies.

use crate::media::SubtitleRenderer;
use ass_core::ScriptFile;
use ui_style_manager::StylePreviewTarget;

/// Adapter exposing any [`SubtitleRenderer`] as a [`StylePreviewTarget`] for the Style Editor.
pub struct SubtitleRendererPreview<'a>(pub &'a dyn SubtitleRenderer);

impl StylePreviewTarget for SubtitleRendererPreview<'_> {
    fn render_preview(
        &self,
        script: &ScriptFile,
        time_ms: i64,
        width: u32,
        height: u32,
        frame_rgba: &mut [u8],
    ) {
        let _ = self
            .0
            .render_over_frame(script, time_ms, width, height, frame_rgba);
    }
}
