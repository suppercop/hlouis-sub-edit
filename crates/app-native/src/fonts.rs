//! DirectWrite font availability and a synchronous libass [`SubtitleRenderer`].

use app_core::media::{FontProvider, SubtitleBBox, SubtitleRenderer};
use ass_core::{ScriptFile, serialize_ass};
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
    text: String,
    width: u32,
    height: u32,
    renderer: AssSubRenderer,
}

/// Synchronous libass compositor (same engine the video worker uses), caching the parsed track
/// until the script text or target frame dimensions change.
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
        let text = serialize_ass(script);
        let mut slot = self.inner.borrow_mut();
        if let Some(cached) = slot.as_mut() {
            if cached.width != width || cached.height != height {
                cached.renderer.resize(width, height);
                cached.width = width;
                cached.height = height;
            }
            if cached.text != text {
                if cached.renderer.load_ass_memory(&text).is_err() {
                    return Vec::new();
                }
                cached.text = text;
            }
        } else {
            let Ok(mut renderer) = AssSubRenderer::new(width, height) else {
                return Vec::new();
            };
            if renderer.load_ass_memory(&text).is_err() {
                return Vec::new();
            }
            *slot = Some(CachedRenderer {
                text,
                width,
                height,
                renderer,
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
}
