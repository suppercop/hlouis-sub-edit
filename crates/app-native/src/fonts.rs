//! DirectWrite font availability and a synchronous libass [`SubtitleRenderer`].

use app_core::media::{FontProvider, SubtitleBBox, SubtitleRenderer};
use ass_core::{EventEntry, KeyValueEntry, ScriptFile, Section, StyleEntry, serialize_ass_into};
use fonts::FontSpec;
use fonts_dwrite::DWriteFontProvider;
use render::AssSubRenderer;
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::path::PathBuf;

/// [`FontProvider`] backed by the Windows DirectWrite system font collection (lazily initialized on
/// first query so application startup does not block enumerating every installed font).
pub struct NativeFontProvider {
    inner: RefCell<Option<DWriteFontProvider>>,
    init_warned: Cell<bool>,
}

impl NativeFontProvider {
    /// Creates a lazy font provider handle without enumerating system fonts up front.
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            inner: RefCell::new(None),
            init_warned: Cell::new(false),
        })
    }

    fn with_provider_using<E: std::fmt::Display, R>(
        &self,
        open: impl FnOnce() -> Result<DWriteFontProvider, E>,
        f: impl FnOnce(&DWriteFontProvider) -> R,
    ) -> Option<R> {
        let mut slot = self.inner.borrow_mut();
        if slot.is_none() {
            match open() {
                Ok(provider) => *slot = Some(provider),
                Err(err) => {
                    if !self.init_warned.replace(true) {
                        eprintln!("DirectWrite font provider unavailable: {err}");
                    }
                }
            }
        }
        slot.as_ref().map(f)
    }

    fn with_provider<R>(&self, f: impl FnOnce(&DWriteFontProvider) -> R) -> Option<R> {
        self.with_provider_using(DWriteFontProvider::new, f)
    }

    /// Queries font availability preserving exact `(family, weight, italic)` styling (`#152`).
    #[must_use]
    pub fn has_font_with_style(&self, family: &str, weight: u16, italic: bool) -> bool {
        self.with_provider(|p| {
            fonts::FontProvider::has_font(p, &FontSpec::new(family, weight, italic))
        })
        .unwrap_or(false)
    }
}

impl fonts::FontProvider for NativeFontProvider {
    fn has_font(&self, spec: &FontSpec) -> bool {
        self.has_font_with_style(&spec.family, spec.weight, spec.italic)
    }

    fn missing_glyphs(&self, spec: &FontSpec, glyphs: &BTreeSet<char>) -> Vec<char> {
        self.with_provider(|p| fonts::FontProvider::missing_glyphs(p, spec, glyphs))
            .unwrap_or_default()
    }
}

impl FontProvider for NativeFontProvider {
    fn has_font(&self, family: &str) -> bool {
        self.has_font_with_style(family, 400, false)
    }

    fn has_font_styled(&self, family: &str, weight: u16, italic: bool) -> bool {
        self.has_font_with_style(family, weight, italic)
    }

    fn worker_factory(&self) -> Option<Box<dyn FnOnce() -> Option<Box<dyn FontProvider>> + Send>> {
        Some(Box::new(|| {
            Self::new()
                .ok()
                .map(|p| Box::new(p) as Box<dyn FontProvider>)
        }))
    }

    fn available_fonts(&self) -> Vec<String> {
        self.with_provider(DWriteFontProvider::list_live_installed_families)
            .unwrap_or_default()
    }

    fn refresh_fonts(&self) {
        *self.inner.borrow_mut() = None;
        let _ = self.with_provider_using(DWriteFontProvider::new_fresh, |_| {});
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

struct DualFnv128 {
    h1: u64,
    h2: u64,
}

impl DualFnv128 {
    const fn new() -> Self {
        Self {
            h1: 0xcbf2_9ce4_8422_2325,
            h2: 0x1465_0fb0_739d_0383,
        }
    }

    #[inline]
    fn write_bytes(&mut self, bytes: &[u8]) {
        self.write_u64(bytes.len() as u64);
        for &b in bytes {
            self.h1 = (self.h1 ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
            self.h2 = (self.h2 ^ u64::from(b))
                .rotate_left(7)
                .wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
    }

    #[inline]
    fn write_u64(&mut self, v: u64) {
        self.h1 = (self.h1 ^ v).wrapping_mul(0x0100_0000_01b3);
        self.h2 = (self.h2 ^ v)
            .rotate_left(13)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }

    #[inline]
    fn write_str(&mut self, s: &str) {
        self.write_bytes(s.as_bytes());
    }

    #[inline]
    fn write_f64(&mut self, v: f64) {
        self.write_u64(v.to_bits());
    }

    #[inline]
    fn write_i32(&mut self, v: i32) {
        self.write_u64(u64::from(v.cast_unsigned()));
    }
}

fn digest_kv_entries(h: &mut DualFnv128, kv: &ass_core::KeyValueSection) {
    h.write_u64(2);
    h.write_str(&kv.header);
    h.write_u64(kv.entries.len() as u64);
    for e in &kv.entries {
        match e {
            KeyValueEntry::KeyValue {
                key,
                separator,
                value,
            } => {
                h.write_u64(10);
                h.write_str(key);
                h.write_str(separator);
                h.write_str(value);
            }
            KeyValueEntry::Comment(c) => {
                h.write_u64(11);
                h.write_str(c);
            }
            KeyValueEntry::Blank => h.write_u64(12),
            KeyValueEntry::Raw(r) => {
                h.write_u64(13);
                h.write_str(r);
            }
        }
    }
}

fn digest_styles(h: &mut DualFnv128, ss: &ass_core::StylesSection) {
    h.write_u64(3);
    h.write_str(&ss.header);
    h.write_u64(ss.format.len() as u64);
    for col in &ss.format {
        h.write_str(col);
    }
    if let Some(raw) = &ss.raw_format_line {
        h.write_str(raw);
    }
    for e in ss.pre_format_entries.iter().chain(ss.entries.iter()) {
        match e {
            StyleEntry::Style(st) => {
                h.write_u64(20);
                h.write_str(st.name());
                h.write_str(st.fontname());
                h.write_f64(st.fontsize());
                h.write_str(st.primary_colour());
                h.write_str(st.secondary_colour());
                h.write_str(st.outline_colour());
                h.write_str(st.back_colour());
                h.write_i32(st.bold());
                h.write_i32(st.italic());
                h.write_i32(st.underline());
                h.write_i32(st.strike_out());
                h.write_f64(st.scale_x());
                h.write_f64(st.scale_y());
                h.write_f64(st.spacing());
                h.write_f64(st.angle());
                h.write_i32(st.border_style());
                h.write_f64(st.outline());
                h.write_f64(st.shadow());
                h.write_i32(st.alignment());
                h.write_i32(st.margin_l());
                h.write_i32(st.margin_r());
                h.write_i32(st.margin_v());
                h.write_i32(st.encoding());
            }
            StyleEntry::Comment(c) => {
                h.write_u64(21);
                h.write_str(c);
            }
            StyleEntry::Blank => h.write_u64(22),
            StyleEntry::Raw(r) => {
                h.write_u64(23);
                h.write_str(r);
            }
        }
    }
}

fn digest_events(h: &mut DualFnv128, es: &ass_core::EventsSection) {
    h.write_u64(4);
    h.write_str(&es.header);
    h.write_u64(es.format.len() as u64);
    for col in &es.format {
        h.write_str(col);
    }
    if let Some(raw) = &es.raw_format_line {
        h.write_str(raw);
    }
    for e in es.pre_format_entries().iter().chain(es.entries().iter()) {
        match e {
            EventEntry::Event(ev) => {
                h.write_u64(30);
                h.write_u64(ev.kind() as u64);
                h.write_i32(ev.layer());
                h.write_u64(u64::from(ev.start().as_cs()));
                h.write_u64(u64::from(ev.end().as_cs()));
                h.write_str(ev.style());
                h.write_str(ev.name());
                h.write_i32(ev.margin_l());
                h.write_i32(ev.margin_r());
                h.write_i32(ev.margin_v());
                h.write_str(ev.effect());
                h.write_str(ev.text());
            }
            EventEntry::Comment(c) => {
                h.write_u64(31);
                h.write_str(c);
            }
            EventEntry::Blank => h.write_u64(32),
            EventEntry::Raw(r) => {
                h.write_u64(33);
                h.write_str(r);
            }
        }
    }
}

fn script_digest128(script: &ScriptFile) -> (u64, u64) {
    let mut h = DualFnv128::new();
    h.write_u64(u64::from(script.has_bom));
    h.write_u64(match script.line_ending {
        ass_core::LineEnding::CrLf => 1,
        ass_core::LineEnding::Lf => 2,
    });
    h.write_u64(u64::from(script.trailing_newline));
    if let Some(les) = &script.line_endings {
        h.write_u64(les.len() as u64);
        for le in les {
            h.write_u64(match le {
                ass_core::LineEnding::CrLf => 1,
                ass_core::LineEnding::Lf => 2,
            });
        }
    } else {
        h.write_u64(0);
    }
    h.write_u64(script.sections.len() as u64);
    for sec in &script.sections {
        match sec {
            Section::Preamble(lines) => {
                h.write_u64(1);
                h.write_u64(lines.len() as u64);
                for l in lines {
                    h.write_str(l);
                }
            }
            Section::ScriptInfo(kv) | Section::AegisubGarbage(kv) => digest_kv_entries(&mut h, kv),
            Section::Styles(ss) => digest_styles(&mut h, ss),
            Section::Events(es) => digest_events(&mut h, es),
            Section::Fonts(rs) | Section::Graphics(rs) | Section::Unknown(rs) => {
                h.write_u64(5);
                h.write_str(&rs.header);
                h.write_u64(rs.lines.len() as u64);
                for l in &rs.lines {
                    h.write_str(l);
                }
            }
        }
    }
    (h.h1, h.h2)
}

struct CachedRenderer {
    digest: (u64, u64),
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
        let digest = script_digest128(script);
        let mut slot = self.inner.borrow_mut();
        if let Some(cached) = slot.as_mut() {
            if cached.width != width || cached.height != height {
                cached.renderer.resize(width, height);
                cached.width = width;
                cached.height = height;
            }
            if cached.digest != digest {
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
                cached.digest = digest;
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
                digest,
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

    #[test]
    fn b15_script_digest_detects_style_and_info_mutations_without_clone() {
        let mut s = ScriptFile::new_default();
        let d0 = script_digest128(&s);
        s.ensure_script_info_mut().set("PlayResX", "1280");
        let d1 = script_digest128(&s);
        assert_ne!(d0, d1);
        s.ensure_styles_section_mut()
            .get_style_mut(0)
            .expect("default style")
            .set_fontname("Times New Roman");
        let d2 = script_digest128(&s);
        assert_ne!(d1, d2);
    }

    #[test]
    fn w14_p2_dwrite_provider_init_failure_warns_and_sets_init_warned() {
        let provider = NativeFontProvider::new().unwrap();
        assert!(!provider.init_warned.get());
        let res = provider
            .with_provider_using::<String, _>(|| Err("synthetic dwrite error".to_owned()), |_| 42);
        assert_eq!(res, None);
        assert!(provider.init_warned.get());
    }

    #[test]
    fn w14_p2_native_font_provider_preserves_weight_and_italic_in_has_font() {
        let provider = NativeFontProvider::new().unwrap();
        let regular_spec = FontSpec::new("Arial", 400, false);
        let bold_italic_spec = FontSpec::new("Arial", 700, true);
        let missing_spec = FontSpec::new("NonExistentW14FontFamilyXYZ", 900, true);
        assert!(!fonts::FontProvider::has_font(&provider, &missing_spec));
        assert_eq!(
            fonts::FontProvider::has_font(&provider, &regular_spec),
            provider.has_font_with_style("Arial", 400, false)
        );
        assert_eq!(
            fonts::FontProvider::has_font(&provider, &bold_italic_spec),
            provider.has_font_with_style("Arial", 700, true)
        );
    }
}
