//! Windows GDI `GetTextExtentPoint32W` / `GetTextMetricsW` text-extents provider matching
//! Aegisub 3.5.1's `aegisub.text_extents(style, text)` (font created at `fontsize * 64` positive
//! cell height, then scaled down by `1 / 64`).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use windows_sys::Win32::Foundation::SIZE;
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateFontW, DeleteDC, DeleteObject, GetTextExtentPoint32W,
    GetTextMetricsW, HDC, HFONT, HGDIOBJ, SelectObject, TEXTMETRICW,
};

const MAX_GDI_FONT_CACHE: usize = 512;
const HGDI_ERROR_PTR: *mut core::ffi::c_void = (-1isize) as *mut core::ffi::c_void;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct GdiFontKey {
    family_lower: String,
    lf_height: i32,
    weight: i32,
    italic: bool,
}

#[derive(Debug, Clone, Copy)]
struct CachedFont {
    hfont: HFONT,
    height: f64,
    descent: f64,
    ext_lead: f64,
    last_used: u64,
}

/// Converts an ASS `Bold` field (`-1`/`1` -> `700`, `0` -> `400`, or explicit weight) to a Win32
/// GDI `lfWeight`.
#[inline]
#[must_use]
pub fn ass_bold_to_gdi_weight(bold: i32) -> i32 {
    match bold {
        0 => 400,
        -1 | 1 => 700,
        other => other.clamp(100, 1000),
    }
}

/// Single-threaded Windows GDI text-extents measurer with a cached memory DC, bounded `HFONT`
/// LRU cache, and reusable UTF-16 scratch buffer.
pub struct GdiTextExtents {
    hdc: HDC,
    orig_obj: Cell<HGDIOBJ>,
    selected_hfont: Cell<HFONT>,
    tick: Cell<u64>,
    cache: RefCell<HashMap<GdiFontKey, CachedFont>>,
    utf16_buf: RefCell<Vec<u16>>,
}

fn encode_lf_face_name_utf16(fam: &str) -> [u16; 32] {
    let mut out = [0u16; 32];
    let mut len = 0usize;
    for ch in fam.chars() {
        let needed = ch.len_utf16();
        if len + needed > 31 {
            break;
        }
        ch.encode_utf16(&mut out[len..]);
        len += needed;
    }
    out
}

#[inline]
fn select_object_ok(obj: HGDIOBJ) -> bool {
    !obj.is_null() && obj != HGDI_ERROR_PTR
}

impl GdiTextExtents {
    /// Creates a new GDI memory DC for text measurement. Returns `None` if `CreateCompatibleDC`
    /// fails.
    #[must_use]
    pub fn new() -> Option<Self> {
        // SAFETY: `CreateCompatibleDC(null)` creates a memory DC compatible with the screen.
        let hdc = unsafe { CreateCompatibleDC(std::ptr::null_mut()) };
        if hdc.is_null() {
            return None;
        }
        Some(Self {
            hdc,
            orig_obj: Cell::new(std::ptr::null_mut()),
            selected_hfont: Cell::new(std::ptr::null_mut()),
            tick: Cell::new(0),
            cache: RefCell::new(HashMap::new()),
            utf16_buf: RefCell::new(Vec::with_capacity(64)),
        })
    }

    fn next_tick(&self) -> u64 {
        let t = self.tick.get().wrapping_add(1);
        self.tick.set(t);
        t
    }

    /// Measures `text` using Windows GDI at `fontsize * 64` positive cell height (`tmHeight`),
    /// returning `(width_px, height_px, descent_px, ext_lead_px)` before `Spacing`/`ScaleX`/`ScaleY`.
    #[must_use]
    pub fn measure_raw(
        &self,
        fontname: &str,
        fontsize: f64,
        bold: i32,
        italic: bool,
        text: &str,
    ) -> Option<(f64, f64, f64, f64)> {
        let fam = fontname.trim().trim_start_matches('@');
        if fam.is_empty() {
            return None;
        }
        #[allow(clippy::cast_possible_truncation)]
        let lf_height = (fontsize.max(1.0) * 64.0).round().clamp(64.0, 655_360.0) as i32;
        let weight = ass_bold_to_gdi_weight(bold);
        let key = GdiFontKey {
            family_lower: fam.to_ascii_lowercase(),
            lf_height,
            weight,
            italic,
        };

        let stamp = self.next_tick();
        let cached = self.get_or_insert_font(fam, lf_height, weight, italic, key, stamp)?;

        if text.is_empty() {
            return Some((0.0, cached.height, cached.descent, cached.ext_lead));
        }

        let mut buf = self.utf16_buf.borrow_mut();
        buf.clear();
        buf.extend(text.encode_utf16());
        let Ok(len_i32) = i32::try_from(buf.len()) else {
            return None;
        };
        let mut size = SIZE::default();
        // SAFETY: `self.hdc` has `cached.hfont` selected, `buf` holds `len_i32` UTF-16 code units,
        // and `size` is valid writable memory.
        let ok_ext =
            unsafe { GetTextExtentPoint32W(self.hdc, buf.as_ptr(), len_i32, &raw mut size) };
        if ok_ext == 0 {
            return None;
        }
        Some((
            f64::from(size.cx) / 64.0,
            cached.height,
            cached.descent,
            cached.ext_lead,
        ))
    }

    fn get_or_insert_font(
        &self,
        family: &str,
        lf_height: i32,
        weight: i32,
        italic: bool,
        key: GdiFontKey,
        stamp: u64,
    ) -> Option<CachedFont> {
        let mut cache = self.cache.borrow_mut();
        if let Some(entry) = cache.get_mut(&key) {
            entry.last_used = stamp;
            let entry_copy = *entry;
            if self.selected_hfont.get() != entry_copy.hfont {
                // SAFETY: `self.hdc` is a valid memory DC and `entry_copy.hfont` is a live `HFONT`.
                let prev = unsafe { SelectObject(self.hdc, entry_copy.hfont) };
                if !select_object_ok(prev) {
                    return None;
                }
                self.selected_hfont.set(entry_copy.hfont);
            }
            return Some(entry_copy);
        }

        let face_utf16 = encode_lf_face_name_utf16(family);
        // SAFETY: `face_utf16` is null-terminated UTF-16; positive `lf_height` selects cell height
        // matching Aegisub's `GetTextExtentPoint32` at `size * 64`.
        let hfont = unsafe {
            CreateFontW(
                lf_height,
                0,
                0,
                0,
                weight,
                u32::from(italic),
                0,
                0,
                1, // DEFAULT_CHARSET
                0, // OUT_DEFAULT_PRECIS
                0, // CLIP_DEFAULT_PRECIS
                0, // DEFAULT_QUALITY
                0, // DEFAULT_PITCH | FF_DONTCARE
                face_utf16.as_ptr(),
            )
        };
        if hfont.is_null() {
            return None;
        }
        // SAFETY: `self.hdc` is a valid memory DC and `hfont` is non-null.
        let prev = unsafe { SelectObject(self.hdc, hfont) };
        if !select_object_ok(prev) {
            // SAFETY: `hfont` failed to select cleanly, delete it without leaving it leaked.
            unsafe { DeleteObject(hfont) };
            return None;
        }
        if self.orig_obj.get().is_null() {
            self.orig_obj.set(prev);
        }
        self.selected_hfont.set(hfont);
        let mut tm = TEXTMETRICW::default();
        // SAFETY: `self.hdc` has `hfont` selected and `tm` is valid writable memory.
        let ok_tm = unsafe { GetTextMetricsW(self.hdc, &raw mut tm) };
        if ok_tm == 0 {
            // SAFETY: Restore previous object and delete the newly created `hfont`.
            unsafe {
                SelectObject(self.hdc, prev);
                DeleteObject(hfont);
            }
            self.selected_hfont.set(std::ptr::null_mut());
            return None;
        }
        if cache.len() >= MAX_GDI_FONT_CACHE
            && let Some(evict_key) = cache
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
            && let Some(evicted) = cache.remove(&evict_key)
        {
            if self.selected_hfont.get() == evicted.hfont {
                let orig = self.orig_obj.get();
                if !orig.is_null() {
                    // SAFETY: Restore original DC object before deleting currently-selected font.
                    unsafe { SelectObject(self.hdc, orig) };
                }
                self.selected_hfont.set(std::ptr::null_mut());
            }
            // SAFETY: `evicted.hfont` is no longer selected in `self.hdc`.
            unsafe { DeleteObject(evicted.hfont) };
        }
        let entry = CachedFont {
            hfont,
            height: f64::from(tm.tmHeight) / 64.0,
            descent: f64::from(tm.tmDescent) / 64.0,
            ext_lead: f64::from(tm.tmExternalLeading) / 64.0,
            last_used: stamp,
        };
        cache.insert(key, entry);
        Some(entry)
    }
}

impl Drop for GdiTextExtents {
    fn drop(&mut self) {
        // SAFETY: Restore original GDI object if captured, delete all cached `HFONT` handles, then
        // delete the memory DC.
        unsafe {
            let orig = self.orig_obj.get();
            if !orig.is_null() {
                SelectObject(self.hdc, orig);
            }
            for entry in self.cache.get_mut().values() {
                DeleteObject(entry.hfont);
            }
            DeleteDC(self.hdc);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a12_utf16_face_name_truncates_on_surrogate_boundary_and_cache_stays_bounded() {
        // 30 ASCII chars + 1 astral emoji (2 UTF-16 code units): cannot split surrogate pair at slot 30!
        let mut fam = "A".repeat(30);
        fam.push('😀');
        let encoded = encode_lf_face_name_utf16(&fam);
        let nul_pos = encoded.iter().position(|&u| u == 0).unwrap_or(32);
        assert_eq!(
            nul_pos, 30,
            "must not leave lone high surrogate at index 30"
        );
        assert!(String::from_utf16(&encoded[..nul_pos]).is_ok());

        let Some(ext) = GdiTextExtents::new() else {
            return;
        };
        for i in 0..(MAX_GDI_FONT_CACHE + 40) {
            let sz = 10.0 + (i as f64) * 0.5;
            let _ = ext.measure_raw("Segoe UI", sz, 0, false, "Test");
        }
        assert!(
            ext.cache.borrow().len() <= MAX_GDI_FONT_CACHE,
            "GDI font cache must stay bounded <= {MAX_GDI_FONT_CACHE}, got {}",
            ext.cache.borrow().len()
        );
    }
}
