//! Platform FFI helpers isolated to a single module per project rules.

use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::ProcessStatus::{
    K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

/// Process memory counters in megabytes (MiB).
#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessMemoryMib {
    pub working_set_mib: f64,
    pub private_mib: f64,
}

/// Returns total user + kernel CPU time consumed by the current process in seconds.
#[must_use]
pub fn process_cpu_seconds() -> Option<f64> {
    let mut create = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: `GetCurrentProcess()` returns a pseudo-handle to the current process, and all
    // four `FILETIME` pointers point to initialized stack storage.
    let ok = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &raw mut create,
            &raw mut exit,
            &raw mut kernel,
            &raw mut user,
        )
    };
    if ok == 0 {
        return None;
    }
    let to_u64 = |ft: FILETIME| -> u64 {
        (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
    };
    let total_100ns = to_u64(kernel).saturating_add(to_u64(user));
    Some(total_100ns as f64 / 10_000_000.0)
}

/// Returns the current process's Working Set and Private Commit sizes in MiB.
#[must_use]
pub fn process_memory_mib() -> Option<ProcessMemoryMib> {
    const MIB: f64 = 1024.0 * 1024.0;
    let cb = u32::try_from(std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>()).ok()?;
    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb,
        ..Default::default()
    };
    let ptr: *mut PROCESS_MEMORY_COUNTERS = (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>();
    // SAFETY: `GetCurrentProcess()` returns a pseudo-handle to the current process, and `counters`
    // is a properly aligned `PROCESS_MEMORY_COUNTERS_EX` buffer whose `cb` field and size parameter
    // signal the extended struct.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), ptr, cb) };
    if ok == 0 {
        return None;
    }
    Some(ProcessMemoryMib {
        working_set_mib: counters.WorkingSetSize as f64 / MIB,
        private_mib: counters.PrivateUsage as f64 / MIB,
    })
}

#[cfg(windows)]
mod clipboard_win32 {
    use std::ffi::c_void;

    const CF_UNICODETEXT: u32 = 13;
    const CF_DIBV5: u32 = 17;
    const GMEM_MOVEABLE: u32 = 0x0002;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(hwnd_new_owner: isize) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn GetClipboardData(u_format: u32) -> isize;
        fn SetClipboardData(u_format: u32, h_mem: isize) -> isize;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(u_flags: u32, dw_bytes: usize) -> isize;
        fn GlobalFree(h_mem: isize) -> isize;
        fn GlobalLock(h_mem: isize) -> *mut c_void;
        fn GlobalUnlock(h_mem: isize) -> i32;
        fn GlobalSize(h_mem: isize) -> usize;
    }

    struct ClipboardGuard;

    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            // SAFETY: Constructed only after a successful `OpenClipboard(0)` call.
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    struct GlobalLockGuard(isize);

    impl Drop for GlobalLockGuard {
        fn drop(&mut self) {
            // SAFETY: Constructed only after a non-null `GlobalLock` on `self.0`.
            unsafe {
                let _ = GlobalUnlock(self.0);
            }
        }
    }

    struct OwnedGlobalMem(isize);

    impl OwnedGlobalMem {
        fn disarm(mut self) -> isize {
            let h = self.0;
            self.0 = 0;
            h
        }
    }

    impl Drop for OwnedGlobalMem {
        fn drop(&mut self) {
            if self.0 != 0 {
                // SAFETY: `self.0` was allocated by `GlobalAlloc` and not transferred to Windows.
                unsafe {
                    let _ = GlobalFree(self.0);
                }
            }
        }
    }

    /// Reads Unicode text (`CF_UNICODETEXT`) from the Windows OS clipboard, if available.
    pub fn read_text() -> Option<String> {
        // SAFETY: Passing `0` associates the opened clipboard with the current task.
        if unsafe { OpenClipboard(0) } == 0 {
            return None;
        }
        let _clipboard_guard = ClipboardGuard;
        // SAFETY: Clipboard is currently open; `CF_UNICODETEXT` returns a handle or `0`.
        let handle = unsafe { GetClipboardData(CF_UNICODETEXT) };
        if handle == 0 {
            return None;
        }
        // SAFETY: `handle` is a global memory object returned by `GetClipboardData`.
        let byte_size = unsafe { GlobalSize(handle) };
        let max_u16 = byte_size / std::mem::size_of::<u16>();
        if max_u16 == 0 {
            return None;
        }
        // SAFETY: Locks the global clipboard memory object before reading UTF-16 code units.
        let ptr = unsafe { GlobalLock(handle) };
        if ptr.is_null() {
            return None;
        }
        let _lock_guard = GlobalLockGuard(handle);
        // SAFETY: `GlobalLock` succeeded and `max_u16` fits within `GlobalSize(handle)`.
        let slice = unsafe { std::slice::from_raw_parts(ptr.cast::<u16>(), max_u16) };
        let nul_pos = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        Some(String::from_utf16_lossy(&slice[..nul_pos]))
    }

    /// Writes a prebuilt `BITMAPV5HEADER` + bottom-up BGRA payload as `CF_DIBV5` to the Windows clipboard.
    pub fn write_dibv5(dib: &[u8]) -> Result<(), String> {
        // SAFETY: `GMEM_MOVEABLE` allocates a movable global memory block of `dib.len()` bytes.
        let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE, dib.len()) };
        if hmem == 0 {
            return Err("GlobalAlloc failed while allocating clipboard image".to_owned());
        }
        let owned = OwnedGlobalMem(hmem);
        // SAFETY: `hmem` is a valid non-null handle returned by `GlobalAlloc`.
        let dst = unsafe { GlobalLock(hmem) };
        if dst.is_null() {
            return Err("GlobalLock failed while copying clipboard image".to_owned());
        }
        {
            let _lock_guard = GlobalLockGuard(hmem);
            // SAFETY: `dst` points to a writable buffer of at least `dib.len()` bytes allocated above,
            // and `dib.as_ptr()` does not alias `dst`.
            unsafe {
                std::ptr::copy_nonoverlapping(dib.as_ptr(), dst.cast::<u8>(), dib.len());
            }
        }
        // SAFETY: Passing `0` opens the clipboard for the current task.
        if unsafe { OpenClipboard(0) } == 0 {
            return Err("OpenClipboard failed while writing image to clipboard".to_owned());
        }
        let _clipboard_guard = ClipboardGuard;
        // SAFETY: Clipboard is currently open by this thread.
        if unsafe { EmptyClipboard() } == 0 {
            return Err("EmptyClipboard failed while writing image to clipboard".to_owned());
        }
        // SAFETY: Clipboard is open and emptied, and `hmem` holds a complete `CF_DIBV5` payload
        // whose ownership transfers to Windows upon success (`!= 0`).
        let set_res = unsafe { SetClipboardData(CF_DIBV5, hmem) };
        if set_res == 0 {
            return Err("SetClipboardData(CF_DIBV5) failed".to_owned());
        }
        let _ = owned.disarm();
        Ok(())
    }
}

#[cfg(windows)]
mod known_folder_win32 {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    const FOLDERID_DESKTOP: Guid = Guid {
        data1: 0xB4BF_CC3A,
        data2: 0xDB2C,
        data3: 0x424C,
        data4: [0xB0, 0x29, 0x7F, 0xE9, 0x9A, 0x87, 0xC6, 0x41],
    };

    const FOLDERID_PICTURES: Guid = Guid {
        data1: 0x33E2_8130,
        data2: 0x4E1E,
        data3: 0x4676,
        data4: [0x83, 0x5A, 0x98, 0x39, 0x5C, 0x3B, 0xC3, 0xBB],
    };

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetKnownFolderPath(
            rfid: *const Guid,
            dw_flags: u32,
            h_token: isize,
            ppsz_path: *mut *mut u16,
        ) -> i32;
    }

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoTaskMemFree(pv: *mut std::ffi::c_void);
    }

    struct CoTaskMemPath(*mut u16);

    impl Drop for CoTaskMemPath {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `SHGetKnownFolderPath` and must be freed via `CoTaskMemFree`.
                unsafe {
                    CoTaskMemFree(self.0.cast());
                }
            }
        }
    }

    #[must_use]
    pub fn resolve_known_folder(name: &str) -> Option<PathBuf> {
        let guid = if name.eq_ignore_ascii_case("desktop") {
            &FOLDERID_DESKTOP
        } else if name.eq_ignore_ascii_case("pictures") {
            &FOLDERID_PICTURES
        } else {
            return None;
        };
        let mut pwstr: *mut u16 = std::ptr::null_mut();
        // SAFETY: `guid` points to a valid `KNOWNFOLDERID`, `pwstr` receives an allocated
        // NUL-terminated UTF-16 string freed unconditionally by `CoTaskMemPath::drop`.
        let hr = unsafe { SHGetKnownFolderPath(guid, 0, 0, &raw mut pwstr) };
        let _guard = CoTaskMemPath(pwstr);
        if hr != 0 || pwstr.is_null() {
            return None;
        }
        let mut len = 0usize;
        // SAFETY: `SHGetKnownFolderPath` succeeded and wrote a NUL-terminated UTF-16 string.
        while unsafe { *pwstr.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: `pwstr` is valid for `len` `u16` elements.
        let slice = unsafe { std::slice::from_raw_parts(pwstr, len) };
        Some(PathBuf::from(OsString::from_wide(slice)))
    }
}

/// Encodes a tightly-packed RGBA8 frame (`width * height * 4`) into a `CF_DIBV5` payload
/// (`124`-byte `BITMAPV5HEADER` with `BI_BITFIELDS` + bottom-up 32-bit BGRA scanlines).
///
/// # Errors
/// Returns an error if dimensions are zero/overflowing or `rgba.len() != width * height * 4`.
pub fn build_dibv5_from_rgba(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    const HEADER_SIZE: usize = 124;
    const BI_BITFIELDS: u32 = 3;
    const LCS_SRGB: u32 = 0x7352_4742;
    const LCS_GM_IMAGES: u32 = 4;

    if width == 0 || height == 0 {
        return Err("cannot encode empty image for clipboard".to_owned());
    }
    let w_i32 = i32::try_from(width).map_err(|_| "image width exceeds i32 range".to_owned())?;
    let h_i32 = i32::try_from(height).map_err(|_| "image height exceeds i32 range".to_owned())?;
    let w = width as usize;
    let h = height as usize;
    let stride = w
        .checked_mul(4)
        .ok_or_else(|| "image row stride overflows".to_owned())?;
    let pixel_bytes = stride
        .checked_mul(h)
        .ok_or_else(|| "image pixel buffer size overflows".to_owned())?;
    if rgba.len() != pixel_bytes {
        return Err(format!(
            "clipboard RGBA length mismatch: expected {pixel_bytes} bytes, got {}",
            rgba.len()
        ));
    }
    let size_image = u32::try_from(pixel_bytes)
        .map_err(|_| "clipboard image exceeds 32-bit DIB size limit".to_owned())?;

    let mut out = vec![0u8; HEADER_SIZE + pixel_bytes];
    out[0..4].copy_from_slice(&124u32.to_le_bytes()); // bV5Size
    out[4..8].copy_from_slice(&w_i32.to_le_bytes()); // bV5Width
    out[8..12].copy_from_slice(&h_i32.to_le_bytes()); // bV5Height (positive = bottom-up)
    out[12..14].copy_from_slice(&1u16.to_le_bytes()); // bV5Planes
    out[14..16].copy_from_slice(&32u16.to_le_bytes()); // bV5BitCount
    out[16..20].copy_from_slice(&BI_BITFIELDS.to_le_bytes()); // bV5Compression
    out[20..24].copy_from_slice(&size_image.to_le_bytes()); // bV5SizeImage
    out[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes()); // bV5RedMask
    out[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes()); // bV5GreenMask
    out[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes()); // bV5BlueMask
    out[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes()); // bV5AlphaMask
    out[56..60].copy_from_slice(&LCS_SRGB.to_le_bytes()); // bV5CSType
    out[108..112].copy_from_slice(&LCS_GM_IMAGES.to_le_bytes()); // bV5Intent

    let pixels_dst = &mut out[HEADER_SIZE..];
    for dst_row in 0..h {
        let src_row = h - 1 - dst_row;
        let src = &rgba[src_row * stride..(src_row + 1) * stride];
        let dst = &mut pixels_dst[dst_row * stride..(dst_row + 1) * stride];
        for (sp, dp) in src
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst.as_chunks_mut::<4>().0.iter_mut())
        {
            dp[0] = sp[2]; // B
            dp[1] = sp[1]; // G
            dp[2] = sp[0]; // R
            dp[3] = sp[3]; // A
        }
    }
    Ok(out)
}

/// Writes an RGBA8 frame (`width * height * 4`) to the OS clipboard as `CF_DIBV5` (`H04-01`).
///
/// # Errors
/// Returns an error if the dimensions/payload are invalid or the OS clipboard rejects the image.
pub fn write_clipboard_rgba_dib(width: u32, height: u32, rgba: &[u8]) -> Result<(), String> {
    let dib = build_dibv5_from_rgba(width, height, rgba)?;
    #[cfg(windows)]
    {
        clipboard_win32::write_dibv5(&dib)
    }
    #[cfg(not(windows))]
    {
        let _ = dib;
        Err("OS image clipboard is only supported on Windows".to_owned())
    }
}

/// Resolves Windows Known Folders (`"Desktop"`, `"Pictures"`) via `SHGetKnownFolderPath` (`Opus-#12`).
#[must_use]
pub fn resolve_known_screenshot_folder(name: &str) -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    {
        known_folder_win32::resolve_known_folder(name)
    }
    #[cfg(not(windows))]
    {
        let _ = name;
        None
    }
}

/// Reads plain UTF-8 text from the host OS clipboard (`CF_UNICODETEXT` on Windows).
#[must_use]
pub fn read_clipboard_text() -> Option<String> {
    #[cfg(windows)]
    {
        clipboard_win32::read_text()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::build_dibv5_from_rgba;

    #[test]
    fn h04_01_build_dibv5_from_rgba_writes_bottom_up_bgra_header_and_pixels() {
        // 2x2 RGBA image:
        // top row:    red (255,0,0,255), green (0,255,0,255)
        // bottom row: blue (0,0,255,255), semi-white (255,255,255,128)
        let rgba = [
            255, 0, 0, 255, 0, 255, 0, 255, // top row
            0, 0, 255, 255, 255, 255, 255, 128, // bottom row
        ];
        let dib = build_dibv5_from_rgba(2, 2, &rgba).expect("valid dibv5");
        assert_eq!(dib.len(), 124 + 16);
        assert_eq!(u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]), 124);
        assert_eq!(i32::from_le_bytes([dib[4], dib[5], dib[6], dib[7]]), 2);
        assert_eq!(i32::from_le_bytes([dib[8], dib[9], dib[10], dib[11]]), 2);
        assert_eq!(u16::from_le_bytes([dib[14], dib[15]]), 32);
        assert_eq!(u32::from_le_bytes([dib[16], dib[17], dib[18], dib[19]]), 3);
        assert_eq!(u32::from_le_bytes([dib[20], dib[21], dib[22], dib[23]]), 16);
        // Bottom-up: first DIB row is bottom source row (blue, semi-white) in BGRA.
        assert_eq!(&dib[124..132], &[255, 0, 0, 255, 255, 255, 255, 128]);
        // Second DIB row is top source row (red, green) in BGRA.
        assert_eq!(&dib[132..140], &[0, 0, 255, 255, 0, 255, 0, 255]);

        assert!(build_dibv5_from_rgba(0, 2, &[]).is_err());
        assert!(build_dibv5_from_rgba(2, 2, &[0; 12]).is_err());
    }
}
