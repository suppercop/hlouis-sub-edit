//! The only `unsafe` in this crate: Win32 cursor / DPI / GDI screen capture calls.

use crate::{Point, Rect};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, EnumDisplayMonitors, GdiFlush, GetDC, HBITMAP, HDC,
    HGDIOBJ, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MonitorFromPoint,
    ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor,
    MDT_EFFECTIVE_DPI, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN,
};
use windows::core::BOOL;

/// Sentinel returned by `SelectObject` when selecting a non-region GDI object fails.
const HGDI_ERROR_PTR: *mut core::ffi::c_void = (-1isize) as *mut core::ffi::c_void;

/// Makes the calling thread per-monitor-DPI-aware (v2) until dropped, so every coordinate and
/// screen DC below is in physical pixels regardless of the process manifest.
pub struct PhysicalPixels {
    previous: DPI_AWARENESS_CONTEXT,
}

impl PhysicalPixels {
    pub fn enter() -> Self {
        // SAFETY: changes only the calling thread's DPI awareness; the previous context is
        // restored on drop. A null return (unsupported) is handled by restoring nothing.
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        Self { previous }
    }
}

impl Drop for PhysicalPixels {
    fn drop(&mut self) {
        if !self.previous.0.is_null() {
            // SAFETY: restores the context returned by `SetThreadDpiAwarenessContext` above on
            // the same thread.
            unsafe {
                SetThreadDpiAwarenessContext(self.previous);
            }
        }
    }
}

/// Cursor position in the current thread's DPI awareness.
pub fn cursor_pos() -> windows::core::Result<Point> {
    let mut p = POINT::default();
    // SAFETY: `p` is a live, writable POINT.
    unsafe { GetCursorPos(&raw mut p)? };
    Ok(Point { x: p.x, y: p.y })
}

/// Virtual-screen rectangle (all monitors) in the current thread's DPI awareness.
pub fn virtual_screen() -> Rect {
    // SAFETY: `GetSystemMetrics` has no preconditions.
    unsafe {
        Rect {
            x: GetSystemMetrics(SM_XVIRTUALSCREEN),
            y: GetSystemMetrics(SM_YVIRTUALSCREEN),
            width: GetSystemMetrics(SM_CXVIRTUALSCREEN),
            height: GetSystemMetrics(SM_CYVIRTUALSCREEN),
        }
    }
}

/// Returns `true` if `p` lies on any active display monitor (excluding multi-monitor dead zones).
pub fn point_on_any_monitor(p: Point) -> bool {
    // SAFETY: `MonitorFromPoint` has no preconditions and returns NULL when `p` is outside all
    // monitors with `MONITOR_DEFAULTTONULL`.
    let mon = unsafe { MonitorFromPoint(POINT { x: p.x, y: p.y }, MONITOR_DEFAULTTONULL) };
    !mon.is_invalid()
}

/// Enumerates the bounding rectangles of all active monitors in physical virtual-screen pixels.
pub fn monitor_rects() -> Vec<Rect> {
    unsafe extern "system" fn enum_proc(
        _mon: HMONITOR,
        _dc: HDC,
        rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        if !rect.is_null() && data.0 != 0 {
            // SAFETY: `rect` is provided by Windows for the duration of this callback, and
            // `data` points to the live `Vec<Rect>` passed by `monitor_rects`.
            let r = unsafe { *rect };
            let out = unsafe { &mut *(data.0 as *mut Vec<Rect>) };
            out.push(Rect {
                x: r.left,
                y: r.top,
                width: r.right.saturating_sub(r.left),
                height: r.bottom.saturating_sub(r.top),
            });
        }
        BOOL(1)
    }

    let mut rects = Vec::with_capacity(4);
    let ptr = (&raw mut rects) as isize;
    // SAFETY: `rects` outlives the synchronous `EnumDisplayMonitors` call; `enum_proc` only
    // pushes onto `rects` on this thread.
    let ok = unsafe { EnumDisplayMonitors(None, None, Some(enum_proc), LPARAM(ptr)) };
    if !ok.as_bool() || rects.is_empty() {
        rects.push(virtual_screen());
    }
    rects
}

/// Effective DPI of the monitor nearest to `p` (96 = 100 %).
pub fn dpi_at(p: Point) -> Option<u32> {
    // SAFETY: `MonitorFromPoint` returns a monitor handle or NULL in 0-monitor/headless
    // sessions; we guard `mon.is_invalid()` before calling `GetDpiForMonitor`.
    unsafe {
        let mon = MonitorFromPoint(POINT { x: p.x, y: p.y }, MONITOR_DEFAULTTONEAREST);
        if mon.is_invalid() {
            return None;
        }
        let (mut dx, mut dy) = (0u32, 0u32);
        GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &raw mut dx, &raw mut dy).ok()?;
        Some(dx)
    }
}

/// Reusable GDI capture resources (DC + `DIBSection`) released in reverse order on drop.
pub struct ReusableCapture {
    screen: HDC,
    mem: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    width: i32,
    height: i32,
    byte_len: usize,
}

impl ReusableCapture {
    pub fn new() -> Self {
        Self {
            screen: HDC::default(),
            mem: HDC::default(),
            bitmap: HBITMAP::default(),
            old: HGDIOBJ::default(),
            bits: core::ptr::null_mut(),
            width: 0,
            height: 0,
            byte_len: 0,
        }
    }

    fn release_bitmap(&mut self) {
        // SAFETY: `self.old` and `self.bitmap` were created/selected on `self.mem` in `ensure`.
        unsafe {
            if !self.old.0.is_null() {
                SelectObject(self.mem, self.old);
                self.old = HGDIOBJ::default();
            }
            if !self.bitmap.0.is_null() {
                let _ = DeleteObject(self.bitmap.into());
                self.bitmap = HBITMAP::default();
            }
        }
        self.bits = core::ptr::null_mut();
        self.width = 0;
        self.height = 0;
        self.byte_len = 0;
    }

    /// Releases all cached GDI handles (bitmap, memory DC, screen DC) so the next capture
    /// acquires a fresh screen DC (e.g. after `WM_DISPLAYCHANGE` or monitor hotplug).
    pub fn reset(&mut self) {
        self.release_bitmap();
        // SAFETY: handles were obtained in `ensure` and are nulled immediately after release.
        unsafe {
            if !self.mem.0.is_null() {
                let _ = DeleteDC(self.mem);
                self.mem = HDC::default();
            }
            if !self.screen.0.is_null() {
                ReleaseDC(None::<HWND>, self.screen);
                self.screen = HDC::default();
            }
        }
    }

    fn ensure(&mut self, width: i32, height: i32) -> Result<(), &'static str> {
        let w = usize::try_from(width).map_err(|_| "negative width")?;
        let h = usize::try_from(height).map_err(|_| "negative height")?;
        let byte_len = w
            .checked_mul(h)
            .and_then(|px| px.checked_mul(4))
            .ok_or("capture size overflow")?;
        if w == 0 || h == 0 {
            return Err("bad capture buffer");
        }
        if self.width == width && self.height == height && !self.bits.is_null() {
            return Ok(());
        }
        self.release_bitmap();
        // SAFETY: standard GDI resource creation; handles are stored immediately and released
        // in `release_bitmap` / `Drop`.
        unsafe {
            if self.screen.0.is_null() {
                self.screen = GetDC(None);
                if self.screen.0.is_null() {
                    return Err("GetDC(screen) failed");
                }
            }
            if self.mem.0.is_null() {
                self.mem = CreateCompatibleDC(Some(self.screen));
                if self.mem.0.is_null() {
                    return Err("CreateCompatibleDC failed");
                }
            }
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: u32::try_from(std::mem::size_of::<BITMAPINFOHEADER>()).unwrap_or(40),
                    biWidth: width,
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = core::ptr::null_mut();
            self.bitmap = CreateDIBSection(
                Some(self.mem),
                &raw const info,
                DIB_RGB_COLORS,
                &raw mut bits,
                None,
                0,
            )
            .map_err(|_| "CreateDIBSection failed")?;
            if bits.is_null() {
                self.release_bitmap();
                return Err("CreateDIBSection returned no bits");
            }
            let old = SelectObject(self.mem, self.bitmap.into());
            if old.0.is_null() || old.0 == HGDI_ERROR_PTR {
                self.release_bitmap();
                return Err("SelectObject failed");
            }
            self.old = old;
            self.bits = bits.cast::<u8>();
            self.width = width;
            self.height = height;
            self.byte_len = byte_len;
        }
        Ok(())
    }

    /// Captures `r` and passes the top-down BGRA slice directly to `f` without an intermediate copy.
    pub fn capture_with<T>(
        &mut self,
        r: Rect,
        f: impl FnOnce(&[u8]) -> T,
    ) -> Result<T, &'static str> {
        self.ensure(r.width, r.height)?;
        // SAFETY: `self.mem`, `self.screen`, and `self.bitmap` are live; `GdiFlush()` ensures the
        // GDI command queue completes `BitBlt` before reading `self.bits` (`self.byte_len` bytes).
        let slice = unsafe {
            BitBlt(
                self.mem,
                0,
                0,
                r.width,
                r.height,
                Some(self.screen),
                r.x,
                r.y,
                // CAPTUREBLT includes layered (e.g. translucent) windows.
                SRCCOPY | CAPTUREBLT,
            )
            .map_err(|_| "BitBlt failed")?;
            let _ = GdiFlush();
            std::slice::from_raw_parts(self.bits, self.byte_len)
        };
        Ok(f(slice))
    }
}

impl Drop for ReusableCapture {
    fn drop(&mut self) {
        self.reset();
    }
}

/// Copies the screen rectangle `r` into `out` as top-down BGRA rows (`out.len()` must be
/// `r.width * r.height * 4`). Areas outside every monitor come back black.
pub fn capture_bgra(r: Rect, out: &mut [u8]) -> Result<(), &'static str> {
    let w = usize::try_from(r.width).map_err(|_| "negative width")?;
    let h = usize::try_from(r.height).map_err(|_| "negative height")?;
    let expected = w
        .checked_mul(h)
        .and_then(|px| px.checked_mul(4))
        .ok_or("capture size overflow")?;
    if w == 0 || h == 0 || out.len() != expected {
        return Err("bad capture buffer");
    }
    let mut cap = ReusableCapture::new();
    cap.capture_with(r, |src| out.copy_from_slice(src))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w14_p2_reusable_capture_with_gdi_flush_reads_4x4_bgra() {
        let mut expected = Vec::with_capacity(4 * 4 * 4);
        for i in 0..16u8 {
            expected.extend_from_slice(&[0x40 + i, 0x30 + i, 0x20 + i, 0xFF]);
        }
        // SAFETY: Allocates an isolated memory DC + 4x4 32-bit DIB section as a deterministic
        // `HDC` source for `ReusableCapture::capture_with` (`BitBlt` + `GdiFlush`), releasing all
        // GDI objects cleanly before returning.
        unsafe {
            let src_dc = CreateCompatibleDC(None);
            assert!(!src_dc.0.is_null(), "CreateCompatibleDC failed");
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: u32::try_from(std::mem::size_of::<BITMAPINFOHEADER>()).unwrap_or(40),
                    biWidth: 4,
                    biHeight: -4,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut src_bits: *mut core::ffi::c_void = core::ptr::null_mut();
            let src_bmp = CreateDIBSection(
                Some(src_dc),
                &raw const info,
                DIB_RGB_COLORS,
                &raw mut src_bits,
                None,
                0,
            )
            .expect("CreateDIBSection failed");
            let old = SelectObject(src_dc, src_bmp.into());
            core::ptr::copy_nonoverlapping(
                expected.as_ptr(),
                src_bits.cast::<u8>(),
                expected.len(),
            );
            let _ = GdiFlush();

            let mut cap = ReusableCapture::new();
            cap.screen = src_dc;
            let got = cap
                .capture_with(
                    Rect {
                        x: 0,
                        y: 0,
                        width: 4,
                        height: 4,
                    },
                    <[u8]>::to_vec,
                )
                .expect("BitBlt from memory DC with GdiFlush must succeed");
            assert_eq!(got, expected);

            // Clear borrowed memory DC before `ReusableCapture::drop` so it does not call `ReleaseDC`.
            cap.release_bitmap();
            if !cap.mem.0.is_null() {
                let _ = DeleteDC(cap.mem);
                cap.mem = HDC::default();
            }
            cap.screen = HDC::default();

            SelectObject(src_dc, old);
            let _ = DeleteObject(src_bmp.into());
            let _ = DeleteDC(src_dc);
        }
    }
}
