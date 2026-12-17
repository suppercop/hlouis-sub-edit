//! Isolated Win32 / DXGI / `DisplayConfig` FFI bindings for native HDR monitor detection
//! and click-through `Rgba16Float` child `HWND` swapchain hosting.
//!
//! All `unsafe` inside `app-native` is confined to this single module.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

#[cfg(any(windows, test))]
pub(crate) mod file_dialog_path;
#[cfg(windows)]
mod fonts_zip_picker;
#[cfg(windows)]
mod win_file_dialog;
#[cfg(windows)]
pub(crate) use fonts_zip_picker::{pick_fonts_zip_destination, pick_save_path_only};
#[cfg(windows)]
pub(crate) use win_file_dialog::{pick_folder, pick_open_file, pick_open_files, pick_save_file};

/// Snapshot of a display monitor's Windows HDR & luminance configuration.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct MonitorHdrRaw {
    pub monitor_key: isize,
    pub is_hdr_enabled: bool,
    pub sdr_white_nits: f32,
    pub max_luminance_nits: f32,
    pub min_luminance_nits: f32,
    pub max_full_frame_nits: f32,
    pub bits_per_color: u8,
}

#[cfg(windows)]
mod imp {
    use super::MonitorHdrRaw;
    use egui_wgpu::wgpu;
    use std::num::NonZeroIsize;
    use std::sync::Once;
    use windows::Win32::Devices::Display::{
        DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
        DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SDR_WHITE_LEVEL,
        DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes,
        QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
    };
    use windows::Win32::Foundation::{ERROR_SUCCESS, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ERROR_NOT_FOUND, IDXGIFactory1, IDXGIOutput6,
    };
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, HBRUSH, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW,
        MonitorFromWindow,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, HCURSOR, HICON, HTTRANSPARENT, HWND_TOP,
        PostMessageW, RegisterClassExW, SW_HIDE, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOOWNERZORDER,
        SWP_SHOWWINDOW, SetWindowPos, ShowWindow, ShowWindowAsync, WM_APP, WM_ERASEBKGND,
        WM_NCHITTEST, WNDCLASSEXW, WS_CHILD, WS_CLIPSIBLINGS, WS_EX_NOACTIVATE,
        WS_EX_NOPARENTNOTIFY, WS_EX_TRANSPARENT,
    };
    use windows::core::{Interface as _, PCWSTR};

    const WM_HDR_CHILD_DESTROY: u32 = WM_APP + 1;

    // NUL-terminated UTF-16 class name: "HlouisHdrVideoOverlay\0".
    const HDR_CHILD_CLASS_W: &[u16] = &[
        b'H' as u16,
        b'l' as u16,
        b'o' as u16,
        b'u' as u16,
        b'i' as u16,
        b's' as u16,
        b'H' as u16,
        b'd' as u16,
        b'r' as u16,
        b'V' as u16,
        b'i' as u16,
        b'd' as u16,
        b'e' as u16,
        b'o' as u16,
        b'O' as u16,
        b'v' as u16,
        b'e' as u16,
        b'r' as u16,
        b'l' as u16,
        b'a' as u16,
        b'y' as u16,
        0,
    ];

    static REGISTER_CLASS: Once = Once::new();

    #[inline]
    fn hwnd_from_isize(raw: isize) -> Option<HWND> {
        (raw != 0).then_some(HWND(raw as *mut std::ffi::c_void))
    }

    // SAFETY: Standard Win32 window procedure signature invoked by USER32.
    unsafe extern "system" fn hdr_child_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
            WM_ERASEBKGND => LRESULT(1),
            WM_HDR_CHILD_DESTROY => {
                // SAFETY: Posted exclusively by `HdrChildHwnd::drop` on another thread to destroy
                // the child window on its creating UI thread where `DestroyWindow` succeeds.
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                LRESULT(0)
            }
            _ => {
                // SAFETY: `hwnd`, `msg`, `wparam`, `lparam` come directly from Windows message dispatch.
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
    }

    fn ensure_child_class_registered() -> Option<HINSTANCE> {
        // SAFETY: `GetModuleHandleW(None)` returns the current executable module handle cleanly.
        let module = unsafe { GetModuleHandleW(PCWSTR::null()) }.ok()?;
        let hinstance = HINSTANCE(module.0);
        REGISTER_CLASS.call_once(|| {
            let wc = WNDCLASSEXW {
                cbSize: u32::try_from(size_of::<WNDCLASSEXW>()).unwrap_or(0),
                lpfnWndProc: Some(hdr_child_wndproc),
                hInstance: hinstance,
                hIcon: HICON::default(),
                hCursor: HCURSOR::default(),
                hbrBackground: HBRUSH::default(),
                lpszClassName: PCWSTR(HDR_CHILD_CLASS_W.as_ptr()),
                ..Default::default()
            };
            // SAFETY: `wc` is valid, initialized on the stack, with static NUL-terminated UTF-16 name.
            unsafe {
                let _ = RegisterClassExW(&raw const wc);
            }
        });
        Some(hinstance)
    }

    pub(crate) fn monitor_handle_for_window(parent_hwnd: isize) -> Option<isize> {
        let hwnd = hwnd_from_isize(parent_hwnd)?;
        // SAFETY: `MonitorFromWindow` accepts any valid or stale HWND and returns null on failure.
        let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        (!hmon.is_invalid()).then_some(hmon.0 as isize)
    }

    #[allow(clippy::cast_possible_truncation)]
    fn sdr_white_nits_for_monitor(hmonitor: HMONITOR) -> Option<f32> {
        let mut monitor_info = MONITORINFOEXW::default();
        monitor_info.monitorInfo.cbSize = u32::try_from(size_of::<MONITORINFOEXW>()).ok()?;
        let lpmi = (&raw mut monitor_info).cast::<MONITORINFO>();
        // SAFETY: `lpmi` points to initialized `MONITORINFOEXW` with `cbSize` set.
        if !unsafe { GetMonitorInfoW(hmonitor, lpmi) }.as_bool() {
            return None;
        }
        let gdi_device_name = monitor_info.szDevice;

        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        // SAFETY: output counts point to stack `u32` variables.
        if unsafe {
            GetDisplayConfigBufferSizes(
                QDC_ONLY_ACTIVE_PATHS,
                &raw mut path_count,
                &raw mut mode_count,
            )
        } != ERROR_SUCCESS
        {
            return None;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        // SAFETY: `paths` and `modes` buffers match the reported `path_count` and `mode_count`.
        if unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &raw mut path_count,
                paths.as_mut_ptr(),
                &raw mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        } != ERROR_SUCCESS
        {
            return None;
        }

        for path in paths.iter().take(path_count as usize) {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            source.header.size =
                u32::try_from(size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>()).ok()?;
            source.header.adapterId = path.sourceInfo.adapterId;
            source.header.id = path.sourceInfo.id;
            // SAFETY: `source.header` is initialized with the matching Win32 struct type & byte size.
            if unsafe { DisplayConfigGetDeviceInfo(&raw mut source.header) }
                != ERROR_SUCCESS.0.cast_signed()
            {
                continue;
            }
            if source.viewGdiDeviceName != gdi_device_name {
                continue;
            }

            let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL::default();
            white.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL;
            white.header.size = u32::try_from(size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>()).ok()?;
            white.header.adapterId = path.targetInfo.adapterId;
            white.header.id = path.targetInfo.id;
            // SAFETY: `white.header` is initialized with the matching Win32 struct type & byte size.
            if unsafe { DisplayConfigGetDeviceInfo(&raw mut white.header) }
                != ERROR_SUCCESS.0.cast_signed()
            {
                return None;
            }
            return (white.SDRWhiteLevel > 0).then(|| white.SDRWhiteLevel as f32 * 80.0 / 1000.0);
        }
        None
    }

    pub(crate) fn query_monitor_hdr_info(parent_hwnd: isize) -> Option<MonitorHdrRaw> {
        let hwnd = hwnd_from_isize(parent_hwnd)?;
        // SAFETY: `MonitorFromWindow` safely resolves nearest monitor handle.
        let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        if hmon.is_invalid() {
            return None;
        }
        // SAFETY: `CreateDXGIFactory1` creates a temporary read-only enumeration factory.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
        for adapter_idx in 0.. {
            // SAFETY: `factory` is a valid COM interface; `EnumAdapters1` only takes an index.
            let adapter = match unsafe { factory.EnumAdapters1(adapter_idx) } {
                Ok(a) => a,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(_) => break,
            };
            for output_idx in 0.. {
                // SAFETY: `adapter` is valid; `EnumOutputs` only takes an index.
                let output = match unsafe { adapter.EnumOutputs(output_idx) } {
                    Ok(o) => o,
                    Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(_) => break,
                };
                // SAFETY: `output` is valid; `GetDesc` fills a stack descriptor.
                let Ok(desc) = (unsafe { output.GetDesc() }) else {
                    continue;
                };
                if desc.Monitor != hmon {
                    continue;
                }
                let Ok(output6) = output.cast::<IDXGIOutput6>() else {
                    return None;
                };
                // SAFETY: `output6` is valid; `GetDesc1` fills `DXGI_OUTPUT_DESC1`.
                let desc1 = unsafe { output6.GetDesc1() }.ok()?;
                let is_hdr_enabled = desc1.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
                    || desc1.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709;
                let sdr_white_nits = sdr_white_nits_for_monitor(hmon).unwrap_or(203.0);
                return Some(MonitorHdrRaw {
                    monitor_key: hmon.0 as isize,
                    is_hdr_enabled,
                    sdr_white_nits,
                    max_luminance_nits: desc1.MaxLuminance,
                    min_luminance_nits: desc1.MinLuminance,
                    max_full_frame_nits: desc1.MaxFullFrameLuminance,
                    bits_per_color: u8::try_from(desc1.BitsPerColor).unwrap_or(8),
                });
            }
        }
        None
    }

    pub(crate) struct HdrChildHwnd {
        hwnd: isize,
        creator_thread: std::thread::ThreadId,
    }

    impl HdrChildHwnd {
        pub(crate) fn create(parent_hwnd: isize, rect_px: [i32; 4]) -> Option<Self> {
            let parent = hwnd_from_isize(parent_hwnd)?;
            let hinstance = ensure_child_class_registered()?;
            let x = rect_px[0];
            let y = rect_px[1];
            let w = rect_px[2].saturating_sub(rect_px[0]).max(1);
            let h = rect_px[3].saturating_sub(rect_px[1]).max(1);
            // SAFETY: Class was registered above, `parent` is a valid HWND, static class string is NUL-terminated.
            let child = unsafe {
                CreateWindowExW(
                    WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_NOPARENTNOTIFY,
                    PCWSTR(HDR_CHILD_CLASS_W.as_ptr()),
                    PCWSTR::null(),
                    WS_CHILD | WS_CLIPSIBLINGS,
                    x,
                    y,
                    w,
                    h,
                    Some(parent),
                    None,
                    Some(hinstance),
                    None,
                )
            }
            .ok()?;
            (!child.is_invalid()).then_some(Self {
                hwnd: child.0 as isize,
                creator_thread: std::thread::current().id(),
            })
        }

        pub(crate) fn set_bounds_preserving_visibility(&self, rect_px: [i32; 4]) {
            let Some(hwnd) = hwnd_from_isize(self.hwnd) else {
                return;
            };
            let x = rect_px[0];
            let y = rect_px[1];
            let w = rect_px[2].saturating_sub(rect_px[0]).max(1);
            let h = rect_px[3].saturating_sub(rect_px[1]).max(1);
            // SAFETY: `self.hwnd` is exclusively owned by this wrapper and destroyed only in `Drop`.
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOP),
                    x,
                    y,
                    w,
                    h,
                    SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                );
            }
        }

        pub(crate) fn set_bounds_and_visibility(&self, rect_px: [i32; 4], visible: bool) {
            let Some(hwnd) = hwnd_from_isize(self.hwnd) else {
                return;
            };
            let x = rect_px[0];
            let y = rect_px[1];
            let w = rect_px[2].saturating_sub(rect_px[0]).max(1);
            let h = rect_px[3].saturating_sub(rect_px[1]).max(1);
            let flags = SWP_NOACTIVATE
                | SWP_NOOWNERZORDER
                | if visible {
                    SWP_SHOWWINDOW
                } else {
                    SWP_HIDEWINDOW
                };
            // SAFETY: `self.hwnd` is exclusively owned by this wrapper and destroyed only in `Drop`.
            unsafe {
                let _ = SetWindowPos(hwnd, Some(HWND_TOP), x, y, w, h, flags);
            }
        }

        pub(crate) fn hide(&self) {
            let Some(hwnd) = hwnd_from_isize(self.hwnd) else {
                return;
            };
            // SAFETY: `self.hwnd` is a valid child window owned by `self`.
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        }

        pub(crate) fn create_wgpu_surface(
            &self,
            instance: &wgpu::Instance,
        ) -> Result<wgpu::Surface<'static>, String> {
            let Some(nz_hwnd) = NonZeroIsize::new(self.hwnd) else {
                return Err("invalid zero child HWND".to_owned());
            };
            let mut win_handle = wgpu::rwh::Win32WindowHandle::new(nz_hwnd);
            // SAFETY: `GetModuleHandleW(None)` retrieves the process HINSTANCE cleanly.
            if let Ok(module) = unsafe { GetModuleHandleW(PCWSTR::null()) } {
                win_handle.hinstance = NonZeroIsize::new(module.0 as isize);
            }
            let raw_window_handle = wgpu::rwh::RawWindowHandle::Win32(win_handle);
            let raw_display_handle =
                wgpu::rwh::RawDisplayHandle::Windows(wgpu::rwh::WindowsDisplayHandle::new());
            // SAFETY: `self.hwnd` remains alive until `Drop`, and `HdrSurface` drops `surface`
            // strictly before dropping `HdrChildHwnd`.
            unsafe {
                instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                    raw_display_handle: Some(raw_display_handle),
                    raw_window_handle,
                })
            }
            .map_err(|e| format!("create HDR wgpu surface: {e}"))
        }
    }

    impl Drop for HdrChildHwnd {
        fn drop(&mut self) {
            if let Some(hwnd) = hwnd_from_isize(self.hwnd) {
                if std::thread::current().id() == self.creator_thread {
                    // SAFETY: Same thread that called `CreateWindowExW`; `wgpu::Surface` is already dropped.
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                } else {
                    // Win32 forbids `DestroyWindow` from another thread: hide asynchronously and
                    // marshal destruction back to the creator thread's message queue.
                    // SAFETY: `hwnd` is exclusively owned and valid until `WM_HDR_CHILD_DESTROY` runs.
                    unsafe {
                        let _ = ShowWindowAsync(hwnd, SW_HIDE);
                        let _ =
                            PostMessageW(Some(hwnd), WM_HDR_CHILD_DESTROY, WPARAM(0), LPARAM(0));
                    }
                }
            }
            self.hwnd = 0;
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, HWND_MESSAGE, IsWindow, MSG, PM_REMOVE, PeekMessageW,
            TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE,
        };

        #[test]
        fn hdr_child_hwnd_drop_on_worker_thread_destroys_window_via_message_marshal() {
            // SAFETY: Creating a local message-only parent window for isolated lifecycle test.
            let hinst = ensure_child_class_registered().expect("class registered");
            let parent = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    PCWSTR(HDR_CHILD_CLASS_W.as_ptr()),
                    PCWSTR::null(),
                    WINDOW_STYLE::default(),
                    0,
                    0,
                    16,
                    16,
                    Some(HWND_MESSAGE),
                    None,
                    Some(hinst),
                    None,
                )
            }
            .expect("create message-only parent");

            let child =
                HdrChildHwnd::create(parent.0 as isize, [0, 0, 32, 32]).expect("create child");
            let raw_child = child.hwnd;
            // Dropping on a worker thread must NOT leak the HWND once creator thread pumps messages.
            std::thread::spawn(move || drop(child))
                .join()
                .expect("join");

            let mut msg = MSG::default();
            // SAFETY: Standard thread message pump on owning thread.
            unsafe {
                while PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&raw const msg);
                    DispatchMessageW(&raw const msg);
                }
                assert!(
                    !IsWindow(hwnd_from_isize(raw_child)).as_bool(),
                    "cross-thread HdrChildHwnd drop must destroy the child HWND cleanly"
                );
                let _ = DestroyWindow(parent);
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::MonitorHdrRaw;
    use egui_wgpu::wgpu;

    pub(crate) fn monitor_handle_for_window(_parent_hwnd: isize) -> Option<isize> {
        None
    }

    pub(crate) fn query_monitor_hdr_info(_parent_hwnd: isize) -> Option<MonitorHdrRaw> {
        None
    }

    pub(crate) struct HdrChildHwnd;

    impl HdrChildHwnd {
        pub(crate) fn create(_parent_hwnd: isize, _rect_px: [i32; 4]) -> Option<Self> {
            None
        }

        pub(crate) fn set_bounds_and_visibility(&self, _rect_px: [i32; 4], _visible: bool) {}

        pub(crate) fn hide(&self) {}

        pub(crate) fn create_wgpu_surface(
            &self,
            _instance: &wgpu::Instance,
        ) -> Result<wgpu::Surface<'static>, String> {
            Err("Windows HDR child surface is only available on Windows".to_owned())
        }
    }
}

#[cfg(windows)]
mod file_modal {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId, IsIconic,
    };

    fn owned_window(raw: isize) -> Option<HWND> {
        if raw == 0 {
            return None;
        }
        let hwnd = HWND(raw as *mut std::ffi::c_void);
        let mut pid = 0;
        // SAFETY: USER32 validates the possibly stale registered HWND; pid is a live output.
        unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
        (pid == std::process::id()).then_some(hwnd)
    }

    // Consider only the two registered editor windows. Never parent to a different
    // application, a tooltip or a transient OS dialog from the same process.
    fn targets(
        main: isize,
        detached: isize,
        foreground: isize,
        main_iconic: bool,
        detached_iconic: bool,
    ) -> (isize, isize) {
        if detached != 0
            && detached != main
            && (main == 0 || (!detached_iconic && (foreground == detached || main_iconic)))
        {
            (detached, main)
        } else {
            (main, if detached == main { 0 } else { detached })
        }
    }

    /// Held across the synchronous picker, including error and cancellation returns.
    pub(crate) struct FileModal {
        pub(crate) owner: isize,
        disabled: isize,
    }

    impl FileModal {
        pub(crate) fn begin(main: isize, detached: isize) -> Self {
            let status = |raw| {
                owned_window(raw).map_or((0, false), |hwnd| {
                    // SAFETY: handle belongs to this process; both are read-only queries.
                    unsafe {
                        if IsWindowEnabled(hwnd).as_bool() {
                            (raw, IsIconic(hwnd).as_bool())
                        } else {
                            (0, false)
                        }
                    }
                })
            };
            let (main, main_iconic) = status(main);
            let (detached, detached_iconic) = status(detached);
            // SAFETY: GetForegroundWindow borrows no pointers and may return null.
            let active = unsafe { GetForegroundWindow() }.0 as isize;
            let (owner, sibling) = targets(main, detached, active, main_iconic, detached_iconic);
            let mut disabled = 0;
            if let Some(hwnd) = owned_window(sibling) {
                // SAFETY: synchronous UI-thread call on our other top-level window.
                // TRUE means it was disabled already; never re-enable someone else's lock.
                if !unsafe { EnableWindow(hwnd, false) }.as_bool() {
                    disabled = sibling;
                }
            }
            Self { owner, disabled }
        }
    }

    impl Drop for FileModal {
        fn drop(&mut self) {
            if let Some(hwnd) = owned_window(self.disabled) {
                // SAFETY: re-check ownership after the nested modal loop before restoring input.
                let _ = unsafe { EnableWindow(hwnd, true) };
            }
        }
    }

    #[test]
    fn w19_modal_locks_only_the_other_editor_window_and_prefers_the_active_one() {
        assert_eq!(targets(11, 22, 22, false, false), (22, 11));
        assert_eq!(targets(11, 22, 11, false, false), (11, 22));
        assert_eq!(targets(11, 22, 99, true, false), (22, 11));
        assert_eq!(targets(11, 22, 99, false, false), (11, 22));
        assert_eq!(targets(11, 22, 22, false, true), (11, 22));
        assert_eq!(targets(11, 11, 11, false, false), (11, 0));
        assert_eq!(targets(11, 0, 0, false, false), (11, 0));
        assert_eq!(targets(0, 22, 0, false, false), (22, 0));
    }
}

#[cfg(windows)]
pub(crate) use file_modal::FileModal;

#[cfg(any(not(windows), test))]
pub(crate) struct OwnerHwnd(std::num::NonZeroIsize);

#[cfg(any(not(windows), test))]
impl OwnerHwnd {
    pub(crate) fn new(hwnd: isize) -> Option<Self> {
        std::num::NonZeroIsize::new(hwnd).map(Self)
    }
}

#[cfg(any(not(windows), test))]
impl egui_wgpu::wgpu::rwh::HasWindowHandle for OwnerHwnd {
    fn window_handle(
        &self,
    ) -> Result<egui_wgpu::wgpu::rwh::WindowHandle<'_>, egui_wgpu::wgpu::rwh::HandleError> {
        let mut win = egui_wgpu::wgpu::rwh::Win32WindowHandle::new(self.0);
        #[cfg(windows)]
        {
            // SAFETY: `GetModuleHandleW(None)` retrieves the current process `HINSTANCE` cleanly.
            if let Ok(module) = unsafe {
                windows::Win32::System::LibraryLoader::GetModuleHandleW(
                    windows::core::PCWSTR::null(),
                )
            } {
                win.hinstance = std::num::NonZeroIsize::new(module.0 as isize);
            }
        }
        // SAFETY: `self.0` holds a live top-level Win32 `HWND` for the synchronous modal file
        // dialog duration, matching the returned `WindowHandle<'_>` borrow lifetime.
        Ok(unsafe {
            egui_wgpu::wgpu::rwh::WindowHandle::borrow_raw(
                egui_wgpu::wgpu::rwh::RawWindowHandle::Win32(win),
            )
        })
    }
}

#[cfg(any(not(windows), test))]
impl egui_wgpu::wgpu::rwh::HasDisplayHandle for OwnerHwnd {
    fn display_handle(
        &self,
    ) -> Result<egui_wgpu::wgpu::rwh::DisplayHandle<'_>, egui_wgpu::wgpu::rwh::HandleError> {
        let disp = egui_wgpu::wgpu::rwh::WindowsDisplayHandle::new();
        // SAFETY: `WindowsDisplayHandle` carries zero borrowed pointers or OS handles.
        Ok(unsafe {
            egui_wgpu::wgpu::rwh::DisplayHandle::borrow_raw(
                egui_wgpu::wgpu::rwh::RawDisplayHandle::Windows(disp),
            )
        })
    }
}

pub(crate) use imp::{HdrChildHwnd, monitor_handle_for_window, query_monitor_hdr_info};
