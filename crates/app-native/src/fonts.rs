//! DirectWrite font availability and a synchronous libass [`SubtitleRenderer`].

use app_core::media::{FontProvider, SubtitleBBox, SubtitleRenderer};
use ass_core::{ScriptFile, serialize_ass_into};
use fonts::FontSpec;
use fonts_dwrite::DWriteFontProvider;
use render::AssSubRenderer;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::PathBuf;

/// [`FontProvider`] backed by the Windows DirectWrite system font collection (lazily initialized on
/// first query so application startup does not block enumerating every installed font).
pub struct NativeFontProvider {
    inner: RefCell<Option<DWriteFontProvider>>,
}

impl NativeFontProvider {
    /// Creates a lazy font provider handle without enumerating system fonts up front.
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            inner: RefCell::new(None),
        })
    }

    fn with_provider<R>(&self, f: impl FnOnce(&DWriteFontProvider) -> R) -> Option<R> {
        let mut slot = self.inner.borrow_mut();
        if slot.is_none() {
            *slot = DWriteFontProvider::new().ok();
        }
        slot.as_ref().map(f)
    }
}

impl FontProvider for NativeFontProvider {
    fn has_font(&self, family: &str) -> bool {
        self.with_provider(|p| fonts::FontProvider::has_font(p, &FontSpec::new(family, 400, false)))
            .unwrap_or(false)
    }

    fn available_fonts(&self) -> Vec<String> {
        self.with_provider(DWriteFontProvider::family_names)
            .unwrap_or_default()
    }

    fn missing_glyphs(
        &self,
        family: &str,
        weight: u16,
        italic: bool,
        glyphs: &BTreeSet<char>,
    ) -> Vec<char> {
        self.with_provider(|p| {
            fonts::FontProvider::missing_glyphs(p, &FontSpec::new(family, weight, italic), glyphs)
        })
        .unwrap_or_default()
    }

    fn font_file(&self, family: &str, weight: u16, italic: bool) -> Option<PathBuf> {
        self.with_provider(|p| {
            p.matched_face(&FontSpec::new(family, weight, italic))
                .and_then(|matched| matched.file.map(|(path, _)| path))
        })
        .flatten()
    }
}

struct CachedRenderer {
    script: ScriptFile,
    text: String,
    scratch: String,
    width: u32,
    height: u32,
    renderer: AssSubRenderer,
    #[cfg(test)]
    serialize_count: usize,
}

/// Synchronous libass compositor (same engine the video worker uses), caching the parsed track
/// until the script model or target frame dimensions change (zero serialization/allocations on steady frames).
#[derive(Default)]
pub struct LibassRenderer {
    inner: RefCell<Option<CachedRenderer>>,
}

impl SubtitleRenderer for LibassRenderer {
    fn render_over_frame(
        &self,
        script: &ScriptFile,
        time_ms: i64,
        width: u32,
        height: u32,
        frame_rgba: &mut [u8],
    ) -> Vec<SubtitleBBox> {
        let mut slot = self.inner.borrow_mut();
        if let Some(cached) = slot.as_mut() {
            if cached.width != width || cached.height != height {
                cached.renderer.resize(width, height);
                cached.width = width;
                cached.height = height;
            }
            if cached.script != *script {
                serialize_ass_into(script, &mut cached.scratch);
                #[cfg(test)]
                {
                    cached.serialize_count += 1;
                }
                if cached.text != cached.scratch {
                    if cached.renderer.load_ass_memory(&cached.scratch).is_err() {
                        return Vec::new();
                    }
                    std::mem::swap(&mut cached.text, &mut cached.scratch);
                }
                cached.script.clone_from(script);
            }
        } else {
            let Ok(mut renderer) = AssSubRenderer::new(width, height) else {
                return Vec::new();
            };
            let mut text = String::new();
            serialize_ass_into(script, &mut text);
            if renderer.load_ass_memory(&text).is_err() {
                return Vec::new();
            }
            *slot = Some(CachedRenderer {
                script: script.clone(),
                text,
                scratch: String::new(),
                width,
                height,
                renderer,
                #[cfg(test)]
                serialize_count: 1,
            });
        }
        if let Some(cached) = slot.as_mut() {
            let _ = cached
                .renderer
                .render_and_blend_rgba(time_ms, frame_rgba, width, height);
        }
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_font_provider_initializes_lazily_on_first_query() {
        let provider = NativeFontProvider::new().expect("lazy construction must succeed");
        assert!(
            provider.inner.borrow().is_none(),
            "startup must not eagerly enumerate DirectWrite fonts"
        );
        let _ = provider.available_fonts();
        #[cfg(windows)]
        assert!(
            provider.inner.borrow().is_some(),
            "first query must initialize DirectWrite provider on Windows"
        );
    }

    #[test]
    fn libass_renderer_skips_reserializing_unchanged_scripts() {
        let mut script = ScriptFile::new_default();
        script
            .events_section_mut()
            .expect("default script has Events section")
            .push_event(ass_core::AssEvent::dialogue(
                ass_core::AssTime::ZERO,
                ass_core::AssTime::from_cs(500),
                "Steady line",
            ));
        let renderer = LibassRenderer::default();
        let mut frame = vec![0u8; 64 * 64 * 4];
        let _ = renderer.render_over_frame(&script, 100, 64, 64, &mut frame);
        let _ = renderer.render_over_frame(&script, 200, 64, 64, &mut frame);
        let _ = renderer.render_over_frame(&script, 300, 64, 64, &mut frame);
        let count_after_steady = renderer
            .inner
            .borrow()
            .as_ref()
            .map_or(0, |c| c.serialize_count);
        assert_eq!(
            count_after_steady, 1,
            "unchanged script frames must not re-run serialize_ass"
        );

        script
            .events_section_mut()
            .expect("default script has Events section")
            .push_event(ass_core::AssEvent::dialogue(
                ass_core::AssTime::from_cs(600),
                ass_core::AssTime::from_cs(900),
                "Edited line",
            ));
        let _ = renderer.render_over_frame(&script, 700, 64, 64, &mut frame);
        let count_after_edit = renderer
            .inner
            .borrow()
            .as_ref()
            .map_or(0, |c| c.serialize_count);
        assert_eq!(count_after_edit, 2, "edited script must reserialize once");
    }
}
