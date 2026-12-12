//! Bundled dual-weight `HLouis Sans` (`Light` for Light/Aqua themes, `Regular` for Dark themes),
//! `HLouis Mono`, background CJK/system fallback loading, pure-Rust system font discovery, and
//! per-widget (`hlouis_grid` / `hlouis_editbox`) custom font family registration.

use egui::{FontData, FontDefinitions, FontFamily};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};

/// Display name for the bundled `HLouis Sans` font family (option 0 in font pickers).
pub const DEFAULT_UI_FONT_NAME: &str = "HLouis Sans";

/// Font key for the bundled `HLouis Sans` Light weight (`opsz=14, wght=390`), used on Light &
/// Aqua Splash themes to avoid optical over-bolding on bright backgrounds.
pub const BUNDLED_UI_LIGHT_FONT_NAME: &str = "hlouis_sans_light";

/// Font key for the bundled `HLouis Sans` Regular weight (`opsz=14, wght=430`), used on Dark
/// themes for crisp legibility on dark surfaces.
pub const BUNDLED_UI_DARK_FONT_NAME: &str = "hlouis_sans_dark";

/// Primary bundled `HLouis Sans` font key alias (retained for compatibility with existing callers;
/// both [`BUNDLED_UI_LIGHT_FONT_NAME`] and [`BUNDLED_UI_DARK_FONT_NAME`] are always embedded).
pub const BUNDLED_UI_FONT_NAME: &str = BUNDLED_UI_DARK_FONT_NAME;

/// Bundled `HLouis Sans` Light (`SIL OFL 1.1`, `opsz=14, wght=390`, `1.210em` vertical metrics).
pub const BUNDLED_UI_LIGHT_FONT_BYTES: &[u8] =
    include_bytes!("../../../assets/fonts/HLouisSans-Light.ttf");

/// Bundled `HLouis Sans` Regular (`SIL OFL 1.1`, `opsz=14, wght=430`, `1.210em` vertical metrics).
pub const BUNDLED_UI_DARK_FONT_BYTES: &[u8] =
    include_bytes!("../../../assets/fonts/HLouisSans-Regular.ttf");

/// Bundled `HLouis Sans` Regular bytes alias (retained for compatibility with existing callers).
pub const BUNDLED_UI_FONT_BYTES: &[u8] = BUNDLED_UI_DARK_FONT_BYTES;

/// Font family entry name for the bundled `HLouis Mono` edit-box/syntax font.
pub const BUNDLED_MONO_FONT_NAME: &str = "hlouis_mono";

/// Bundled `HLouis Mono` Regular (`SIL OFL 1.1`, recorded in `licenses/OFL-1.1-HLouisFonts.txt`).
pub const BUNDLED_MONO_FONT_BYTES: &[u8] =
    include_bytes!("../../../assets/fonts/HLouisMono-Regular.ttf");

/// Named [`FontFamily`] registered for the subtitle grid (`FontFamily::Name("hlouis_grid".into())`).
pub const GRID_FONT_FAMILY_NAME: &str = "hlouis_grid";

/// Named [`FontFamily`] registered for the subtitle edit box (`FontFamily::Name("hlouis_editbox".into())`).
pub const EDIT_BOX_FONT_FAMILY_NAME: &str = "hlouis_editbox";

/// Returns the bundled `HLouis Sans` font data key for the requested theme polarity.
#[inline]
#[must_use]
pub const fn bundled_ui_font_key(dark_mode: bool) -> &'static str {
    if dark_mode {
        BUNDLED_UI_DARK_FONT_NAME
    } else {
        BUNDLED_UI_LIGHT_FONT_NAME
    }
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

fn grid_font_family() -> FontFamily {
    FontFamily::Name(Arc::from(GRID_FONT_FAMILY_NAME))
}

fn edit_box_font_family() -> FontFamily {
    FontFamily::Name(Arc::from(EDIT_BOX_FONT_FAMILY_NAME))
}

fn ensure_bundled_font_data(defs: &mut FontDefinitions) {
    defs.font_data
        .entry(BUNDLED_UI_LIGHT_FONT_NAME.to_owned())
        .or_insert_with(|| Arc::new(FontData::from_static(BUNDLED_UI_LIGHT_FONT_BYTES)));
    defs.font_data
        .entry(BUNDLED_UI_DARK_FONT_NAME.to_owned())
        .or_insert_with(|| Arc::new(FontData::from_static(BUNDLED_UI_DARK_FONT_BYTES)));
    defs.font_data
        .entry(BUNDLED_MONO_FONT_NAME.to_owned())
        .or_insert_with(|| Arc::new(FontData::from_static(BUNDLED_MONO_FONT_BYTES)));
}

/// Builds startup-only [`FontDefinitions`] using exclusively the statically bundled dual-weight
/// `HLouis Sans` (`Light` + `Regular`) and `HLouis Mono` fonts (zero disk I/O), binding
/// `FontFamily::Proportional[0]` to [`BUNDLED_UI_LIGHT_FONT_NAME`] (`!dark_mode`) or
/// [`BUNDLED_UI_DARK_FONT_NAME`] (`dark_mode`).
#[must_use]
pub fn build_fast_font_definitions_for_polarity(dark_mode: bool) -> FontDefinitions {
    let mut defs = FontDefinitions::default();
    let ui_key = bundled_ui_font_key(dark_mode);

    ensure_bundled_font_data(&mut defs);

    if let Some(list) = defs.families.get_mut(&FontFamily::Proportional) {
        list.insert(0, ui_key.to_owned());
    }
    if let Some(list) = defs.families.get_mut(&FontFamily::Monospace) {
        list.insert(0, BUNDLED_MONO_FONT_NAME.to_owned());
        let fallback_idx = list.len().min(1);
        list.insert(fallback_idx, ui_key.to_owned());
    }
    let prop_chain = defs
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_else(|| vec![ui_key.to_owned()]);
    defs.families.insert(grid_font_family(), prop_chain.clone());
    defs.families.insert(edit_box_font_family(), prop_chain);
    defs
}

/// Builds startup-only [`FontDefinitions`] defaulting to Light polarity (`"hlouis_sans_light"`).
#[must_use]
pub fn build_fast_font_definitions() -> FontDefinitions {
    build_fast_font_definitions_for_polarity(false)
}

/// Spawns a low-overhead background thread to read optional system/CJK fallback fonts into
/// [`FontDefinitions`] without stalling Frame-1 startup, binding the requested theme polarity.
#[must_use]
pub fn spawn_background_font_loader_for_polarity(
    cfg: FontConfig,
    dark_mode: bool,
) -> std::sync::mpsc::Receiver<FontDefinitions> {
    let (tx, rx) = std::sync::mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("hlouis-fonts".to_owned())
        .spawn(move || {
            let defs = build_font_definitions_for_polarity(&cfg, dark_mode);
            let _ = tx.send(defs);
        });
    rx
}

/// Spawns a background font loader defaulting to Light polarity (`"hlouis_sans_light"`).
#[must_use]
pub fn spawn_background_font_loader(cfg: FontConfig) -> std::sync::mpsc::Receiver<FontDefinitions> {
    spawn_background_font_loader_for_polarity(cfg, false)
}

/// Builds [`FontDefinitions`] with bundled dual-weight `HLouis Sans` (`Proportional` #1 matching
/// `dark_mode`) and `HLouis Mono` (`Monospace` #1), optional proportional/monospace system
/// fallback fonts, and a shared CJK fallback chain.
#[must_use]
pub fn build_font_definitions_for_polarity(cfg: &FontConfig, dark_mode: bool) -> FontDefinitions {
    let mut defs = build_fast_font_definitions_for_polarity(dark_mode);
    let grid_fam = grid_font_family();
    let edit_fam = edit_box_font_family();

    insert_first_available_font(
        &mut defs,
        "hlouis_ui_fallback",
        &cfg.proportional_paths,
        &[FontFamily::Proportional, grid_fam.clone(), edit_fam.clone()],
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
        &[
            FontFamily::Proportional,
            FontFamily::Monospace,
            grid_fam,
            edit_fam,
        ],
        false,
    );
    defs
}

/// Builds [`FontDefinitions`] defaulting to Light polarity (`"hlouis_sans_light"`).
#[must_use]
pub fn build_font_definitions(cfg: &FontConfig) -> FontDefinitions {
    build_font_definitions_for_polarity(cfg, false)
}

/// Switches bundled `HLouis Sans` font weight inside `defs` to match `dark_mode` with zero disk
/// I/O. Returns `true` if any family list changed.
pub fn apply_polarity_to_font_definitions(defs: &mut FontDefinitions, dark_mode: bool) -> bool {
    let target = bundled_ui_font_key(dark_mode);
    let other = bundled_ui_font_key(!dark_mode);
    if !defs.font_data.contains_key(target) {
        return false;
    }

    let mut changed = false;
    for family in [
        FontFamily::Proportional,
        FontFamily::Monospace,
        grid_font_family(),
        edit_box_font_family(),
    ] {
        if let Some(list) = defs.families.get_mut(&family) {
            for entry in list.iter_mut() {
                if entry == other {
                    target.clone_into(entry);
                    changed = true;
                }
            }
        }
    }
    changed
}

const CTX_FONT_DEFS_ID: &str = "hlouis_ui_theme_font_defs";
const CTX_CUSTOM_FACES_ID: &str = "hlouis_ui_theme_custom_faces";
const CTX_PREVIEW_FONT_STATE_ID: &str = "hlouis_ui_theme_preview_font_state";

/// Maximum number of custom preview font families retained simultaneously by
/// [`PreviewFontState`] and the in-memory font byte cache (`Opus #23`).
pub const MAX_PREVIEW_FONT_FAMILIES: usize = 24;

/// Per-`egui::Context` bounded LRU tracker for custom font-dialog preview families (`Opus #23`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreviewFontState {
    /// Least-recently-used key at the front, most-recently-used key at the back.
    lru: VecDeque<String>,
}

impl PreviewFontState {
    /// Number of tracked custom preview font families (`<= MAX_PREVIEW_FONT_FAMILIES`).
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.lru.len()
    }

    /// Returns `true` if no custom preview font families are currently tracked.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lru.is_empty()
    }

    /// Returns `true` if `key` is currently retained in the preview LRU cache.
    #[inline]
    #[must_use]
    pub fn contains(&self, key: &str) -> bool {
        self.lru.iter().any(|k| k == key)
    }

    /// Promotes `key` to most-recently-used if already tracked. Returns `true` if order changed.
    pub fn touch(&mut self, key: &str) -> bool {
        if self.lru.back().is_some_and(|back| back == key) {
            return false;
        }
        if let Some(pos) = self.lru.iter().position(|k| k == key)
            && let Some(item) = self.lru.remove(pos)
        {
            self.lru.push_back(item);
            return true;
        }
        false
    }

    /// Records `key` as most-recently-used and evicts any least-recently-used keys past `cap`.
    pub fn record_access_and_evict(&mut self, key: String, cap: usize) -> Vec<String> {
        let limit = cap.max(1);
        if !self.touch(&key) {
            self.lru.push_back(key);
        }
        let mut evicted = Vec::new();
        while self.lru.len() > limit {
            if let Some(old) = self.lru.pop_front() {
                evicted.push(old);
            }
        }
        evicted
    }
}

fn ctx_fonts_active(ctx: &egui::Context) -> bool {
    ctx.cumulative_pass_nr() > 0
        || ctx.memory(|m| m.areas().is_visible(&egui::LayerId::background()))
}

fn read_ctx_font_defs_arc(ctx: &egui::Context) -> Option<Arc<FontDefinitions>> {
    let key = egui::Id::unique(CTX_FONT_DEFS_ID);
    ctx.data(|d| d.get_temp::<Arc<FontDefinitions>>(key))
}

fn read_ctx_font_defs(ctx: &egui::Context) -> Option<FontDefinitions> {
    if let Some(cached) = read_ctx_font_defs_arc(ctx) {
        return Some((*cached).clone());
    }
    // `ctx.fonts(...)` panics in egui 0.37 before the first `Context::run()` pass.
    if ctx_fonts_active(ctx) {
        return Some(ctx.fonts(|f| f.definitions().clone()));
    }
    None
}

/// Installs `defs` into `ctx` and caches the pending [`FontDefinitions`] in `ctx` temp data so
/// same-frame or pre-first-pass font polarity / custom family updates never see stale definitions
/// or panic before `Context::run()`.
pub fn install_font_definitions(ctx: &egui::Context, defs: FontDefinitions) {
    let key = egui::Id::unique(CTX_FONT_DEFS_ID);
    ctx.data_mut(|d| d.insert_temp(key, Arc::new(defs.clone())));
    ctx.set_fonts(defs);
}

/// Returns the most recently installed [`FontDefinitions`] on `ctx` (including pending updates
/// queued before the next `Context::run()` pass).
#[must_use]
pub fn active_font_definitions(ctx: &egui::Context) -> Option<FontDefinitions> {
    read_ctx_font_defs(ctx)
}

/// Ensures `ctx`'s active `FontDefinitions` bind `FontFamily::Proportional[0]` (and bundled
/// fallbacks) to the weight matching `dark_mode`, with zero disk I/O and zero clones when already
/// aligned. Returns `true` if `ctx.set_fonts` was invoked.
#[must_use]
pub fn sync_ctx_font_polarity(ctx: &egui::Context, dark_mode: bool) -> bool {
    let target = bundled_ui_font_key(dark_mode);
    let other = bundled_ui_font_key(!dark_mode);
    let grid_fam = grid_font_family();
    let edit_fam = edit_box_font_family();

    let key = egui::Id::unique(CTX_FONT_DEFS_ID);
    let cached_needs = ctx.data(|d| {
        d.get_temp::<Arc<FontDefinitions>>(key).map(|defs| {
            defs.font_data.contains_key(target)
                && [
                    &FontFamily::Proportional,
                    &FontFamily::Monospace,
                    &grid_fam,
                    &edit_fam,
                ]
                .into_iter()
                .any(|fam| {
                    defs.families
                        .get(fam)
                        .is_some_and(|list| list.iter().any(|name| name == other))
                })
        })
    });

    let needs_update = match cached_needs {
        Some(v) => v,
        None if ctx_fonts_active(ctx) => ctx.fonts(|f| {
            let defs = f.definitions();
            defs.font_data.contains_key(target)
                && [
                    &FontFamily::Proportional,
                    &FontFamily::Monospace,
                    &grid_fam,
                    &edit_fam,
                ]
                .into_iter()
                .any(|fam| {
                    defs.families
                        .get(fam)
                        .is_some_and(|list| list.iter().any(|name| name == other))
                })
        }),
        None => false,
    };
    if !needs_update {
        return false;
    }

    let Some(mut defs) = read_ctx_font_defs(ctx) else {
        return false;
    };
    if apply_polarity_to_font_definitions(&mut defs, dark_mode) {
        install_font_definitions(ctx, defs);
        true
    } else {
        false
    }
}

/// Applies background-loaded [`FontDefinitions`] to `ctx`, aligning bundled `HLouis Sans` weight
/// to `dark_mode` and preserving any previously registered custom Grid / `EditBox` font faces.
pub fn apply_background_font_definitions(
    ctx: &egui::Context,
    mut defs: FontDefinitions,
    dark_mode: bool,
) {
    let _ = apply_polarity_to_font_definitions(&mut defs, dark_mode);
    install_font_definitions(ctx, defs);
    let faces_key = egui::Id::unique(CTX_CUSTOM_FACES_ID);
    if let Some((grid_face, edit_face)) = ctx.data(|d| d.get_temp::<(String, String)>(faces_key)) {
        register_custom_font_families(ctx, &grid_face, &edit_face, dark_mode);
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust System Font Scanner & Custom Grid / EditBox Family Registration
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct SystemFontEntry {
    family: String,
    path: PathBuf,
    ttc_index: u32,
    score: u8,
}

#[derive(Debug)]
struct SystemFontCatalog {
    /// Sorted unique display names starting with [`DEFAULT_UI_FONT_NAME`].
    families: Vec<String>,
    /// Case-insensitive lookup (`lowercase family -> best Regular font file`).
    by_lower: HashMap<String, SystemFontEntry>,
}

#[derive(Debug, Default)]
struct CustomFontByteLru {
    entries: HashMap<String, (String, Arc<FontData>)>,
    lru: VecDeque<String>,
}

impl CustomFontByteLru {
    fn get_and_touch(&mut self, lower_face: &str) -> Option<(String, Arc<FontData>)> {
        let hit = self.entries.get(lower_face)?.clone();
        if self.lru.back().is_some_and(|k| k == lower_face) {
            return Some(hit);
        }
        if let Some(pos) = self.lru.iter().position(|k| k == lower_face)
            && let Some(k) = self.lru.remove(pos)
        {
            self.lru.push_back(k);
        }
        Some(hit)
    }

    fn insert_bounded(&mut self, lower_face: String, val: (String, Arc<FontData>), cap: usize) {
        let limit = cap.max(1);
        if self.entries.contains_key(&lower_face) {
            self.entries.insert(lower_face.clone(), val);
            let _ = self.get_and_touch(&lower_face);
            return;
        }
        self.entries.insert(lower_face.clone(), val);
        self.lru.push_back(lower_face);
        while self.lru.len() > limit {
            if let Some(evicted) = self.lru.pop_front() {
                self.entries.remove(&evicted);
            }
        }
    }

    fn remove(&mut self, lower_face: &str) {
        if self.entries.remove(lower_face).is_some() {
            self.lru.retain(|k| k != lower_face);
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.lru.clear();
    }
}

const MAX_PREVIEW_MISSING_CACHE: usize = 64;

#[derive(Debug, Clone)]
struct ResolvedPreviewFont {
    key: Arc<str>,
    family: FontFamily,
    data: Arc<FontData>,
}

enum PreviewLookup {
    Found(ResolvedPreviewFont),
    Missing,
    Uncached,
}

#[derive(Debug, Default)]
struct PreviewResolutionCache {
    found: HashMap<String, ResolvedPreviewFont>,
    found_lru: VecDeque<String>,
    missing: VecDeque<String>,
}

impl PreviewResolutionCache {
    fn lookup(&mut self, trimmed_face: &str) -> PreviewLookup {
        if let Some(hit) = self.found.get(trimmed_face).cloned() {
            if self.found_lru.back().map(String::as_str) != Some(trimmed_face)
                && let Some(pos) = self.found_lru.iter().position(|k| k == trimmed_face)
                && let Some(k) = self.found_lru.remove(pos)
            {
                self.found_lru.push_back(k);
            }
            return PreviewLookup::Found(hit);
        }
        if self.missing.iter().any(|k| k == trimmed_face) {
            return PreviewLookup::Missing;
        }
        PreviewLookup::Uncached
    }

    fn insert_found(&mut self, trimmed_face: String, val: ResolvedPreviewFont, cap: usize) {
        let limit = cap.max(1);
        self.missing.retain(|k| k != &trimmed_face);
        if self.found.contains_key(&trimmed_face) {
            self.found.insert(trimmed_face.clone(), val);
            let _ = self.lookup(&trimmed_face);
            return;
        }
        self.found.insert(trimmed_face.clone(), val);
        self.found_lru.push_back(trimmed_face);
        while self.found_lru.len() > limit {
            if let Some(evicted) = self.found_lru.pop_front() {
                self.found.remove(&evicted);
            }
        }
    }

    fn insert_missing(&mut self, trimmed_face: String) {
        if self.missing.iter().any(|k| k == &trimmed_face) {
            return;
        }
        self.missing.push_back(trimmed_face);
        while self.missing.len() > MAX_PREVIEW_MISSING_CACHE {
            let _ = self.missing.pop_front();
        }
    }

    fn clear(&mut self) {
        self.found.clear();
        self.found_lru.clear();
        self.missing.clear();
    }
}

static SYSTEM_FONT_CATALOG: RwLock<Option<Arc<SystemFontCatalog>>> = RwLock::new(None);
static CUSTOM_FONT_CACHE: OnceLock<Mutex<CustomFontByteLru>> = OnceLock::new();
static PREVIEW_RESOLUTION_CACHE: OnceLock<Mutex<PreviewResolutionCache>> = OnceLock::new();

#[inline]
fn read_be_u16(buf: &[u8], off: usize) -> Option<u16> {
    let bytes: [u8; 2] = buf.get(off..off + 2)?.try_into().ok()?;
    Some(u16::from_be_bytes(bytes))
}

#[inline]
fn read_be_u32(buf: &[u8], off: usize) -> Option<u32> {
    let bytes: [u8; 4] = buf.get(off..off + 4)?.try_into().ok()?;
    Some(u32::from_be_bytes(bytes))
}

fn decode_sfnt_name_string(raw: &[u8], platform_id: u16, encoding_id: u16) -> Option<String> {
    if platform_id == 3 && matches!(encoding_id, 1 | 10) || platform_id == 0 {
        if raw.len() < 2 || !raw.len().is_multiple_of(2) {
            return None;
        }
        let mut units = Vec::with_capacity(raw.len() / 2);
        for &chunk in raw.as_chunks::<2>().0 {
            units.push(u16::from_be_bytes(chunk));
        }
        let s = String::from_utf16(&units).ok()?;
        let trimmed = s.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    if platform_id == 1 && encoding_id == 0 {
        if raw.is_empty() || !raw.iter().all(|&b| (0x20..0x7F).contains(&b)) {
            return None;
        }
        let s = std::str::from_utf8(raw).ok()?.trim();
        return (!s.is_empty()).then(|| s.to_owned());
    }
    None
}

fn score_font_style(subfamily: &str, weight_class: Option<u16>, is_italic: bool) -> u8 {
    let lower = subfamily.to_ascii_lowercase();
    let looks_italic = is_italic || lower.contains("italic") || lower.contains("oblique");
    let looks_bold = lower.contains("bold")
        || lower.contains("black")
        || lower.contains("heavy")
        || lower.contains("semibold")
        || lower.contains("demi")
        || lower.contains("extrabold")
        || lower.contains("medium");
    let looks_light = lower.contains("light") || lower.contains("thin") || lower.contains("hair");
    let looks_condensed =
        lower.contains("condensed") || lower.contains("narrow") || lower.contains("compressed");
    let is_regular_name = lower.is_empty()
        || matches!(
            lower.as_str(),
            "regular" | "normal" | "book" | "roman" | "plain"
        );

    if is_regular_name && !looks_italic && weight_class.is_none_or(|w| (380..=420).contains(&w)) {
        return 100;
    }
    if is_regular_name && !looks_italic {
        return 90;
    }
    if !looks_italic && !looks_bold && !looks_light && !looks_condensed {
        return 80;
    }
    if !looks_italic && !looks_bold {
        return 60;
    }
    if !looks_italic {
        return 40;
    }
    15
}

fn parse_sfnt_face_info(file: &mut File, table_dir_offset: u64) -> Option<(String, u8)> {
    const MAX_TABLES: usize = 64;
    const MAX_NAME_TABLE_LEN: usize = 262_144;

    file.seek(SeekFrom::Start(table_dir_offset)).ok()?;
    let mut header = [0u8; 12];
    file.read_exact(&mut header).ok()?;
    let sfnt_ver = read_be_u32(&header, 0)?;
    if !matches!(sfnt_ver, 0x0001_0000 | 0x4F54_544F | 0x7472_7565) {
        return None;
    }
    let num_tables = usize::from(read_be_u16(&header, 4)?).min(MAX_TABLES);
    let mut dir = vec![0u8; num_tables * 16];
    file.read_exact(&mut dir).ok()?;

    let mut name_loc: Option<(u32, u32)> = None;
    let mut os2_loc: Option<(u32, u32)> = None;
    for i in 0..num_tables {
        let base = i * 16;
        let tag = dir.get(base..base + 4)?;
        let offset = read_be_u32(&dir, base + 8)?;
        let length = read_be_u32(&dir, base + 12)?;
        if tag == b"name" {
            name_loc = Some((offset, length));
        } else if tag == b"OS/2" {
            os2_loc = Some((offset, length));
        }
    }

    let (name_off, name_len) = name_loc?;
    let name_len_usize = usize::try_from(name_len).ok()?;
    if !(6..=MAX_NAME_TABLE_LEN).contains(&name_len_usize) {
        return None;
    }

    let mut weight_class: Option<u16> = None;
    let mut is_italic = false;
    if let Some((os2_off, os2_len)) = os2_loc
        && os2_len >= 64
    {
        let mut os2 = [0u8; 64];
        if file.seek(SeekFrom::Start(u64::from(os2_off))).is_ok()
            && file.read_exact(&mut os2).is_ok()
        {
            weight_class = read_be_u16(&os2, 4);
            if let Some(fs_sel) = read_be_u16(&os2, 62) {
                is_italic = (fs_sel & 0x01) != 0;
            }
        }
    }

    file.seek(SeekFrom::Start(u64::from(name_off))).ok()?;
    let mut name_buf = vec![0u8; name_len_usize];
    file.read_exact(&mut name_buf).ok()?;

    let (family, subfamily) = parse_name_table_records(&name_buf)?;
    let score = score_font_style(&subfamily, weight_class, is_italic);
    Some((family, score))
}

fn parse_name_table_records(name_buf: &[u8]) -> Option<(String, String)> {
    let count = usize::from(read_be_u16(name_buf, 2)?);
    let string_offset = usize::from(read_be_u16(name_buf, 4)?);
    if string_offset > name_buf.len() {
        return None;
    }

    let mut best_typo_family: Option<(u8, String)> = None;
    let mut best_legacy_family: Option<(u8, String)> = None;
    let mut best_subfamily: Option<(u8, String)> = None;

    for i in 0..count {
        let rec = 6 + i * 12;
        if rec + 12 > name_buf.len() {
            break;
        }
        let platform_id = read_be_u16(name_buf, rec)?;
        let encoding_id = read_be_u16(name_buf, rec + 2)?;
        let language_id = read_be_u16(name_buf, rec + 4)?;
        let name_id = read_be_u16(name_buf, rec + 6)?;
        if !matches!(name_id, 1 | 2 | 16 | 17) {
            continue;
        }
        let str_len = usize::from(read_be_u16(name_buf, rec + 8)?);
        let str_off = usize::from(read_be_u16(name_buf, rec + 10)?);
        let start = string_offset.checked_add(str_off)?;
        let end = start.checked_add(str_len)?;
        let raw = name_buf.get(start..end)?;

        let priority: u8 = if platform_id == 3 && encoding_id == 1 && language_id == 0x0409 {
            4
        } else if platform_id == 3 && matches!(encoding_id, 1 | 10) {
            3
        } else if platform_id == 0 {
            2
        } else if platform_id == 1 && encoding_id == 0 {
            1
        } else {
            continue;
        };

        let Some(decoded) = decode_sfnt_name_string(raw, platform_id, encoding_id) else {
            continue;
        };
        let slot = match name_id {
            16 => &mut best_typo_family,
            1 => &mut best_legacy_family,
            2 | 17 => &mut best_subfamily,
            _ => continue,
        };
        if slot.as_ref().is_none_or(|(p, _)| priority > *p) {
            *slot = Some((priority, decoded));
        }
    }

    let family = best_typo_family.or(best_legacy_family).map(|(_, s)| s)?;
    if family.starts_with('@') || family.chars().any(char::is_control) {
        return None;
    }
    let subfamily = best_subfamily.map_or(String::new(), |(_, s)| s);
    Some((family, subfamily))
}

fn scan_font_file(path: &Path, entries: &mut Vec<SystemFontEntry>) {
    const MAX_TTC_FACES: usize = 16;

    let Ok(mut file) = File::open(path) else {
        return;
    };
    let mut magic = [0u8; 12];
    if file.read_exact(&mut magic).is_err() {
        return;
    }
    if &magic[0..4] == b"ttcf" {
        let Some(num_fonts) = read_be_u32(&magic, 8) else {
            return;
        };
        let face_count = usize::try_from(num_fonts).unwrap_or(0).min(MAX_TTC_FACES);
        let mut offsets = vec![0u8; face_count * 4];
        if file.read_exact(&mut offsets).is_err() {
            return;
        }
        for idx in 0..face_count {
            let Some(face_off) = read_be_u32(&offsets, idx * 4) else {
                continue;
            };
            if let Some((family, score)) = parse_sfnt_face_info(&mut file, u64::from(face_off)) {
                entries.push(SystemFontEntry {
                    family,
                    path: path.to_path_buf(),
                    ttc_index: u32::try_from(idx).unwrap_or(0),
                    score,
                });
            }
        }
    } else if let Some((family, score)) = parse_sfnt_face_info(&mut file, 0) {
        entries.push(SystemFontEntry {
            family,
            path: path.to_path_buf(),
            ttc_index: 0,
            score,
        });
    }
}

fn system_font_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(windir) = std::env::var_os("WINDIR") {
        dirs.push(PathBuf::from(windir).join("Fonts"));
    } else {
        dirs.push(PathBuf::from(r"C:\Windows\Fonts"));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        dirs.push(
            PathBuf::from(local)
                .join("Microsoft")
                .join("Windows")
                .join("Fonts"),
        );
    }
    let unix_fonts = PathBuf::from("/usr/share/fonts");
    if unix_fonts.is_dir() {
        dirs.push(unix_fonts);
    }
    dirs
}

fn scan_dir_recursive(dir: &Path, depth: u8, entries: &mut Vec<SystemFontEntry>) {
    if depth == 0 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() {
            scan_dir_recursive(&path, depth - 1, entries);
            continue;
        }
        let is_sfnt = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case("ttf")
                    || ext.eq_ignore_ascii_case("otf")
                    || ext.eq_ignore_ascii_case("ttc")
            });
        if is_sfnt {
            scan_font_file(&path, entries);
        }
    }
}

fn build_system_font_catalog_from_dirs(dirs: &[PathBuf]) -> SystemFontCatalog {
    let mut raw_entries = Vec::new();
    for dir in dirs {
        if dir.is_dir() {
            scan_dir_recursive(dir, 3, &mut raw_entries);
        }
    }

    let mut by_lower: HashMap<String, SystemFontEntry> = HashMap::new();
    for entry in raw_entries {
        if entry.family.eq_ignore_ascii_case(DEFAULT_UI_FONT_NAME) {
            continue;
        }
        let key = entry.family.to_lowercase();
        match by_lower.get(&key) {
            Some(existing) if existing.score >= entry.score => {}
            _ => {
                by_lower.insert(key, entry);
            }
        }
    }

    let mut sorted: BTreeMap<String, String> = BTreeMap::new();
    for (lower, entry) in &by_lower {
        sorted.insert(lower.clone(), entry.family.clone());
    }

    let mut families = Vec::with_capacity(sorted.len() + 1);
    families.push(DEFAULT_UI_FONT_NAME.to_owned());
    families.extend(sorted.into_values());

    SystemFontCatalog { families, by_lower }
}

fn system_font_catalog_arc() -> Arc<SystemFontCatalog> {
    if let Some(existing) = SYSTEM_FONT_CATALOG
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
    {
        return Arc::clone(existing);
    }
    let built = Arc::new(build_system_font_catalog_from_dirs(&system_font_dirs()));
    let mut guard = SYSTEM_FONT_CATALOG
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(existing) = guard.as_ref() {
        return Arc::clone(existing);
    }
    *guard = Some(Arc::clone(&built));
    built
}

/// Rescans installed system font directories on disk, drops cached custom font byte buffers for
/// uninstalled fonts, and returns the live sorted list starting with [`DEFAULT_UI_FONT_NAME`].
pub fn refresh_installed_system_font_families() -> Vec<String> {
    if let Some(cache) = CUSTOM_FONT_CACHE.get()
        && let Ok(mut guard) = cache.lock()
    {
        guard.clear();
    }
    if let Some(cache) = PREVIEW_RESOLUTION_CACHE.get()
        && let Ok(mut guard) = cache.lock()
    {
        guard.clear();
    }
    let built = Arc::new(build_system_font_catalog_from_dirs(&system_font_dirs()));
    let mut guard = SYSTEM_FONT_CATALOG
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    *guard = Some(Arc::clone(&built));
    built.families.clone()
}

/// Returns a sorted list of installed system TTF/OTF/TTC font family names, always starting
/// with [`DEFAULT_UI_FONT_NAME`] (`"HLouis Sans"`) at index `0`.
#[must_use]
pub fn installed_system_font_families() -> Vec<String> {
    system_font_catalog_arc().families.clone()
}

/// Returns `true` when `face` is the bundled UI font or resolves to an existing font file on disk.
#[must_use]
pub fn is_system_font_installed(face: &str) -> bool {
    if is_bundled_face_name(face) {
        return true;
    }
    let lower = face.trim().to_lowercase();
    let catalog = system_font_catalog_arc();
    catalog
        .by_lower
        .get(&lower)
        .is_some_and(|entry| entry.path.is_file())
}

fn is_bundled_face_name(face: &str) -> bool {
    let trimmed = face.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case(DEFAULT_UI_FONT_NAME)
        || trimmed.eq_ignore_ascii_case("hlouis_sans")
        || trimmed.eq_ignore_ascii_case(BUNDLED_UI_LIGHT_FONT_NAME)
        || trimmed.eq_ignore_ascii_case(BUNDLED_UI_DARK_FONT_NAME)
}

fn sanitize_custom_font_key(lower_face: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut key = String::with_capacity("hlouis_sys_".len() + lower_face.len() + 17);
    key.push_str("hlouis_sys_");
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in lower_face.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    for ch in lower_face.chars() {
        if ch.is_ascii_alphanumeric() {
            key.push(ch);
        } else {
            key.push('_');
        }
    }
    key.push('_');
    for shift in (0..16).rev() {
        let nibble = usize::try_from((hash >> (shift * 4)) & 0x0f).unwrap_or(0);
        key.push(char::from(HEX[nibble]));
    }
    key
}

#[cfg(test)]
static TEST_SYSTEM_FONT_DISK_PROBES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

fn load_cached_system_font(face: &str) -> Option<(String, Arc<FontData>)> {
    #[cfg(test)]
    TEST_SYSTEM_FONT_DISK_PROBES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    if is_bundled_face_name(face) {
        return None;
    }
    let lower = face.trim().to_lowercase();
    let catalog = system_font_catalog_arc();
    let Some(entry) = catalog.by_lower.get(&lower).filter(|e| e.path.is_file()) else {
        if let Some(cache) = CUSTOM_FONT_CACHE.get()
            && let Ok(mut guard) = cache.lock()
        {
            guard.remove(&lower);
        }
        return None;
    };
    let cache = CUSTOM_FONT_CACHE.get_or_init(|| Mutex::new(CustomFontByteLru::default()));
    if let Ok(mut guard) = cache.lock()
        && let Some(cached) = guard.get_and_touch(&lower)
    {
        return Some(cached);
    }

    let loaded = std::fs::read(&entry.path).ok().map(|bytes| {
        let mut data = FontData::from_owned(bytes);
        data.index = entry.ttc_index;
        let key = sanitize_custom_font_key(&lower);
        (key, Arc::new(data))
    });

    if let Ok(mut guard) = cache.lock() {
        if let Some(ref hit) = loaded {
            guard.insert_bounded(lower, hit.clone(), MAX_PREVIEW_FONT_FAMILIES);
        } else {
            guard.remove(&lower);
        }
    }
    loaded
}

fn build_widget_family_chain(
    custom_key: Option<&str>,
    bundled_key: &str,
    proportional_chain: &[String],
) -> Vec<String> {
    let mut chain = Vec::with_capacity(proportional_chain.len() + 2);
    if let Some(k) = custom_key {
        chain.push(k.to_owned());
    }
    chain.push(bundled_key.to_owned());
    for existing in proportional_chain {
        if existing == BUNDLED_UI_LIGHT_FONT_NAME
            || existing == BUNDLED_UI_DARK_FONT_NAME
            || custom_key == Some(existing.as_str())
            || chain.iter().any(|c| c == existing)
        {
            continue;
        }
        chain.push(existing.clone());
    }
    chain
}

/// Registers `FontFamily::Name("hlouis_grid".into())` and
/// `FontFamily::Name("hlouis_editbox".into())` on `ctx` pointing to either the theme-matched
/// bundled `HLouis Sans` weight (`""` / `"HLouis Sans"`) or the cached system TTF/OTF/TTC font
/// bytes (with bundled `HLouis Sans` and CJK fallbacks behind it).
///
/// Safe to call on theme/preference changes: skips `ctx.set_fonts` completely when all font keys
/// and family chains are already up to date.
pub fn register_custom_font_families(
    ctx: &egui::Context,
    grid_font_face: &str,
    edit_box_font_face: &str,
    dark_mode: bool,
) {
    let faces_key = egui::Id::unique(CTX_CUSTOM_FACES_ID);
    ctx.data_mut(|d| {
        d.insert_temp(
            faces_key,
            (grid_font_face.to_owned(), edit_box_font_face.to_owned()),
        );
    });

    let bundled = bundled_ui_font_key(dark_mode);
    let grid_custom = load_cached_system_font(grid_font_face);
    let edit_custom = load_cached_system_font(edit_box_font_face);

    let grid_fam = grid_font_family();
    let edit_fam = edit_box_font_family();
    let grid_key = grid_custom.as_ref().map(|(k, _)| k.as_str());
    let edit_key = edit_custom.as_ref().map(|(k, _)| k.as_str());

    let defs_aligned = |defs: &FontDefinitions| -> bool {
        if !defs.font_data.contains_key(BUNDLED_UI_LIGHT_FONT_NAME)
            || !defs.font_data.contains_key(BUNDLED_UI_DARK_FONT_NAME)
        {
            return false;
        }
        if let Some(k) = grid_key
            && !defs.font_data.contains_key(k)
        {
            return false;
        }
        if let Some(k) = edit_key
            && !defs.font_data.contains_key(k)
        {
            return false;
        }
        let prop_ok = defs
            .families
            .get(&FontFamily::Proportional)
            .and_then(|v| v.first())
            .map(String::as_str)
            == Some(bundled);
        let chain_ok = |fam: &FontFamily, custom: Option<&str>| {
            let Some(list) = defs.families.get(fam) else {
                return false;
            };
            match custom {
                Some(k) => {
                    list.first().map(String::as_str) == Some(k)
                        && list.get(1).map(String::as_str) == Some(bundled)
                }
                None => list.first().map(String::as_str) == Some(bundled),
            }
        };
        prop_ok && chain_ok(&grid_fam, grid_key) && chain_ok(&edit_fam, edit_key)
    };

    let defs_key = egui::Id::unique(CTX_FONT_DEFS_ID);
    let already_synced = ctx
        .data(|d| {
            d.get_temp::<Arc<FontDefinitions>>(defs_key)
                .map(|defs| defs_aligned(&defs))
        })
        .unwrap_or_else(|| {
            if ctx_fonts_active(ctx) {
                ctx.fonts(|f| defs_aligned(f.definitions()))
            } else {
                false
            }
        });

    if already_synced {
        return;
    }

    let mut defs = read_ctx_font_defs(ctx)
        .unwrap_or_else(|| build_fast_font_definitions_for_polarity(dark_mode));
    ensure_bundled_font_data(&mut defs);
    if let Some((k, data)) = &grid_custom {
        defs.font_data.insert(k.clone(), Arc::clone(data));
    }
    if let Some((k, data)) = &edit_custom {
        defs.font_data.insert(k.clone(), Arc::clone(data));
    }

    // Ensure Proportional starts with the polarity-matched bundled HLouis Sans.
    let _ = apply_polarity_to_font_definitions(&mut defs, dark_mode);
    if let Some(prop) = defs.families.get_mut(&FontFamily::Proportional)
        && prop.first().map(String::as_str) != Some(bundled)
    {
        prop.retain(|n| n != BUNDLED_UI_LIGHT_FONT_NAME && n != BUNDLED_UI_DARK_FONT_NAME);
        prop.insert(0, bundled.to_owned());
    }

    let prop_chain = defs
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_else(|| vec![bundled.to_owned()]);

    let grid_chain = build_widget_family_chain(grid_key, bundled, &prop_chain);
    let edit_chain = build_widget_family_chain(edit_key, bundled, &prop_chain);
    defs.families.insert(grid_fam, grid_chain);
    defs.families.insert(edit_fam, edit_chain);
    install_font_definitions(ctx, defs);
}

#[inline]
fn key_used_by_core_family(defs: &FontDefinitions, key: &str) -> bool {
    let grid_fam = grid_font_family();
    let edit_fam = edit_box_font_family();
    [
        &FontFamily::Proportional,
        &FontFamily::Monospace,
        &grid_fam,
        &edit_fam,
    ]
    .into_iter()
    .any(|fam| {
        defs.families
            .get(fam)
            .is_some_and(|list| list.iter().any(|name| name == key))
    })
}

fn touch_preview_lru_if_needed(ctx: &egui::Context, key: &str) {
    let state_id = egui::Id::unique(CTX_PREVIEW_FONT_STATE_ID);
    // N18: Only move a key already tracked in the LRU; never re-insert or evict here.
    ctx.data_mut(|d| {
        let state = d.get_temp_mut_or_default::<PreviewFontState>(state_id);
        let _ = state.touch(key);
    });
}

fn ensure_preview_font_resolved(
    ctx: &egui::Context,
    key: &str,
    fam: &FontFamily,
    data: &Arc<FontData>,
    dark_mode: bool,
) -> Option<FontFamily> {
    let pending_contains = read_ctx_font_defs_arc(ctx)
        .map(|defs| defs.font_data.contains_key(key) && defs.families.contains_key(fam));

    // N18: Only treat a family as active when pending defs (CTX_FONT_DEFS_ID) still contain it.
    let allowed_active = pending_contains.unwrap_or(true);
    let already_active = allowed_active
        && ctx_fonts_active(ctx)
        && ctx.fonts(|f| {
            let defs = f.definitions();
            defs.font_data.contains_key(key) && defs.families.contains_key(fam)
        });
    if already_active {
        touch_preview_lru_if_needed(ctx, key);
        return Some(fam.clone());
    }

    if pending_contains == Some(true) {
        touch_preview_lru_if_needed(ctx, key);
        return None;
    }

    let bundled = bundled_ui_font_key(dark_mode);
    let mut defs = read_ctx_font_defs(ctx)
        .unwrap_or_else(|| build_fast_font_definitions_for_polarity(dark_mode));
    ensure_bundled_font_data(&mut defs);
    let prop_chain = defs
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_else(|| vec![bundled.to_owned()]);
    let chain = build_widget_family_chain(Some(key), bundled, &prop_chain);

    let state_id = egui::Id::unique(CTX_PREVIEW_FONT_STATE_ID);
    let mut state = ctx
        .data(|d| d.get_temp::<PreviewFontState>(state_id))
        .unwrap_or_default();
    let evicted = state.record_access_and_evict(key.to_owned(), MAX_PREVIEW_FONT_FAMILIES);
    for old_key in evicted {
        if old_key != key {
            let old_fam = FontFamily::Name(Arc::from(old_key.as_str()));
            defs.families.remove(&old_fam);
            if !key_used_by_core_family(&defs, &old_key) {
                defs.font_data.remove(&old_key);
            }
        }
    }
    ctx.data_mut(|d| d.insert_temp(state_id, state));

    defs.font_data.insert(key.to_owned(), Arc::clone(data));
    defs.families.insert(fam.clone(), chain);
    install_font_definitions(ctx, defs);
    ctx.request_repaint();
    None
}

#[cfg(test)]
#[allow(clippy::needless_pass_by_value)]
fn ensure_preview_font_entry(
    ctx: &egui::Context,
    key: String,
    data: Arc<FontData>,
    dark_mode: bool,
) -> Option<FontFamily> {
    let fam = FontFamily::Name(Arc::from(key.as_str()));
    ensure_preview_font_resolved(ctx, &key, &fam, &data, dark_mode)
}

fn resolve_preview_font_cached(face: &str) -> Option<ResolvedPreviewFont> {
    if is_bundled_face_name(face) {
        return None;
    }
    let trimmed = face.trim();
    let cache =
        PREVIEW_RESOLUTION_CACHE.get_or_init(|| Mutex::new(PreviewResolutionCache::default()));
    if let Ok(mut guard) = cache.lock() {
        match guard.lookup(trimmed) {
            PreviewLookup::Found(hit) => return Some(hit),
            PreviewLookup::Missing => return None,
            PreviewLookup::Uncached => {}
        }
    }

    let resolved = load_cached_system_font(trimmed).map(|(key_str, data)| {
        let key: Arc<str> = Arc::from(key_str.as_str());
        let family = FontFamily::Name(Arc::clone(&key));
        ResolvedPreviewFont { key, family, data }
    });
    if let Ok(mut guard) = cache.lock() {
        match &resolved {
            Some(hit) => {
                guard.insert_found(trimmed.to_owned(), hit.clone(), MAX_PREVIEW_FONT_FAMILIES);
            }
            None => guard.insert_missing(trimmed.to_owned()),
        }
    }
    resolved
}

/// Ensures `face` (if it resolves to an installed system TTF/OTF/TTC font) is registered on `ctx`
/// under a dedicated preview [`FontFamily::Name`] so font picker dialogs can preview the selected
/// typeface cleanly without affecting UI/Grid/`EditBox` font families, capped by a bounded LRU
/// cache ([`MAX_PREVIEW_FONT_FAMILIES`] = 24) that evicts least-recently-used entries from both
/// `font_data` and `families` (`Opus #23`).
///
/// Because `egui::Context::set_fonts` activates new [`FontDefinitions`] on the next `begin_pass`
/// once any text has been laid out in the current pass, this returns `Some(fam)` **only** when
/// `fam` is already active in `epaint::Fonts`. When registering `face` for the first time, it
/// installs the updated definitions, requests a repaint, and returns `None` so the caller safely
/// renders with its fallback family until the next pass.
///
/// Returns `None` when `face` resolves to the bundled `HLouis Sans` font or is not installed.
/// Skips `ctx.set_fonts` when the preview family is already active.
#[must_use]
pub fn ensure_preview_font_family(
    ctx: &egui::Context,
    face: &str,
    dark_mode: bool,
) -> Option<FontFamily> {
    let resolved = resolve_preview_font_cached(face)?;
    ensure_preview_font_resolved(
        ctx,
        &resolved.key,
        &resolved.family,
        &resolved.data,
        dark_mode,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_custom_font_key_preserves_distinct_non_ascii_names() {
        let a = sanitize_custom_font_key("メイリオ");
        let b = sanitize_custom_font_key("ＭＳ ゴシック");
        let c = sanitize_custom_font_key("____");
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_ne!(b, c);
        assert_eq!(a, sanitize_custom_font_key("メイリオ"));
    }

    #[test]
    fn ensure_preview_font_family_defers_until_active_and_never_panics_mid_frame() {
        let preview_face = if is_system_font_installed("Arial") {
            "Arial".to_owned()
        } else if let Some(first_sys) = installed_system_font_families().into_iter().nth(1) {
            first_sys
        } else {
            return;
        };

        // Pre-run call before Context::run_ui() must not panic on ctx.fonts(...) and defers cleanly.
        let pre_ctx = egui::Context::default();
        assert_eq!(
            ensure_preview_font_family(&pre_ctx, DEFAULT_UI_FONT_NAME, false),
            None
        );
        assert_eq!(
            ensure_preview_font_family(&pre_ctx, "NonExistentFontW17", false),
            None
        );
        assert_eq!(
            ensure_preview_font_family(&pre_ctx, &preview_face, false),
            None
        );
        let mut pre_frame0_fam = None;
        let mut pre_out = pre_ctx.run_ui(egui::RawInput::default(), |ui| {
            pre_frame0_fam = ensure_preview_font_family(ui.ctx(), &preview_face, false);
            let fam = pre_frame0_fam.clone().unwrap_or(FontFamily::Proportional);
            ui.fonts_mut(|f| {
                let g = f.layout_no_wrap(
                    "AaBbYyZz".to_owned(),
                    egui::FontId::new(16.0, fam),
                    egui::Color32::WHITE,
                );
                assert!(g.rect.width() > 0.0);
            });
        });
        pre_out.textures_delta.clear();
        assert!(
            pre_frame0_fam.is_some(),
            "pre-registered preview font must become active on frame 0"
        );

        // Mid-frame call inside ctx.run_ui() after prior text layout (frame 0 -> frame 1),
        // exercising both Light and Dark polarities.
        for dark_mode in [false, true] {
            let ctx = egui::Context::default();
            install_font_definitions(&ctx, build_fast_font_definitions_for_polarity(dark_mode));
            let mut frame0_fam = Some(FontFamily::Proportional);
            let mut out0 = ctx.run_ui(egui::RawInput::default(), |ui| {
                // Simulate earlier dialog widgets laying out text before the Sample preview box.
                ui.fonts_mut(|f| {
                    let _ = f.layout_no_wrap(
                        "Sample".to_owned(),
                        egui::FontId::proportional(12.0),
                        egui::Color32::WHITE,
                    );
                });
                frame0_fam = ensure_preview_font_family(ui.ctx(), &preview_face, dark_mode);
                let fam = frame0_fam.clone().unwrap_or(FontFamily::Proportional);
                ui.fonts_mut(|f| {
                    let g = f.layout_no_wrap(
                        "AaBbYyZz".to_owned(),
                        egui::FontId::new(16.0, fam),
                        egui::Color32::WHITE,
                    );
                    assert!(g.rect.width() > 0.0);
                });
            });
            out0.textures_delta.clear();
            assert_eq!(
                frame0_fam, None,
                "mid-frame registration pass must return None instead of an unregistered FontFamily"
            );
            assert!(
                ctx.has_requested_repaint(),
                "mid-frame registration must request repaint so the preview updates on the next pass"
            );

            let mut frame1_fam = None;
            let mut out1 = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.fonts_mut(|f| {
                    let _ = f.layout_no_wrap(
                        "Sample".to_owned(),
                        egui::FontId::proportional(12.0),
                        egui::Color32::WHITE,
                    );
                });
                frame1_fam = ensure_preview_font_family(ui.ctx(), &preview_face, dark_mode);
                let fam = frame1_fam.clone().unwrap_or(FontFamily::Proportional);
                ui.fonts_mut(|f| {
                    let g = f.layout_no_wrap(
                        "AaBbYyZz".to_owned(),
                        egui::FontId::new(16.0, fam),
                        egui::Color32::WHITE,
                    );
                    assert!(g.rect.width() > 0.0);
                });
            });
            out1.textures_delta.clear();
            assert!(
                matches!(frame1_fam, Some(FontFamily::Name(ref name)) if name.starts_with("hlouis_sys_")),
                "frame 1 (dark_mode={dark_mode}) must return active FontFamily::Name for {preview_face:?}, got {frame1_fam:?}"
            );
        }
    }

    #[test]
    fn opus_23_byte_lru_evicts_least_recently_used_at_cap_24() {
        let data = Arc::new(FontData::from_static(BUNDLED_UI_LIGHT_FONT_BYTES));
        let mut byte_lru = CustomFontByteLru::default();
        for i in 0..24usize {
            byte_lru.insert_bounded(
                format!("face_{i}"),
                (format!("hlouis_sys_lru_{i}"), Arc::clone(&data)),
                MAX_PREVIEW_FONT_FAMILIES,
            );
        }
        assert_eq!(byte_lru.entries.len(), MAX_PREVIEW_FONT_FAMILIES);
        assert!(byte_lru.get_and_touch("face_0").is_some());
        for i in 24..40usize {
            byte_lru.insert_bounded(
                format!("face_{i}"),
                (format!("hlouis_sys_lru_{i}"), Arc::clone(&data)),
                MAX_PREVIEW_FONT_FAMILIES,
            );
        }
        assert_eq!(byte_lru.entries.len(), MAX_PREVIEW_FONT_FAMILIES);
        assert!(byte_lru.entries.contains_key("face_0"));
        assert!(!byte_lru.entries.contains_key("face_1"));
        assert!(byte_lru.entries.contains_key("face_39"));
    }

    #[test]
    fn opus_23_preview_font_lru_caps_at_24_and_evicts_least_recently_used() {
        let data = Arc::new(FontData::from_static(BUNDLED_UI_LIGHT_FONT_BYTES));
        let ctx = egui::Context::default();
        install_font_definitions(&ctx, build_fast_font_definitions_for_polarity(false));
        let flush = |c: &egui::Context| {
            let mut out = c.run_ui(egui::RawInput::default(), |_| {});
            out.textures_delta.clear();
        };
        flush(&ctx);

        // Register an active custom grid font key to verify preview eviction never drops core families.
        let active_grid_key = "hlouis_sys_active_grid_sentinel".to_owned();
        {
            let mut defs = active_font_definitions(&ctx).expect("defs");
            defs.font_data
                .insert(active_grid_key.clone(), Arc::clone(&data));
            if let Some(list) = defs.families.get_mut(&grid_font_family()) {
                list.insert(0, active_grid_key.clone());
            }
            install_font_definitions(&ctx, defs);
        }
        flush(&ctx);

        let keys: Vec<String> = (0..40)
            .map(|i| format!("hlouis_sys_preview_test_{i:02}"))
            .collect();
        for key in &keys[..24] {
            let _ = ensure_preview_font_entry(&ctx, key.clone(), Arc::clone(&data), false);
            flush(&ctx);
        }
        assert!(
            ensure_preview_font_entry(&ctx, keys[0].clone(), Arc::clone(&data), false).is_some()
        );

        for key in &keys[24..40] {
            let _ = ensure_preview_font_entry(&ctx, key.clone(), Arc::clone(&data), false);
            flush(&ctx);
        }
        // Previewing active_grid_key then pushing 24 more must evict its preview family without dropping its font_data.
        let _ = ensure_preview_font_entry(&ctx, active_grid_key.clone(), Arc::clone(&data), false);
        flush(&ctx);
        for i in 0..24usize {
            let extra = format!("hlouis_sys_preview_extra_{i:02}");
            let _ = ensure_preview_font_entry(&ctx, extra, Arc::clone(&data), false);
            flush(&ctx);
        }

        let state = ctx
            .data(|d| d.get_temp::<PreviewFontState>(egui::Id::unique(CTX_PREVIEW_FONT_STATE_ID)))
            .expect("preview font state");
        assert!(state.len() <= MAX_PREVIEW_FONT_FAMILIES);
        let defs = active_font_definitions(&ctx).expect("active defs");
        let preview_data_n = defs
            .font_data
            .keys()
            .filter(|k| k.starts_with("hlouis_sys_") && *k != &active_grid_key)
            .count();
        let preview_fam_n = defs
            .families
            .keys()
            .filter(|f| matches!(f, FontFamily::Name(n) if n.starts_with("hlouis_sys_")))
            .count();
        assert!(preview_data_n <= MAX_PREVIEW_FONT_FAMILIES);
        assert!(preview_fam_n <= MAX_PREVIEW_FONT_FAMILIES);
        assert!(!defs.font_data.contains_key(&keys[1]));
        assert!(defs.font_data.contains_key(&active_grid_key));

        // End-to-end check on real system fonts when installed on host.
        let sys_fonts: Vec<String> = installed_system_font_families()
            .into_iter()
            .filter(|f| f != DEFAULT_UI_FONT_NAME)
            .take(40)
            .collect();
        if !sys_fonts.is_empty() {
            let sys_ctx = egui::Context::default();
            install_font_definitions(&sys_ctx, build_fast_font_definitions_for_polarity(false));
            flush(&sys_ctx);
            for face in &sys_fonts {
                let _ = ensure_preview_font_family(&sys_ctx, face, false);
                flush(&sys_ctx);
            }
            let sys_defs = active_font_definitions(&sys_ctx).expect("sys defs");
            assert!(
                sys_defs
                    .families
                    .keys()
                    .filter(|f| matches!(f, FontFamily::Name(n) if n.starts_with("hlouis_sys_")))
                    .count()
                    <= MAX_PREVIEW_FONT_FAMILIES
            );
        }
    }

    #[test]
    fn n18_same_frame_eviction_keeps_font_definitions_matching_lru() {
        let data = Arc::new(FontData::from_static(BUNDLED_UI_LIGHT_FONT_BYTES));
        let ctx = egui::Context::default();
        install_font_definitions(&ctx, build_fast_font_definitions_for_polarity(false));
        let flush = |c: &egui::Context| {
            let mut out = c.run_ui(egui::RawInput::default(), |_| {});
            out.textures_delta.clear();
        };
        flush(&ctx);

        let keys: Vec<String> = (0..=MAX_PREVIEW_FONT_FAMILIES)
            .map(|i| format!("hlouis_sys_n18_{i:02}"))
            .collect();
        for key in &keys[..MAX_PREVIEW_FONT_FAMILIES] {
            let _ = ensure_preview_font_entry(&ctx, key.clone(), Arc::clone(&data), false);
            flush(&ctx);
        }

        // Same frame: font 25 evicts keys[0], then keys[0] is requested again before begin_pass.
        let mut f0_same_frame = None;
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.fonts_mut(|f| {
                let _ = f.layout_no_wrap(
                    "warm".to_owned(),
                    egui::FontId::proportional(12.0),
                    egui::Color32::WHITE,
                );
            });
            let f25 = ensure_preview_font_entry(
                ui.ctx(),
                keys[MAX_PREVIEW_FONT_FAMILIES].clone(),
                Arc::clone(&data),
                false,
            );
            assert!(f25.is_none());
            f0_same_frame =
                ensure_preview_font_entry(ui.ctx(), keys[0].clone(), Arc::clone(&data), false);
        });
        out.textures_delta.clear();
        assert!(
            f0_same_frame.is_none(),
            "N18: evicted keys[0] must not be treated as active in the same frame"
        );
        flush(&ctx);

        let state = ctx
            .data(|d| d.get_temp::<PreviewFontState>(egui::Id::unique(CTX_PREVIEW_FONT_STATE_ID)))
            .expect("preview font state");
        let defs = active_font_definitions(&ctx).expect("active defs");
        let lru_set: std::collections::BTreeSet<String> = state.lru.iter().cloned().collect();
        let data_set: std::collections::BTreeSet<String> = defs
            .font_data
            .keys()
            .filter(|k| k.starts_with("hlouis_sys_"))
            .cloned()
            .collect();
        let fam_set: std::collections::BTreeSet<String> = defs
            .families
            .keys()
            .filter_map(|f| match f {
                FontFamily::Name(n) if n.starts_with("hlouis_sys_") => Some(n.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(data_set, lru_set, "N18: font_data must match LRU exactly");
        assert_eq!(fam_set, lru_set, "N18: families must match LRU exactly");
    }

    #[test]
    fn r24_ensure_preview_font_family_steady_state_avoids_disk_probe() {
        use std::sync::atomic::Ordering;

        let preview_face = installed_system_font_families()
            .into_iter()
            .find(|f| f != DEFAULT_UI_FONT_NAME);
        let ctx = egui::Context::default();
        install_font_definitions(&ctx, build_fast_font_definitions_for_polarity(false));

        if let Some(ref face) = preview_face {
            let _ = ensure_preview_font_family(&ctx, face, false);
        }
        let _ = ensure_preview_font_family(&ctx, "NonExistentPreviewFontR24", false);
        let mut out0 = ctx.run_ui(egui::RawInput::default(), |_| {});
        out0.textures_delta.clear();

        let mut hit_probes = 0usize;
        let mut miss_probes = 0usize;
        let mut out1 = ctx.run_ui(egui::RawInput::default(), |ui| {
            if let Some(ref face) = preview_face {
                let fam = ensure_preview_font_family(ui.ctx(), face, false);
                assert!(fam.is_some(), "preview font should be active");
                let before = TEST_SYSTEM_FONT_DISK_PROBES.load(Ordering::Relaxed);
                for _ in 0..8 {
                    assert!(ensure_preview_font_family(ui.ctx(), face, false).is_some());
                }
                hit_probes = TEST_SYSTEM_FONT_DISK_PROBES
                    .load(Ordering::Relaxed)
                    .saturating_sub(before);
            }
            let before_miss = TEST_SYSTEM_FONT_DISK_PROBES.load(Ordering::Relaxed);
            for _ in 0..8 {
                assert!(
                    ensure_preview_font_family(ui.ctx(), "NonExistentPreviewFontR24", false)
                        .is_none()
                );
            }
            miss_probes = TEST_SYSTEM_FONT_DISK_PROBES
                .load(Ordering::Relaxed)
                .saturating_sub(before_miss);
        });
        out1.textures_delta.clear();
        assert_eq!(
            hit_probes, 0,
            "R24(2): repeated active preview lookup must not re-probe disk"
        );
        assert_eq!(
            miss_probes, 0,
            "R24(2): repeated missing preview lookup must not re-probe disk"
        );
    }
}
