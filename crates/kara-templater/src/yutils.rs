//! Pure-Rust implementation of the Aegisub `Yutils` helper library
//! (`Yutils.shape`, `Yutils.math`, `Yutils.ass`, `Yutils.utf8`, `Yutils.decode`).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use mlua::chunk::ChunkMode;
use mlua::{Function, Lua, MultiValue, Table, Value, Variadic};
use ttf_parser::{Face, GlyphId, OutlineBuilder};

const MAX_TEXT_SHAPE_BYTES: usize = 64 * 1024;
const MAX_SHAPE_VERTICES: usize = 500_000;

/// Font lookup & outline cache shared across `Yutils` calls in a VM (and cached system-wide).
#[derive(Default)]
struct SystemFontIndex {
    /// `(family_lower, bold, italic)` -> `Some((path, face_index))` or `None` negative cache hit.
    faces: HashMap<(String, u16, bool), Option<(PathBuf, u32)>>,
    loaded: HashMap<PathBuf, Arc<Vec<u8>>>,
}

static SYSTEM_FONT_INDEX: OnceLock<Mutex<SystemFontIndex>> = OnceLock::new();

fn system_font_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(windir) = std::env::var_os("WINDIR") {
        dirs.push(PathBuf::from(windir).join("Fonts"));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        dirs.push(
            PathBuf::from(local)
                .join("Microsoft")
                .join("Windows")
                .join("Fonts"),
        );
    }
    dirs.push(PathBuf::from("/usr/share/fonts"));
    dirs.push(PathBuf::from("/usr/local/share/fonts"));
    dirs
}

fn known_font_candidates(family_lower: &str, bold: bool, italic: bool) -> &'static [&'static str] {
    match (family_lower, bold, italic) {
        ("arial", false, false) => &["arial.ttf", "Arial.ttf"],
        ("arial", true, false) => &["arialbd.ttf", "Arialbd.ttf"],
        ("arial", false, true) => &["ariali.ttf", "Ariali.ttf"],
        ("arial", true, true) => &["arialbi.ttf", "Arialbi.ttf"],
        ("segoe ui", false, false) => &["segoeui.ttf", "SegoeUI.ttf"],
        ("segoe ui", true, false) => &["segoeuib.ttf", "SegoeUIB.ttf"],
        ("segoe ui", false, true) => &["segoeuii.ttf"],
        ("segoe ui", true, true) => &["segoeuiz.ttf"],
        ("verdana", false, false) => &["verdana.ttf"],
        ("verdana", true, false) => &["verdanab.ttf"],
        ("verdana", false, true) => &["verdanai.ttf"],
        ("verdana", true, true) => &["verdanaz.ttf"],
        ("tahoma", false, false) => &["tahoma.ttf"],
        ("tahoma", true, false) => &["tahomabd.ttf"],
        ("times new roman", false, false) => &["times.ttf", "Times.ttf"],
        ("times new roman", true, false) => &["timesbd.ttf"],
        ("times new roman", false, true) => &["timesi.ttf"],
        ("times new roman", true, true) => &["timesbi.ttf"],
        ("consolas", false, false) => &["consola.ttf"],
        ("consolas", true, false) => &["consolab.ttf"],
        ("consolas", false, true) => &["consolai.ttf"],
        ("consolas", true, true) => &["consolaz.ttf"],
        ("calibri", false, false) => &["calibri.ttf"],
        ("calibri", true, false) => &["calibrib.ttf"],
        ("calibri", false, true) => &["calibrii.ttf"],
        ("calibri", true, true) => &["calibriz.ttf"],
        ("comic sans ms", false, false) => &["comic.ttf"],
        ("comic sans ms", true, false) => &["comicbd.ttf"],
        ("trebuchet ms", false, false) => &["trebuc.ttf"],
        ("trebuchet ms", true, false) => &["trebucbd.ttf"],
        ("courier new", false, false) => &["cour.ttf"],
        ("courier new", true, false) => &["courbd.ttf"],
        ("georgia", false, false) => &["georgia.ttf"],
        ("impact", false, false) => &["impact.ttf"],
        ("dejavu sans", false, false) => &["DejaVuSans.ttf", "truetype/dejavu/DejaVuSans.ttf"],
        ("dejavu sans", true, false) => {
            &["DejaVuSans-Bold.ttf", "truetype/dejavu/DejaVuSans-Bold.ttf"]
        }
        ("liberation sans", false, false) => &[
            "LiberationSans-Regular.ttf",
            "truetype/liberation/LiberationSans-Regular.ttf",
        ],
        ("noto sans", false, false) => {
            &["NotoSans-Regular.ttf", "truetype/noto/NotoSans-Regular.ttf"]
        }
        _ => &[],
    }
}

#[cfg(windows)]
fn resolve_via_directwrite(clean: &str, weight: u16, italic: bool) -> Option<(PathBuf, u32)> {
    thread_local! {
        static DWRITE_PROVIDER: std::cell::RefCell<Option<fonts_dwrite::DWriteFontProvider>> =
            const { std::cell::RefCell::new(None) };
    }
    DWRITE_PROVIDER.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = fonts_dwrite::DWriteFontProvider::new().ok();
        }
        let provider = slot.as_ref()?;
        let spec = fonts::FontSpec::new(clean, weight, italic);
        provider.matched_face(&spec)?.file
    })
}

fn load_cached_path_uncontended(
    lock: &Mutex<SystemFontIndex>,
    path: PathBuf,
    face_idx: u32,
) -> Option<(Arc<Vec<u8>>, u32)> {
    if let Ok(guard) = lock.lock()
        && let Some(bytes) = guard.loaded.get(&path)
    {
        return Some((Arc::clone(bytes), face_idx));
    }
    let raw = std::fs::read(&path).ok()?;
    let arc = Arc::new(raw);
    if let Ok(mut guard) = lock.lock() {
        guard.loaded.insert(path, Arc::clone(&arc));
    }
    Some((arc, face_idx))
}

fn safe_font_family(family: &str) -> Option<&str> {
    let clean = family.trim().trim_start_matches('@');
    if clean.is_empty() || clean.contains(['/', '\\', ':', '\0']) || clean.contains("..") {
        return None;
    }
    let mut comps = std::path::Path::new(clean).components();
    match (comps.next(), comps.next()) {
        (Some(std::path::Component::Normal(_)), None) => Some(clean),
        _ => None,
    }
}

fn read_font_within_dir(
    dir: &std::path::Path,
    candidate: &std::path::Path,
) -> Option<(PathBuf, Vec<u8>)> {
    if !candidate.is_file() {
        return None;
    }
    let canon_dir = std::fs::canonicalize(dir).ok()?;
    let canon_p = std::fs::canonicalize(candidate).ok()?;
    if !canon_p.starts_with(&canon_dir) {
        return None;
    }
    let raw = std::fs::read(&canon_p).ok()?;
    Some((canon_p, raw))
}

const fn effective_font_weight(bold: bool, bold_weight: Option<i32>) -> u16 {
    match bold_weight {
        Some(w) if w >= 100 => {
            if w > 1000 {
                1000
            } else {
                #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
                {
                    w as u16
                }
            }
        }
        _ if bold => 700,
        _ => 400,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SystemFontProbeOrder {
    FilenameShortcutsFirst,
    DirectWriteFirst,
}

#[inline]
const fn system_font_probe_order(weight: u16) -> SystemFontProbeOrder {
    if weight == 400 || weight == 700 {
        SystemFontProbeOrder::FilenameShortcutsFirst
    } else {
        SystemFontProbeOrder::DirectWriteFirst
    }
}

fn probe_system_font_shortcuts(
    lock: &Mutex<SystemFontIndex>,
    clean: &str,
    fam_lower: &str,
    bold: bool,
    italic: bool,
    key: &(String, u16, bool),
) -> Option<(Arc<Vec<u8>>, u32)> {
    let dirs = system_font_dirs();
    for dir in &dirs {
        for cand in known_font_candidates(fam_lower, bold, italic) {
            let p = dir.join(cand);
            if let Some((canon_p, raw)) = read_font_within_dir(dir, &p) {
                let arc = Arc::new(raw);
                if let Ok(mut guard) = lock.lock() {
                    guard.loaded.insert(canon_p.clone(), Arc::clone(&arc));
                    guard.faces.insert(key.clone(), Some((canon_p, 0)));
                }
                return Some((arc, 0));
            }
        }
        if !bold && !italic {
            for ext in ["ttf", "otf", "ttc"] {
                let p = dir.join(format!("{clean}.{ext}"));
                if let Some((canon_p, raw)) = read_font_within_dir(dir, &p) {
                    let arc = Arc::new(raw);
                    if let Ok(mut guard) = lock.lock() {
                        guard.loaded.insert(canon_p.clone(), Arc::clone(&arc));
                        guard.faces.insert(key.clone(), Some((canon_p, 0)));
                    }
                    return Some((arc, 0));
                }
            }
        }
    }
    None
}

#[cfg(windows)]
fn probe_system_font_directwrite(
    lock: &Mutex<SystemFontIndex>,
    clean: &str,
    weight: u16,
    italic: bool,
    key: &(String, u16, bool),
) -> Option<(Arc<Vec<u8>>, u32)> {
    if let Some((path, face_idx)) = resolve_via_directwrite(clean, weight, italic)
        && path.is_file()
        && let Some((arc, idx)) = load_cached_path_uncontended(lock, path.clone(), face_idx)
    {
        if let Ok(mut guard) = lock.lock() {
            guard.faces.insert(key.clone(), Some((path, face_idx)));
        }
        return Some((arc, idx));
    }
    None
}

fn load_system_font(
    family: &str,
    bold: bool,
    bold_weight: Option<i32>,
    italic: bool,
) -> Option<(Arc<Vec<u8>>, u32)> {
    let clean = safe_font_family(family)?;
    let fam_lower = clean.to_ascii_lowercase();
    let weight = effective_font_weight(bold, bold_weight);
    let key = (fam_lower.clone(), weight, italic);
    let lock = SYSTEM_FONT_INDEX.get_or_init(|| Mutex::new(SystemFontIndex::default()));

    // Phase 1: fast in-memory lookup under brief lock; perform any disk I/O outside lock.
    {
        let guard = lock.lock().ok()?;
        if let Some(entry) = guard.faces.get(&key) {
            return match entry.clone() {
                Some((path, face_idx)) => {
                    drop(guard);
                    load_cached_path_uncontended(lock, path, face_idx)
                }
                None => None,
            };
        }
    }

    match system_font_probe_order(weight) {
        SystemFontProbeOrder::FilenameShortcutsFirst => {
            if let Some(hit) =
                probe_system_font_shortcuts(lock, clean, &fam_lower, bold, italic, &key)
            {
                return Some(hit);
            }
            #[cfg(windows)]
            if let Some(hit) = probe_system_font_directwrite(lock, clean, weight, italic, &key) {
                return Some(hit);
            }
        }
        SystemFontProbeOrder::DirectWriteFirst => {
            #[cfg(windows)]
            if let Some(hit) = probe_system_font_directwrite(lock, clean, weight, italic, &key) {
                return Some(hit);
            }
            if let Some(hit) =
                probe_system_font_shortcuts(lock, clean, &fam_lower, bold, italic, &key)
            {
                return Some(hit);
            }
        }
    }

    if let Ok(mut guard) = lock.lock() {
        guard.faces.insert(key, None);
    }
    None
}
type LazyFontCache = Mutex<HashMap<(String, u16, bool), Option<crate::FontFace>>>;

#[derive(Clone)]
struct YutilsFontStore {
    custom_fonts: Arc<HashMap<String, Vec<u8>>>,
    font_loader: Option<crate::FontFaceLoader>,
    loader_cache: Arc<LazyFontCache>,
}

impl YutilsFontStore {
    fn new(
        custom_fonts: Arc<HashMap<String, Vec<u8>>>,
        font_loader: Option<crate::FontFaceLoader>,
    ) -> Self {
        Self {
            custom_fonts,
            font_loader,
            loader_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn resolve_lazy_font(
        &self,
        family: &str,
        weight: u16,
        italic: bool,
    ) -> Option<crate::FontFace> {
        let loader = self.font_loader.as_ref()?;
        let fam_lower = family.trim().trim_start_matches('@').to_ascii_lowercase();
        if fam_lower.is_empty() {
            return None;
        }
        let key = (fam_lower.clone(), weight, italic);
        if let Ok(guard) = self.loader_cache.lock()
            && let Some(hit) = guard.get(&key)
        {
            return hit.clone();
        }
        let fetched_bytes = loader(&fam_lower, weight, italic);
        if let Ok(mut guard) = self.loader_cache.lock() {
            guard.insert(key, fetched_bytes.clone());
        }
        fetched_bytes
    }

    fn with_face<R>(
        &self,
        font_name: &str,
        bold: bool,
        bold_weight: Option<i32>,
        italic: bool,
        f: impl FnOnce(&Face<'_>) -> R,
    ) -> Option<R> {
        if let Some(bytes) = find_custom_font(&self.custom_fonts, font_name, bold, italic)
            && let Ok(face) = Face::parse(bytes, 0)
        {
            return Some(f(&face));
        }
        let weight = effective_font_weight(bold, bold_weight);
        if let Some((bytes, face_idx)) = self.resolve_lazy_font(font_name, weight, italic)
            && let Ok(face) = Face::parse(&bytes, face_idx)
        {
            return Some(f(&face));
        }
        if let Some((bytes, face_idx)) = load_system_font(font_name, bold, bold_weight, italic)
            && let Ok(face) = Face::parse(&bytes, face_idx)
        {
            return Some(f(&face));
        }
        None
    }
}

fn find_custom_font<'a>(
    custom: &'a HashMap<String, Vec<u8>>,
    family: &str,
    bold: bool,
    italic: bool,
) -> Option<&'a [u8]> {
    let clean = family.trim().trim_start_matches('@').to_ascii_lowercase();
    if let Some(b) = custom.get(&clean) {
        return Some(b.as_slice());
    }
    if bold && italic {
        let k = format!("{clean} bold italic");
        if let Some(b) = custom.get(&k) {
            return Some(b.as_slice());
        }
    }
    if bold {
        let k = format!("{clean} bold");
        if let Some(b) = custom.get(&k) {
            return Some(b.as_slice());
        }
    }
    if italic {
        let k = format!("{clean} italic");
        if let Some(b) = custom.get(&k) {
            return Some(b.as_slice());
        }
    }
    None
}

/// Formats a shape coordinate rounded cleanly (up to 2 decimal places, trailing zeros trimmed).
fn push_coord(out: &mut String, v: f64) {
    let v = if v.is_finite() { v } else { 0.0 };
    let r100 = (v * 100.0).round();
    let r = if r100 == 0.0 { 0.0 } else { r100 / 100.0 };
    if (r - r.round()).abs() < 1e-9 && r.abs() < 1e14 {
        #[allow(clippy::cast_possible_truncation)]
        let i = r.round() as i64;
        let _ = write!(out, "{i}");
        return;
    }
    let s = format!("{r:.2}");
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    if trimmed == "-0" || trimmed.is_empty() {
        out.push('0');
    } else {
        out.push_str(trimmed);
    }
}

struct AssOutlineBuilder<'a> {
    out: &'a mut String,
    cursor_x: f64,
    ascent: f64,
    scale_em: f64,
    scale_x: f64,
    scale_y: f64,
    last_x: f64,
    last_y: f64,
    last_cmd: u8,
}

impl AssOutlineBuilder<'_> {
    #[inline]
    fn tx(&self, x: f32) -> f64 {
        (self.cursor_x + f64::from(x) * self.scale_em) * self.scale_x
    }

    #[inline]
    fn ty(&self, y: f32) -> f64 {
        (self.ascent - f64::from(y)) * self.scale_em * self.scale_y
    }

    #[inline]
    fn push_space(&mut self) {
        if !self.out.is_empty() {
            self.out.push(' ');
        }
    }

    #[inline]
    fn push_xy(&mut self, x: f64, y: f64) {
        push_coord(self.out, x);
        self.out.push(' ');
        push_coord(self.out, y);
    }
}

impl OutlineBuilder for AssOutlineBuilder<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        let sx = self.tx(x);
        let sy = self.ty(y);
        self.push_space();
        self.out.push_str("m ");
        self.push_xy(sx, sy);
        self.last_x = sx;
        self.last_y = sy;
        self.last_cmd = b'm';
    }

    fn line_to(&mut self, x: f32, y: f32) {
        let sx = self.tx(x);
        let sy = self.ty(y);
        if self.last_cmd == b'l' {
            self.out.push(' ');
        } else {
            self.push_space();
            self.out.push_str("l ");
            self.last_cmd = b'l';
        }
        self.push_xy(sx, sy);
        self.last_x = sx;
        self.last_y = sy;
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        // Exact degree elevation from quadratic (P0, P1, P2) to cubic (P0, C1, C2, P2).
        let p0x = self.last_x;
        let p0y = self.last_y;
        let p1x = self.tx(x1);
        let p1y = self.ty(y1);
        let p2x = self.tx(x);
        let p2y = self.ty(y);
        let c1x = p0x + (2.0 / 3.0) * (p1x - p0x);
        let c1y = p0y + (2.0 / 3.0) * (p1y - p0y);
        let c2x = p2x + (2.0 / 3.0) * (p1x - p2x);
        let c2y = p2y + (2.0 / 3.0) * (p1y - p2y);
        if self.last_cmd == b'b' {
            self.out.push(' ');
        } else {
            self.push_space();
            self.out.push_str("b ");
            self.last_cmd = b'b';
        }
        self.push_xy(c1x, c1y);
        self.out.push(' ');
        self.push_xy(c2x, c2y);
        self.out.push(' ');
        self.push_xy(p2x, p2y);
        self.last_x = p2x;
        self.last_y = p2y;
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let c1x = self.tx(x1);
        let c1y = self.ty(y1);
        let c2x = self.tx(x2);
        let c2y = self.ty(y2);
        let p3x = self.tx(x);
        let p3y = self.ty(y);
        if self.last_cmd == b'b' {
            self.out.push(' ');
        } else {
            self.push_space();
            self.out.push_str("b ");
            self.last_cmd = b'b';
        }
        self.push_xy(c1x, c1y);
        self.out.push(' ');
        self.push_xy(c2x, c2y);
        self.out.push(' ');
        self.push_xy(p3x, p3y);
        self.last_x = p3x;
        self.last_y = p3y;
    }

    fn close(&mut self) {}
}

fn append_rect(out: &mut String, x0: f64, y0: f64, x1: f64, y1: f64) {
    if !out.is_empty() {
        out.push(' ');
    }
    out.push_str("m ");
    push_coord(out, x0);
    out.push(' ');
    push_coord(out, y0);
    out.push_str(" l ");
    push_coord(out, x1);
    out.push(' ');
    push_coord(out, y0);
    out.push(' ');
    push_coord(out, x1);
    out.push(' ');
    push_coord(out, y1);
    out.push(' ');
    push_coord(out, x0);
    out.push(' ');
    push_coord(out, y1);
}

#[derive(Debug, Clone, Copy)]
#[allow(clippy::struct_excessive_bools)]
struct FontSpec {
    bold: bool,
    bold_weight: Option<i32>,
    italic: bool,
    underline: bool,
    strikeout: bool,
    size: f64,
    xscale: f64,
    yscale: f64,
    spacing: f64,
}

fn text_to_shape_with_face(
    face: &Face<'_>,
    text: &str,
    spec: FontSpec,
) -> Result<String, mlua::Error> {
    if text.len() > MAX_TEXT_SHAPE_BYTES {
        return Err(mlua::Error::RuntimeError(format!(
            "Yutils text_to_shape input ({} bytes) exceeds limit {MAX_TEXT_SHAPE_BYTES}",
            text.len()
        )));
    }
    let size = spec.size.max(1.0);
    let scale_x = spec.xscale / 100.0;
    let scale_y = spec.yscale / 100.0;

    let (ascent, descent_pos) = if let Some(os2) = face.tables().os2 {
        let win_asc = f64::from(os2.windows_ascender());
        let win_desc = f64::from(-os2.windows_descender());
        if win_asc > 0.0 || win_desc > 0.0 {
            (win_asc, win_desc.max(0.0))
        } else {
            (
                f64::from(face.ascender()),
                f64::from(-face.descender()).max(0.0),
            )
        }
    } else {
        (
            f64::from(face.ascender()),
            f64::from(-face.descender()).max(0.0),
        )
    };
    let cell = ascent + descent_pos;
    let scale_em = if cell > 0.0 {
        size / cell
    } else {
        size / f64::from(face.units_per_em().max(1))
    };

    let mut out = String::with_capacity(text.len().saturating_mul(64).min(1024 * 1024));
    let mut cursor_x = 0.0;
    for ch in text.chars() {
        let gid = face.glyph_index(ch).unwrap_or(GlyphId(0));
        {
            let mut builder = AssOutlineBuilder {
                out: &mut out,
                cursor_x,
                ascent,
                scale_em,
                scale_x,
                scale_y,
                last_x: 0.0,
                last_y: 0.0,
                last_cmd: 0,
            };
            let _ = face.outline_glyph(gid, &mut builder);
        }
        let adv = f64::from(face.glyph_hor_advance(gid).unwrap_or(0));
        cursor_x += adv * scale_em + spec.spacing;
    }

    let total_w = cursor_x * scale_x;
    let total_h = (ascent + descent_pos) * scale_em * scale_y;
    let baseline = ascent * scale_em * scale_y;
    if total_w > 0.0 {
        let thick = (size * 0.06 * scale_y).max(0.5);
        if spec.underline {
            let y0 = (baseline + descent_pos * scale_em * scale_y * 0.25).min(total_h - thick);
            append_rect(&mut out, 0.0, y0, total_w, y0 + thick);
        }
        if spec.strikeout {
            let y0 = (baseline - ascent * scale_em * scale_y * 0.32).max(0.0);
            append_rect(&mut out, 0.0, y0, total_w, y0 + thick);
        }
    }
    Ok(out)
}

/// Clean geometric vector outline fallback used only when the requested font is absent on disk
/// (e.g., synthetic test font names in headless CI).
fn text_to_shape_fallback(text: &str, spec: FontSpec) -> Result<String, mlua::Error> {
    if text.len() > MAX_TEXT_SHAPE_BYTES {
        return Err(mlua::Error::RuntimeError(format!(
            "Yutils text_to_shape input ({} bytes) exceeds limit {MAX_TEXT_SHAPE_BYTES}",
            text.len()
        )));
    }
    let size = spec.size.max(1.0);
    let scale_x = spec.xscale / 100.0;
    let scale_y = spec.yscale / 100.0;
    let adv = size * 0.58;
    let height = size * scale_y;
    let top = size * 0.14 * scale_y;
    let bot = size * 0.84 * scale_y;

    let mut out = String::with_capacity(text.len().saturating_mul(64).min(1024 * 1024));
    let mut cursor_x = 0.0;
    for ch in text.chars() {
        if !ch.is_whitespace() {
            let x0 = (cursor_x + adv * 0.12) * scale_x;
            let x1 = (cursor_x + adv * 0.88) * scale_x;
            let stroke = (size * 0.09 * scale_x.min(scale_y)).max(0.5);
            let inner_x0 = x0 + stroke;
            let inner_x1 = x1 - stroke;
            let top_in = top + stroke;
            let bot_in = bot - stroke;
            append_rect(&mut out, x0, top, x1, bot);
            if inner_x1 > inner_x0 && bot_in > top_in {
                // Counter-wound inner cutout so glyphs form clean hollow outline boxes.
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str("m ");
                push_coord(&mut out, inner_x0);
                out.push(' ');
                push_coord(&mut out, top_in);
                out.push_str(" l ");
                push_coord(&mut out, inner_x0);
                out.push(' ');
                push_coord(&mut out, bot_in);
                out.push(' ');
                push_coord(&mut out, inner_x1);
                out.push(' ');
                push_coord(&mut out, bot_in);
                out.push(' ');
                push_coord(&mut out, inner_x1);
                out.push(' ');
                push_coord(&mut out, top_in);
            }
        }
        cursor_x += adv + spec.spacing;
    }

    let total_w = cursor_x * scale_x;
    if total_w > 0.0 {
        let thick = (size * 0.06 * scale_y).max(0.5);
        if spec.underline {
            let y0 = (bot + size * 0.06 * scale_y).min(height - thick);
            append_rect(&mut out, 0.0, y0, total_w, y0 + thick);
        }
        if spec.strikeout {
            let y0 = f64::midpoint(top, bot) - thick * 0.5;
            append_rect(&mut out, 0.0, y0, total_w, y0 + thick);
        }
    }
    Ok(out)
}

fn generate_text_shape(
    fonts: &YutilsFontStore,
    font_name: &str,
    text: &str,
    spec: FontSpec,
) -> Result<String, mlua::Error> {
    if text.len() > MAX_TEXT_SHAPE_BYTES {
        return Err(mlua::Error::RuntimeError(format!(
            "Yutils text_to_shape input ({} bytes) exceeds limit {MAX_TEXT_SHAPE_BYTES}",
            text.len()
        )));
    }
    if text.is_empty() {
        return Ok(String::new());
    }
    if let Some(res) = fonts.with_face(
        font_name,
        spec.bold,
        spec.bold_weight,
        spec.italic,
        |face| text_to_shape_with_face(face, text, spec),
    ) {
        return res;
    }
    text_to_shape_fallback(text, spec)
}

fn measure_with_face(face: &Face<'_>, text: &str, spec: FontSpec) -> (f64, f64, f64, f64) {
    let size = spec.size.max(1.0);
    let scale_x = spec.xscale / 100.0;
    let scale_y = spec.yscale / 100.0;
    let (ascent, descent_pos, ext_lead) = if let Some(os2) = face.tables().os2 {
        let win_asc = f64::from(os2.windows_ascender());
        let win_desc = f64::from(-os2.windows_descender());
        if win_asc > 0.0 || win_desc > 0.0 {
            let hhea_total = f64::from(face.ascender()) - f64::from(face.descender())
                + f64::from(face.line_gap());
            let gap = (hhea_total - (win_asc + win_desc)).max(0.0);
            (win_asc, win_desc.max(0.0), gap)
        } else {
            (
                f64::from(face.ascender()),
                f64::from(-face.descender()).max(0.0),
                f64::from(face.line_gap()).max(0.0),
            )
        }
    } else {
        (
            f64::from(face.ascender()),
            f64::from(-face.descender()).max(0.0),
            f64::from(face.line_gap()).max(0.0),
        )
    };
    let cell = ascent + descent_pos;
    let scale_em = if cell > 0.0 {
        size / cell
    } else {
        size / f64::from(face.units_per_em().max(1))
    };
    let mut cursor_x = 0.0;
    for ch in text.chars() {
        let gid = face.glyph_index(ch).unwrap_or(GlyphId(0));
        let adv = f64::from(face.glyph_hor_advance(gid).unwrap_or(0));
        cursor_x += adv * scale_em + spec.spacing;
    }
    (
        cursor_x * scale_x,
        (ascent + descent_pos) * scale_em * scale_y,
        descent_pos * scale_em * scale_y,
        ext_lead * scale_em * scale_y,
    )
}

// ===========================================================================
// ASS shape parser & geometry transformations
// ===========================================================================

#[derive(Debug, Clone, Copy)]
enum ShapeCmd {
    Move(f64, f64),
    Line(f64, f64),
    Bezier(f64, f64, f64, f64, f64, f64),
}

#[derive(Debug, Clone, Copy)]
enum ShapeToken {
    Cmd(u8),
    Num(f64),
    Skip,
}

fn tokenize_shape(shape: &str) -> Vec<ShapeToken> {
    let mut toks = Vec::new();
    for part in shape.split_whitespace() {
        let bytes = part.as_bytes();
        if bytes.len() == 1 && matches!(bytes[0], b'm' | b'n' | b'l' | b'b' | b's' | b'p' | b'c') {
            toks.push(ShapeToken::Cmd(bytes[0]));
        } else if let Ok(v) = part.parse::<f64>()
            && v.is_finite()
        {
            toks.push(ShapeToken::Num(v));
        } else {
            toks.push(ShapeToken::Skip);
        }
    }
    toks
}

fn parse_shape_cmds(shape: &str) -> Vec<ShapeCmd> {
    let toks = tokenize_shape(shape);
    let mut cmds = Vec::new();
    let mut cur_cmd = b'm';
    let mut i = 0usize;
    let take_num = |toks: &[ShapeToken], idx: &mut usize| -> Option<f64> {
        if let Some(ShapeToken::Num(v)) = toks.get(*idx) {
            *idx += 1;
            Some(*v)
        } else {
            None
        }
    };
    while i < toks.len() {
        match toks[i] {
            ShapeToken::Cmd(c) => {
                cur_cmd = c;
                i += 1;
            }
            ShapeToken::Num(_) => match cur_cmd {
                b'm' | b'n' => {
                    if let (Some(x), Some(y)) = (take_num(&toks, &mut i), take_num(&toks, &mut i)) {
                        cmds.push(ShapeCmd::Move(x, y));
                        cur_cmd = b'l';
                    } else {
                        i += 1;
                    }
                }
                b'l' | b's' | b'p' => {
                    if let (Some(x), Some(y)) = (take_num(&toks, &mut i), take_num(&toks, &mut i)) {
                        cmds.push(ShapeCmd::Line(x, y));
                    } else {
                        i += 1;
                    }
                }
                b'b' => {
                    let c1x = take_num(&toks, &mut i);
                    let c1y = take_num(&toks, &mut i);
                    let c2x = take_num(&toks, &mut i);
                    let c2y = take_num(&toks, &mut i);
                    let p3x = take_num(&toks, &mut i);
                    let p3y = take_num(&toks, &mut i);
                    if let (Some(x1), Some(y1), Some(x2), Some(y2), Some(x3), Some(y3)) =
                        (c1x, c1y, c2x, c2y, p3x, p3y)
                    {
                        cmds.push(ShapeCmd::Bezier(x1, y1, x2, y2, x3, y3));
                    } else {
                        break;
                    }
                }
                _ => i += 1,
            },
            ShapeToken::Skip => i += 1,
        }
    }
    cmds
}

fn format_cmds(cmds: &[ShapeCmd]) -> String {
    let mut out = String::with_capacity(cmds.len().saturating_mul(16).min(16 * 1024 * 1024));
    let mut prev_cmd = 0u8;
    for cmd in cmds {
        match *cmd {
            ShapeCmd::Move(x, y) => {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str("m ");
                push_coord(&mut out, x);
                out.push(' ');
                push_coord(&mut out, y);
                prev_cmd = b'm';
            }
            ShapeCmd::Line(x, y) => {
                if prev_cmd == b'l' {
                    out.push(' ');
                } else {
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    out.push_str("l ");
                    prev_cmd = b'l';
                }
                push_coord(&mut out, x);
                out.push(' ');
                push_coord(&mut out, y);
            }
            ShapeCmd::Bezier(x1, y1, x2, y2, x3, y3) => {
                if prev_cmd == b'b' {
                    out.push(' ');
                } else {
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    out.push_str("b ");
                    prev_cmd = b'b';
                }
                push_coord(&mut out, x1);
                out.push(' ');
                push_coord(&mut out, y1);
                out.push(' ');
                push_coord(&mut out, x2);
                out.push(' ');
                push_coord(&mut out, y2);
                out.push(' ');
                push_coord(&mut out, x3);
                out.push(' ');
                push_coord(&mut out, y3);
            }
        }
    }
    out
}

fn shape_bounding(shape: &str) -> Option<(f64, f64, f64, f64)> {
    let cmds = parse_shape_cmds(shape);
    if cmds.is_empty() {
        return None;
    }
    let mut x0 = f64::INFINITY;
    let mut y0 = f64::INFINITY;
    let mut x1 = f64::NEG_INFINITY;
    let mut y1 = f64::NEG_INFINITY;
    let mut update = |x: f64, y: f64| {
        x0 = x0.min(x);
        y0 = y0.min(y);
        x1 = x1.max(x);
        y1 = y1.max(y);
    };
    for cmd in cmds {
        match cmd {
            ShapeCmd::Move(x, y) | ShapeCmd::Line(x, y) => update(x, y),
            ShapeCmd::Bezier(c1x, c1y, c2x, c2y, p3x, p3y) => {
                update(c1x, c1y);
                update(c2x, c2y);
                update(p3x, p3y);
            }
        }
    }
    x0.is_finite().then_some((x0, y0, x1, y1))
}

#[allow(clippy::too_many_arguments)]
fn flatten_cubic_into(
    p0: (f64, f64),
    p1: (f64, f64),
    p2: (f64, f64),
    p3: (f64, f64),
    tol_sq: f64,
    depth: u8,
    max_vertices: usize,
    out: &mut Vec<ShapeCmd>,
) -> Result<(), mlua::Error> {
    let dx = p3.0 - p0.0;
    let dy = p3.1 - p0.1;
    let len_sq = dx * dx + dy * dy;
    let d1_sq = if len_sq < 1e-12 {
        (p1.0 - p0.0).powi(2) + (p1.1 - p0.1).powi(2)
    } else {
        let cross1 = (p1.0 - p0.0) * dy - (p1.1 - p0.1) * dx;
        (cross1 * cross1) / len_sq
    };
    let d2_sq = if len_sq < 1e-12 {
        (p2.0 - p3.0).powi(2) + (p2.1 - p3.1).powi(2)
    } else {
        let cross2 = (p2.0 - p0.0) * dy - (p2.1 - p0.1) * dx;
        (cross2 * cross2) / len_sq
    };

    if depth >= 10 || (d1_sq <= tol_sq && d2_sq <= tol_sq) {
        if out.len() >= max_vertices {
            return Err(mlua::Error::RuntimeError(format!(
                "Yutils shape vertex limit exceeded ({max_vertices})"
            )));
        }
        out.push(ShapeCmd::Line(p3.0, p3.1));
        return Ok(());
    }

    let m01 = (f64::midpoint(p0.0, p1.0), f64::midpoint(p0.1, p1.1));
    let m12 = (f64::midpoint(p1.0, p2.0), f64::midpoint(p1.1, p2.1));
    let m23 = (f64::midpoint(p2.0, p3.0), f64::midpoint(p2.1, p3.1));
    let q012 = (f64::midpoint(m01.0, m12.0), f64::midpoint(m01.1, m12.1));
    let q123 = (f64::midpoint(m12.0, m23.0), f64::midpoint(m12.1, m23.1));
    let mid = (f64::midpoint(q012.0, q123.0), f64::midpoint(q012.1, q123.1));

    flatten_cubic_into(p0, m01, q012, mid, tol_sq, depth + 1, max_vertices, out)?;
    flatten_cubic_into(mid, q123, m23, p3, tol_sq, depth + 1, max_vertices, out)
}

fn flatten_cmds(
    cmds: &[ShapeCmd],
    tolerance: f64,
    max_vertices: usize,
) -> Result<Vec<ShapeCmd>, mlua::Error> {
    if cmds.len() > max_vertices {
        return Err(mlua::Error::RuntimeError(format!(
            "Yutils shape vertex limit exceeded ({max_vertices})"
        )));
    }
    let tol_sq = if tolerance.is_finite() {
        tolerance.max(0.05).powi(2)
    } else {
        0.25
    };
    let mut out = Vec::with_capacity(cmds.len().saturating_mul(2).min(max_vertices));
    let mut cur = (0.0, 0.0);
    for &cmd in cmds {
        match cmd {
            ShapeCmd::Move(x, y) => {
                if out.len() >= max_vertices {
                    return Err(mlua::Error::RuntimeError(format!(
                        "Yutils shape vertex limit exceeded ({max_vertices})"
                    )));
                }
                cur = (x, y);
                out.push(ShapeCmd::Move(x, y));
            }
            ShapeCmd::Line(x, y) => {
                if out.len() >= max_vertices {
                    return Err(mlua::Error::RuntimeError(format!(
                        "Yutils shape vertex limit exceeded ({max_vertices})"
                    )));
                }
                cur = (x, y);
                out.push(ShapeCmd::Line(x, y));
            }
            ShapeCmd::Bezier(x1, y1, x2, y2, x3, y3) => {
                flatten_cubic_into(
                    cur,
                    (x1, y1),
                    (x2, y2),
                    (x3, y3),
                    tol_sq,
                    0,
                    max_vertices,
                    &mut out,
                )?;
                cur = (x3, y3);
            }
        }
    }
    Ok(out)
}

const MAX_SPLIT_VERTICES: usize = 1_000_000;

fn split_shape(shape: &str, max_len: f64) -> Result<String, mlua::Error> {
    let cmds = flatten_cmds(&parse_shape_cmds(shape), 0.5, MAX_SHAPE_VERTICES)?;
    if cmds.len() > MAX_SPLIT_VERTICES {
        return Err(mlua::Error::RuntimeError(format!(
            "Yutils.shape.split: vertex limit exceeded ({MAX_SPLIT_VERTICES})"
        )));
    }
    let max_d = if max_len.is_finite() {
        max_len.max(0.05)
    } else {
        0.05
    };
    let mut out = Vec::with_capacity(cmds.len().saturating_mul(2).min(MAX_SPLIT_VERTICES));
    let mut cur = (0.0, 0.0);
    for cmd in cmds {
        match cmd {
            ShapeCmd::Move(x, y) => {
                if !x.is_finite() || !y.is_finite() {
                    return Err(mlua::Error::RuntimeError(
                        "Yutils.shape.split: non-finite vertex coordinate".to_owned(),
                    ));
                }
                if out.len() >= MAX_SPLIT_VERTICES {
                    return Err(mlua::Error::RuntimeError(format!(
                        "Yutils.shape.split: vertex limit exceeded ({MAX_SPLIT_VERTICES})"
                    )));
                }
                cur = (x, y);
                out.push(ShapeCmd::Move(x, y));
            }
            ShapeCmd::Line(x, y) => {
                if !x.is_finite() || !y.is_finite() {
                    return Err(mlua::Error::RuntimeError(
                        "Yutils.shape.split: non-finite vertex coordinate".to_owned(),
                    ));
                }
                let dx = x - cur.0;
                let dy = y - cur.1;
                let dist = dx.hypot(dy);
                if !dist.is_finite() {
                    return Err(mlua::Error::RuntimeError(
                        "Yutils.shape.split: segment distance is not finite".to_owned(),
                    ));
                }
                if dist > max_d {
                    let remaining = MAX_SPLIT_VERTICES.saturating_sub(out.len());
                    #[allow(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        clippy::cast_precision_loss
                    )]
                    let f_steps = (dist / max_d).ceil().max(1.0);
                    #[allow(clippy::cast_precision_loss)]
                    if !f_steps.is_finite() || f_steps > (remaining as f64) {
                        return Err(mlua::Error::RuntimeError(format!(
                            "Yutils.shape.split: vertex limit exceeded ({MAX_SPLIT_VERTICES})"
                        )));
                    }
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let steps = (f_steps as usize).max(1);
                    out.reserve(steps);
                    for k in 1..=steps {
                        #[allow(clippy::cast_precision_loss)]
                        let t = (k as f64) / f_steps;
                        out.push(ShapeCmd::Line(cur.0 + dx * t, cur.1 + dy * t));
                    }
                } else {
                    if out.len() >= MAX_SPLIT_VERTICES {
                        return Err(mlua::Error::RuntimeError(format!(
                            "Yutils.shape.split: vertex limit exceeded ({MAX_SPLIT_VERTICES})"
                        )));
                    }
                    out.push(ShapeCmd::Line(x, y));
                }
                cur = (x, y);
            }
            ShapeCmd::Bezier(..) => {}
        }
    }
    Ok(format_cmds(&out))
}

#[allow(clippy::too_many_lines)]
fn shape_to_outline(
    shape: &str,
    wx: f64,
    wy: f64,
    mode: &str,
    max_vertices: usize,
) -> Result<String, mlua::Error> {
    let flat = flatten_cmds(&parse_shape_cmds(shape), 0.5, max_vertices)?;
    let mut contours: Vec<Vec<(f64, f64)>> = Vec::new();
    for cmd in flat {
        match cmd {
            ShapeCmd::Move(x, y) => {
                contours.push(vec![(x, y)]);
            }
            ShapeCmd::Line(x, y) => {
                if let Some(last) = contours.last_mut() {
                    if let Some(&(px, py)) = last.last()
                        && (x - px).hypot(y - py) > 1e-6
                    {
                        last.push((x, y));
                    }
                } else {
                    contours.push(vec![(x, y)]);
                }
            }
            ShapeCmd::Bezier(..) => {}
        }
    }

    let mut out = Vec::new();
    let miter_limit = if mode.eq_ignore_ascii_case("bevel") {
        1.0
    } else {
        4.0
    };

    for mut pts in contours {
        if pts.is_empty() {
            continue;
        }
        if pts.len() >= 2
            && let (Some(&first), Some(&last)) = (pts.first(), pts.last())
            && (first.0 - last.0).hypot(first.1 - last.1) < 1e-4
        {
            pts.pop();
        }
        let n = pts.len();
        let added = if n <= 2 { 4 } else { n.saturating_mul(2) };
        if out.len().saturating_add(added) > max_vertices {
            return Err(mlua::Error::RuntimeError(format!(
                "Yutils shape.to_outline vertex limit exceeded ({max_vertices})"
            )));
        }
        if n == 1 {
            let (x, y) = pts[0];
            out.push(ShapeCmd::Move(x - wx, y - wy));
            out.push(ShapeCmd::Line(x + wx, y - wy));
            out.push(ShapeCmd::Line(x + wx, y + wy));
            out.push(ShapeCmd::Line(x - wx, y + wy));
            continue;
        }
        if n == 2 {
            let (x0, y0) = pts[0];
            let (x1, y1) = pts[1];
            let dx = x1 - x0;
            let dy = y1 - y0;
            let len = dx.hypot(dy).max(1e-9);
            let nx = -dy / len * wx;
            let ny = dx / len * wy;
            out.push(ShapeCmd::Move(x0 + nx, y0 + ny));
            out.push(ShapeCmd::Line(x1 + nx, y1 + ny));
            out.push(ShapeCmd::Line(x1 - nx, y1 - ny));
            out.push(ShapeCmd::Line(x0 - nx, y0 - ny));
            continue;
        }

        // Closed polygon ring: determine orientation via signed shoelace area.
        let mut area2 = 0.0;
        for i in 0..n {
            let (x0, y0) = pts[i];
            let (x1, y1) = pts[(i + 1) % n];
            area2 += x0 * y1 - x1 * y0;
        }
        // Normal pointing outward from the polygon contour.
        let sign = if area2 >= 0.0 { 1.0 } else { -1.0 };

        let mut outer = Vec::with_capacity(n);
        let mut inner = Vec::with_capacity(n);
        for i in 0..n {
            let p_prev = pts[(i + n - 1) % n];
            let p_cur = pts[i];
            let p_next = pts[(i + 1) % n];

            let mut e1x = p_cur.0 - p_prev.0;
            let mut e1y = p_cur.1 - p_prev.1;
            let l1 = e1x.hypot(e1y).max(1e-9);
            e1x /= l1;
            e1y /= l1;

            let mut e2x = p_next.0 - p_cur.0;
            let mut e2y = p_next.1 - p_cur.1;
            let l2 = e2x.hypot(e2y).max(1e-9);
            e2x /= l2;
            e2y /= l2;

            // Outward unit normals for e1 and e2.
            let n1x = sign * e1y;
            let n1y = -sign * e1x;
            let n2x = sign * e2y;
            let n2y = -sign * e2x;

            let mut mx = n1x + n2x;
            let mut my = n1y + n2y;
            let mlen = mx.hypot(my);
            let (ox, oy) = if mlen < 1e-6 {
                (n1x * wx, n1y * wy)
            } else {
                mx /= mlen;
                my /= mlen;
                let dot = (mx * n1x + my * n1y).abs().max(1.0 / miter_limit);
                let scale = (1.0 / dot).min(miter_limit);
                (mx * scale * wx, my * scale * wy)
            };

            outer.push((p_cur.0 + ox, p_cur.1 + oy));
            inner.push((p_cur.0 - ox, p_cur.1 - oy));
        }

        if let Some(&(fx, fy)) = outer.first() {
            out.push(ShapeCmd::Move(fx, fy));
            for &(x, y) in &outer[1..] {
                out.push(ShapeCmd::Line(x, y));
            }
        }
        if let Some(&(fx, fy)) = inner.last() {
            out.push(ShapeCmd::Move(fx, fy));
            for &(x, y) in inner.iter().rev().skip(1) {
                out.push(ShapeCmd::Line(x, y));
            }
        }
    }
    Ok(format_cmds(&out))
}

#[inline]
const fn ass_bold_is_on(weight: i32) -> bool {
    weight < 0 || weight == 1 || weight >= 700
}

fn parse_bold_weight_val(val: &Value) -> Option<i32> {
    match *val {
        Value::Boolean(b) => Some(if b { -1 } else { 0 }),
        Value::Integer(n) =>
        {
            #[allow(clippy::cast_possible_truncation)]
            Some(n.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32)
        }
        Value::Number(f) if f.is_finite() =>
        {
            #[allow(clippy::cast_possible_truncation)]
            Some(f.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32)
        }
        _ => None,
    }
}

fn read_bold_from_table(tbl: &Table) -> (bool, Option<i32>) {
    let Ok(v) = tbl.get::<Value>("bold") else {
        return (false, None);
    };
    if let Value::Boolean(b) = v {
        if let Ok(rw) = tbl.get::<Value>("__bold_weight")
            && let Some(w) = parse_bold_weight_val(&rw)
            && b == ass_bold_is_on(w)
        {
            return (b, Some(w));
        }
        (b, Some(if b { -1 } else { 0 }))
    } else {
        let w = parse_bold_weight_val(&v);
        (w.is_some_and(ass_bold_is_on), w)
    }
}

fn parse_bool_or_num(val: &Value) -> bool {
    match *val {
        Value::Boolean(b) => b,
        Value::Integer(n) => n != 0,
        Value::Number(n) => n != 0.0,
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_font_spec_and_name(
    font_arg: &Value,
    bold: Option<&Value>,
    italic: Option<&Value>,
    underline: Option<&Value>,
    strikeout: Option<&Value>,
    size: Option<f64>,
    xscale: Option<f64>,
    yscale: Option<f64>,
    spacing: Option<f64>,
) -> (String, FontSpec) {
    if let Value::Table(tbl) = font_arg {
        let name = tbl
            .raw_get::<String>("fontname")
            .unwrap_or_else(|_| "Arial".to_owned());
        let (tbl_bold, tbl_bold_weight) = read_bold_from_table(tbl);
        let tbl_italic = tbl
            .raw_get::<Value>("italic")
            .is_ok_and(|v| parse_bool_or_num(&v));
        let tbl_ul = tbl
            .raw_get::<Value>("underline")
            .is_ok_and(|v| parse_bool_or_num(&v));
        let tbl_so = tbl
            .raw_get::<Value>("strikeout")
            .is_ok_and(|v| parse_bool_or_num(&v));
        let tbl_size = tbl.raw_get::<f64>("fontsize").unwrap_or(48.0);
        let tbl_scale_x = tbl.raw_get::<f64>("scale_x").unwrap_or(100.0);
        let tbl_scale_y = tbl.raw_get::<f64>("scale_y").unwrap_or(100.0);
        let tbl_spacing = tbl.raw_get::<f64>("spacing").unwrap_or(0.0);
        return (
            name,
            FontSpec {
                bold: bold
                    .and_then(parse_bold_weight_val)
                    .map_or(tbl_bold, ass_bold_is_on),
                bold_weight: bold.and_then(parse_bold_weight_val).or(tbl_bold_weight),
                italic: italic.map_or(tbl_italic, parse_bool_or_num),
                underline: underline.map_or(tbl_ul, parse_bool_or_num),
                strikeout: strikeout.map_or(tbl_so, parse_bool_or_num),
                size: size.unwrap_or(tbl_size),
                xscale: xscale.unwrap_or(tbl_scale_x),
                yscale: yscale.unwrap_or(tbl_scale_y),
                spacing: spacing.unwrap_or(tbl_spacing),
            },
        );
    }

    let name = match font_arg {
        Value::String(s) => s
            .to_str()
            .map_or_else(|_| "Arial".to_owned(), |st| st.to_owned()),
        _ => "Arial".to_owned(),
    };
    (
        name,
        FontSpec {
            bold: bold
                .and_then(parse_bold_weight_val)
                .is_some_and(ass_bold_is_on),
            bold_weight: bold.and_then(parse_bold_weight_val),
            italic: italic.is_some_and(parse_bool_or_num),
            underline: underline.is_some_and(parse_bool_or_num),
            strikeout: strikeout.is_some_and(parse_bool_or_num),
            size: size.unwrap_or(48.0),
            xscale: xscale.unwrap_or(100.0),
            yscale: yscale.unwrap_or(100.0),
            spacing: spacing.unwrap_or(0.0),
        },
    )
}

const PURE_LUA_YUTILS_HELPERS: &str = r#"
do
    local _floor = math.floor
    local _cos = math.cos
    local _sin = math.sin
    local _rad = math.rad
    local _deg = math.deg
    local _acos = math.acos
    local _sqrt = math.sqrt
    local _abs = math.abs
    local _ceil = math.ceil
    local _tan = math.tan
    local _random = math.random
    local _format = string.format
    local _match = string.match
    local _tonumber = tonumber

    local function _trim_num(val, min, max)
        if val < min then return min elseif val > max then return max else return val end
    end

    local function _mat_mul(a, b)
        local r = {}
        for row = 0, 3 do
            local r4 = row * 4
            for col = 1, 4 do
                r[r4 + col] =
                    a[r4 + 1] * b[col] +
                    a[r4 + 2] * b[4 + col] +
                    a[r4 + 3] * b[8 + col] +
                    a[r4 + 4] * b[12 + col]
            end
        end
        return r
    end

    local function _mat_invert(m)
        local inv = {}
        inv[1] = m[6]*m[11]*m[16] - m[6]*m[12]*m[15] - m[10]*m[7]*m[16] + m[10]*m[8]*m[15] + m[14]*m[7]*m[12] - m[14]*m[8]*m[11]
        inv[5] = -m[5]*m[11]*m[16] + m[5]*m[12]*m[15] + m[9]*m[7]*m[16] - m[9]*m[8]*m[15] - m[13]*m[7]*m[12] + m[13]*m[8]*m[11]
        inv[9] = m[5]*m[10]*m[16] - m[5]*m[12]*m[14] - m[9]*m[6]*m[16] + m[9]*m[8]*m[14] + m[13]*m[6]*m[12] - m[13]*m[8]*m[10]
        inv[13] = -m[5]*m[10]*m[15] + m[5]*m[11]*m[14] + m[9]*m[6]*m[15] - m[9]*m[7]*m[14] - m[13]*m[6]*m[11] + m[13]*m[7]*m[10]
        inv[2] = -m[2]*m[11]*m[16] + m[2]*m[12]*m[15] + m[10]*m[3]*m[16] - m[10]*m[4]*m[15] - m[14]*m[3]*m[12] + m[14]*m[4]*m[11]
        inv[6] = m[1]*m[11]*m[16] - m[1]*m[12]*m[15] - m[9]*m[3]*m[16] + m[9]*m[4]*m[15] + m[13]*m[3]*m[12] - m[13]*m[4]*m[11]
        inv[10] = -m[1]*m[10]*m[16] + m[1]*m[12]*m[14] + m[9]*m[2]*m[16] - m[9]*m[4]*m[14] - m[13]*m[2]*m[12] + m[13]*m[4]*m[10]
        inv[14] = m[1]*m[10]*m[15] - m[1]*m[11]*m[14] - m[9]*m[2]*m[15] + m[9]*m[3]*m[14] + m[13]*m[2]*m[11] - m[13]*m[3]*m[10]
        inv[3] = m[2]*m[7]*m[16] - m[2]*m[8]*m[15] - m[6]*m[3]*m[16] + m[6]*m[4]*m[15] + m[14]*m[3]*m[8] - m[14]*m[4]*m[7]
        inv[7] = -m[1]*m[7]*m[16] + m[1]*m[8]*m[15] + m[5]*m[3]*m[16] - m[5]*m[4]*m[15] - m[13]*m[3]*m[8] + m[13]*m[4]*m[7]
        inv[11] = m[1]*m[6]*m[16] - m[1]*m[8]*m[14] - m[5]*m[2]*m[16] + m[5]*m[4]*m[14] + m[13]*m[2]*m[8] - m[13]*m[4]*m[6]
        inv[15] = -m[1]*m[6]*m[15] + m[1]*m[7]*m[14] + m[5]*m[2]*m[15] - m[5]*m[3]*m[14] - m[13]*m[2]*m[7] + m[13]*m[3]*m[6]
        inv[4] = -m[2]*m[7]*m[12] + m[2]*m[8]*m[11] + m[6]*m[3]*m[12] - m[6]*m[4]*m[11] - m[10]*m[3]*m[8] + m[10]*m[4]*m[7]
        inv[8] = m[1]*m[7]*m[12] - m[1]*m[8]*m[11] - m[5]*m[3]*m[12] + m[5]*m[4]*m[11] + m[9]*m[3]*m[8] - m[9]*m[4]*m[7]
        inv[12] = -m[1]*m[6]*m[12] + m[1]*m[8]*m[10] + m[5]*m[2]*m[12] - m[5]*m[4]*m[10] - m[9]*m[2]*m[8] + m[9]*m[4]*m[6]
        inv[16] = m[1]*m[6]*m[11] - m[1]*m[7]*m[10] - m[5]*m[2]*m[11] + m[5]*m[3]*m[10] + m[9]*m[2]*m[7] - m[9]*m[3]*m[6]
        local det = m[1]*inv[1] + m[2]*inv[5] + m[3]*inv[9] + m[4]*inv[13]
        if det == 0 then return nil end
        local inv_det = 1 / det
        for i = 1, 16 do inv[i] = inv[i] * inv_det end
        return inv
    end

    local function create_matrix(init)
        local data = {
            1, 0, 0, 0,
            0, 1, 0, 0,
            0, 0, 1, 0,
            0, 0, 0, 1,
        }
        if type(init) == "table" then
            for i = 1, 16 do
                if type(init[i]) == "number" then data[i] = init[i] end
            end
        end
        local mat = { data = data }
        function mat.get_data(a)
            local copy = {}
            for i = 1, 16 do copy[i] = mat.data[i] end
            return copy
        end
        function mat.identity(a)
            mat.data = {1,0,0,0, 0,1,0,0, 0,0,1,0, 0,0,0,1}
            return mat
        end
        function mat.multiply(a, b)
            local arg = (a == mat) and b or a
            local mb = type(arg) == "table" and (arg.data or arg) or nil
            if mb then mat.data = _mat_mul(mat.data, mb) end
            return mat
        end
        function mat.translate(a, b, c, d)
            local x, y, z
            if a == mat then x, y, z = b, c, d else x, y, z = a, b, c end
            local t = {
                1, 0, 0, x or 0,
                0, 1, 0, y or 0,
                0, 0, 1, z or 0,
                0, 0, 0, 1,
            }
            mat.data = _mat_mul(mat.data, t)
            return mat
        end
        function mat.scale(a, b, c, d)
            local x, y, z
            if a == mat then x, y, z = b, c, d else x, y, z = a, b, c end
            local sx = x or 1
            local t = {
                sx, 0, 0, 0,
                0, y or 1, 0, 0,
                0, 0, z or 1, 0,
                0, 0, 0, 1,
            }
            mat.data = _mat_mul(mat.data, t)
            return mat
        end
        function mat.rotate(a, b, c)
            local axis, angle
            if a == mat then axis, angle = b, c else axis, angle = a, b end
            local r = _rad(angle or 0)
            local cs, sn = _cos(r), _sin(r)
            local t
            if axis == "x" then
                t = {1,0,0,0, 0,cs,-sn,0, 0,sn,cs,0, 0,0,0,1}
            elseif axis == "y" then
                t = {cs,0,sn,0, 0,1,0,0, -sn,0,cs,0, 0,0,0,1}
            else
                t = {cs,-sn,0,0, sn,cs,0,0, 0,0,1,0, 0,0,0,1}
            end
            mat.data = _mat_mul(mat.data, t)
            return mat
        end
        function mat.inverse()
            local inv = _mat_invert(mat.data)
            if inv then mat.data = inv end
            return mat
        end
        function mat.transform(a, b, c, d, e)
            local x, y, z, w
            if a == mat then x, y, z, w = b, c, d, e else x, y, z, w = a, b, c, d end
            local md = mat.data
            local vx, vy, vz, vw = x or 0, y or 0, z or 0, w or 1
            return
                md[1]*vx + md[2]*vy + md[3]*vz + md[4]*vw,
                md[5]*vx + md[6]*vy + md[7]*vz + md[8]*vw,
                md[9]*vx + md[10]*vy + md[11]*vz + md[12]*vw,
                md[13]*vx + md[14]*vy + md[15]*vz + md[16]*vw
        end
        return mat
    end

    Yutils.math = {
        create_matrix = create_matrix,
        bezier = function(pct, pts)
            local n = #pts
            if n == 0 then return {0, 0} end
            local dim = #pts[1]
            local work = {}
            for i = 1, n do
                local p = {}
                for k = 1, dim do p[k] = pts[i][k] or 0 end
                work[i] = p
            end
            for r = 1, n - 1 do
                for i = 1, n - r do
                    for k = 1, dim do
                        work[i][k] = (1 - pct) * work[i][k] + pct * work[i + 1][k]
                    end
                end
            end
            return work[1]
        end,
        degree = function(v1, v2, x2, y2)
            local ax, ay, az, bx, by, bz
            if type(v1) == "table" and type(v2) == "table" then
                ax, ay, az = v1[1] or 0, v1[2] or 0, v1[3] or 0
                bx, by, bz = v2[1] or 0, v2[2] or 0, v2[3] or 0
            else
                ax, ay, az = v1 or 0, v2 or 0, 0
                bx, by, bz = x2 or 0, y2 or 0, 0
            end
            local la = _sqrt(ax*ax + ay*ay + az*az)
            local lb = _sqrt(bx*bx + by*by + bz*bz)
            if la == 0 or lb == 0 then return 0 end
            local cos_v = _trim_num((ax*bx + ay*by + az*bz) / (la * lb), -1, 1)
            return _deg(_acos(cos_v))
        end,
        distance = function(x, y, z, y2)
            if y2 ~= nil then
                return _sqrt((z - x)^2 + (y2 - y)^2)
            end
            local dz = z or 0
            return _sqrt(x*x + y*y + dz*dz)
        end,
        arc_curve = function(x, y, cx, cy, angle)
            local curves = {}
            if angle == 0 then return curves end
            local segs = _ceil(_abs(angle) / 90)
            local step_deg = angle / segs
            local rx = x - cx
            local ry = y - cy
            for s = 1, segs do
                local phi = _rad(step_deg)
                local k = (4 / 3) * _tan(phi / 4)
                local c1x = cx + rx - k * ry
                local c1y = cy + ry + k * rx
                local cphi, sphi = _cos(phi), _sin(phi)
                local nrx = rx * cphi - ry * sphi
                local nry = rx * sphi + ry * cphi
                local ex = cx + nrx
                local ey = cy + nry
                local c2x = ex + k * nry
                local c2y = ey - k * nrx
                curves[s] = {c1x, c1y, c2x, c2y, ex, ey}
                rx, ry = nrx, nry
            end
            return curves
        end,
        randomsteps = function(min, max, step)
            if max < min then min, max = max, min end
            if not step or step <= 0 then return min end
            local steps = _floor((max - min) / step)
            if steps <= 0 then return min end
            return min + _random(0, steps) * step
        end,
        round = function(val, dec)
            local mult = 10 ^ (dec or 0)
            return _floor(val * mult + 0.5) / mult
        end,
        trim = _trim_num,
        ortho = function(v1, v2)
            local ax, ay, az = v1[1] or 0, v1[2] or 0, v1[3] or 0
            local bx, by, bz = v2[1] or 0, v2[2] or 0, v2[3] or 0
            return {ay*bz - az*by, az*bx - ax*bz, ax*by - ay*bx}
        end,
        stretch = function(v, len)
            local ax, ay, az = v[1] or 0, v[2] or 0, v[3] or 0
            local cur = _sqrt(ax*ax + ay*ay + az*az)
            if cur == 0 then return {0, 0, 0} end
            local s = len / cur
            if v[3] ~= nil then return {ax*s, ay*s, az*s} end
            return {ax*s, ay*s}
        end,
    }

    local function _parse_ca(c)
        if type(c) ~= "string" then return nil end
        local a, b, g, r = _match(c, "^&[Hh](%x%x)(%x%x)(%x%x)(%x%x)&?$")
        if r then
            return _tonumber(r, 16), _tonumber(g, 16), _tonumber(b, 16), _tonumber(a, 16), 4
        end
        local b6, g6, r6 = _match(c, "^&[Hh](%x%x)(%x%x)(%x%x)&?$")
        if r6 then
            return _tonumber(r6, 16), _tonumber(g6, 16), _tonumber(b6, 16), nil, 3
        end
        local a1 = _match(c, "^&[Hh](%x%x)&?$")
        if a1 then
            return _tonumber(a1, 16), nil, nil, nil, 1
        end
        return nil
    end

    Yutils.ass = {
        convert_coloralpha = function(a, b, c, d)
            if type(a) == "string" then
                local r, g, bl, al, kind = _parse_ca(a)
                if kind == 4 then return r, g, bl, al
                elseif kind == 3 then return r, g, bl
                elseif kind == 1 then return r
                end
                return nil
            elseif type(a) == "number" and b == nil then
                return _format("&H%02X&", _floor(_trim_num(a, 0, 255) + 0.5))
            elseif type(a) == "number" and type(b) == "number" and type(c) == "number" then
                local r = _floor(_trim_num(a, 0, 255) + 0.5)
                local g = _floor(_trim_num(b, 0, 255) + 0.5)
                local bl = _floor(_trim_num(c, 0, 255) + 0.5)
                if type(d) == "number" then
                    local al = _floor(_trim_num(d, 0, 255) + 0.5)
                    return _format("&H%02X%02X%02X%02X", al, bl, g, r)
                end
                return _format("&H%02X%02X%02X&", bl, g, r)
            end
            return nil
        end,
        interpolate_coloralpha = function(pct, ca1, ca2)
            local t = _trim_num(pct, 0, 1)
            local r1, g1, b1, a1, k1 = _parse_ca(ca1)
            local r2, g2, b2, a2, k2 = _parse_ca(ca2)
            if not k1 or not k2 then return ca1 end
            if k1 == 1 and k2 == 1 then
                return _format("&H%02X&", _floor((r1 + (r2 - r1) * t) + 0.5))
            end
            if k1 == 4 or k2 == 4 then
                local al1 = (k1 == 4) and a1 or (k1 == 1 and r1 or 0)
                local al2 = (k2 == 4) and a2 or (k2 == 1 and r2 or 0)
                local rr = _floor(((r1 or 0) + ((r2 or 0) - (r1 or 0)) * t) + 0.5)
                local gg = _floor(((g1 or 0) + ((g2 or 0) - (g1 or 0)) * t) + 0.5)
                local bb = _floor(((b1 or 0) + ((b2 or 0) - (b1 or 0)) * t) + 0.5)
                local aa = _floor((al1 + (al2 - al1) * t) + 0.5)
                if _match(ca1, "&$") then
                    return _format("&H%02X%02X%02X%02X&", aa, bb, gg, rr)
                end
                return _format("&H%02X%02X%02X%02X", aa, bb, gg, rr)
            end
            local rr = _floor((r1 + (r2 - r1) * t) + 0.5)
            local gg = _floor((g1 + (g2 - g1) * t) + 0.5)
            local bb = _floor((b1 + (b2 - b1) * t) + 0.5)
            return _format("&H%02X%02X%02X&", bb, gg, rr)
        end,
    }

    Yutils.utf8 = {
        charrange = unicode.charwidth,
        len = unicode.len,
        chars = function(s)
            local iter = unicode.chars(s)
            local idx = 0
            return function()
                local ch = iter()
                if ch == nil then return nil end
                idx = idx + 1
                return idx, ch
            end
        end,
    }
end
"#;

/// Installs the built-in pure-Rust `Yutils` (and lowercase `yutils`) library into `lua`.
#[allow(
    clippy::too_many_lines,
    clippy::type_complexity,
    clippy::cast_precision_loss
)]
pub(crate) fn install_yutils(
    lua: &Lua,
    custom_fonts: &Arc<HashMap<String, Vec<u8>>>,
    font_loader: Option<&crate::FontFaceLoader>,
) -> Result<Table, mlua::Error> {
    let globals = lua.globals();
    let yutils_tbl = lua.create_table_with_capacity(0, 6)?;
    let shape_tbl = lua.create_table_with_capacity(0, 10)?;
    let decode_tbl = lua.create_table_with_capacity(0, 2)?;

    let font_store = YutilsFontStore::new(Arc::clone(custom_fonts), font_loader.cloned());

    let store_for_text = font_store.clone();
    let shape_text = lua.create_function(
        move |_,
              (
            text,
            font_arg,
            bold,
            italic,
            underline,
            strikeout,
            size,
            xscale,
            yscale,
            spacing,
        ): (
            String,
            Value,
            Option<Value>,
            Option<Value>,
            Option<Value>,
            Option<Value>,
            Option<f64>,
            Option<f64>,
            Option<f64>,
            Option<f64>,
        )| {
            let (font_name, spec) = parse_font_spec_and_name(
                &font_arg,
                bold.as_ref(),
                italic.as_ref(),
                underline.as_ref(),
                strikeout.as_ref(),
                size,
                xscale,
                yscale,
                spacing,
            );
            generate_text_shape(&store_for_text, &font_name, &text, spec)
        },
    )?;

    let shape_bounding = lua.create_function(|_, shape: String| match shape_bounding(&shape) {
        Some((x0, y0, x1, y1)) => Ok(Variadic::from_iter([x0, y0, x1, y1])),
        None => Ok(Variadic::new()),
    })?;

    let shape_move = lua.create_function(|_, (shape, dx, dy): (String, f64, f64)| {
        let mut cmds = parse_shape_cmds(&shape);
        for cmd in &mut cmds {
            match cmd {
                ShapeCmd::Move(x, y) | ShapeCmd::Line(x, y) => {
                    *x += dx;
                    *y += dy;
                }
                ShapeCmd::Bezier(x1, y1, x2, y2, x3, y3) => {
                    *x1 += dx;
                    *y1 += dy;
                    *x2 += dx;
                    *y2 += dy;
                    *x3 += dx;
                    *y3 += dy;
                }
            }
        }
        Ok(format_cmds(&cmds))
    })?;

    let shape_scale = lua.create_function(|_, (shape, sx, sy): (String, f64, Option<f64>)| {
        let sy = sy.unwrap_or(sx);
        let mut cmds = parse_shape_cmds(&shape);
        for cmd in &mut cmds {
            match cmd {
                ShapeCmd::Move(x, y) | ShapeCmd::Line(x, y) => {
                    *x *= sx;
                    *y *= sy;
                }
                ShapeCmd::Bezier(x1, y1, x2, y2, x3, y3) => {
                    *x1 *= sx;
                    *y1 *= sy;
                    *x2 *= sx;
                    *y2 *= sy;
                    *x3 *= sx;
                    *y3 *= sy;
                }
            }
        }
        Ok(format_cmds(&cmds))
    })?;

    let shape_rotate = lua.create_function(
        |_, (shape, deg, cx, cy): (String, f64, Option<f64>, Option<f64>)| {
            let cx = cx.unwrap_or(0.0);
            let cy = cy.unwrap_or(0.0);
            let rad = deg.to_radians();
            let (sin_a, cos_a) = rad.sin_cos();
            let rot = |x: &mut f64, y: &mut f64| {
                let rx = *x - cx;
                let ry = *y - cy;
                *x = cx + rx * cos_a - ry * sin_a;
                *y = cy + rx * sin_a + ry * cos_a;
            };
            let mut cmds = parse_shape_cmds(&shape);
            for cmd in &mut cmds {
                match cmd {
                    ShapeCmd::Move(x, y) | ShapeCmd::Line(x, y) => rot(x, y),
                    ShapeCmd::Bezier(x1, y1, x2, y2, x3, y3) => {
                        rot(x1, y1);
                        rot(x2, y2);
                        rot(x3, y3);
                    }
                }
            }
            Ok(format_cmds(&cmds))
        },
    )?;

    let shape_flatten = lua.create_function(|_, (shape, tolerance): (String, Option<f64>)| {
        let cmds = flatten_cmds(
            &parse_shape_cmds(&shape),
            tolerance.unwrap_or(0.5),
            MAX_SHAPE_VERTICES,
        )?;
        Ok(format_cmds(&cmds))
    })?;

    let shape_filter = lua.create_function(|_, (shape, func): (String, Function)| {
        let mut cmds = parse_shape_cmds(&shape);
        let apply_pt = |x: &mut f64, y: &mut f64, typ: &str| -> Result<(), mlua::Error> {
            let mv: MultiValue = func.call((*x, *y, typ))?;
            let mut it = mv.into_iter();
            if let Some(nx_val) = it.next()
                && let Some(nx) = match nx_val {
                    Value::Integer(v) => Some(v as f64),
                    Value::Number(v) => Some(v),
                    _ => None,
                }
            {
                *x = nx;
            }
            if let Some(ny_val) = it.next()
                && let Some(ny) = match ny_val {
                    Value::Integer(v) => Some(v as f64),
                    Value::Number(v) => Some(v),
                    _ => None,
                }
            {
                *y = ny;
            }
            Ok(())
        };
        for cmd in &mut cmds {
            match cmd {
                ShapeCmd::Move(x, y) => apply_pt(x, y, "m")?,
                ShapeCmd::Line(x, y) => apply_pt(x, y, "l")?,
                ShapeCmd::Bezier(x1, y1, x2, y2, x3, y3) => {
                    apply_pt(x1, y1, "b")?;
                    apply_pt(x2, y2, "b")?;
                    apply_pt(x3, y3, "b")?;
                }
            }
        }
        Ok(format_cmds(&cmds))
    })?;

    let shape_split =
        lua.create_function(|_, (shape, max_len): (String, f64)| split_shape(&shape, max_len))?;

    let shape_to_outline = lua.create_function(
        |_, (shape, width_xy, width_y, mode): (String, f64, Option<f64>, Option<String>)| {
            let wy = width_y.unwrap_or(width_xy);
            let mode_str = mode.as_deref().unwrap_or("round");
            shape_to_outline(&shape, width_xy, wy, mode_str, MAX_SHAPE_VERTICES)
        },
    )?;

    shape_tbl.raw_set("text", shape_text)?;
    shape_tbl.raw_set("bounding", shape_bounding)?;
    shape_tbl.raw_set("move", shape_move)?;
    shape_tbl.raw_set("scale", shape_scale)?;
    shape_tbl.raw_set("rotate", shape_rotate)?;
    shape_tbl.raw_set("flatten", shape_flatten)?;
    shape_tbl.raw_set("filter", shape_filter)?;
    shape_tbl.raw_set("split", shape_split)?;
    shape_tbl.raw_set("to_outline", shape_to_outline)?;

    let store_for_decode = font_store;
    let decode_create_font = lua.create_function(
        move |lua,
              (font_arg, bold, italic, underline, strikeout, size, xscale, yscale, spacing): (
            Value,
            Option<Value>,
            Option<Value>,
            Option<Value>,
            Option<Value>,
            Option<f64>,
            Option<f64>,
            Option<f64>,
            Option<f64>,
        )| {
            let (font_name, spec) = parse_font_spec_and_name(
                &font_arg,
                bold.as_ref(),
                italic.as_ref(),
                underline.as_ref(),
                strikeout.as_ref(),
                size,
                xscale,
                yscale,
                spacing,
            );
            let font_tbl = lua.create_table_with_capacity(0, 3)?;
            let fn_name_shape = font_name.clone();
            let store_shape = store_for_decode.clone();
            let to_shape = lua.create_function(move |_, text: String| {
                generate_text_shape(&store_shape, &fn_name_shape, &text, spec)
            })?;
            let fn_name_ext = font_name;
            let store_ext = store_for_decode.clone();
            let text_extents = lua.create_function(move |_, text: String| {
                let (w, h, d, el) = store_ext
                    .with_face(
                        &fn_name_ext,
                        spec.bold,
                        spec.bold_weight,
                        spec.italic,
                        |face| measure_with_face(face, &text, spec),
                    )
                    .unwrap_or_else(|| {
                        let s = spec.size.max(1.0);
                        let sx = spec.xscale / 100.0;
                        let sy = spec.yscale / 100.0;
                        #[allow(clippy::cast_precision_loss)]
                        let n = text.chars().count() as f64;
                        (
                            (n * s * 0.58 + n * spec.spacing) * sx,
                            s * sy,
                            s * sy * 0.2,
                            0.0,
                        )
                    });
                Ok((w, h, d, el))
            })?;
            font_tbl.raw_set("text_to_shape", to_shape)?;
            font_tbl.raw_set("text_extents", text_extents)?;
            Ok(font_tbl)
        },
    )?;
    decode_tbl.raw_set("create_font", decode_create_font)?;

    yutils_tbl.raw_set("shape", shape_tbl)?;
    yutils_tbl.raw_set("decode", decode_tbl)?;

    globals.raw_set("Yutils", yutils_tbl.clone())?;
    globals.raw_set("yutils", yutils_tbl.clone())?;

    lua.load(PURE_LUA_YUTILS_HELPERS)
        .set_mode(ChunkMode::Text)
        .exec()?;
    Ok(yutils_tbl)
}

#[cfg(test)]
mod w14_tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn lazy_collection_uses_selected_face_for_metrics_and_outlines() {
        let path = PathBuf::from(std::env::var_os("WINDIR").expect("Windows directory"))
            .join("Fonts/msgothic.ttc");
        if !path.exists() {
            return; // Optional Japanese language pack.
        }
        let bytes = Arc::new(std::fs::read(path).expect("read TTC"));
        let shared = Arc::clone(&bytes);
        let store = YutilsFontStore::new(
            Arc::default(),
            Some(Arc::new(move |_, _, _| Some((Arc::clone(&shared), 1)))),
        );
        let spec = FontSpec {
            bold: false,
            bold_weight: None,
            italic: false,
            underline: false,
            strikeout: false,
            size: 48.0,
            xscale: 100.0,
            yscale: 100.0,
            spacing: 0.0,
        };
        let expected = Face::parse(&bytes, 1).expect("MS UI Gothic");
        let metric = |face: &Face<'_>| measure_with_face(face, "WWWW", spec);
        assert_ne!(
            metric(&expected),
            metric(&Face::parse(&bytes, 0).expect("MS Gothic"))
        );
        assert_eq!(
            store.with_face("Test TTC", false, None, false, metric),
            Some(metric(&expected))
        );
        assert_eq!(
            generate_text_shape(&store, "Test TTC", "WWWW", spec).expect("shape"),
            text_to_shape_with_face(&expected, "WWWW", spec).expect("outline")
        );
    }

    #[test]
    fn safe_font_family_and_dir_containment_block_path_traversal() {
        assert_eq!(safe_font_family("Arial"), Some("Arial"));
        assert_eq!(safe_font_family(" @MS Gothic "), Some("MS Gothic"));
        for bad in [
            "../secret",
            "a/b",
            r"a\b",
            "C:evil",
            "a..b",
            "bad\0font",
            ".",
        ] {
            assert!(
                safe_font_family(bad).is_none(),
                "must reject unsafe font family {bad:?}"
            );
        }

        let base = std::env::temp_dir().join(format!("kt_font_test_{}", std::process::id()));
        let allowed = base.join("fonts");
        let outside = base.join("outside.ttf");
        std::fs::create_dir_all(&allowed).expect("mkdir");
        std::fs::write(&outside, b"SECRET").expect("write outside");
        let traversal = allowed.join("..").join("outside.ttf");
        assert!(
            read_font_within_dir(&allowed, &traversal).is_none(),
            "parent-traversal path outside font dir must be rejected"
        );
        let inside = allowed.join("ok.ttf");
        std::fs::write(&inside, b"OKFONT").expect("write inside");
        let hit = read_font_within_dir(&allowed, &inside).expect("inside font");
        assert_eq!(hit.1, b"OKFONT");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn system_font_probe_order_uses_shortcuts_only_for_400_and_700() {
        assert_eq!(
            system_font_probe_order(400),
            SystemFontProbeOrder::FilenameShortcutsFirst
        );
        assert_eq!(
            system_font_probe_order(700),
            SystemFontProbeOrder::FilenameShortcutsFirst
        );
        for weight in [100, 200, 300, 350, 500, 600, 800, 900, 1000] {
            assert_eq!(
                system_font_probe_order(weight),
                SystemFontProbeOrder::DirectWriteFirst,
                "weight {weight} must ask DirectWrite before filename shortcuts"
            );
        }
        assert_eq!(effective_font_weight(false, None), 400);
        assert_eq!(effective_font_weight(true, None), 700);
        assert_eq!(effective_font_weight(false, Some(300)), 300);
        assert_eq!(effective_font_weight(true, Some(900)), 900);
    }
}
