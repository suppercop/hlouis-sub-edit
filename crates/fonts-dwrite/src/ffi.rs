//! The only `unsafe` in this crate: thin safe wrappers over the DirectWrite COM API.
//!
//! Every DirectWrite method in `windows` is an `unsafe fn` because it calls through a COM vtable.
//! The wrappers below only call them on live interface pointers owned by `windows` smart
//! pointers (released on drop) with correctly sized buffers, which is what each SAFETY comment
//! refers to.

use std::path::Path;
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_FAMILY_MODEL_WEIGHT_STRETCH_STYLE,
    DWRITE_FONT_PROPERTY, DWRITE_FONT_PROPERTY_ID_FULL_NAME,
    DWRITE_FONT_PROPERTY_ID_POSTSCRIPT_NAME, DWRITE_FONT_PROPERTY_ID_WIN32_FAMILY_NAME,
    DWRITE_FONT_STRETCH, DWRITE_FONT_STYLE, DWRITE_FONT_WEIGHT,
    DWRITE_INFORMATIONAL_STRING_WIN32_FAMILY_NAMES, DWRITE_UNICODE_RANGE, DWriteCreateFactory,
    IDWriteFactory6, IDWriteFont, IDWriteFontCollection, IDWriteFontFace, IDWriteFontFace1,
    IDWriteFontFamily, IDWriteFontFile, IDWriteFontSet, IDWriteFontSetBuilder2,
    IDWriteLocalFontFileLoader, IDWriteLocalizedStrings,
};
use windows::core::{BOOL, HRESULT, HSTRING, Interface, PCWSTR, Result};

/// `HRESULT_FROM_WIN32(ERROR_INSUFFICIENT_BUFFER)` returned by `GetUnicodeRanges(None, &mut count)`.
const E_NOT_SUFFICIENT_BUFFER: HRESULT = HRESULT(0x8007_007A_u32.cast_signed());

/// Retries for transient DirectWrite shared-factory / `FontCache` contention errors under load.
const DWRITE_TRANSIENT_RETRIES: usize = 3;

/// Style of a DirectWrite font face.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Slant {
    Normal,
    Oblique,
    Italic,
}

impl Slant {
    const fn from_dwrite(s: DWRITE_FONT_STYLE) -> Self {
        match s.0 {
            1 => Self::Oblique,
            2 => Self::Italic,
            _ => Self::Normal,
        }
    }

    const fn to_dwrite(self) -> DWRITE_FONT_STYLE {
        DWRITE_FONT_STYLE(match self {
            Self::Normal => 0,
            Self::Oblique => 1,
            Self::Italic => 2,
        })
    }
}

/// Weight / stretch / style of one font.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FaceAttrs {
    pub weight: u16,
    pub stretch: u8,
    pub slant: Slant,
}

/// A DirectWrite font set and the WWS font collection built from it.
pub struct Collection {
    factory: IDWriteFactory6,
    set: IDWriteFontSet,
    fonts: IDWriteFontCollection,
}

/// A resolved font.
pub struct Font {
    font: IDWriteFont,
}

impl Collection {
    fn factory() -> Result<IDWriteFactory6> {
        retry_dwrite_result(|| {
            // SAFETY: plain factory creation; the returned interface is owned by the smart pointer.
            unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }
        })
    }

    /// The system font set / collection (served by the Windows font cache, so cheap; on
    /// Windows 10 1809+ it also contains per-user installed fonts).
    pub fn system() -> Result<Self> {
        Self::system_with_updates(false)
    }

    /// Queries the Windows font collection with `checkForUpdates = true` so newly installed or
    /// uninstalled fonts are reflected immediately.
    pub fn system_fresh() -> Result<Self> {
        Self::system_with_updates(true)
    }

    fn system_with_updates(check_for_updates: bool) -> Result<Self> {
        let factory = Self::factory()?;
        retry_dwrite_result(|| {
            // SAFETY: live interface; results are owned smart pointers.
            unsafe {
                let set = factory
                    .GetSystemFontSet(check_for_updates)?
                    .cast::<IDWriteFontSet>()?;
                let fonts = factory
                    .GetSystemFontCollection(
                        check_for_updates,
                        DWRITE_FONT_FAMILY_MODEL_WEIGHT_STRETCH_STYLE,
                    )?
                    .cast::<IDWriteFontCollection>()?;
                Ok(Self {
                    factory: factory.clone(),
                    set,
                    fonts,
                })
            }
        })
    }

    /// A collection of the font files at `files` (unreadable / non-font files are skipped).
    /// Returns the collection and the number of files that were accepted.
    pub fn from_files(files: &[&Path]) -> Result<(Self, usize)> {
        let factory = Self::factory()?;
        retry_dwrite_result(|| {
            // SAFETY: `factory` is a live interface.
            let builder: IDWriteFontSetBuilder2 = unsafe { factory.CreateFontSetBuilder()? };
            let mut accepted = 0usize;
            for path in files {
                let wide = HSTRING::from(path.as_os_str());
                // SAFETY: `wide` is a NUL-terminated UTF-16 string that outlives the call.
                if unsafe { builder.AddFontFile(&wide) }.is_ok() {
                    accepted += 1;
                }
            }
            // SAFETY: live interface; the result is an owned smart pointer.
            let set = unsafe { builder.CreateFontSet()? };
            Ok((Self::from_set(&factory, &set)?, accepted))
        })
    }

    fn from_set(factory: &IDWriteFactory6, set: &IDWriteFontSet) -> Result<Self> {
        retry_dwrite_result(|| {
            // SAFETY: live interfaces; the result is an owned smart pointer.
            let fonts = unsafe {
                factory
                    .CreateFontCollectionFromFontSet(
                        set,
                        DWRITE_FONT_FAMILY_MODEL_WEIGHT_STRETCH_STYLE,
                    )?
                    .cast::<IDWriteFontCollection>()?
            };
            Ok(Self {
                factory: factory.clone(),
                set: set.clone(),
                fonts,
            })
        })
    }

    fn family_count(&self) -> u32 {
        // SAFETY: live interface.
        unsafe { self.fonts.GetFontFamilyCount() }
    }

    /// Enumerates all localized WWS family names and Win32 GDI family names in this collection.
    pub fn family_names(&self) -> Vec<String> {
        let count = self.family_count();
        let mut out = Vec::with_capacity(count as usize * 2);
        let mut buf: Vec<u16> = Vec::new();
        for i in 0..count {
            // SAFETY: `self.fonts` is live and `i < count`.
            let Ok(family) = (unsafe { self.fonts.GetFontFamily(i) }) else {
                continue;
            };
            collect_family_all_names(&family, &mut buf, &mut out);
            // SAFETY: `family` is a live `IDWriteFontFamily` (`IDWriteFontList`).
            let font_count = unsafe { family.GetFontCount() };
            for j in 0..font_count {
                // SAFETY: `family` is live and `j < font_count`.
                if let Ok(font) = unsafe { family.GetFont(j) } {
                    collect_win32_family_names(&font, &mut buf, &mut out);
                }
            }
        }
        out
    }

    /// Enumerates WWS, localized, and Win32 GDI family names whose backing font face resolves to an
    /// existing local file on disk right now, skipping `@`-prefixed vertical GDI aliases,
    /// deduplicating and sorting case-insensitively.
    pub fn installed_family_names_on_disk(&self) -> Vec<String> {
        self.installed_family_names_on_disk_with(|path_str| Path::new(path_str).is_file())
    }

    /// Enumerates WWS, localized, and Win32 GDI family names verified through `file_exists`, skipping
    /// `@`-prefixed vertical GDI aliases, deduplicating and sorting case-insensitively.
    pub fn installed_family_names_on_disk_with(
        &self,
        mut file_exists: impl FnMut(&str) -> bool,
    ) -> Vec<String> {
        let count = self.family_count();
        let mut names = Vec::with_capacity(count as usize * 2);
        let mut buf: Vec<u16> = Vec::new();
        for i in 0..count {
            // SAFETY: `self.fonts` is live and `i < count`.
            let Ok(family) = (unsafe { self.fonts.GetFontFamily(i) }) else {
                continue;
            };
            // SAFETY: `family` is a live `IDWriteFontFamily` (`IDWriteFontList`).
            let font_count = unsafe { family.GetFontCount() };
            let mut has_live_file = false;
            for j in 0..font_count {
                // SAFETY: `family` is live and `j < font_count`.
                let Ok(font) = (unsafe { family.GetFont(j) }) else {
                    continue;
                };
                // SAFETY: `font` is a live `IDWriteFont`.
                let Ok(face) = (unsafe { font.CreateFontFace() }) else {
                    continue;
                };
                if let Some((path_str, _)) = file_key_from_face(&face)
                    && file_exists(&path_str)
                {
                    has_live_file = true;
                    collect_win32_family_names(&font, &mut buf, &mut names);
                }
            }
            if has_live_file {
                collect_family_all_names(&family, &mut buf, &mut names);
            }
        }
        let mut keyed: Vec<(String, String)> = names
            .into_iter()
            .filter(|s| !s.starts_with('@') && !s.trim().is_empty())
            .map(|s| (s.to_lowercase(), s))
            .collect();
        keyed.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        keyed.dedup_by(|a, b| a.0 == b.0);
        keyed.into_iter().map(|(_, s)| s).collect()
    }

    /// Index of the WWS family called `name` (DirectWrite compares case-insensitively across
    /// all localized family names). Returns `Err` on transient COM failure so callers do not
    /// poison lookup caches with `None`.
    pub fn find_family(&self, name: &str) -> Result<Option<u32>> {
        let wide = HSTRING::from(name);
        retry_dwrite_result(|| {
            let mut index = 0u32;
            let mut exists = BOOL(0);
            // SAFETY: `wide` outlives the call; out-pointers reference live locals.
            unsafe {
                self.fonts
                    .FindFamilyName(&wide, &raw mut index, &raw mut exists)?;
            }
            Ok(exists.as_bool().then_some(index))
        })
    }

    /// The fonts whose GDI family name, full name or PostScript name (tried in that order, any
    /// locale) is `name`, as their own collection. `Ok(None)` if definitively absent; `Err` on
    /// transient DirectWrite failure.
    pub fn by_other_name(&self, name: &str) -> Result<Option<Self>> {
        let wide = HSTRING::from(name);
        let empty = HSTRING::new();
        let mut last_err = None;
        for id in [
            DWRITE_FONT_PROPERTY_ID_WIN32_FAMILY_NAME,
            DWRITE_FONT_PROPERTY_ID_FULL_NAME,
            DWRITE_FONT_PROPERTY_ID_POSTSCRIPT_NAME,
        ] {
            let prop = DWRITE_FONT_PROPERTY {
                propertyId: id,
                propertyValue: PCWSTR(wide.as_ptr()),
                localeName: PCWSTR(empty.as_ptr()),
            };
            let subset = match retry_dwrite_result(|| {
                // SAFETY: `prop` points at `wide` / `empty`, which outlive the call; live interface.
                unsafe { self.set.GetMatchingFonts2(&[prop]) }
            }) {
                Ok(s) => s,
                Err(e) => {
                    last_err = Some(e);
                    continue;
                }
            };
            // SAFETY: live interface.
            if unsafe { subset.GetFontCount() } == 0 {
                continue;
            }
            match Self::from_set(&self.factory, &subset) {
                Ok(sub) if sub.family_count() > 0 => return Ok(Some(sub)),
                Ok(_) => {}
                Err(e) => last_err = Some(e),
            }
        }
        if let Some(err) = last_err {
            Err(err)
        } else {
            Ok(None)
        }
    }

    /// `IDWriteFontFamily::GetFirstMatchingFont` for normal stretch.
    pub fn first_matching(&self, family: u32, weight: u16, slant: Slant) -> Result<Font> {
        let clamped_weight = weight.clamp(1, 999);
        retry_dwrite_result(|| {
            // SAFETY: `self.fonts` is a live COM interface; `GetFontFamily` validates `family`
            // bounds and returns an error if out of range.
            unsafe {
                let fam = self.fonts.GetFontFamily(family)?;
                let font = fam.GetFirstMatchingFont(
                    DWRITE_FONT_WEIGHT(i32::from(clamped_weight)),
                    DWRITE_FONT_STRETCH(5),
                    slant.to_dwrite(),
                )?;
                Ok(Font { font })
            }
        })
    }
}

fn collect_localized_strings(
    strings: &IDWriteLocalizedStrings,
    buf: &mut Vec<u16>,
    out: &mut Vec<String>,
) {
    // SAFETY: `strings` is a live `IDWriteLocalizedStrings` interface.
    let count = unsafe { strings.GetCount() };
    for idx in 0..count {
        // SAFETY: `strings` is live and `idx < count`.
        let Ok(len) = (unsafe { strings.GetStringLength(idx) }) else {
            continue;
        };
        buf.resize(len as usize + 1, 0);
        // SAFETY: `strings` is live and `buf` has room for `len + 1` UTF-16 code units.
        if unsafe { strings.GetString(idx, buf) }.is_ok() {
            let s = String::from_utf16_lossy(&buf[..len as usize]);
            if !s.starts_with('@') && !s.trim().is_empty() {
                out.push(s);
            }
        }
    }
}

fn collect_family_all_names(family: &IDWriteFontFamily, buf: &mut Vec<u16>, out: &mut Vec<String>) {
    // SAFETY: `family` is a live `IDWriteFontFamily` interface.
    let Ok(names) = (unsafe { family.GetFamilyNames() }) else {
        return;
    };
    collect_localized_strings(&names, buf, out);
}

fn collect_win32_family_names(font: &IDWriteFont, buf: &mut Vec<u16>, out: &mut Vec<String>) {
    let mut strings: Option<IDWriteLocalizedStrings> = None;
    let mut exists = BOOL(0);
    // SAFETY: `font` is a live `IDWriteFont` interface and out-pointers point to valid locals.
    if unsafe {
        font.GetInformationalStrings(
            DWRITE_INFORMATIONAL_STRING_WIN32_FAMILY_NAMES,
            &raw mut strings,
            &raw mut exists,
        )
    }
    .is_ok()
        && exists.as_bool()
        && let Some(strings) = strings
    {
        collect_localized_strings(&strings, buf, out);
    }
}

fn file_key_from_face(face: &IDWriteFontFace) -> Option<(String, u32)> {
    // SAFETY: live interfaces. `GetFiles` is called first with a null array to get the count,
    // then with an array of exactly that many slots. The reference key returned by
    // `GetReferenceKey` stays valid while `file` is alive, which spans its use below, and the
    // path buffer is sized to the reported length + NUL.
    unsafe {
        let mut count = 0u32;
        face.GetFiles(&raw mut count, None).ok()?;
        if count == 0 {
            return None;
        }
        let mut files: Vec<Option<IDWriteFontFile>> = vec![None; count as usize];
        face.GetFiles(&raw mut count, Some(files.as_mut_ptr()))
            .ok()?;
        let file = files.into_iter().next().flatten()?;
        let mut key: *mut core::ffi::c_void = core::ptr::null_mut();
        let mut key_size = 0u32;
        file.GetReferenceKey(&raw mut key, &raw mut key_size).ok()?;
        if key.is_null() || key_size == 0 {
            return None;
        }
        let loader = file
            .GetLoader()
            .ok()?
            .cast::<IDWriteLocalFontFileLoader>()
            .ok()?;
        let len = loader.GetFilePathLengthFromKey(key, key_size).ok()? as usize;
        let mut buf = vec![0u16; len + 1];
        loader.GetFilePathFromKey(key, key_size, &mut buf).ok()?;
        Some((String::from_utf16_lossy(&buf[..len]), face.GetIndex()))
    }
}

fn retry_dwrite_result<T>(mut op: impl FnMut() -> Result<T>) -> Result<T> {
    let mut attempt = 0usize;
    loop {
        match op() {
            Ok(out) => return Ok(out),
            Err(_) if attempt + 1 < DWRITE_TRANSIENT_RETRIES => {
                attempt += 1;
                std::thread::yield_now();
            }
            Err(err) => return Err(err),
        }
    }
}

fn retry_dwrite_transient<T>(mut op: impl FnMut() -> Option<T>) -> Option<T> {
    for attempt in 0..DWRITE_TRANSIENT_RETRIES {
        if let Some(out) = op() {
            return Some(out);
        }
        if attempt + 1 < DWRITE_TRANSIENT_RETRIES {
            std::thread::yield_now();
        }
    }
    None
}

fn unicode_ranges_from_face(face: &IDWriteFontFace) -> Option<Vec<(u32, u32)>> {
    let face1 = face.cast::<IDWriteFontFace1>().ok()?;
    retry_dwrite_transient(|| {
        // SAFETY: live interface; first call queries the count (expecting `Ok(())` or
        // `E_NOT_SUFFICIENT_BUFFER`), the second fills a buffer of that exact size.
        unsafe {
            let mut count = 0u32;
            match face1.GetUnicodeRanges(None, &raw mut count) {
                Ok(()) => {}
                Err(e) if e.code() == E_NOT_SUFFICIENT_BUFFER => {}
                Err(_) => return None,
            }
            if count == 0 {
                return None;
            }
            let mut ranges = vec![DWRITE_UNICODE_RANGE::default(); count as usize];
            match face1.GetUnicodeRanges(Some(&mut ranges), &raw mut count) {
                Ok(()) => {
                    ranges.truncate(count as usize);
                    let mut out: Vec<(u32, u32)> =
                        ranges.iter().map(|r| (r.first, r.last)).collect();
                    out.sort_unstable();
                    Some(out)
                }
                Err(_) => None,
            }
        }
    })
}

impl Font {
    pub fn attrs(&self) -> FaceAttrs {
        // SAFETY: `self.font` is live for the lifetime of `self`.
        unsafe {
            FaceAttrs {
                weight: u16::try_from(self.font.GetWeight().0).unwrap_or(400),
                stretch: u8::try_from(self.font.GetStretch().0).unwrap_or(5),
                slant: Slant::from_dwrite(self.font.GetStyle()),
            }
        }
    }

    /// `IDWriteFont::HasCharacter` with retries on transient DirectWrite errors under load.
    pub fn has_character(&self, ch: char) -> bool {
        for attempt in 0..DWRITE_TRANSIENT_RETRIES {
            // SAFETY: `self.font` is live.
            match unsafe { self.font.HasCharacter(u32::from(ch)) } {
                Ok(b) => return b.as_bool(),
                Err(_) if attempt + 1 < DWRITE_TRANSIENT_RETRIES => std::thread::yield_now(),
                Err(_) => return false,
            }
        }
        false
    }

    fn face(&self) -> Result<IDWriteFontFace> {
        retry_dwrite_result(|| {
            // SAFETY: `self.font` is live.
            unsafe { self.font.CreateFontFace() }
        })
    }

    /// Creates the `IDWriteFontFace` once and returns its local file key `(path, face_index)`
    /// plus a closure/helper to read its Unicode ranges only on a coverage cache miss.
    pub fn file_key_and_face(&self) -> Result<(Option<(String, u32)>, IDWriteFontFace)> {
        let face = self.face()?;
        let key = file_key_from_face(&face);
        Ok((key, face))
    }

    /// Reads Unicode ranges from an already-created `IDWriteFontFace`.
    pub fn unicode_ranges_for_face(face: &IDWriteFontFace) -> Option<Vec<(u32, u32)>> {
        unicode_ranges_from_face(face)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_ranges_retry_recovers_from_transient_count_query_errors() {
        let mut attempts = 0usize;
        let recovered = retry_dwrite_transient(|| {
            attempts += 1;
            if attempts < DWRITE_TRANSIENT_RETRIES {
                return None;
            }
            Some(vec![(0x0020u32, 0x007Eu32)])
        });
        assert_eq!(attempts, DWRITE_TRANSIENT_RETRIES);
        assert_eq!(recovered, Some(vec![(0x0020, 0x007E)]));

        let mut fail_attempts = 0usize;
        let exhausted = retry_dwrite_transient(|| -> Option<Vec<(u32, u32)>> {
            fail_attempts += 1;
            None
        });
        assert_eq!(fail_attempts, DWRITE_TRANSIENT_RETRIES);
        assert!(exhausted.is_none());
    }
}
