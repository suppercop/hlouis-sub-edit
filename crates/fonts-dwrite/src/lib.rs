//! DirectWrite implementation of [`fonts::FontProvider`] (Windows).
//!
//! Fonts come from any extra folders (e.g. the script's attached-fonts folder, searched first so
//! attached fonts take priority over system fonts), the system font set (which includes per-user
//! installed fonts on Windows 10 1809+), and `%LOCALAPPDATA%\Microsoft\Windows\Fonts` as a lazy
//! fallback. A family is looked up first as a DirectWrite (weight/stretch/style) family; names
//! DirectWrite does not group that way (GDI family names such as `Segoe UI Semibold`, full names,
//! PostScript names — what `VSFilter` / libass accept) are looked up in the font set's name
//! properties and turned into a small collection. Either way the face is chosen by
//! `IDWriteFontFamily::GetFirstMatchingFont` (normal stretch, the requested weight, italic or
//! normal style).
//!
//! Glyph coverage is read once per font file from its `cmap`
//! (`IDWriteFontFace1::GetUnicodeRanges`) and cached process-wide (keyed by path, face index,
//! file size, and modification time) as a BMP bitmap plus coalesced astral ranges, so repeated
//! checks are a single bit test per glyph.
//!
//! The provider holds COM pointers and is therefore `!Send`: create it on the worker thread that
//! runs the font check (construction takes a few milliseconds; coverage data is shared
//! process-wide).

#![deny(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

#[allow(unsafe_code)]
mod ffi;

pub use ffi::{FaceAttrs, Slant};

use fonts::{FontProvider, FontSpec};
use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::UNIX_EPOCH;
use thiserror::Error;

/// Maximum number of entries in the process-wide cmap coverage cache.
const MAX_COVERAGE_CACHE_ENTRIES: usize = 2048;

/// Errors creating a [`DWriteFontProvider`].
#[derive(Debug, Error)]
pub enum FontsDwriteError {
    /// A DirectWrite call failed.
    #[error("DirectWrite error: {0}")]
    DirectWrite(#[from] windows::core::Error),
}

/// Where fonts are loaded from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontSources {
    /// Include the system font set.
    pub system: bool,
    /// Include every font file in `%LOCALAPPDATA%\Microsoft\Windows\Fonts`.
    pub user_fonts: bool,
    /// Extra folders whose font files (`.ttf`, `.otf`, `.ttc`, `.otc`) are loaded (not recursive)
    /// and searched before the system font set.
    pub dirs: Vec<PathBuf>,
}

impl Default for FontSources {
    fn default() -> Self {
        Self {
            system: true,
            user_fonts: true,
            dirs: Vec::new(),
        }
    }
}

/// The face a [`FontSpec`] resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchedFace {
    pub attrs: FaceAttrs,
    /// Font file path and face index, when the font is a local file.
    pub file: Option<(PathBuf, u32)>,
}

/// Glyph coverage of one font: a bitmap for the BMP (pre-OR'd with ignorable BMP glyphs so hot
/// missing-glyph scans need only a single bit test) plus sorted, coalesced inclusive astral ranges.
#[derive(Debug)]
struct Coverage {
    #[cfg(test)]
    bmp: Box<[u64; 1024]>,
    effective_bmp: Box<[u64; 1024]>,
    astral: Vec<(u32, u32)>,
}

/// Fills inclusive bit range `[first, last]` (both `<= 0xFFFF`) in `bmp` using whole-word stores.
#[inline]
fn fill_bmp_range(bmp: &mut [u64; 1024], first: u32, last: u32) {
    let w0 = (first >> 6) as usize;
    let w1 = (last >> 6) as usize;
    let lo_mask = !0u64 << (first & 63);
    let hi_mask = !0u64 >> (63 - (last & 63));
    if w0 == w1 {
        bmp[w0] |= lo_mask & hi_mask;
    } else {
        bmp[w0] |= lo_mask;
        bmp[w0 + 1..w1].fill(!0u64);
        bmp[w1] |= hi_mask;
    }
}

/// Pre-computed BMP bitmap of all characters for which [`is_ignorable_glyph`] is `true`.
/// Every Unicode `White_Space` and explicit formatting codepoint in `is_ignorable_glyph` lies in
/// the BMP (`<= U+FFFF`), so OR-ing this table into `effective_bmp` eliminates per-glyph
/// `char::is_whitespace()` lookups from the missing-glyph hot loop.
fn ignorable_bmp() -> &'static [u64; 1024] {
    static TABLE: OnceLock<[u64; 1024]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut bits = [0u64; 1024];
        for cp in 0u32..=0xFFFF {
            if let Some(ch) = char::from_u32(cp)
                && is_ignorable_glyph(ch)
            {
                bits[(cp >> 6) as usize] |= 1u64 << (cp & 63);
            }
        }
        bits
    })
}

impl Coverage {
    fn from_ranges(ranges: &[(u32, u32)]) -> Self {
        #[cfg(test)]
        let mut bmp = Box::new([0u64; 1024]);
        let mut effective_bmp = Box::new(*ignorable_bmp());
        let mut astral = Vec::new();
        for &(first, last) in ranges {
            if first > last {
                continue;
            }
            if first <= 0xFFFF {
                let bmp_last = last.min(0xFFFF);
                #[cfg(test)]
                fill_bmp_range(&mut bmp, first, bmp_last);
                fill_bmp_range(&mut effective_bmp, first, bmp_last);
            }
            if last > 0xFFFF {
                astral.push((first.max(0x1_0000), last));
            }
        }
        if astral.len() > 1 {
            astral.sort_unstable();
            // Coalesce overlapping or adjacent intervals so binary search & two-pointer scan
            // are always exact.
            let mut write = 0usize;
            for read in 1..astral.len() {
                let (lo, hi) = astral[read];
                if lo <= astral[write].1.saturating_add(1) {
                    if hi > astral[write].1 {
                        astral[write].1 = hi;
                    }
                } else {
                    write += 1;
                    astral[write] = (lo, hi);
                }
            }
            astral.truncate(write + 1);
        }
        Self {
            #[cfg(test)]
            bmp,
            effective_bmp,
            astral,
        }
    }

    #[inline]
    #[cfg(test)]
    fn contains(&self, ch: char) -> bool {
        let c = u32::from(ch);
        if c <= 0xFFFF {
            return self.bmp[(c >> 6) as usize] & (1u64 << (c & 63)) != 0;
        }
        let i = self.astral.partition_point(|&(first, _)| first <= c);
        i > 0 && self.astral[i - 1].1 >= c
    }
}

/// Returns `true` for whitespace and invisible formatting/control characters that should not be
/// reported as missing glyphs (matching Aegisub / `VSFilter` / libass expectations).
#[inline]
fn is_ignorable_glyph(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '\u{00AD}' // soft hyphen
            | '\u{200B}'..='\u{200F}' // ZWSP, ZWNJ, ZWJ, LRM, RLM
            | '\u{202A}'..='\u{202E}' // bidi embeddings/overrides
            | '\u{2060}'..='\u{2069}' // word joiner, bidi isolates
            | '\u{FE00}'..='\u{FE0F}' // variation selectors
            | '\u{FEFF}' // BOM / ZWNBSP
        )
}

/// Cache key: `(lower-cased path, face_index, file_len, mtime_secs)`.
type CoverageKey = (String, u32, u64, u64);

fn make_coverage_key(path: &str, face_index: u32) -> CoverageKey {
    let (len, mtime) = std::fs::metadata(path).map_or((0, 0), |m| {
        let secs = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        (m.len(), secs)
    });
    (path.to_lowercase(), face_index, len, mtime)
}

/// Process-wide cmap coverage cache keyed by `(lower-cased file path, face index, len, mtime)`.
fn coverage_cache() -> &'static Mutex<HashMap<CoverageKey, Arc<Coverage>>> {
    static CACHE: OnceLock<Mutex<HashMap<CoverageKey, Arc<Coverage>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Serializes DirectWrite `GetUnicodeRanges` cache misses across threads so concurrent queries on
/// `DWRITE_FACTORY_TYPE_SHARED` never race on the same font file's cmap mapping.
fn cmap_read_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn coverage_for(
    face: &windows::Win32::Graphics::DirectWrite::IDWriteFontFace,
    key: Option<&CoverageKey>,
) -> Option<Arc<Coverage>> {
    if let Some(key) = key
        && let Some(c) = coverage_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
    {
        return Some(Arc::clone(c));
    }
    let _read_guard = cmap_read_lock()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(key) = key
        && let Some(c) = coverage_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
    {
        return Some(Arc::clone(c));
    }
    let ranges = ffi::Font::unicode_ranges_for_face(face)?;
    if ranges.is_empty() {
        return None;
    }
    let cov = Arc::new(Coverage::from_ranges(&ranges));
    if let Some(key) = key {
        let mut cache = coverage_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if cache.len() >= MAX_COVERAGE_CACHE_ENTRIES {
            cache.clear();
        }
        cache.insert(key.clone(), Arc::clone(&cov));
    }
    Some(cov)
}

struct Resolved {
    font: ffi::Font,
    attrs: FaceAttrs,
    /// Original-case file path and face index.
    file: Option<(String, u32)>,
    /// `None` if the cmap could not be read; glyphs are then probed with `HasCharacter`.
    coverage: Option<Arc<Coverage>>,
}

/// Scans `glyphs` against a resolved face's cached coverage bitmap (or falls back to
/// `HasCharacter` if the cmap was unavailable).
#[inline]
fn missing_glyphs_for_resolved(r: &Resolved, glyphs: &BTreeSet<char>) -> Vec<char> {
    let Some(cov) = r.coverage.as_deref() else {
        return glyphs
            .iter()
            .copied()
            .filter(|&ch| !is_ignorable_glyph(ch) && !r.font.has_character(ch))
            .collect();
    };
    let bmp = &*cov.effective_bmp;
    let astral = &cov.astral;
    let mut missing = Vec::new();
    let has_astral = glyphs.last().is_some_and(|&ch| u32::from(ch) > 0xFFFF);
    if has_astral {
        for &ch in glyphs.range(..='\u{FFFF}') {
            let c = u32::from(ch);
            if (bmp[(c >> 6) as usize] & (1u64 << (c & 63))) == 0 {
                missing.push(ch);
            }
        }
        if astral.is_empty() {
            missing.extend(glyphs.range('\u{10000}'..).copied());
        } else {
            let mut astral_idx = 0usize;
            for &ch in glyphs.range('\u{10000}'..) {
                let c = u32::from(ch);
                while astral_idx < astral.len() && astral[astral_idx].1 < c {
                    astral_idx += 1;
                }
                if !(astral_idx < astral.len() && astral[astral_idx].0 <= c) {
                    missing.push(ch);
                }
            }
        }
    } else {
        for &ch in glyphs {
            let c = u32::from(ch);
            if (bmp[(c >> 6) as usize] & (1u64 << (c & 63))) == 0 {
                missing.push(ch);
            }
        }
    }
    missing
}

/// [`FontProvider`] backed by DirectWrite.
pub struct DWriteFontProvider {
    /// Custom/attached font folders (`FontSources::dirs`), searched *before* `system`.
    custom_paths: Vec<PathBuf>,
    custom: RefCell<Option<(Rc<ffi::Collection>, usize)>>,
    system: Option<Rc<ffi::Collection>>,
    /// Font files from `%LOCALAPPDATA%\Microsoft\Windows\Fonts`, scanned and loaded lazily on
    /// the first lookup that neither `custom` nor `system` can answer.
    user_fonts: bool,
    user_fonts_dir_override: Option<PathBuf>,
    user_paths: OnceCell<Vec<PathBuf>>,
    user: RefCell<Option<(Rc<ffi::Collection>, usize)>>,
    resolved: RefCell<HashMap<FontSpec, Option<Rc<Resolved>>>>,
}

impl std::fmt::Debug for DWriteFontProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DWriteFontProvider")
            .field("system", &self.system.is_some())
            .field("custom_paths", &self.custom_paths.len())
            .field("user_fonts", &self.user_fonts)
            .field("user_paths_scanned", &self.user_paths.get().is_some())
            .field("resolved", &self.resolved.borrow().len())
            .finish_non_exhaustive()
    }
}

/// `%LOCALAPPDATA%\Microsoft\Windows\Fonts`.
#[must_use]
pub fn user_fonts_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| {
        PathBuf::from(d)
            .join("Microsoft")
            .join("Windows")
            .join("Fonts")
    })
}

fn is_font_file(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        ["ttf", "otf", "ttc", "otc"]
            .iter()
            .any(|x| e.eq_ignore_ascii_case(x))
    })
}

fn font_files_in(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = rd
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_file() && is_font_file(p))
        .collect();
    files.sort();
    out.extend(files);
}

fn load_collection(
    cell: &RefCell<Option<(Rc<ffi::Collection>, usize)>>,
    paths: &[PathBuf],
) -> std::result::Result<Option<Rc<ffi::Collection>>, FontsDwriteError> {
    if let Some((col, _)) = cell.borrow().as_ref() {
        return Ok(Some(Rc::clone(col)));
    }
    if paths.is_empty() {
        return Ok(None);
    }
    let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
    let (col, count) = ffi::Collection::from_files(&refs)?;
    let rc = Rc::new(col);
    *cell.borrow_mut() = Some((Rc::clone(&rc), count));
    Ok(Some(rc))
}

impl DWriteFontProvider {
    /// System + user-installed fonts.
    ///
    /// # Errors
    /// Fails if DirectWrite cannot create the font collection.
    pub fn new() -> Result<Self, FontsDwriteError> {
        Self::with_sources(&FontSources::default())
    }

    /// System + user-installed fonts with `checkForUpdates = true` on the DirectWrite system
    /// font collection so newly installed or uninstalled fonts take effect immediately.
    ///
    /// # Errors
    /// Fails if DirectWrite cannot create the font collection.
    pub fn new_fresh() -> Result<Self, FontsDwriteError> {
        Self::with_sources_fresh(&FontSources::default())
    }

    /// Fonts from `sources`.
    ///
    /// # Errors
    /// Fails if DirectWrite cannot create the font collection.
    pub fn with_sources(sources: &FontSources) -> Result<Self, FontsDwriteError> {
        Self::with_sources_inner(sources, false)
    }

    /// Fonts from `sources` forcing a fresh DirectWrite system font collection check.
    ///
    /// # Errors
    /// Fails if DirectWrite cannot create the font collection.
    pub fn with_sources_fresh(sources: &FontSources) -> Result<Self, FontsDwriteError> {
        Self::with_sources_inner(sources, true)
    }

    fn with_sources_inner(
        sources: &FontSources,
        check_for_updates: bool,
    ) -> Result<Self, FontsDwriteError> {
        let mut custom_paths = Vec::new();
        for dir in &sources.dirs {
            font_files_in(dir, &mut custom_paths);
        }
        let system = if sources.system {
            let col = if check_for_updates {
                ffi::Collection::system_fresh()?
            } else {
                ffi::Collection::system()?
            };
            Some(Rc::new(col))
        } else {
            None
        };
        Ok(Self {
            custom_paths,
            custom: RefCell::new(None),
            system,
            user_fonts: sources.user_fonts,
            user_fonts_dir_override: None,
            user_paths: OnceCell::new(),
            user: RefCell::new(None),
            resolved: RefCell::new(HashMap::new()),
        })
    }

    fn custom(&self) -> Result<Option<Rc<ffi::Collection>>, FontsDwriteError> {
        load_collection(&self.custom, &self.custom_paths)
    }

    fn user(&self) -> Result<Option<Rc<ffi::Collection>>, FontsDwriteError> {
        if !self.user_fonts {
            return Ok(None);
        }
        let paths = self.user_paths.get_or_init(|| {
            let mut out = Vec::new();
            if let Some(dir) = self.user_fonts_dir_override.clone().or_else(user_fonts_dir) {
                font_files_in(&dir, &mut out);
            }
            out
        });
        load_collection(&self.user, paths)
    }

    /// Number of font files accepted from the user font folder and extra folders (loads them
    /// if that has not happened yet).
    #[must_use]
    pub fn extra_file_count(&self) -> usize {
        let _ = self.custom();
        let _ = self.user();
        let custom_n = self.custom.borrow().as_ref().map_or(0, |(_, n)| *n);
        let user_n = self.user.borrow().as_ref().map_or(0, |(_, n)| *n);
        custom_n + user_n
    }

    /// Sorted, deduplicated list of available font family names (custom dirs + system + user set).
    #[must_use]
    pub fn family_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        if let Ok(Some(c)) = self.custom() {
            names.extend(c.family_names());
        }
        if let Some(c) = self.system.as_ref() {
            names.extend(c.family_names());
        }
        if let Ok(Some(c)) = self.user() {
            names.extend(c.family_names());
        }
        dedup_sort_family_names(names)
    }

    /// Live disk-verified list of currently installed font family names (custom dirs + system +
    /// `%LOCALAPPDATA%\Microsoft\Windows\Fonts`), excluding `@`-prefixed vertical aliases and
    /// any family whose backing files no longer exist on disk.
    #[must_use]
    pub fn list_live_installed_families(&self) -> Vec<String> {
        let mut names = Vec::new();
        if !self.custom_paths.is_empty() {
            let live_custom: Vec<&Path> = self
                .custom_paths
                .iter()
                .map(PathBuf::as_path)
                .filter(|p| p.is_file())
                .collect();
            if !live_custom.is_empty()
                && let Ok((col, _)) = ffi::Collection::from_files(&live_custom)
            {
                names.extend(col.installed_family_names_on_disk());
            }
        }
        if let Some(c) = self.system.as_ref() {
            names.extend(c.installed_family_names_on_disk());
        }
        if self.user_fonts
            && let Some(dir) = self.user_fonts_dir_override.clone().or_else(user_fonts_dir)
        {
            let mut live_user = Vec::new();
            font_files_in(&dir, &mut live_user);
            if !live_user.is_empty() {
                let refs: Vec<&Path> = live_user.iter().map(PathBuf::as_path).collect();
                if let Ok((col, _)) = ffi::Collection::from_files(&refs) {
                    names.extend(col.installed_family_names_on_disk());
                }
            }
        }
        dedup_sort_family_names(names)
    }

    /// The face `spec` resolves to, or `None` if no font has that family name.
    #[must_use]
    pub fn matched_face(&self, spec: &FontSpec) -> Option<MatchedFace> {
        let r = self.resolve(spec)?;
        Some(MatchedFace {
            attrs: r.attrs,
            file: r.file.as_ref().map(|(p, idx)| (PathBuf::from(p), *idx)),
        })
    }

    fn ensure_resolved(&self, spec: &FontSpec) {
        if self.resolved.borrow().contains_key(spec) {
            return;
        }
        let outcome = self.resolve_uncached(spec).map(|opt| opt.map(Rc::new));
        cache_if_definitive(&mut self.resolved.borrow_mut(), spec, outcome);
    }

    fn resolve(&self, spec: &FontSpec) -> Option<Rc<Resolved>> {
        self.ensure_resolved(spec);
        self.resolved.borrow().get(spec).and_then(Clone::clone)
    }

    fn resolve_uncached(&self, spec: &FontSpec) -> Result<Option<Resolved>, FontsDwriteError> {
        let family = spec.family.trim();
        if family.is_empty() {
            return Ok(None);
        }
        let slant = if spec.italic {
            Slant::Italic
        } else {
            Slant::Normal
        };
        let mut last_err = None;
        let found = try_resolve_source(self.custom(), family, spec.weight, slant, &mut last_err)
            .or_else(|| {
                try_resolve_source(
                    Ok(self.system.as_ref().map(Rc::clone)),
                    family,
                    spec.weight,
                    slant,
                    &mut last_err,
                )
            })
            .or_else(|| try_resolve_source(self.user(), family, spec.weight, slant, &mut last_err));
        let Some((font, file, face)) = found else {
            if let Some(err) = last_err {
                return Err(err);
            }
            return Ok(None);
        };
        let attrs = font.attrs();
        let key = file
            .as_ref()
            .map(|(path, idx)| make_coverage_key(path, *idx));
        let coverage = coverage_for(&face, key.as_ref());
        Ok(Some(Resolved {
            font,
            attrs,
            file,
            coverage,
        }))
    }
}

type ResolvedLiveFace = (
    ffi::Font,
    Option<(String, u32)>,
    windows::Win32::Graphics::DirectWrite::IDWriteFontFace,
);

fn try_resolve_source(
    col: Result<Option<Rc<ffi::Collection>>, FontsDwriteError>,
    family: &str,
    weight: u16,
    slant: Slant,
    last_err: &mut Option<FontsDwriteError>,
) -> Option<ResolvedLiveFace> {
    match col {
        Ok(Some(c)) => match resolve_live_in_collection(&c, family, weight, slant) {
            Ok(res) => res,
            Err(err) => {
                *last_err = Some(err);
                None
            }
        },
        Ok(None) => None,
        Err(err) => {
            *last_err = Some(err);
            None
        }
    }
}

fn resolve_live_in_collection(
    collection: &ffi::Collection,
    family: &str,
    weight: u16,
    slant: Slant,
) -> Result<Option<ResolvedLiveFace>, FontsDwriteError> {
    let Some(font) = find_in(collection, family, weight, slant)? else {
        return Ok(None);
    };
    let (file, face) = match font.file_key_and_face() {
        Ok(pair) => pair,
        Err(err) if ffi::is_missing_font_file_error(&err) => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    if let Some((ref path, _)) = file
        && !Path::new(path).is_file()
    {
        return Ok(None);
    }
    Ok(Some((font, file, face)))
}

fn dedup_sort_family_names(names: Vec<String>) -> Vec<String> {
    let mut keyed: Vec<(String, String)> = names
        .into_iter()
        .filter(|s| !s.starts_with('@') && !s.trim().is_empty())
        .map(|s| (s.to_lowercase(), s))
        .collect();
    keyed.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    keyed.dedup_by(|a, b| a.0 == b.0);
    keyed.into_iter().map(|(_, s)| s).collect()
}

/// Pure helper filtering `(family_name, candidate_paths)` through `exists`, keeping only families
/// with at least one existing non-`@` file, deduplicated and sorted case-insensitively.
pub fn filter_existing_font_families<'a, I, P>(
    entries: I,
    mut exists: impl FnMut(&Path) -> bool,
) -> Vec<String>
where
    I: IntoIterator<Item = (&'a str, P)>,
    P: IntoIterator<Item = &'a Path>,
{
    let mut names = Vec::new();
    for (family, paths) in entries {
        if family.starts_with('@') || family.trim().is_empty() {
            continue;
        }
        if paths.into_iter().any(&mut exists) {
            names.push(family.to_owned());
        }
    }
    dedup_sort_family_names(names)
}

/// Looks `family` up as a WWS family, then by GDI family / full / PostScript name, and picks
/// the face with `GetFirstMatchingFont`.
fn find_in(
    c: &ffi::Collection,
    family: &str,
    weight: u16,
    slant: Slant,
) -> windows::core::Result<Option<ffi::Font>> {
    if let Some(fam) = c.find_family(family)? {
        Ok(Some(c.first_matching(fam, weight, slant)?))
    } else if let Some(sub) = c.by_other_name(family)? {
        Ok(Some(sub.first_matching(0, weight, slant)?))
    } else {
        Ok(None)
    }
}

fn cache_if_definitive<V, E>(
    map: &mut HashMap<FontSpec, Option<V>>,
    spec: &FontSpec,
    outcome: Result<Option<V>, E>,
) {
    if let Ok(resolved) = outcome {
        map.insert(spec.clone(), resolved);
    }
}

impl FontProvider for DWriteFontProvider {
    fn has_font(&self, spec: &FontSpec) -> bool {
        if let Some(entry) = self.resolved.borrow().get(spec) {
            return entry.is_some();
        }
        self.ensure_resolved(spec);
        self.resolved
            .borrow()
            .get(spec)
            .is_some_and(Option::is_some)
    }

    fn missing_glyphs(&self, spec: &FontSpec, glyphs: &BTreeSet<char>) -> Vec<char> {
        if glyphs.is_empty() {
            return Vec::new();
        }
        if let Some(entry) = self.resolved.borrow().get(spec) {
            return match entry {
                Some(r) => missing_glyphs_for_resolved(r, glyphs),
                None => glyphs.iter().copied().collect(),
            };
        }
        self.ensure_resolved(spec);
        let map = self.resolved.borrow();
        match map.get(spec) {
            Some(Some(r)) => missing_glyphs_for_resolved(r, glyphs),
            _ => glyphs.iter().copied().collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coverage_bitmap_and_astral_ranges() {
        let c = Coverage::from_ranges(&[
            (0x20, 0x7E),
            (0xA0, 0xFF),
            (0x3040, 0x309F),
            (0xFFF0, 0x1_0010),
            (0x1F600, 0x1F64F),
        ]);
        assert!(c.contains('A') && c.contains('~') && c.contains('ÿ') && c.contains('あ'));
        assert!(!c.contains('\u{7F}') && !c.contains('Ā') && !c.contains('漢'));
        assert!(c.contains('\u{FFFD}') && c.contains('\u{10005}') && c.contains('😀'));
        assert!(!c.contains('\u{10011}') && !c.contains('\u{1F650}'));
    }

    #[test]
    fn coverage_coalesces_overlapping_astral_and_skips_inverted() {
        let c = Coverage::from_ranges(&[
            (0x1_0000, 0x1_0100),
            (0x1_0010, 0x1_0020),
            (0x1_0101, 0x1_0120),
            (0x50, 0x20), // inverted: ignored
        ]);
        assert_eq!(c.astral, vec![(0x1_0000, 0x1_0120)]);
        assert!(c.contains('\u{10050}'));
        assert!(c.contains('\u{10110}'));
        assert!(!c.contains('A'));
    }

    #[test]
    fn ignorable_glyphs_cover_whitespace_and_format_chars() {
        assert!(is_ignorable_glyph(' '));
        assert!(is_ignorable_glyph('\u{200D}')); // ZWJ
        assert!(is_ignorable_glyph('\u{200C}')); // ZWNJ
        assert!(is_ignorable_glyph('\u{00AD}')); // soft hyphen
        assert!(is_ignorable_glyph('\u{FE0F}')); // variation selector
        assert!(!is_ignorable_glyph('A'));
    }

    #[test]
    fn no_astral_codepoints_are_ignorable() {
        for cp in 0x1_0000u32..=0x10_FFFF {
            if let Some(ch) = char::from_u32(cp) {
                assert!(!is_ignorable_glyph(ch), "astral U+{cp:X} was ignorable");
            }
        }
    }

    #[test]
    fn font_file_extensions() {
        assert!(is_font_file(Path::new("a.TTF")));
        assert!(is_font_file(Path::new("b.otc")));
        assert!(!is_font_file(Path::new("c.fon")));
        assert!(!is_font_file(Path::new("noext")));
    }

    #[test]
    fn a10_transient_dwrite_error_does_not_poison_resolution_cache() {
        let spec = FontSpec::new("TestFont", 400, false);
        let mut cache: HashMap<FontSpec, Option<u32>> = HashMap::new();
        cache_if_definitive(
            &mut cache,
            &spec,
            Err::<Option<u32>, &str>("transient COM failure"),
        );
        assert!(
            !cache.contains_key(&spec),
            "transient error must not latch None into resolved cache"
        );
        cache_if_definitive(&mut cache, &spec, Ok::<Option<u32>, &str>(Some(42)));
        assert_eq!(cache.get(&spec), Some(&Some(42)));

        let missing = FontSpec::new("DefinitelyAbsent", 400, false);
        cache_if_definitive(&mut cache, &missing, Ok::<Option<u32>, &str>(None));
        assert_eq!(cache.get(&missing), Some(&None));
    }

    #[test]
    fn w14_user_fonts_scan_is_deferred_until_user_fallback() {
        let dir = std::env::temp_dir().join(format!("hlouis-dwrite-lazy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");

        let mut provider = DWriteFontProvider::with_sources(&FontSources {
            system: true,
            user_fonts: true,
            dirs: Vec::new(),
        })
        .expect("DWriteFontProvider::with_sources");
        provider.user_fonts_dir_override = Some(dir.clone());

        assert!(
            provider.user_paths.get().is_none(),
            "constructor must defer user_fonts folder scan until needed"
        );
        // System font resolves without touching user_paths.
        assert!(provider.has_font(&FontSpec::new("Segoe UI", 400, false)));
        assert!(
            provider.user_paths.get().is_none(),
            "system font hit must not trigger lazy user_fonts scan"
        );
        // Unresolved font triggers lazy scan in `user()`.
        assert!(!provider.has_font(&FontSpec::new("DefinitelyMissingFont_W14_Lazy", 400, false)));
        assert!(
            provider.user_paths.get().is_some(),
            "fallback lookup must lazily initialize user_paths"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deleted_or_missing_font_file_is_immediately_excluded_from_live_families() {
        let dir =
            std::env::temp_dir().join(format!("hlouis-dwrite-disk-verify-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");

        let present = dir.join("present.ttf");
        let deleted = dir.join("deleted.ttf");
        std::fs::write(&present, b"fake").expect("write present");
        std::fs::write(&deleted, b"fake").expect("write deleted");

        let entries: [(&str, [&Path; 1]); 4] = [
            ("@Arial", [present.as_path()]),
            ("PresentFont", [present.as_path()]),
            ("DeletedFont", [deleted.as_path()]),
            ("presentfont", [present.as_path()]),
        ];
        let before = filter_existing_font_families(entries, Path::is_file);
        assert_eq!(
            before,
            vec!["DeletedFont".to_owned(), "PresentFont".to_owned()]
        );

        std::fs::remove_file(&deleted).expect("delete font file");
        let after = filter_existing_font_families(entries, Path::is_file);
        assert_eq!(after, vec!["PresentFont".to_owned()]);

        // Also test live DWrite Collection verification when a real Windows TTF is available.
        let win_arial = Path::new(r"C:\Windows\Fonts\arial.ttf");
        if win_arial.is_file() {
            let copied = dir.join("arial_copy.ttf");
            std::fs::copy(win_arial, &copied).expect("copy arial.ttf");
            let (col, count) = ffi::Collection::from_files(&[copied.as_path()]).expect("col");
            assert_eq!(count, 1);
            let live_before = col.installed_family_names_on_disk();
            assert!(
                live_before.iter().any(|f| f.eq_ignore_ascii_case("Arial")),
                "expected Arial while file exists, got {live_before:?}"
            );
            std::fs::remove_file(&copied).expect("remove copied font");
            let live_after = col.installed_family_names_on_disk();
            assert!(
                live_after.is_empty(),
                "deleted font file must be excluded immediately, got {live_after:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opus_37_live_families_include_win32_gdi_subfamilies_and_cjk_localized_names() {
        let provider = DWriteFontProvider::new().expect("system DirectWrite");
        let live = provider.list_live_installed_families();
        let has_ci = |target: &str| live.iter().any(|n| n.eq_ignore_ascii_case(target));

        // Standard Windows Win32/GDI split families under WWS `Arial` / `Segoe UI`:
        if Path::new(r"C:\Windows\Fonts\ariblk.ttf").is_file() {
            assert!(
                has_ci("Arial Black"),
                "missing Win32 GDI family Arial Black"
            );
        }
        if Path::new(r"C:\Windows\Fonts\ARIALN.TTF").is_file() {
            assert!(
                has_ci("Arial Narrow"),
                "missing Win32 GDI family Arial Narrow"
            );
        }
        if Path::new(r"C:\Windows\Fonts\seguisb.ttf").is_file() {
            assert!(
                has_ci("Segoe UI Semibold"),
                "missing Win32 GDI family Segoe UI Semibold"
            );
        }

        // Standard Windows CJK localized family names alongside en-us WWS names:
        if Path::new(r"C:\Windows\Fonts\YuGothR.ttc").is_file() {
            assert!(
                has_ci("Yu Gothic") && live.iter().any(|n| n == "游ゴシック"),
                "missing localized Yu Gothic name 游ゴシック"
            );
        }
        if Path::new(r"C:\Windows\Fonts\meiryo.ttc").is_file() {
            assert!(
                has_ci("Meiryo") && live.iter().any(|n| n == "メイリオ"),
                "missing localized Meiryo name メイリオ"
            );
        }
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
pub mod gdi_extents;
