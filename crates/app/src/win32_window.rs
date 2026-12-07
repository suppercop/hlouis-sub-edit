//! Window placement sanitization and Windows caption-bar subclassing for modal-open states.

use settings::UiStatePrefs;

/// Logical/physical monitor work area descriptor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WorkArea {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub scale: f32,
}

impl Default for WorkArea {
    fn default() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1032.0,
            scale: 1.0,
        }
    }
}

/// Client-space physical pixel rectangle `[left, right) x [top, bottom)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalRectPx {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// Physical pixel hit target and millisecond span for lock-free Win32 `WM_LBUTTONDOWN` fast-play.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FastPlayTargetConfig {
    pub rect_px: PhysicalRectPx,
    pub start_ms: u64,
    pub end_ms: u64,
}

/// Converts a logical `egui::Rect` into client-space physical pixels at `pixels_per_point`.
#[must_use]
#[allow(clippy::cast_possible_truncation)]
pub fn physical_rect_from_logical(
    rect: eframe::egui::Rect,
    pixels_per_point: f32,
) -> Option<PhysicalRectPx> {
    if !pixels_per_point.is_finite()
        || pixels_per_point <= 0.0
        || !rect.min.x.is_finite()
        || !rect.min.y.is_finite()
        || !rect.max.x.is_finite()
        || !rect.max.y.is_finite()
    {
        return None;
    }
    let left = (rect.min.x * pixels_per_point).round() as i32;
    let top = (rect.min.y * pixels_per_point).round() as i32;
    let right = (rect.max.x * pixels_per_point).round() as i32;
    let bottom = (rect.max.y * pixels_per_point).round() as i32;
    (left < right && top < bottom).then_some(PhysicalRectPx {
        left,
        top,
        right,
        bottom,
    })
}

/// Returns `true` when client-pixel `(x, y)` lies inside `[left, right) x [top, bottom)`.
#[must_use]
pub const fn point_in_physical_rect(x: i32, y: i32, rect: PhysicalRectPx) -> bool {
    x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom
}

/// Unpacks signed 16-bit screen/client coordinates `(x, y)` from a Win32 `LPARAM`.
#[inline]
#[must_use]
#[allow(clippy::cast_possible_truncation)]
pub fn unpack_lparam_xy(lparam: isize) -> (i32, i32) {
    (
        i32::from((lparam & 0xFFFF) as i16),
        i32::from(((lparam >> 16) & 0xFFFF) as i16),
    )
}

fn try_trigger_fast_play_slot(
    x: i32,
    y: i32,
    modal_blocked: bool,
    target: Option<FastPlayTargetConfig>,
    control: Option<&app_native::NativeAudioControl>,
) -> bool {
    if modal_blocked {
        return false;
    }
    let Some(target) = target else {
        return false;
    };
    if target.start_ms >= target.end_ms || !point_in_physical_rect(x, y, target.rect_px) {
        return false;
    }
    control.is_some_and(|c| c.try_fast_play_ms(target.start_ms, target.end_ms))
}

/// Logical height (points) of the custom Windows caption strip rendered at the top of the frame.
pub const CAPTION_HEIGHT_LOGICAL: f32 = 30.0;
/// Logical width (points) of each right-aligned caption button (`—`, `□`/`❐`, `✕`).
pub const CAPTION_BUTTON_WIDTH_LOGICAL: f32 = 46.0;
/// Logical height (points) of the top resize border when the window is not maximized.
pub const CAPTION_TOP_RESIZE_LOGICAL: f32 = 6.0;
/// Logical width (points) of the top-left / top-right corner resize grip when not maximized.
pub const CAPTION_CORNER_WIDTH_LOGICAL: f32 = 8.0;

pub const HTNOWHERE: isize = 0;
pub const HTCLIENT: isize = 1;
pub const HTCAPTION: isize = 2;
pub const HTTOP: isize = 12;
pub const HTTOPLEFT: isize = 13;
pub const HTTOPRIGHT: isize = 14;

/// Classifies screen coordinates `(x, y)` inside the top caption strip of the main window client
/// rect, returning `Some(HT*)` for top resize borders, client-owned `—`/`□`/`✕` buttons, and the
/// draggable caption area, or `None` to delegate to the default window procedure.
#[must_use]
#[allow(clippy::too_many_arguments, clippy::cast_possible_truncation)]
pub fn classify_caption_hit(
    x: i32,
    y: i32,
    client_left: i32,
    client_top: i32,
    client_right: i32,
    client_bottom: i32,
    scale: f32,
    is_zoomed: bool,
    modal_blocked: bool,
) -> Option<isize> {
    if x < client_left || x >= client_right || y < client_top || y >= client_bottom {
        return None;
    }
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let rel_y = y - client_top;
    let top_border_px = (CAPTION_TOP_RESIZE_LOGICAL * scale).round() as i32;
    let corner_w_px = (CAPTION_CORNER_WIDTH_LOGICAL * scale).round() as i32;
    let caption_h_px = (CAPTION_HEIGHT_LOGICAL * scale).round() as i32;
    let btn_w_px = (CAPTION_BUTTON_WIDTH_LOGICAL * scale).round() as i32;
    let buttons_w_px = 3 * btn_w_px;

    if !is_zoomed && rel_y < top_border_px {
        if modal_blocked {
            return Some(HTNOWHERE);
        }
        if x < client_left + corner_w_px {
            return Some(HTTOPLEFT);
        }
        if x >= client_right - corner_w_px {
            return Some(HTTOPRIGHT);
        }
        return Some(HTTOP);
    }
    if rel_y < caption_h_px {
        if x >= client_right - buttons_w_px {
            return Some(HTCLIENT);
        }
        return Some(if modal_blocked { HTNOWHERE } else { HTCAPTION });
    }
    None
}

/// Identifies one of the three right-aligned Windows caption buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptionButtonKind {
    Minimize,
    MaximizeRestore,
    Close,
}

/// Resolved background highlight and foreground glyph color for a caption button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptionButtonColors {
    pub bg: Option<eframe::egui::Color32>,
    pub fg: eframe::egui::Color32,
}

/// Visual interaction state for a Windows caption button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptionInteraction {
    Idle,
    Hovered,
    Pressed,
    Disabled,
}

impl CaptionInteraction {
    /// Derives the interaction state from modal blocking, hover, and pointer-press flags.
    #[must_use]
    pub const fn from_flags(modal_open: bool, hovered: bool, pressed: bool) -> Self {
        if modal_open {
            Self::Disabled
        } else if pressed {
            Self::Pressed
        } else if hovered {
            Self::Hovered
        } else {
            Self::Idle
        }
    }
}

/// Computes unmistakable hover/pressed fills for `—`, `□`/`❐`, and `✕`, and dims/disables all
/// interactive feedback when an application modal is open.
#[must_use]
pub fn caption_button_colors(
    kind: CaptionButtonKind,
    is_dark: bool,
    interaction: CaptionInteraction,
    text_primary: eframe::egui::Color32,
    text_disabled: eframe::egui::Color32,
) -> CaptionButtonColors {
    use eframe::egui::Color32;

    if interaction == CaptionInteraction::Disabled {
        return CaptionButtonColors {
            bg: None,
            fg: text_disabled,
        };
    }
    match kind {
        CaptionButtonKind::Minimize | CaptionButtonKind::MaximizeRestore => {
            let bg = match interaction {
                CaptionInteraction::Pressed => Some(if is_dark {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 68)
                } else {
                    Color32::from_rgba_unmultiplied(0, 0, 0, 68)
                }),
                CaptionInteraction::Hovered => Some(if is_dark {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 46)
                } else {
                    Color32::from_rgba_unmultiplied(0, 0, 0, 42)
                }),
                CaptionInteraction::Idle | CaptionInteraction::Disabled => None,
            };
            CaptionButtonColors {
                bg,
                fg: text_primary,
            }
        }
        CaptionButtonKind::Close => {
            let bg = match interaction {
                CaptionInteraction::Pressed => Some(Color32::from_rgb(177, 38, 24)),
                CaptionInteraction::Hovered => Some(Color32::from_rgb(196, 43, 28)),
                CaptionInteraction::Idle | CaptionInteraction::Disabled => None,
            };
            let fg = if matches!(
                interaction,
                CaptionInteraction::Hovered | CaptionInteraction::Pressed
            ) {
                Color32::WHITE
            } else {
                text_primary
            };
            CaptionButtonColors { bg, fg }
        }
    }
}

/// Sanitized non-maximized ("Restore Down") window bounds in logical coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NormalWindowRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// Computes a centered normal ("Restore Down") rectangle covering ~78% x 80% of `work`, clamped to
/// `[min 880x540, max 1360x820]` when space allows and strictly `<= 84%` of `work` at any DPI.
#[must_use]
pub fn centered_normal_rect(work: WorkArea) -> NormalWindowRect {
    let work_w = work.width.max(320.0);
    let work_h = work.height.max(240.0);
    let cap_w = (work_w * 0.84).floor().max(320.0);
    let cap_h = (work_h * 0.84).floor().max(240.0);

    let min_w = 880.0_f32.min(cap_w);
    let min_h = 540.0_f32.min(cap_h);
    let max_w = 1360.0_f32.min(cap_w).max(min_w);
    let max_h = 820.0_f32.min(cap_h).max(min_h);

    let width = (work_w * 0.78).round().clamp(min_w, max_w);
    let height = (work_h * 0.80).round().clamp(min_h, max_h);
    let x = (work.x + (work_w - width) * 0.5).round();
    let y = (work.y + (work_h - height) * 0.5).round();

    NormalWindowRect {
        x,
        y,
        width,
        height,
    }
}

/// Returns `true` if persisted normal dimensions look missing, corrupted, or polluted with a
/// maximized frame relative to `work`.
#[cfg(test)]
#[must_use]
pub fn is_polluted_geometry(ui_state: &UiStatePrefs, work: WorkArea) -> bool {
    is_polluted_geometry_on_monitors(ui_state, std::slice::from_ref(&work), work)
}

/// Returns `true` if persisted normal dimensions look missing, minimized (`-32000`), corrupted,
/// or out-of-bounds / maximized-polluted across every active monitor in `monitors` (`D-28`).
#[must_use]
pub fn is_polluted_geometry_on_monitors(
    ui_state: &UiStatePrefs,
    monitors: &[WorkArea],
    primary: WorkArea,
) -> bool {
    let (Some(width), Some(height)) = (ui_state.window_width, ui_state.window_height) else {
        return true;
    };
    if !width.is_finite() || !height.is_finite() || width < 400.0 || height < 300.0 {
        return true;
    }
    let (Some(pos_x), Some(pos_y)) = (ui_state.window_x, ui_state.window_y) else {
        return true;
    };
    if !pos_x.is_finite() || !pos_y.is_finite() || pos_x <= -30_000.0 || pos_y <= -30_000.0 {
        return true;
    }
    let list = if monitors.is_empty() {
        std::slice::from_ref(&primary)
    } else {
        monitors
    };
    // Maximized Win32 windows often record outer border offsets like (-8, -8), and Windows
    // normal/snapped windows include an invisible ~7px left DWM resize border.
    let margin_tolerance = if ui_state.window_maximized { 2.0 } else { 10.0 };
    for &work in list {
        let maximized_bleed = if ui_state.window_maximized {
            width >= work.width * 0.90 || height >= work.height * 0.90
        } else {
            width >= work.width * 0.90 && height >= work.height * 0.90
        };
        if maximized_bleed {
            continue;
        }
        let work_right = work.x + work.width;
        let work_bottom = work.y + work.height;
        if pos_x >= work.x - margin_tolerance
            && pos_y >= work.y - margin_tolerance
            && pos_x + width <= work_right + 16.0
            && pos_y + height <= work_bottom + 16.0
        {
            return false;
        }
    }
    true
}

/// Replaces missing or maximized-polluted `UiStatePrefs` normal geometry with a centered `~78% x 80%`
/// rectangle so clicking Restore Down always reveals a cleanly sized non-maximized window.
#[cfg(test)]
#[must_use]
pub fn sanitize_loaded_geometry(u: &mut UiStatePrefs, work: WorkArea) -> NormalWindowRect {
    sanitize_loaded_geometry_on_monitors(u, std::slice::from_ref(&work), work)
}

/// Multi-monitor version of [`sanitize_loaded_geometry`] (`D-28`): preserves valid window rects on
/// any attached monitor (including negative secondary-monitor coordinates) and resets polluted ones
/// onto `primary`.
#[must_use]
pub fn sanitize_loaded_geometry_on_monitors(
    u: &mut UiStatePrefs,
    monitors: &[WorkArea],
    primary: WorkArea,
) -> NormalWindowRect {
    if is_polluted_geometry_on_monitors(u, monitors, primary) {
        let fallback = centered_normal_rect(primary);
        u.window_width = Some(fallback.width);
        u.window_height = Some(fallback.height);
        u.window_x = Some(fallback.x);
        u.window_y = Some(fallback.y);
        fallback
    } else {
        NormalWindowRect {
            x: u.window_x.unwrap_or(primary.x),
            y: u.window_y.unwrap_or(primary.y),
            width: u.window_width.unwrap_or(1280.0),
            height: u.window_height.unwrap_or(760.0),
        }
    }
}

#[cfg(windows)]
mod native {
    use super::{FastPlayTargetConfig, NormalWindowRect, WorkArea};
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, OnceLock, PoisonError};

    const GW_OWNER: u32 = 4;
    const SPI_GETWORKAREA: u32 = 0x0030;
    const MONITOR_DEFAULTTONEAREST: u32 = 2;
    const SW_SHOWMAXIMIZED: u32 = 3;
    const GWLP_WNDPROC: i32 = -4;

    const WM_NCDESTROY: u32 = 0x0082;
    const WM_NCCALCSIZE: u32 = 0x0083;
    const WM_NCHITTEST: u32 = 0x0084;
    const WM_NCLBUTTONDOWN: u32 = 0x00A1;
    const WM_NCLBUTTONUP: u32 = 0x00A2;
    const WM_NCLBUTTONDBLCLK: u32 = 0x00A3;
    const WM_NCRBUTTONDOWN: u32 = 0x00A4;
    const WM_SYSCOMMAND: u32 = 0x0112;
    const WM_LBUTTONDOWN: u32 = 0x0201;

    const HTSYSMENU: isize = 3;
    const HTMINBUTTON: isize = 8;
    const HTMAXBUTTON: isize = 9;
    const HTCLOSE: isize = 20;

    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_FRAMECHANGED: u32 = 0x0020;

    const SW_MAXIMIZE_CMD: i32 = 3;
    const SW_MINIMIZE_CMD: i32 = 6;
    const SW_RESTORE_CMD: i32 = 9;

    const SC_MINIMIZE: usize = 0xF020;
    const SC_MAXIMIZE: usize = 0xF030;
    const SC_CLOSE: u32 = 0xF060;
    const SC_RESTORE: usize = 0xF120;

    const MF_BYCOMMAND: u32 = 0x0000;
    const MF_ENABLED: u32 = 0x0000;
    const MF_GRAYED: u32 = 0x0001;

    const DWMWA_TEXT_COLOR: u32 = 36;
    const DWMWA_COLOR_DEFAULT: u32 = 0xFFFF_FFFF;

    static SUBCLASSED_WNDPROCS: OnceLock<Mutex<HashMap<isize, isize>>> = OnceLock::new();
    static MODAL_CAPTION_BLOCKED: AtomicBool = AtomicBool::new(false);
    static FAST_PLAY_ENABLED: AtomicBool = AtomicBool::new(false);
    static FAST_PLAY_SLOT: OnceLock<Mutex<FastPlaySlot>> = OnceLock::new();

    fn subclassed_wndprocs() -> &'static Mutex<HashMap<isize, isize>> {
        SUBCLASSED_WNDPROCS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    #[derive(Default)]
    struct FastPlaySlot {
        target: Option<FastPlayTargetConfig>,
        control: Option<app_native::NativeAudioControl>,
    }

    fn fast_play_slot() -> &'static Mutex<FastPlaySlot> {
        FAST_PLAY_SLOT.get_or_init(|| Mutex::new(FastPlaySlot::default()))
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    pub(super) struct Rect {
        pub(super) left: i32,
        pub(super) top: i32,
        pub(super) right: i32,
        pub(super) bottom: i32,
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct NcCalcSizeParams {
        rgrc: [Rect; 3],
        _lppos: *const c_void,
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Margins {
        cx_left_width: i32,
        cx_right_width: i32,
        cy_top_height: i32,
        cy_bottom_height: i32,
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct WindowPlacement {
        length: u32,
        flags: u32,
        show_cmd: u32,
        pt_min_position: Point,
        pt_max_position: Point,
        rc_normal_position: Rect,
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct MonitorInfo {
        cb_size: u32,
        rc_monitor: Rect,
        rc_work: Rect,
        dw_flags: u32,
    }

    const MONITOR_DEFAULTTOPRIMARY: u32 = 1;
    const MDT_EFFECTIVE_DPI: u32 = 0;
    const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
        fn LoadLibraryA(lp_lib_file_name: *const std::ffi::c_char) -> isize;
        fn GetProcAddress(hmodule: isize, lp_proc_name: *const std::ffi::c_char) -> *const c_void;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumThreadWindows(
            dw_thread_id: u32,
            lpfn: Option<unsafe extern "system" fn(isize, isize) -> i32>,
            lparam: isize,
        ) -> i32;
        fn IsWindowVisible(hwnd: isize) -> i32;
        fn IsZoomed(hwnd: isize) -> i32;
        fn IsIconic(hwnd: isize) -> i32;
        fn ShowWindow(hwnd: isize, n_cmd_show: i32) -> i32;
        fn GetWindow(hwnd: isize, u_cmd: u32) -> isize;
        fn GetWindowTextLengthW(hwnd: isize) -> i32;
        fn GetClientRect(hwnd: isize, lp_rect: *mut Rect) -> i32;
        fn ClientToScreen(hwnd: isize, lp_point: *mut Point) -> i32;
        fn GetDpiForSystem() -> u32;
        fn GetDpiForWindow(hwnd: isize) -> u32;
        fn SetThreadDpiAwarenessContext(dpi_context: isize) -> isize;
        #[cfg(test)]
        fn GetThreadDpiAwarenessContext() -> isize;
        #[cfg(test)]
        fn AreDpiAwarenessContextsEqual(dpi_context_a: isize, dpi_context_b: isize) -> i32;
        fn SystemParametersInfoW(
            ui_action: u32,
            ui_param: u32,
            pv_param: *mut c_void,
            f_win_ini: u32,
        ) -> i32;
        fn MonitorFromPoint(pt: Point, dw_flags: u32) -> isize;
        fn MonitorFromWindow(hwnd: isize, dw_flags: u32) -> isize;
        fn GetMonitorInfoW(hmonitor: isize, lpmi: *mut MonitorInfo) -> i32;
        fn EnumDisplayMonitors(
            hdc: isize,
            lprc_clip: *const Rect,
            lpfn_enum: Option<unsafe extern "system" fn(isize, isize, *mut Rect, isize) -> i32>,
            dw_data: isize,
        ) -> i32;
        fn GetWindowPlacement(hwnd: isize, lpwndpl: *mut WindowPlacement) -> i32;
        fn SetWindowPlacement(hwnd: isize, lpwndpl: *const WindowPlacement) -> i32;
        fn SetWindowPos(
            hwnd: isize,
            hwnd_insert_after: isize,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            u_flags: u32,
        ) -> i32;
        fn GetSystemMenu(hwnd: isize, b_revert: i32) -> isize;
        fn EnableMenuItem(hmenu: isize, u_id_enable_item: u32, u_enable: u32) -> i32;
        fn DrawMenuBar(hwnd: isize) -> i32;
        #[cfg_attr(target_pointer_width = "32", link_name = "SetWindowLongW")]
        fn SetWindowLongPtrW(hwnd: isize, n_index: i32, dw_new_long: isize) -> isize;
        fn CallWindowProcW(
            lp_prev_wnd_func: isize,
            hwnd: isize,
            msg: u32,
            wparam: usize,
            lparam: isize,
        ) -> isize;
    }

    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmExtendFrameIntoClientArea(hwnd: isize, p_mar_inset: *const Margins) -> i32;
        fn DwmSetWindowAttribute(
            hwnd: isize,
            dw_attribute: u32,
            pv_attribute: *const c_void,
            cb_attribute: u32,
        ) -> i32;
    }

    struct ThreadDpiAwarenessGuard {
        prev: isize,
    }

    impl ThreadDpiAwarenessGuard {
        fn enter_per_monitor_v2() -> Self {
            // SAFETY: `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2` (`-4`) is a standard Win32
            // pseudo-handle; `SetThreadDpiAwarenessContext` returns the prior context handle (or 0).
            let prev =
                unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
            Self { prev }
        }
    }

    impl Drop for ThreadDpiAwarenessGuard {
        fn drop(&mut self) {
            if self.prev != 0 {
                // SAFETY: `self.prev` was returned by `SetThreadDpiAwarenessContext`.
                unsafe {
                    let _ = SetThreadDpiAwarenessContext(self.prev);
                }
            }
        }
    }

    type GetDpiForMonitorFn = unsafe extern "system" fn(isize, u32, *mut u32, *mut u32) -> i32;

    fn get_dpi_for_monitor_fn() -> Option<GetDpiForMonitorFn> {
        static FN: std::sync::OnceLock<Option<GetDpiForMonitorFn>> = std::sync::OnceLock::new();
        *FN.get_or_init(|| {
            // SAFETY: `"shcore.dll\0"` and `"GetDpiForMonitor\0"` are static NUL-terminated C strings.
            // Loaded `shcore.dll` stays mapped for the lifetime of the process.
            unsafe {
                let module = LoadLibraryA(c"shcore.dll".as_ptr());
                if module == 0 {
                    return None;
                }
                let sym = GetProcAddress(module, c"GetDpiForMonitor".as_ptr());
                if sym.is_null() {
                    return None;
                }
                Some(std::mem::transmute::<*const c_void, GetDpiForMonitorFn>(
                    sym,
                ))
            }
        })
    }

    fn monitor_scale(hmon: isize, fallback_scale: f32) -> f32 {
        if hmon != 0
            && let Some(get_dpi_for_monitor) = get_dpi_for_monitor_fn()
        {
            let mut dx = 0u32;
            let mut dy = 0u32;
            // SAFETY: `hmon` is a live `HMONITOR`; `dx` and `dy` are valid writable `u32` locals.
            let hr =
                unsafe { get_dpi_for_monitor(hmon, MDT_EFFECTIVE_DPI, &raw mut dx, &raw mut dy) };
            if hr == 0 && dx > 0 {
                return (dx.max(96)) as f32 / 96.0;
            }
        }
        fallback_scale
    }

    #[cfg(test)]
    pub(super) fn assert_monitor_queries_restore_thread_dpi_awareness() {
        // SAFETY: Testing thread DPI awareness restoration with standard Win32 pseudo-handle
        // `-1` (UNAWARE), restoring the caller thread's original context before returning.
        unsafe {
            let orig = SetThreadDpiAwarenessContext(-1);
            let _ = primary_work_area();
            let areas = all_monitor_work_areas();
            assert_ne!(areas, Vec::new());
            let after = GetThreadDpiAwarenessContext();
            if orig != 0 {
                assert_ne!(
                    AreDpiAwarenessContextsEqual(after, -1),
                    0,
                    "monitor queries must restore caller thread DPI awareness context"
                );
                let _ = SetThreadDpiAwarenessContext(orig);
            }
        }
    }

    /// Queries primary Windows monitor work area in logical points plus DPI scale.
    #[must_use]
    pub fn primary_work_area() -> WorkArea {
        let _dpi_guard = ThreadDpiAwarenessGuard::enter_per_monitor_v2();
        let mut rc = Rect::default();
        // SAFETY: `SPI_GETWORKAREA` writes one initialized `Rect` into `rc`.
        let ok =
            unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut rc).cast::<c_void>(), 0) };
        // SAFETY: `GetDpiForSystem` takes no pointers and returns system DPI.
        let fallback_scale = unsafe { GetDpiForSystem() }.max(96) as f32 / 96.0;
        if ok == 0 || rc.right <= rc.left || rc.bottom <= rc.top {
            return WorkArea {
                scale: fallback_scale,
                ..WorkArea::default()
            };
        }
        // SAFETY: `MonitorFromPoint` takes a value `Point` and returns the primary monitor handle.
        let hmon = unsafe {
            MonitorFromPoint(
                Point {
                    x: rc.left,
                    y: rc.top,
                },
                MONITOR_DEFAULTTOPRIMARY,
            )
        };
        let scale = monitor_scale(hmon, fallback_scale);
        WorkArea {
            x: rc.left as f32 / scale,
            y: rc.top as f32 / scale,
            width: (rc.right - rc.left) as f32 / scale,
            height: (rc.bottom - rc.top) as f32 / scale,
            scale,
        }
    }

    /// Enumerates all attached display work areas in logical points (`D-28`).
    #[must_use]
    pub fn all_monitor_work_areas() -> Vec<WorkArea> {
        struct EnumCtx {
            fallback_scale: f32,
            areas: Vec<WorkArea>,
        }

        unsafe extern "system" fn enum_mon_proc(
            hmon: isize,
            _hdc: isize,
            _rc: *mut Rect,
            lparam: isize,
        ) -> i32 {
            let ctx_ptr = lparam as *mut EnumCtx;
            if ctx_ptr.is_null() {
                return 1;
            }
            let mut mi = MonitorInfo {
                cb_size: u32::try_from(std::mem::size_of::<MonitorInfo>()).unwrap_or(u32::MAX),
                ..Default::default()
            };
            // SAFETY: `hmon` is supplied by `EnumDisplayMonitors`, `mi` has valid `cb_size`,
            // and `ctx_ptr` points to our live `EnumCtx` stack local.
            unsafe {
                if GetMonitorInfoW(hmon, &raw mut mi) != 0
                    && mi.rc_work.right > mi.rc_work.left
                    && mi.rc_work.bottom > mi.rc_work.top
                {
                    let ctx = &mut *ctx_ptr;
                    let scale = monitor_scale(hmon, ctx.fallback_scale);
                    ctx.areas.push(WorkArea {
                        x: mi.rc_work.left as f32 / scale,
                        y: mi.rc_work.top as f32 / scale,
                        width: (mi.rc_work.right - mi.rc_work.left) as f32 / scale,
                        height: (mi.rc_work.bottom - mi.rc_work.top) as f32 / scale,
                        scale,
                    });
                }
            }
            1
        }

        let _dpi_guard = ThreadDpiAwarenessGuard::enter_per_monitor_v2();
        // SAFETY: `GetDpiForSystem` takes no pointers and returns system DPI.
        let dpi = unsafe { GetDpiForSystem() }.max(96);
        let mut ctx = EnumCtx {
            fallback_scale: dpi as f32 / 96.0,
            areas: Vec::new(),
        };
        // SAFETY: `&raw mut ctx` remains valid for the synchronous duration of `EnumDisplayMonitors`.
        unsafe {
            let _ = EnumDisplayMonitors(
                0,
                std::ptr::null(),
                Some(enum_mon_proc),
                (&raw mut ctx) as isize,
            );
        }
        if ctx.areas.is_empty() {
            ctx.areas.push(primary_work_area());
        }
        ctx.areas
    }

    /// Finds the visible top-level main editor window owned by the current UI thread.
    #[must_use]
    pub fn find_main_hwnd() -> isize {
        unsafe extern "system" fn enum_proc(hwnd: isize, lparam: isize) -> i32 {
            // SAFETY: Win32 passes valid `hwnd` and our initialized `lparam` pointer during
            // `EnumThreadWindows`.
            unsafe {
                if IsWindowVisible(hwnd) != 0
                    && GetWindow(hwnd, GW_OWNER) == 0
                    && GetWindowTextLengthW(hwnd) > 0
                {
                    let out = lparam as *mut isize;
                    if !out.is_null() {
                        *out = hwnd;
                        return 0;
                    }
                }
            }
            1
        }

        let mut found: isize = 0;
        // SAFETY: `GetCurrentThreadId` has no preconditions, and `&raw mut found` remains valid
        // for the synchronous duration of `EnumThreadWindows`.
        unsafe {
            EnumThreadWindows(
                GetCurrentThreadId(),
                Some(enum_proc),
                (&raw mut found) as isize,
            );
        }
        found
    }

    /// Ensures a maximized window's underlying `WINDOWPLACEMENT.rcNormalPosition` points to the
    /// sanitized centered normal rectangle instead of maximized screen coordinates.
    pub fn sanitize_maximized_normal_placement(hwnd: isize, normal: NormalWindowRect) {
        if hwnd == 0 {
            return;
        }
        let Ok(wp_len) = u32::try_from(std::mem::size_of::<WindowPlacement>()) else {
            return;
        };
        let mut wp = WindowPlacement {
            length: wp_len,
            ..Default::default()
        };
        // SAFETY: `wp.length` is set to `size_of::<WindowPlacement>()`.
        if unsafe { GetWindowPlacement(hwnd, &raw mut wp) } == 0 {
            return;
        }
        if wp.show_cmd != SW_SHOWMAXIMIZED {
            return;
        }
        let Ok(mi_len) = u32::try_from(std::mem::size_of::<MonitorInfo>()) else {
            return;
        };
        let mut mi = MonitorInfo {
            cb_size: mi_len,
            ..Default::default()
        };
        // SAFETY: `MonitorFromWindow` returns the nearest monitor handle and `mi.cb_size` is set.
        let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        // SAFETY: `mi.cb_size` matches `MonitorInfo`.
        if hmon == 0 || unsafe { GetMonitorInfoW(hmon, &raw mut mi) } == 0 {
            return;
        }
        let work_width_px = mi.rc_work.right - mi.rc_work.left;
        let work_height_px = mi.rc_work.bottom - mi.rc_work.top;
        if work_width_px <= 0 || work_height_px <= 0 {
            return;
        }
        let cur_width = wp.rc_normal_position.right - wp.rc_normal_position.left;
        let cur_height = wp.rc_normal_position.bottom - wp.rc_normal_position.top;
        let polluted = cur_width <= 0
            || cur_height <= 0
            || (cur_width as f32) >= (work_width_px as f32) * 0.88
            || (cur_height as f32) >= (work_height_px as f32) * 0.88;
        if !polluted {
            return;
        }
        // SAFETY: `GetDpiForWindow` safely returns current window DPI (falls back to 96 if 0).
        let scale = (unsafe { GetDpiForWindow(hwnd) }.max(96)) as f32 / 96.0;
        let (target_width, target_height) = compute_clamped_normal_size(
            work_width_px,
            work_height_px,
            normal.width,
            normal.height,
            scale,
        );
        let mut primary_work = Rect::default();
        // SAFETY: `SPI_GETWORKAREA` writes one initialized `Rect` into `primary_work`.
        let primary_ok = unsafe {
            SystemParametersInfoW(
                SPI_GETWORKAREA,
                0,
                (&raw mut primary_work).cast::<c_void>(),
                0,
            )
        };
        if primary_ok == 0
            || primary_work.right <= primary_work.left
            || primary_work.bottom <= primary_work.top
        {
            primary_work = mi.rc_work;
        }
        wp.rc_normal_position = compute_workspace_centered_placement(
            mi.rc_work,
            primary_work,
            target_width,
            target_height,
        );
        // SAFETY: `wp` preserves `show_cmd == SW_SHOWMAXIMIZED` while updating only `rcNormalPosition`.
        unsafe {
            SetWindowPlacement(hwnd, &raw const wp);
        }
    }

    pub(super) const fn compute_workspace_centered_placement(
        monitor_work: Rect,
        primary_work: Rect,
        target_width: i32,
        target_height: i32,
    ) -> Rect {
        // `WINDOWPLACEMENT.rcNormalPosition` uses workspace coordinates relative to the PRIMARY
        // monitor work-area top-left (`SPI_GETWORKAREA`), not the target monitor's own top-left.
        let work_width_px = monitor_work.right - monitor_work.left;
        let work_height_px = monitor_work.bottom - monitor_work.top;
        let left = (monitor_work.left - primary_work.left) + (work_width_px - target_width) / 2;
        let top = (monitor_work.top - primary_work.top) + (work_height_px - target_height) / 2;
        Rect {
            left,
            top,
            right: left + target_width,
            bottom: top + target_height,
        }
    }

    pub(super) fn compute_clamped_normal_size(
        work_width_px: i32,
        work_height_px: i32,
        normal_width: f32,
        normal_height: f32,
        scale: f32,
    ) -> (i32, i32) {
        let max_width_px = ((work_width_px as f32) * 0.84).round().max(1.0);
        let max_height_px = ((work_height_px as f32) * 0.84).round().max(1.0);
        let min_width_px = 320.0_f32.min(max_width_px);
        let min_height_px = 240.0_f32.min(max_height_px);
        #[allow(clippy::cast_possible_truncation)]
        let target_width =
            ((normal_width * scale).round()).clamp(min_width_px, max_width_px) as i32;
        #[allow(clippy::cast_possible_truncation)]
        let target_height =
            ((normal_height * scale).round()).clamp(min_height_px, max_height_px) as i32;
        (target_width, target_height)
    }

    const fn is_blocked_caption_hit(hit: isize) -> bool {
        matches!(hit, HTMINBUTTON | HTMAXBUTTON | HTCLOSE | HTSYSMENU)
    }

    fn monitor_work_top(hwnd: isize) -> Option<i32> {
        let mi_len = u32::try_from(std::mem::size_of::<MonitorInfo>()).ok()?;
        let mut mi = MonitorInfo {
            cb_size: mi_len,
            ..Default::default()
        };
        // SAFETY: `MonitorFromWindow` returns nearest monitor and `mi.cb_size` matches `MonitorInfo`.
        let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        // SAFETY: `mi` is initialized with valid `cb_size`.
        if hmon != 0 && unsafe { GetMonitorInfoW(hmon, &raw mut mi) } != 0 {
            Some(mi.rc_work.top)
        } else {
            None
        }
    }

    fn handle_fast_play_lbuttondown(lparam: isize) {
        if FAST_PLAY_ENABLED.load(Ordering::Acquire)
            && !MODAL_CAPTION_BLOCKED.load(Ordering::Acquire)
            && let Some(slot) = FAST_PLAY_SLOT.get()
            && let Ok(guard) = slot.try_lock()
        {
            let (x, y) = super::unpack_lparam_xy(lparam);
            let _ = super::try_trigger_fast_play_slot(
                x,
                y,
                false,
                guard.target,
                guard.control.as_ref(),
            );
        }
    }

    fn reset_fast_play_on_destroy() {
        FAST_PLAY_ENABLED.store(false, Ordering::Release);
        if let Some(slot) = FAST_PLAY_SLOT.get()
            && let Ok(mut guard) = slot.try_lock()
        {
            guard.target = None;
            guard.control = None;
        }
    }

    unsafe extern "system" fn caption_subclass_proc(
        hwnd: isize,
        msg: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        let prev = subclassed_wndprocs()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&hwnd)
            .copied()
            .unwrap_or(0);
        if msg == WM_NCDESTROY {
            if prev != 0 {
                // SAFETY: Restores original wndproc before forwarding `WM_NCDESTROY`.
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_WNDPROC, prev);
                }
            }
            let remaining = {
                let mut map = subclassed_wndprocs()
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let _ = map.remove(&hwnd);
                map.len()
            };
            if remaining == 0 {
                MODAL_CAPTION_BLOCKED.store(false, Ordering::Release);
                reset_fast_play_on_destroy();
            }
        } else if msg == WM_NCCALCSIZE && wparam != 0 {
            // SAFETY: `IsIconic` queries minimized state of `hwnd`.
            if prev != 0 && unsafe { IsIconic(hwnd) } == 0 {
                let nccsp = lparam as *mut NcCalcSizeParams;
                // SAFETY: Win32 guarantees `lparam` points to `NCCALCSIZE_PARAMS` when `wparam != 0`.
                let orig_top = unsafe { (*nccsp).rgrc[0].top };
                // SAFETY: Let `DefWindowProcW` compute exact DPI-aware left/right/bottom borders.
                let ret = unsafe { CallWindowProcW(prev, hwnd, msg, wparam, lparam) };
                // SAFETY: `hwnd` is valid; `nccsp` remains valid for the duration of `WM_NCCALCSIZE`.
                unsafe {
                    (*nccsp).rgrc[0].top = if IsZoomed(hwnd) != 0 {
                        monitor_work_top(hwnd).unwrap_or(orig_top)
                    } else {
                        orig_top
                    };
                }
                return ret;
            }
        } else if msg == WM_NCHITTEST {
            let (x, y) = super::unpack_lparam_xy(lparam);
            let mut client_rc = Rect::default();
            let mut origin = Point::default();
            // SAFETY: `hwnd` is valid and `client_rc`/`origin` are stack-allocated out structs.
            let got_client = unsafe {
                GetClientRect(hwnd, &raw mut client_rc) != 0
                    && ClientToScreen(hwnd, &raw mut origin) != 0
            };
            let blocked = MODAL_CAPTION_BLOCKED.load(Ordering::Acquire);
            if got_client {
                // SAFETY: `GetDpiForWindow` returns the window's DPI (falling back to 96 if 0).
                let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
                let scale = dpi as f32 / 96.0;
                // SAFETY: `IsZoomed` queries maximized state of `hwnd`.
                let zoomed = unsafe { IsZoomed(hwnd) } != 0;
                if let Some(hit) = super::classify_caption_hit(
                    x,
                    y,
                    origin.x,
                    origin.y,
                    origin.x + client_rc.right,
                    origin.y + client_rc.bottom,
                    scale,
                    zoomed,
                    blocked,
                ) {
                    return hit;
                }
            }
            if prev != 0 {
                // SAFETY: Forwards hit-test outside custom caption strip to original wndproc.
                let hit = unsafe { CallWindowProcW(prev, hwnd, msg, wparam, lparam) };
                if blocked && is_blocked_caption_hit(hit) {
                    return super::HTNOWHERE;
                }
                return hit;
            }
        } else if msg == WM_LBUTTONDOWN {
            handle_fast_play_lbuttondown(lparam);
        } else if MODAL_CAPTION_BLOCKED.load(Ordering::Acquire) {
            match msg {
                WM_NCLBUTTONDOWN | WM_NCLBUTTONUP | WM_NCLBUTTONDBLCLK | WM_NCRBUTTONDOWN =>
                {
                    #[allow(clippy::cast_possible_wrap)]
                    if is_blocked_caption_hit(wparam as isize) {
                        return 0;
                    }
                }
                WM_SYSCOMMAND => {
                    let cmd = wparam & 0xFFF0;
                    if matches!(
                        cmd,
                        SC_MINIMIZE | SC_MAXIMIZE | SC_RESTORE | 0xF060 /* SC_CLOSE */
                    ) {
                        return 0;
                    }
                }
                _ => {}
            }
        }
        if prev != 0 {
            // SAFETY: Forwards unhandled messages to the original winit window procedure.
            unsafe { CallWindowProcW(prev, hwnd, msg, wparam, lparam) }
        } else {
            0
        }
    }

    /// Installs the Win32 caption-button subclass once per `hwnd` (`I-19` per-HWND map) and
    /// extends the DWM frame 1 px into the top client edge so Windows 11 rounded corners and drop
    /// shadow remain intact.
    pub fn install_caption_subclass(hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        {
            let map = subclassed_wndprocs()
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if map.contains_key(&hwnd) {
                return;
            }
        }
        let proc_ptr = caption_subclass_proc as *const () as usize;
        #[allow(clippy::cast_possible_wrap)]
        let new_proc = proc_ptr as isize;
        // SAFETY: Called on the UI thread owning `hwnd`; stores original wndproc per HWND.
        let prev = unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, new_proc) };
        if prev != 0 && prev != new_proc {
            {
                let mut map = subclassed_wndprocs()
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let _ = map.insert(hwnd, prev);
            }
            let margins = Margins {
                cx_left_width: 0,
                cx_right_width: 0,
                cy_top_height: 1,
                cy_bottom_height: 0,
            };
            // SAFETY: `hwnd` is a valid top-level window on the UI thread; extends top border 1 px
            // and triggers one frame recalculation (`WM_NCCALCSIZE`).
            unsafe {
                let _ = DwmExtendFrameIntoClientArea(hwnd, &raw const margins);
                let _ = SetWindowPos(
                    hwnd,
                    0,
                    0,
                    0,
                    0,
                    0,
                    SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }

    /// Returns `true` when `hwnd` is currently maximized (`IsZoomed`).
    #[must_use]
    pub fn is_window_maximized(hwnd: isize) -> bool {
        // SAFETY: `IsZoomed` safely returns 0 on null/invalid handles.
        hwnd != 0 && unsafe { IsZoomed(hwnd) } != 0
    }

    /// Minimizes the main window (`SW_MINIMIZE`).
    pub fn minimize_window(hwnd: isize) {
        if hwnd != 0 {
            // SAFETY: `hwnd` is a valid top-level window on the UI thread.
            unsafe {
                let _ = ShowWindow(hwnd, SW_MINIMIZE_CMD);
            }
        }
    }

    /// Toggles between maximized and sanitized normal ("Restore Down") window bounds.
    pub fn toggle_maximize_restore(hwnd: isize, normal: NormalWindowRect) {
        if hwnd == 0 {
            return;
        }
        // SAFETY: `hwnd` is a valid top-level window on the UI thread.
        if unsafe { IsZoomed(hwnd) } != 0 {
            sanitize_maximized_normal_placement(hwnd, normal);
            // SAFETY: `hwnd` is valid and maximized; restores cleanly to sanitized normal bounds.
            unsafe {
                let _ = ShowWindow(hwnd, SW_RESTORE_CMD);
            }
        } else {
            // SAFETY: `hwnd` is valid; maximizes cleanly onto current monitor work area.
            unsafe {
                let _ = ShowWindow(hwnd, SW_MAXIMIZE_CMD);
            }
        }
    }

    /// Registers or clears the `NativeAudioControl` used by Win32 `WM_LBUTTONDOWN` fast-play.
    pub fn set_fast_play_control(control: Option<app_native::NativeAudioControl>) {
        let mut guard = fast_play_slot()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.control = control;
    }

    /// Publishes or clears the active `"Play selection (S)"` physical hit rect & range.
    pub fn sync_fast_play_target(target: Option<FastPlayTargetConfig>) {
        if target.is_none() {
            FAST_PLAY_ENABLED.store(false, Ordering::Release);
        }
        let mut guard = fast_play_slot()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.target = target;
        FAST_PLAY_ENABLED.store(target.is_some(), Ordering::Release);
    }

    /// Synchronizes Win32 title-bar dimming and close/caption button blocking with modal state.
    pub fn sync_modal_caption_state(hwnd: isize, blocked: bool, is_dark: bool) {
        MODAL_CAPTION_BLOCKED.store(blocked, Ordering::Release);
        if hwnd == 0 {
            return;
        }
        // DWM COLORREF is 0x00BBGGRR: neutral muted gray while modal is open, else OS default.
        let text_color: u32 = if blocked {
            if is_dark { 0x0068_6868 } else { 0x00A6_A6A6 }
        } else {
            DWMWA_COLOR_DEFAULT
        };
        // SAFETY: `DWMWA_TEXT_COLOR` expects a 4-byte `COLORREF`.
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_TEXT_COLOR,
                (&raw const text_color).cast::<c_void>(),
                4,
            );
            let hmenu = GetSystemMenu(hwnd, 0);
            if hmenu != 0 {
                let flag = if blocked { MF_GRAYED } else { MF_ENABLED };
                EnableMenuItem(hmenu, SC_CLOSE, MF_BYCOMMAND | flag);
                DrawMenuBar(hwnd);
            }
        }
    }
}

#[cfg(windows)]
pub use native::{
    all_monitor_work_areas, find_main_hwnd, install_caption_subclass, is_window_maximized,
    minimize_window, primary_work_area, sanitize_maximized_normal_placement, set_fast_play_control,
    sync_fast_play_target, sync_modal_caption_state, toggle_maximize_restore,
};

#[cfg(not(windows))]
mod stub {
    use super::{FastPlayTargetConfig, NormalWindowRect, WorkArea};

    /// Returns a 1080p default work area on non-Windows hosts.
    #[must_use]
    pub fn primary_work_area() -> WorkArea {
        WorkArea::default()
    }

    /// Returns a single default primary monitor work area on non-Windows hosts.
    #[must_use]
    pub fn all_monitor_work_areas() -> Vec<WorkArea> {
        vec![primary_work_area()]
    }

    /// No-op on non-Windows hosts.
    #[must_use]
    pub const fn find_main_hwnd() -> isize {
        0
    }

    /// No-op on non-Windows hosts.
    pub const fn sanitize_maximized_normal_placement(_hwnd: isize, _normal: NormalWindowRect) {}

    /// No-op on non-Windows hosts.
    pub const fn install_caption_subclass(_hwnd: isize) {}

    /// No-op on non-Windows hosts.
    #[must_use]
    pub const fn is_window_maximized(_hwnd: isize) -> bool {
        false
    }

    /// No-op on non-Windows hosts.
    pub const fn minimize_window(_hwnd: isize) {}

    /// No-op on non-Windows hosts.
    pub const fn toggle_maximize_restore(_hwnd: isize, _normal: NormalWindowRect) {}

    /// No-op on non-Windows hosts.
    pub fn set_fast_play_control(_control: Option<app_native::NativeAudioControl>) {}

    /// No-op on non-Windows hosts.
    pub const fn sync_fast_play_target(_target: Option<FastPlayTargetConfig>) {}

    /// No-op on non-Windows hosts.
    pub const fn sync_modal_caption_state(_hwnd: isize, _blocked: bool, _is_dark: bool) {}
}

#[cfg(not(windows))]
pub use stub::{
    all_monitor_work_areas, find_main_hwnd, install_caption_subclass, is_window_maximized,
    minimize_window, primary_work_area, sanitize_maximized_normal_placement, set_fast_play_control,
    sync_fast_play_target, sync_modal_caption_state, toggle_maximize_restore,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn centered_normal_rect_stays_within_84_percent_across_dpi_scales() {
        let screens = [
            // 1080p at 100%, 125%, 150%, 200% scaling
            WorkArea {
                x: 0.0,
                y: 0.0,
                width: 1920.0,
                height: 1032.0,
                scale: 1.0,
            },
            WorkArea {
                x: 0.0,
                y: 0.0,
                width: 1536.0,
                height: 825.0,
                scale: 1.25,
            },
            WorkArea {
                x: 0.0,
                y: 0.0,
                width: 1280.0,
                height: 688.0,
                scale: 1.5,
            },
            WorkArea {
                x: 0.0,
                y: 0.0,
                width: 960.0,
                height: 516.0,
                scale: 2.0,
            },
            // 1440p at 100%
            WorkArea {
                x: 0.0,
                y: 0.0,
                width: 2560.0,
                height: 1392.0,
                scale: 1.0,
            },
        ];
        for work in screens {
            let r = centered_normal_rect(work);
            assert!(
                r.width <= work.width * 0.84 + 0.5 && r.height <= work.height * 0.84 + 0.5,
                "normal rect must stay <= 84% of work area {work:?}, got {r:?}"
            );
            assert!(r.width <= 1360.0 && r.height <= 820.0);
            assert!(r.x >= work.x && r.y >= work.y);
            assert!(r.x + r.width <= work.x + work.width);
            assert!(r.y + r.height <= work.y + work.height);
        }
    }

    #[test]
    fn sanitize_loaded_geometry_resets_maximized_bleed_and_preserves_valid_normal_rect() {
        let work = WorkArea::default();

        // Polluted maximized coordinates from earlier sessions (-8, -8, 1920x1008) must reset.
        let mut polluted = UiStatePrefs {
            window_width: Some(1920.0),
            window_height: Some(1008.0),
            window_x: Some(-8.0),
            window_y: Some(-8.0),
            window_maximized: true,
            ..UiStatePrefs::default()
        };
        let sanitized = sanitize_loaded_geometry(&mut polluted, work);
        assert!(is_polluted_geometry(
            &UiStatePrefs {
                window_width: Some(1920.0),
                window_height: Some(1008.0),
                window_x: Some(-8.0),
                window_y: Some(-8.0),
                window_maximized: true,
                ..UiStatePrefs::default()
            },
            work
        ));
        assert_eq!(sanitized.width, 1360.0);
        assert_eq!(sanitized.height, 820.0);
        assert!(polluted.window_maximized);
        assert_eq!(polluted.window_width, Some(1360.0));
        assert_eq!(polluted.window_height, Some(820.0));
        assert!(polluted.window_x.is_some_and(|x| x > 0.0));
        assert!(polluted.window_y.is_some_and(|y| y > 0.0));

        // Explicit user-sized non-maximized window (< 90% work area) stays intact.
        let mut custom = UiStatePrefs {
            window_width: Some(1200.0),
            window_height: Some(720.0),
            window_x: Some(160.0),
            window_y: Some(90.0),
            window_maximized: true,
            ..UiStatePrefs::default()
        };
        let kept = sanitize_loaded_geometry(&mut custom, work);
        assert_eq!(
            kept,
            NormalWindowRect {
                x: 160.0,
                y: 90.0,
                width: 1200.0,
                height: 720.0
            }
        );

        // D-28: secondary monitor to the left with negative coordinates (-1920..0) stays intact,
        // while minimized sentinel (-32000, -32000) is always sanitized onto primary monitor.
        let left_monitor = WorkArea {
            x: -1920.0,
            y: 0.0,
            width: 1920.0,
            height: 1040.0,
            scale: 1.0,
        };
        let monitors = [work, left_monitor];
        let mut secondary = UiStatePrefs {
            window_width: Some(1280.0),
            window_height: Some(720.0),
            window_x: Some(-1600.0),
            window_y: Some(100.0),
            window_maximized: false,
            ..UiStatePrefs::default()
        };
        let kept_left = sanitize_loaded_geometry_on_monitors(&mut secondary, &monitors, work);
        assert_eq!(kept_left.x, -1600.0);
        assert_eq!(kept_left.width, 1280.0);

        let mut minimized = UiStatePrefs {
            window_width: Some(1280.0),
            window_height: Some(720.0),
            window_x: Some(-32_000.0),
            window_y: Some(-32_000.0),
            window_maximized: false,
            ..UiStatePrefs::default()
        };
        let sanitized_min = sanitize_loaded_geometry_on_monitors(&mut minimized, &monitors, work);
        assert!(sanitized_min.x >= work.x);
        assert!(sanitized_min.y >= work.y);
    }

    #[test]
    fn caption_hit_test_routes_resize_drag_buttons_and_modal_blocking_across_dpi() {
        // Normal window at 100% scale: client (100, 100) .. (1100, 800)
        assert_eq!(
            classify_caption_hit(102, 102, 100, 100, 1100, 800, 1.0, false, false),
            Some(HTTOPLEFT)
        );
        assert_eq!(
            classify_caption_hit(1097, 102, 100, 100, 1100, 800, 1.0, false, false),
            Some(HTTOPRIGHT)
        );
        assert_eq!(
            classify_caption_hit(500, 102, 100, 100, 1100, 800, 1.0, false, false),
            Some(HTTOP)
        );
        // Draggable left/middle caption area (below 6 px resize strip, above 30 px).
        assert_eq!(
            classify_caption_hit(350, 118, 100, 100, 1100, 800, 1.0, false, false),
            Some(HTCAPTION)
        );
        // Rightmost 3 * 46 = 138 px belong to egui (`HTCLIENT`) for crisp button hover/click.
        for btn_x in [1100 - 137, 1100 - 91, 1100 - 20] {
            assert_eq!(
                classify_caption_hit(btn_x, 118, 100, 100, 1100, 800, 1.0, false, false),
                Some(HTCLIENT)
            );
        }
        // Boundary pixel just left of Minimize button belongs to HTCAPTION.
        assert_eq!(
            classify_caption_hit(1100 - 139, 118, 100, 100, 1100, 800, 1.0, false, false),
            Some(HTCAPTION)
        );
        // Below 30 px caption bar delegates (`None`).
        assert_eq!(
            classify_caption_hit(1080, 130, 100, 100, 1100, 800, 1.0, false, false),
            None
        );

        // Maximized at 150% DPI (`scale = 1.5`): top-right corner pixel hits HTCLIENT (Fitts's Law).
        // `buttons_w_px = 3 * round(46 * 1.5) = 3 * 69 = 207`, `caption_h_px = 45`.
        assert_eq!(
            classify_caption_hit(1919, 0, 0, 0, 1920, 1032, 1.5, true, false),
            Some(HTCLIENT)
        );
        assert_eq!(
            classify_caption_hit(1920 - 207, 44, 0, 0, 1920, 1032, 1.5, true, false),
            Some(HTCLIENT)
        );
        assert_eq!(
            classify_caption_hit(1920 - 208, 0, 0, 0, 1920, 1032, 1.5, true, false),
            Some(HTCAPTION)
        );

        // Modal open: top resize & caption drag return HTNOWHERE; buttons stay HTCLIENT so egui
        // renders disabled glyphs with zero hover/click response.
        assert_eq!(
            classify_caption_hit(500, 102, 100, 100, 1100, 800, 1.0, false, true),
            Some(HTNOWHERE)
        );
        assert_eq!(
            classify_caption_hit(350, 118, 100, 100, 1100, 800, 1.0, false, true),
            Some(HTNOWHERE)
        );
        assert_eq!(
            classify_caption_hit(1080, 118, 100, 100, 1100, 800, 1.0, false, true),
            Some(HTCLIENT)
        );
    }

    #[test]
    fn caption_button_colors_enforce_hover_contrast_and_modal_dimming() {
        use eframe::egui::Color32;

        let primary = Color32::from_rgb(42, 44, 48);
        let disabled = Color32::from_rgb(120, 122, 126);

        // Light mode hover & press on Minimize / MaximizeRestore.
        let min_light_hover = caption_button_colors(
            CaptionButtonKind::Minimize,
            false,
            CaptionInteraction::Hovered,
            primary,
            disabled,
        );
        assert_eq!(
            min_light_hover.bg,
            Some(Color32::from_rgba_unmultiplied(0, 0, 0, 42))
        );
        assert_eq!(min_light_hover.fg, primary);

        let max_light_press = caption_button_colors(
            CaptionButtonKind::MaximizeRestore,
            false,
            CaptionInteraction::Pressed,
            primary,
            disabled,
        );
        assert_eq!(
            max_light_press.bg,
            Some(Color32::from_rgba_unmultiplied(0, 0, 0, 68))
        );

        // Dark mode hover & press on Minimize / MaximizeRestore.
        let min_dark_hover = caption_button_colors(
            CaptionButtonKind::Minimize,
            true,
            CaptionInteraction::Hovered,
            primary,
            disabled,
        );
        assert_eq!(
            min_dark_hover.bg,
            Some(Color32::from_rgba_unmultiplied(255, 255, 255, 46))
        );
        let max_dark_press = caption_button_colors(
            CaptionButtonKind::MaximizeRestore,
            true,
            CaptionInteraction::Pressed,
            primary,
            disabled,
        );
        assert_eq!(
            max_dark_press.bg,
            Some(Color32::from_rgba_unmultiplied(255, 255, 255, 68))
        );

        // Close button uses #C42B1C hover and #B12618 press with white glyph.
        let close_hover = caption_button_colors(
            CaptionButtonKind::Close,
            false,
            CaptionInteraction::Hovered,
            primary,
            disabled,
        );
        assert_eq!(close_hover.bg, Some(Color32::from_rgb(196, 43, 28)));
        assert_eq!(close_hover.fg, Color32::WHITE);

        let close_press = caption_button_colors(
            CaptionButtonKind::Close,
            true,
            CaptionInteraction::Pressed,
            primary,
            disabled,
        );
        assert_eq!(close_press.bg, Some(Color32::from_rgb(177, 38, 24)));
        assert_eq!(close_press.fg, Color32::WHITE);

        // Modal open: zero hover/press background fill and disabled glyph across all 3 buttons.
        for kind in [
            CaptionButtonKind::Minimize,
            CaptionButtonKind::MaximizeRestore,
            CaptionButtonKind::Close,
        ] {
            for is_dark in [false, true] {
                let c = caption_button_colors(
                    kind,
                    is_dark,
                    CaptionInteraction::from_flags(true, true, true),
                    primary,
                    disabled,
                );
                assert_eq!(c.bg, None);
                assert_eq!(c.fg, disabled);
            }
        }
    }

    #[test]
    fn fast_play_physical_rect_conversion_hit_test_and_modal_gate() {
        let logical = eframe::egui::Rect::from_min_size(
            eframe::egui::pos2(120.0, 240.0),
            eframe::egui::vec2(19.0, 19.0),
        );
        let px = physical_rect_from_logical(logical, 1.25).expect("valid scaled rect");
        assert_eq!(
            px,
            PhysicalRectPx {
                left: 150,
                top: 300,
                right: 174,
                bottom: 324,
            }
        );
        assert!(point_in_physical_rect(150, 300, px));
        assert!(point_in_physical_rect(173, 323, px));
        assert!(!point_in_physical_rect(149, 310, px));
        assert!(!point_in_physical_rect(174, 310, px));
        assert!(!point_in_physical_rect(160, 324, px));

        assert_eq!(physical_rect_from_logical(logical, 0.0), None);
        assert_eq!(physical_rect_from_logical(logical, f32::NAN), None);
        assert_eq!(
            physical_rect_from_logical(eframe::egui::Rect::NOTHING, 1.0),
            None
        );

        // Signed Win32 LPARAM unpacking preserves negative coordinates cleanly.
        let neg_x = (-12i16).cast_unsigned() as usize;
        let pos_y = 320i16.cast_unsigned() as usize;
        let lparam = ((pos_y << 16) | neg_x).cast_signed();
        assert_eq!(unpack_lparam_xy(lparam), (-12, 320));

        // Modal open, miss, and empty range never attempt trigger dispatch.
        let cfg = FastPlayTargetConfig {
            rect_px: px,
            start_ms: 100,
            end_ms: 500,
        };
        let ctrl = app_native::NativeAudioControl::new();
        assert!(!try_trigger_fast_play_slot(
            160,
            310,
            true,
            Some(cfg),
            Some(&ctrl)
        ));
        assert!(!try_trigger_fast_play_slot(
            10,
            310,
            false,
            Some(cfg),
            Some(&ctrl)
        ));
        assert!(!try_trigger_fast_play_slot(
            160,
            310,
            false,
            Some(FastPlayTargetConfig {
                rect_px: px,
                start_ms: 500,
                end_ms: 500,
            }),
            Some(&ctrl)
        ));
    }

    #[cfg(windows)]
    #[test]
    fn compute_clamped_normal_size_never_panics_on_tiny_work_area() {
        assert_eq!(
            native::compute_clamped_normal_size(200, 150, 1280.0, 720.0, 1.0),
            (168, 126)
        );
        assert_eq!(
            native::compute_clamped_normal_size(1920, 1080, 100.0, 100.0, 1.0),
            (320, 240)
        );
        assert_eq!(
            native::compute_clamped_normal_size(1920, 1080, 1280.0, 720.0, 1.0),
            (1280, 720)
        );
    }

    #[test]
    fn w14_p1_half_screen_snapped_normal_window_with_dwm_border_is_not_polluted() {
        let work = WorkArea {
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1032.0,
            scale: 1.0,
        };
        // Win+Left half-screen snapped normal window has full height and ~7px DWM left bleed.
        let snapped_left = UiStatePrefs {
            window_width: Some(960.0),
            window_height: Some(1032.0),
            window_x: Some(-7.0),
            window_y: Some(0.0),
            window_maximized: false,
            ..UiStatePrefs::default()
        };
        assert!(!is_polluted_geometry(&snapped_left, work));

        // Maximized bleed stored without `window_maximized = true` is still detected as polluted.
        let unmarked_max = UiStatePrefs {
            window_width: Some(1920.0),
            window_height: Some(1008.0),
            window_x: Some(-8.0),
            window_y: Some(-8.0),
            window_maximized: false,
            ..UiStatePrefs::default()
        };
        assert!(is_polluted_geometry(&unmarked_max, work));
    }

    #[cfg(windows)]
    #[test]
    fn w14_p1_secondary_monitor_workspace_placement_and_dpi_awareness_restoration() {
        // Secondary monitor to the left (-1920..0) while primary has a top taskbar (top=40).
        let secondary_work = native::Rect {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1040,
        };
        let primary_work = native::Rect {
            left: 0,
            top: 40,
            right: 1920,
            bottom: 1080,
        };
        let placed =
            native::compute_workspace_centered_placement(secondary_work, primary_work, 1280, 720);
        // Screen center on secondary: (-1600, 160); relative to primary_work (0, 40): (-1600, 120).
        assert_eq!(placed.left, -1600);
        assert_eq!(placed.top, 120);
        assert_eq!(placed.right, -320);
        assert_eq!(placed.bottom, 840);

        native::assert_monitor_queries_restore_thread_dpi_awareness();
    }
}
