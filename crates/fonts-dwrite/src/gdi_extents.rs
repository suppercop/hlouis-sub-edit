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

/// Single-threaded Windows GDI text-extents measurer with a cached memory DC, `HFONT` cache, and
/// reusable UTF-16 scratch buffer.
pub struct GdiTextExtents {
    hdc: HDC,
    orig_obj: Cell<HGDIOBJ>,
    cache: RefCell<HashMap<GdiFontKey, CachedFont>>,
    utf16_buf: RefCell<Vec<u16>>,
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
            cache: RefCell::new(HashMap::new()),
            utf16_buf: RefCell::new(Vec::with_capacity(64)),
        })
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

        let mut cache = self.cache.borrow_mut();
        let cached = if let Some(&entry) = cache.get(&key) {
            // SAFETY: `self.hdc` is a valid memory DC and `entry.hfont` is a live `HFONT` owned by `cache`.
            unsafe { SelectObject(self.hdc, entry.hfont) };
            entry
        } else {
            let mut face_utf16: Vec<u16> = fam.encode_utf16().take(31).collect();
            face_utf16.push(0);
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
            if self.orig_obj.get().is_null() {
                self.orig_obj.set(prev);
            }
            let mut tm = TEXTMETRICW::default();
            // SAFETY: `self.hdc` has `hfont` selected and `tm` is valid writable memory.
            let ok_tm = unsafe { GetTextMetricsW(self.hdc, &raw mut tm) };
            if ok_tm == 0 {
                // SAFETY: Restore previous object and delete the newly created `hfont`.
                unsafe {
                    if !prev.is_null() {
                        SelectObject(self.hdc, prev);
                    }
                    DeleteObject(hfont);
                }
                return None;
            }
            let entry = CachedFont {
                hfont,
                height: f64::from(tm.tmHeight) / 64.0,
                descent: f64::from(tm.tmDescent) / 64.0,
                ext_lead: f64::from(tm.tmExternalLeading) / 64.0,
            };
            cache.insert(key, entry);
            entry
        };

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
