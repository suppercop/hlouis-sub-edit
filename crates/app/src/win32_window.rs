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

/// Maps a registered Win32 global hotkey ID (`100..=104`) to its canonical command ID (`H05-09`).
#[must_use]
pub const fn classify_win32_global_hotkey_id(hotkey_id: usize) -> Option<&'static str> {
    match hotkey_id {
        100 | 104 => Some("audio/play/toggle"),
        101 => Some("audio/stop"),
        102 => Some("grid/line/prev"),
        103 => Some("grid/line/next"),
        _ => None,
    }
}

/// Maps a Win32 (`wparam`, `lparam`) keystroke to our platform-neutral numpad key tag
/// (`300..=309` = Numpad0..9, `310` = `NumpadEnter`, `311..=315` = Add/Sub/Mul/Div/Decimal)
/// before egui collapses them into main `Num0..9`/`Enter` (`#61-app`).
#[must_use]
pub const fn classify_win32_numpad_key(wparam: usize, lparam: isize) -> Option<u16> {
    const VK_RETURN: usize = 0x0D;
    const VK_NUMPAD0: usize = 0x60;
    const VK_NUMPAD9: usize = 0x69;
    const VK_MULTIPLY: usize = 0x6A;
    const VK_ADD: usize = 0x6B;
    const VK_SUBTRACT: usize = 0x6D;
    const VK_DECIMAL: usize = 0x6E;
    const VK_DIVIDE: usize = 0x6F;
    const KF_EXTENDED_MASK: isize = 1 << 24;
    #[allow(clippy::cast_possible_truncation)]
    match wparam {
        VK_NUMPAD0..=VK_NUMPAD9 => Some(300 + (wparam - VK_NUMPAD0) as u16),
        VK_RETURN if (lparam & KF_EXTENDED_MASK) != 0 => Some(310),
        VK_ADD => Some(311),
        VK_SUBTRACT => Some(312),
        VK_MULTIPLY => Some(313),
        VK_DIVIDE => Some(314),
        VK_DECIMAL => Some(315),
        _ => None,
    }
}

/// Packs a Win32 numpad key code (`300..=315`) and modifier flags into the `u32` chord format
/// consumed by `EditorApp::push_packed_win32_numpad_chords`.
#[inline]
#[must_use]
pub fn pack_win32_numpad_chord(code: u16, ctrl: bool, shift: bool, alt: bool) -> u32 {
    let mods = u32::from(ctrl) | (u32::from(shift) << 1) | (u32::from(alt) << 2);
    (mods << 16) | u32::from(code)
}

/// Tracks the currently subclassed detached video `HWND` and computes `(remove_hwnd, install_hwnd)`
/// transitions on each frame (`N-21`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DetachedNumpadSubclassTracker {
    attached_hwnd: isize,
}

impl DetachedNumpadSubclassTracker {
    /// Updates tracked `HWND` for `(main_hwnd, next_det_hwnd)` and returns
    /// `(hwnd_to_remove, hwnd_to_install)`, preventing duplicate attachment onto `main_hwnd`
    /// and detaching cleanly whenever the detached video window changes or closes.
    #[must_use]
    pub fn sync(&mut self, main_hwnd: isize, next_det_hwnd: isize) -> (isize, isize) {
        let effective = if next_det_hwnd != 0 && next_det_hwnd != main_hwnd {
            next_det_hwnd
        } else {
            0
        };
        if effective == self.attached_hwnd {
            return (0, 0);
        }
        let to_remove = self.attached_hwnd;
        self.attached_hwnd = effective;
        (to_remove, effective)
    }

    /// Clears the tracked `HWND` and returns the previously attached handle (if any) for teardown.
    #[must_use]
    pub fn take_attached(&mut self) -> isize {
        std::mem::replace(&mut self.attached_hwnd, 0)
    }

    /// Returns the currently tracked detached video `HWND` (or `0` when detached/inactive).
    #[cfg(test)]
    #[must_use]
    pub const fn attached_hwnd(self) -> isize {
        self.attached_hwnd
    }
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

/// Logical fallback height (points) of the custom Windows caption strip before first layout sync (`+5%`, `W17-17`).
pub const CAPTION_HEIGHT_LOGICAL: f32 = app_core::ui_shell::CAPTION_BAR_HEIGHT;
/// Logical width (points) of each right-aligned caption button (`—`, `□`/`❐`, `✕`).
pub const CAPTION_BUTTON_WIDTH_LOGICAL: f32 = 46.0;
/// Logical height (points) of the top resize border when the window is not maximized.
pub const CAPTION_TOP_RESIZE_LOGICAL: f32 = 6.0;
/// Logical width (points) of the top-left / top-right corner resize grip when not maximized.
pub const CAPTION_CORNER_WIDTH_LOGICAL: f32 = 8.0;

static LIVE_CAPTION_HEIGHT_BITS: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(CAPTION_HEIGHT_LOGICAL.to_bits());

/// Updates the active caption bar logical height used by Win32 `WM_NCHITTEST` hit-testing.
pub fn set_live_caption_height_logical(height: f32) {
    if height.is_finite() && height > 0.0 {
        LIVE_CAPTION_HEIGHT_BITS.store(height.to_bits(), std::sync::atomic::Ordering::Release);
    }
}

/// Reads the live caption bar logical height synced from the latest UI frame.
#[must_use]
pub fn live_caption_height_logical() -> f32 {
    f32::from_bits(LIVE_CAPTION_HEIGHT_BITS.load(std::sync::atomic::Ordering::Acquire))
}

pub const HTNOWHERE: isize = 0;
pub const HTCLIENT: isize = 1;
pub const HTCAPTION: isize = 2;
pub const HTSYSMENU: isize = 3;
pub const HTMINBUTTON: isize = 8;
pub const HTMAXBUTTON: isize = 9;
pub const HTLEFT: isize = 10;
pub const HTRIGHT: isize = 11;
pub const HTTOP: isize = 12;
pub const HTTOPLEFT: isize = 13;
pub const HTTOPRIGHT: isize = 14;
pub const HTBOTTOM: isize = 15;
pub const HTBOTTOMLEFT: isize = 16;
pub const HTBOTTOMRIGHT: isize = 17;
pub const HTCLOSE: isize = 20;

/// Returns `true` when `hit` represents a window caption button, title drag region, or resize
/// border that must be blocked while an internal egui modal dialog is open (`H05-06`).
#[must_use]
pub const fn is_blocked_modal_hit(hit: isize) -> bool {
    matches!(
        hit,
        HTCAPTION
            | HTSYSMENU
            | HTMINBUTTON
            | HTMAXBUTTON
            | HTLEFT
            | HTRIGHT
            | HTTOP
            | HTTOPLEFT
            | HTTOPRIGHT
            | HTBOTTOM
            | HTBOTTOMLEFT
            | HTBOTTOMRIGHT
            | HTCLOSE
    )
}

/// Returns `true` when a non-client hit / button message `hit` must be swallowed while a modal
/// dialog is open. `close_allowed` keeps the close button live when the open modals are ones a
/// close request dismisses itself (the Preferences draft is discarded like Cancel, W20).
#[must_use]
pub const fn is_blocked_modal_hit_for(hit: isize, close_allowed: bool) -> bool {
    if close_allowed && hit == HTCLOSE {
        return false;
    }
    is_blocked_modal_hit(hit)
}

/// Returns `true` when a masked `WM_SYSCOMMAND` (`wparam & 0xFFF0`) is a close request
/// (`Alt+F4`, system menu Close). While a modal is open it is routed to the app's close handler
/// as `WM_CLOSE` instead of being swallowed, so the request is never silently ignored (W20).
#[must_use]
pub const fn is_close_syscommand(cmd: usize) -> bool {
    cmd == 0xF060 /* SC_CLOSE */
}

/// Returns `true` when a masked `WM_SYSCOMMAND` (`wparam & 0xFFF0`) must be suppressed while a
/// modal dialog is open (`H05-06`: blocks `Alt+Space` sysmenu, move, size and close).
///
/// `[UPGRADE]` W22 (owner): minimize, maximize and restore stay live while a modal is open, as
/// in any Windows app: the caption buttons, the taskbar button (a minimized window comes back
/// through `SC_RESTORE`) and Win+Up / Win+Down work; the modal stays open and re-centres.
#[must_use]
pub const fn is_blocked_modal_syscommand(cmd: usize) -> bool {
    matches!(
        cmd,
        0xF000 /* SC_SIZE */
            | 0xF010 /* SC_MOVE */
            | 0xF060 /* SC_CLOSE */
            | 0xF100 /* SC_KEYMENU */
    )
}

/// Returns `true` when `WINDOWPLACEMENT.rcNormalPosition` has been polluted by fullscreen/maximized
/// dimensions (`>= 90%` of work area in BOTH width and height), while preserving Windows Aero Snap
/// (`50% x 100%`) normal rects (`H05-05`).
#[must_use]
pub fn is_normal_placement_polluted(
    cur_width: i32,
    cur_height: i32,
    work_width_px: i32,
    work_height_px: i32,
) -> bool {
    if cur_width <= 0 || cur_height <= 0 || work_width_px <= 0 || work_height_px <= 0 {
        return true;
    }
    f64::from(cur_width) >= f64::from(work_width_px) * 0.90
        && f64::from(cur_height) >= f64::from(work_height_px) * 0.90
}

/// Encodes `title` into a fixed UTF-16 stack buffer `(buf, len)` without heap allocation.
#[must_use]
pub fn encode_title_utf16_stack(title: &str) -> ([u16; 128], usize) {
    let mut buf = [0u16; 128];
    let mut len = 0usize;
    for unit in title.encode_utf16() {
        if len >= buf.len() {
            break;
        }
        buf[len] = unit;
        len += 1;
    }
    (buf, len)
}

/// Classifies screen coordinates `(x, y)` inside the top caption strip of the main window client
/// rect using [`CAPTION_HEIGHT_LOGICAL`].
#[cfg(test)]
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
    classify_caption_hit_with_height(
        x,
        y,
        client_left,
        client_top,
        client_right,
        client_bottom,
        scale,
        is_zoomed,
        modal_blocked,
        CAPTION_HEIGHT_LOGICAL,
    )
}

/// Classifies screen coordinates `(x, y)` inside a dynamic `caption_height_logical` caption strip
/// at the top of the main window client rect, returning `Some(HT*)` or `None` to delegate.
#[must_use]
#[allow(clippy::too_many_arguments, clippy::cast_possible_truncation)]
pub fn classify_caption_hit_with_height(
    x: i32,
    y: i32,
    client_left: i32,
    client_top: i32,
    client_right: i32,
    client_bottom: i32,
    scale: f32,
    is_zoomed: bool,
    modal_blocked: bool,
    caption_height_logical: f32,
) -> Option<isize> {
    if x < client_left || x >= client_right || y < client_top || y >= client_bottom {
        return None;
    }
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let caption_h = if caption_height_logical.is_finite() && caption_height_logical > 0.0 {
        caption_height_logical
    } else {
        CAPTION_HEIGHT_LOGICAL
    };
    let rel_y = y - client_top;
    let top_border_px = (CAPTION_TOP_RESIZE_LOGICAL * scale).round() as i32;
    let corner_w_px = (CAPTION_CORNER_WIDTH_LOGICAL * scale).round() as i32;
    let caption_h_px = (caption_h * scale).round() as i32;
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

/// Computes a centered normal ("Restore Down") rectangle in logical points covering ~78% x 80%
/// of `work`, clamped to `[min 880x540, max 1360x820]` when space allows and strictly `<= 84%` of
/// `work` at any DPI.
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

/// Computes a centered normal ("Restore Down") rectangle in physical virtual-screen pixels from a
/// physical [`WorkArea`] (scaling logical caps by `work.scale`).
#[must_use]
pub fn centered_normal_rect_physical(work: WorkArea) -> NormalWindowRect {
    let scale = if work.scale.is_finite() && work.scale > 0.0 {
        work.scale
    } else {
        1.0
    };
    let logical_work = WorkArea {
        x: work.x / scale,
        y: work.y / scale,
        width: work.width / scale,
        height: work.height / scale,
        scale,
    };
    let r = centered_normal_rect(logical_work);
    NormalWindowRect {
        x: (r.x * scale).round(),
        y: (r.y * scale).round(),
        width: (r.width * scale).round(),
        height: (r.height * scale).round(),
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
    // normal/snapped windows include an invisible ~7px (scaled by DPI) left/right/bottom DWM
    // resize border.
    for &work in list {
        let scale = if work.scale.is_finite() && work.scale > 0.0 {
            work.scale
        } else {
            1.0
        };
        let margin_tolerance = 10.0 * scale;
        let edge_tolerance = 16.0 * scale;
        let maximized_bleed = width >= work.width * 0.90 && height >= work.height * 0.90;
        if maximized_bleed {
            continue;
        }
        let work_right = work.x + work.width;
        let work_bottom = work.y + work.height;
        if pos_x >= work.x - margin_tolerance
            && pos_y >= work.y - margin_tolerance
            && pos_x + width <= work_right + edge_tolerance
            && pos_y + height <= work_bottom + edge_tolerance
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

/// Multi-monitor version of [`sanitize_loaded_geometry`] (`D-28`): preserves valid physical
/// virtual-screen window rects on any attached monitor (including negative secondary-monitor
/// coordinates and mixed-DPI monitors) and resets polluted ones onto `primary`.
#[must_use]
pub fn sanitize_loaded_geometry_on_monitors(
    u: &mut UiStatePrefs,
    monitors: &[WorkArea],
    primary: WorkArea,
) -> NormalWindowRect {
    if is_polluted_geometry_on_monitors(u, monitors, primary) {
        let fallback = centered_normal_rect_physical(primary);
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
    use std::ffi::c_void;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Mutex, OnceLock, PoisonError};

    const GW_OWNER: u32 = 4;
    const SPI_GETWORKAREA: u32 = 0x0030;
    const MONITOR_DEFAULTTONEAREST: u32 = 2;
    const SW_SHOWMAXIMIZED: u32 = 3;

    const WM_DISPLAYCHANGE: u32 = 0x007E;
    const WM_NCDESTROY: u32 = 0x0082;
    const WM_NCCALCSIZE: u32 = 0x0083;
    const WM_NCHITTEST: u32 = 0x0084;
    const WM_NCLBUTTONDOWN: u32 = 0x00A1;
    const WM_NCLBUTTONUP: u32 = 0x00A2;
    const WM_NCLBUTTONDBLCLK: u32 = 0x00A3;
    const WM_NCRBUTTONDOWN: u32 = 0x00A4;
    const WM_KEYDOWN: u32 = 0x0100;
    const WM_SYSKEYDOWN: u32 = 0x0104;
    const WM_SYSCOMMAND: u32 = 0x0112;
    const WM_LBUTTONDOWN: u32 = 0x0201;
    const WM_HOTKEY: u32 = 0x0312;

    const MOD_ALT: u32 = 0x0001;
    const MOD_CONTROL: u32 = 0x0002;
    const MOD_NOREPEAT: u32 = 0x4000;
    const VK_SPACE: u32 = 0x20;
    const VK_MEDIA_NEXT_TRACK: u32 = 0xB0;
    const VK_MEDIA_PREV_TRACK: u32 = 0xB1;
    const VK_MEDIA_STOP: u32 = 0xB2;
    const VK_MEDIA_PLAY_PAUSE: u32 = 0xB3;

    const VK_SHIFT: i32 = 0x10;
    const VK_CONTROL: i32 = 0x11;
    const VK_MENU: i32 = 0x12;

    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_FRAMECHANGED: u32 = 0x0020;

    const SW_MAXIMIZE_CMD: i32 = 3;
    const SW_MINIMIZE_CMD: i32 = 6;
    const SW_RESTORE_CMD: i32 = 9;

    const SC_CLOSE: u32 = 0xF060;

    static DISPLAY_CHANGED: AtomicBool = AtomicBool::new(false);

    /// Returns and clears the pending Win32 `WM_DISPLAYCHANGE` flag (`H14-08`).
    #[must_use]
    pub fn take_display_changed() -> bool {
        DISPLAY_CHANGED.swap(false, Ordering::AcqRel)
    }

    const MF_BYCOMMAND: u32 = 0x0000;
    const MF_ENABLED: u32 = 0x0000;
    const MF_GRAYED: u32 = 0x0001;

    const DWMWA_TEXT_COLOR: u32 = 36;
    const DWMWA_COLOR_DEFAULT: u32 = 0xFFFF_FFFF;

    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
    const LOAD_LIBRARY_SEARCH_DEFAULT_DIRS: u32 = 0x0000_1000;
    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5; // (DWORD)-11
    const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4; // (DWORD)-12
    const MB_OK: u32 = 0x0000_0000;
    const MB_ICONERROR: u32 = 0x0000_0010;
    const MB_SETFOREGROUND: u32 = 0x0001_0000;
    const GWL_STYLE: i32 = -16;
    const GWL_EXSTYLE: i32 = -20;
    const WS_OVERLAPPEDWINDOW_U32: u32 = 0x00CF_0000;

    const CAPTION_SUBCLASS_ID: usize = 0x484C_5345;
    const DETACHED_NUMPAD_SUBCLASS_ID: usize = 0x484C_5346;
    static ACTIVE_SUBCLASS_COUNT: AtomicUsize = AtomicUsize::new(0);
    static ACTIVE_DETACHED_SUBCLASS_COUNT: AtomicUsize = AtomicUsize::new(0);
    static MODAL_CAPTION_BLOCKED: AtomicBool = AtomicBool::new(false);
    /// While a modal is open: `true` when a close request dismisses the open modals itself
    /// (Preferences draft like Cancel), so the close button stays live (W20).
    static MODAL_CLOSE_ALLOWED: AtomicBool = AtomicBool::new(false);
    static FAST_PLAY_ENABLED: AtomicBool = AtomicBool::new(false);
    static FAST_PLAY_SLOT: OnceLock<Mutex<FastPlaySlot>> = OnceLock::new();
    static NUMPAD_CHORDS: OnceLock<Mutex<Vec<u32>>> = OnceLock::new();
    static GLOBAL_HOTKEYS_ENABLED: AtomicBool = AtomicBool::new(false);
    static GLOBAL_HOTKEY_COMMANDS: OnceLock<Mutex<Vec<&'static str>>> = OnceLock::new();

    fn numpad_chords_slot() -> &'static Mutex<Vec<u32>> {
        NUMPAD_CHORDS.get_or_init(|| Mutex::new(Vec::new()))
    }

    fn global_hotkey_commands_slot() -> &'static Mutex<Vec<&'static str>> {
        GLOBAL_HOTKEY_COMMANDS.get_or_init(|| Mutex::new(Vec::new()))
    }

    /// Drains global hotkey command IDs received from Win32 `WM_HOTKEY` (`H05-09`).
    #[must_use]
    pub fn drain_win32_global_hotkey_commands() -> Vec<&'static str> {
        global_hotkey_commands_slot()
            .lock()
            .map_or_else(|_| Vec::new(), |mut g| std::mem::take(&mut *g))
    }

    /// Registers or unregisters Win32 global hotkeys on `hwnd` (`H05-09`).
    pub fn sync_global_hotkeys(hwnd: isize, enabled: bool) -> Result<(), String> {
        const SPECS: [(i32, u32, u32); 5] = [
            (100, MOD_NOREPEAT, VK_MEDIA_PLAY_PAUSE),
            (101, MOD_NOREPEAT, VK_MEDIA_STOP),
            (102, MOD_NOREPEAT, VK_MEDIA_PREV_TRACK),
            (103, MOD_NOREPEAT, VK_MEDIA_NEXT_TRACK),
            (104, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, VK_SPACE),
        ];
        GLOBAL_HOTKEYS_ENABLED.store(enabled, Ordering::Release);
        if hwnd == 0 {
            return Ok(());
        }
        if !enabled {
            for (id, _, _) in SPECS {
                // SAFETY: `hwnd` is a valid top-level window handle on the UI thread; unregisters
                // only our fixed global hotkey IDs (`100..=104`).
                unsafe {
                    let _ = UnregisterHotKey(hwnd, id);
                }
            }
            if let Ok(mut guard) = global_hotkey_commands_slot().lock() {
                guard.clear();
            }
            return Ok(());
        }
        let mut any_ok = false;
        for (id, mods, vk) in SPECS {
            // SAFETY: `hwnd` is a valid top-level window handle on the UI thread; binds a fixed ID.
            let ok = unsafe { RegisterHotKey(hwnd, id, mods, vk) } != 0;
            any_ok |= ok;
        }
        if any_ok {
            Ok(())
        } else {
            GLOBAL_HOTKEYS_ENABLED.store(false, Ordering::Release);
            Err("Win32 RegisterHotKey failed: all global hotkey combinations are already claimed by another application".to_owned())
        }
    }

    /// Drains packed `(mods << 16) | numpad_tag` chords captured from Win32 keystrokes (`#61-app`).
    #[must_use]
    pub fn drain_win32_numpad_chords() -> Vec<u32> {
        numpad_chords_slot()
            .lock()
            .map_or_else(|_| Vec::new(), |mut g| std::mem::take(&mut *g))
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

    type SubclassProc = unsafe extern "system" fn(
        hwnd: isize,
        umsg: u32,
        wparam: usize,
        lparam: isize,
        uid_subclass: usize,
        dw_ref_data: usize,
    ) -> isize;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
        fn LoadLibraryExW(lp_lib_file_name: *const u16, h_file: isize, dw_flags: u32) -> isize;
        fn GetProcAddress(hmodule: isize, lp_proc_name: *const std::ffi::c_char) -> *const c_void;
        fn SetDllDirectoryW(lp_path_name: *const u16) -> i32;
        fn SetDefaultDllDirectories(directory_flags: u32) -> i32;
        fn AddDllDirectory(new_directory: *const u16) -> *mut c_void;
        fn AttachConsole(dw_process_id: u32) -> i32;
        fn GetStdHandle(n_std_handle: u32) -> isize;
        #[cfg(test)]
        fn GetModuleHandleW(lp_module_name: *const u16) -> isize;
        #[cfg(test)]
        fn FindResourceW(hmodule: isize, lp_name: *const u16, lp_type: *const u16) -> isize;
        #[cfg(test)]
        fn LoadResource(hmodule: isize, hres_info: isize) -> isize;
        #[cfg(test)]
        fn LockResource(hres_data: isize) -> *const c_void;
        #[cfg(test)]
        fn SizeofResource(hmodule: isize, hres_info: isize) -> u32;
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
        fn GetWindowTextW(hwnd: isize, lp_string: *mut u16, n_max_count: i32) -> i32;
        fn GetClientRect(hwnd: isize, lp_rect: *mut Rect) -> i32;
        fn GetWindowRect(hwnd: isize, lp_rect: *mut Rect) -> i32;
        fn ClientToScreen(hwnd: isize, lp_point: *mut Point) -> i32;
        fn GetDpiForSystem() -> u32;
        fn GetDpiForWindow(hwnd: isize) -> u32;
        #[cfg_attr(target_pointer_width = "32", link_name = "GetWindowLongW")]
        fn GetWindowLongPtrW(hwnd: isize, n_index: i32) -> isize;
        fn AdjustWindowRectExForDpi(
            lp_rect: *mut Rect,
            dw_style: u32,
            b_menu: i32,
            dw_ex_style: u32,
            dpi: u32,
        ) -> i32;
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
        fn MonitorFromRect(rc: *const Rect, dw_flags: u32) -> isize;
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
        fn GetKeyState(n_virt_key: i32) -> i16;
        fn RegisterHotKey(hwnd: isize, id: i32, fs_modifiers: u32, vk: u32) -> i32;
        fn UnregisterHotKey(hwnd: isize, id: i32) -> i32;
        fn MessageBoxW(
            hwnd: isize,
            lp_text: *const u16,
            lp_caption: *const u16,
            u_type: u32,
        ) -> i32;
        fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
        fn MessageBeep(u_type: u32) -> i32;
        fn FlashWindowEx(pfwi: *const FlashWindowInfo) -> i32;
        #[cfg(test)]
        fn GetSystemMetrics(n_index: i32) -> i32;
    }

    #[repr(C)]
    struct FlashWindowInfo {
        cb_size: u32,
        hwnd: isize,
        dw_flags: u32,
        u_count: u32,
        dw_timeout: u32,
    }

    const WM_CLOSE: u32 = 0x0010;
    const FLASHW_ALL: u32 = 0x0000_0003;

    #[link(name = "comctl32")]
    unsafe extern "system" {
        fn SetWindowSubclass(
            hwnd: isize,
            pfn_subclass: SubclassProc,
            uid_subclass: usize,
            dw_ref_data: usize,
        ) -> i32;
        fn GetWindowSubclass(
            hwnd: isize,
            pfn_subclass: SubclassProc,
            uid_subclass: usize,
            pdw_ref_data: *mut usize,
        ) -> i32;
        fn RemoveWindowSubclass(
            hwnd: isize,
            pfn_subclass: SubclassProc,
            uid_subclass: usize,
        ) -> i32;
        fn DefSubclassProc(hwnd: isize, umsg: u32, wparam: usize, lparam: isize) -> isize;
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

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn clean_win32_dir_for_add_dll(dir: &Path) -> Option<PathBuf> {
        if !dir.is_dir() {
            return None;
        }
        let canon = std::fs::canonicalize(dir).ok()?;
        let s = canon.to_string_lossy();
        let clean = if let Some(stripped) = s.strip_prefix(r"\\?\")
            && !stripped.starts_with("UNC\\")
        {
            PathBuf::from(stripped)
        } else {
            canon
        };
        clean.is_absolute().then_some(clean)
    }

    /// Hardens the process DLL search path against current-working-directory hijacking while
    /// preserving the application directory, `System32`, and optional dev `.native\bin`.
    pub fn harden_dll_search_order() -> bool {
        let empty: [u16; 1] = [0];
        // SAFETY: Passing a valid NUL-terminated empty UTF-16 string removes CWD from the legacy
        // DLL search path; `LOAD_LIBRARY_SEARCH_DEFAULT_DIRS` restricts dynamic loads to
        // `APPLICATION_DIR | USER_DIRS | SYSTEM32`.
        let (dir_ok, def_ok) = unsafe {
            let d = SetDllDirectoryW(empty.as_ptr());
            let f = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_DEFAULT_DIRS);
            (d, f)
        };
        if let Some(native_dir) = std::env::var_os("HLOUIS_NATIVE_DIR") {
            let bin = PathBuf::from(native_dir).join("bin");
            if let Some(clean) = clean_win32_dir_for_add_dll(&bin) {
                let wide = to_wide_null(&clean.to_string_lossy());
                // SAFETY: `wide` is a valid NUL-terminated absolute directory path.
                unsafe {
                    let _ = AddDllDirectory(wide.as_ptr());
                }
            }
        }
        if let Ok(exe) = std::env::current_exe() {
            for ancestor in exe.ancestors().skip(1).take(8) {
                let candidate = ancestor.join(".native").join("bin");
                if let Some(clean) = clean_win32_dir_for_add_dll(&candidate) {
                    let wide = to_wide_null(&clean.to_string_lossy());
                    // SAFETY: `wide` is a valid NUL-terminated absolute directory path.
                    unsafe {
                        let _ = AddDllDirectory(wide.as_ptr());
                    }
                    break;
                }
            }
        }
        dir_ok != 0 && def_ok != 0
    }

    /// Attaches to the parent terminal's console when launched as a GUI-subsystem binary without
    /// redirected standard handles so `--help`, `--version`, and CLI errors still print.
    pub fn attach_parent_console_if_present() {
        // SAFETY: `GetStdHandle` queries process std handles; `AttachConsole(ATTACH_PARENT_PROCESS)`
        // attaches only if a parent console exists and never allocates a new console window.
        unsafe {
            let out = GetStdHandle(STD_OUTPUT_HANDLE);
            let err = GetStdHandle(STD_ERROR_HANDLE);
            if out == 0 || out == -1 || err == 0 || err == -1 {
                let _ = AttachConsole(ATTACH_PARENT_PROCESS);
            }
        }
    }

    /// Displays a native Win32 modal error dialog reporting crash recovery paths.
    pub fn show_crash_recovery_message_box(hwnd: isize, title: &str, body: &str) {
        let title_w = to_wide_null(title);
        let body_w = to_wide_null(body);
        // SAFETY: Both UTF-16 strings are NUL-terminated and live across the synchronous `MessageBoxW` call.
        unsafe {
            let _ = MessageBoxW(
                hwnd,
                body_w.as_ptr(),
                title_w.as_ptr(),
                MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
            );
        }
    }

    type GetDpiForMonitorFn = unsafe extern "system" fn(isize, u32, *mut u32, *mut u32) -> i32;

    fn get_dpi_for_monitor_fn() -> Option<GetDpiForMonitorFn> {
        static FN: std::sync::OnceLock<Option<GetDpiForMonitorFn>> = std::sync::OnceLock::new();
        *FN.get_or_init(|| {
            const SHCORE_W: [u16; 11] = [
                b's' as u16,
                b'h' as u16,
                b'c' as u16,
                b'o' as u16,
                b'r' as u16,
                b'e' as u16,
                b'.' as u16,
                b'd' as u16,
                b'l' as u16,
                b'l' as u16,
                0,
            ];
            // SAFETY: `SHCORE_W` is a NUL-terminated UTF-16 string and `LOAD_LIBRARY_SEARCH_SYSTEM32`
            // pins loading strictly to `%SystemRoot%\System32`. Loaded `shcore.dll` stays mapped
            // for the lifetime of the process.
            unsafe {
                let module = LoadLibraryExW(SHCORE_W.as_ptr(), 0, LOAD_LIBRARY_SEARCH_SYSTEM32);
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

    /// Queries primary Windows monitor work area in physical virtual-screen pixels plus DPI scale.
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
            x: rc.left as f32,
            y: rc.top as f32,
            width: (rc.right - rc.left) as f32,
            height: (rc.bottom - rc.top) as f32,
            scale,
        }
    }

    /// Enumerates all attached display work areas in physical virtual-screen pixels (`D-28`).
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
                        x: mi.rc_work.left as f32,
                        y: mi.rc_work.top as f32,
                        width: (mi.rc_work.right - mi.rc_work.left) as f32,
                        height: (mi.rc_work.bottom - mi.rc_work.top) as f32,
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

    /// Finds the visible detached video viewport `HWND` on the current UI thread matching the
    /// localized `expected_title` (or `"Video"` fallback) without heap allocations (`H05-02`).
    #[must_use]
    pub fn find_detached_video_hwnd_with_title(main_hwnd: isize, expected_title: &str) -> isize {
        struct Search {
            main_hwnd: isize,
            title_utf16: [u16; 128],
            title_len: usize,
            fallback_len: usize,
            found: isize,
        }

        const FALLBACK_VIDEO: [u16; 5] = [0x0056, 0x0069, 0x0064, 0x0065, 0x006F];

        unsafe extern "system" fn enum_proc(hwnd: isize, lparam: isize) -> i32 {
            let ctx_ptr = lparam as *mut Search;
            if ctx_ptr.is_null() {
                return 1;
            }
            // SAFETY: `hwnd` is supplied by `EnumThreadWindows` and `ctx_ptr` points to live `Search`.
            unsafe {
                let ctx = &mut *ctx_ptr;
                if hwnd != ctx.main_hwnd && IsWindowVisible(hwnd) != 0 {
                    let mut buf = [0u16; 128];
                    let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), 128);
                    if let Ok(len_u) = usize::try_from(len) {
                        let got = &buf[..len_u];
                        let matches_localized =
                            ctx.title_len > 0 && got == &ctx.title_utf16[..ctx.title_len];
                        let matches_fallback =
                            ctx.fallback_len > 0 && got == &FALLBACK_VIDEO[..ctx.fallback_len];
                        if matches_localized || matches_fallback {
                            ctx.found = hwnd;
                            return 0;
                        }
                    }
                }
            }
            1
        }

        let (title_utf16, title_len) = super::encode_title_utf16_stack(expected_title);
        let mut search = Search {
            main_hwnd,
            title_utf16,
            title_len,
            fallback_len: FALLBACK_VIDEO.len(),
            found: 0,
        };
        // SAFETY: `GetCurrentThreadId` has no preconditions, and `&raw mut search` remains valid
        // for the synchronous duration of `EnumThreadWindows`.
        unsafe {
            EnumThreadWindows(
                GetCurrentThreadId(),
                Some(enum_proc),
                (&raw mut search) as isize,
            );
        }
        search.found
    }

    /// Returns `true` when `hwnd` is currently minimized (`IsIconic`).
    #[must_use]
    pub fn is_window_iconic(hwnd: isize) -> bool {
        // SAFETY: `IsIconic` safely returns 0 on null/invalid handles.
        hwnd != 0 && unsafe { IsIconic(hwnd) } != 0
    }

    /// Returns the monitor DPI scale factor (`>= 1.0`) for `hwnd`.
    #[must_use]
    pub fn window_dpi_scale(hwnd: isize) -> f32 {
        if hwnd == 0 {
            return 1.0;
        }
        // SAFETY: `GetDpiForWindow` returns the DPI for `hwnd` (or 0 if invalid).
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        dpi as f32 / 96.0
    }

    /// Captures `(outer_x_px, outer_y_px, client_w_px, client_h_px, maximized, minimized)` in
    /// physical virtual-screen pixels directly from `hwnd`.
    #[must_use]
    pub fn capture_window_physical_geometry(
        hwnd: isize,
    ) -> Option<(f32, f32, f32, f32, bool, bool)> {
        if hwnd == 0 {
            return None;
        }
        let mut outer = Rect::default();
        let mut client = Rect::default();
        // SAFETY: `hwnd` is checked non-zero and `outer`/`client` are stack-allocated out structs.
        let (minimized, maximized, ok) = unsafe {
            let min = IsIconic(hwnd) != 0;
            let max = IsZoomed(hwnd) != 0;
            let ok = GetWindowRect(hwnd, &raw mut outer) != 0
                && GetClientRect(hwnd, &raw mut client) != 0;
            (min, max, ok)
        };
        if !ok {
            return None;
        }
        Some((
            outer.left as f32,
            outer.top as f32,
            (client.right - client.left) as f32,
            (client.bottom - client.top) as f32,
            maximized,
            minimized,
        ))
    }

    fn measure_borderless_top_frame_deltas(hwnd: isize, target_dpi: Option<u32>) -> (i32, i32) {
        // Maximized windows have an extra invisible TOP border: for restore
        // bounds use the destination DPI, never the current window's borders.
        if target_dpi.is_none() {
            let mut outer = Rect::default();
            let mut client = Rect::default();
            // SAFETY: both output rectangles live until these synchronous calls return.
            if unsafe {
                GetWindowRect(hwnd, &raw mut outer) != 0
                    && GetClientRect(hwnd, &raw mut client) != 0
            } {
                let fw = ((outer.right - outer.left) - (client.right - client.left)).max(0);
                let fh = ((outer.bottom - outer.top) - (client.bottom - client.top)).max(0);
                return (fw, fh);
            }
        }
        // SAFETY: `GetDpiForWindow`, `GetWindowLongPtrW`, and `AdjustWindowRectExForDpi` take
        // valid stack pointers and `hwnd`.
        unsafe {
            let dpi = target_dpi.unwrap_or_else(|| GetDpiForWindow(hwnd).max(96));
            let style = u32::try_from(GetWindowLongPtrW(hwnd, GWL_STYLE).max(0))
                .unwrap_or(WS_OVERLAPPEDWINDOW_U32);
            let ex_style = u32::try_from(GetWindowLongPtrW(hwnd, GWL_EXSTYLE).max(0)).unwrap_or(0);
            let mut rc = Rect::default();
            let normal_style = if target_dpi.is_some() {
                WS_OVERLAPPEDWINDOW_U32
            } else {
                style
            };
            if AdjustWindowRectExForDpi(&raw mut rc, normal_style, 0, ex_style, dpi) != 0 {
                return ((rc.right - rc.left).max(0), rc.bottom.max(0));
            }
        }
        (0, 0)
    }

    /// Restore an ordinary decorated viewport, first migrating to its destination DPI,
    /// then sizing its client area in physical pixels. No activation or Z-order changes.
    #[allow(clippy::cast_possible_truncation)]
    pub fn place_detached_video(hwnd: isize, normal: NormalWindowRect) {
        if hwnd == 0 || is_window_iconic(hwnd) || is_window_maximized(hwnd) {
            return;
        }
        let x = normal.x.round() as i32;
        let y = normal.y.round() as i32;
        let flags = SWP_NOZORDER | SWP_NOACTIVATE;
        // SAFETY: hwnd is a live detached viewport owned by this UI thread. Neither
        // call accesses a pointer or changes activation. Measure after WM_DPICHANGED.
        unsafe {
            if SetWindowPos(hwnd, 0, x, y, 0, 0, flags | SWP_NOSIZE) == 0 {
                return;
            }
            let mut frame = Rect::default();
            let mut client = Rect::default();
            if GetWindowRect(hwnd, &raw mut frame) == 0 || GetClientRect(hwnd, &raw mut client) == 0
            {
                return;
            }
            let extra_w = ((frame.right - frame.left) - (client.right - client.left)).max(0);
            let extra_h = ((frame.bottom - frame.top) - (client.bottom - client.top)).max(0);
            let width = (normal.width.round() as i32).saturating_add(extra_w);
            let height = (normal.height.round() as i32).saturating_add(extra_h);
            let _ = SetWindowPos(hwnd, 0, x, y, width, height, flags);
        }
    }

    /// Applies physical virtual-screen placement (`normal`, `initial_maximized`) on Frame 0 after
    /// `install_caption_subclass` strips the ~31 px native titlebar, keeping exact `inner_rect`
    /// height and placing windows on mixed-DPI secondary monitors without off-screen jumps.
    #[allow(clippy::cast_possible_truncation)]
    pub fn apply_initial_window_placement(
        hwnd: isize,
        normal: NormalWindowRect,
        initial_maximized: bool,
    ) {
        if hwnd == 0 {
            return;
        }
        let x_px = normal.x.round() as i32;
        let y_px = normal.y.round() as i32;
        let client_width_px = normal.width.round().max(320.0) as i32;
        let client_height_px = normal.height.round().max(240.0) as i32;

        // SAFETY: `IsZoomed` and `IsIconic` query valid `hwnd` state.
        let is_zoomed = unsafe { IsZoomed(hwnd) } != 0;
        let is_iconic = unsafe { IsIconic(hwnd) } != 0;
        if is_iconic {
            return;
        }

        if !initial_maximized && !is_zoomed {
            // Move first so `hwnd` adopts the target monitor's DPI before measuring frame borders.
            // SAFETY: Moves `hwnd` to `(x_px, y_px)` without altering size/activation/z-order.
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    0,
                    x_px,
                    y_px,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            let (frame_w, frame_h) = measure_borderless_top_frame_deltas(hwnd, None);
            let outer_w = client_width_px.saturating_add(frame_w);
            let outer_h = client_height_px.saturating_add(frame_h);
            // SAFETY: Sets exact outer position and frame-adjusted size on `hwnd`.
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    0,
                    x_px,
                    y_px,
                    outer_w,
                    outer_h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            return;
        }

        let target = Rect {
            left: x_px,
            top: y_px,
            right: x_px.saturating_add(client_width_px),
            bottom: y_px.saturating_add(client_height_px),
        };
        // SAFETY: target is an initialized screen rectangle; the nearest monitor may be null.
        let monitor = unsafe { MonitorFromRect(&raw const target, MONITOR_DEFAULTTONEAREST) };
        let Ok(cb_size) = u32::try_from(std::mem::size_of::<MonitorInfo>()) else {
            return;
        };
        let mut info = MonitorInfo {
            cb_size,
            ..Default::default()
        };
        // SAFETY: info has the required size and monitor is checked before use.
        if monitor != 0 && unsafe { GetMonitorInfoW(monitor, &raw mut info) } != 0 {
            let offset = workspace_offset(info.rc_work, info.rc_monitor);
            let dpi = (monitor_scale(monitor, window_dpi_scale(hwnd)) * 96.0).round();
            #[allow(clippy::cast_sign_loss)]
            let (frame_w, frame_h) = measure_borderless_top_frame_deltas(hwnd, Some(dpi as u32));
            let outer_w = client_width_px.saturating_add(frame_w);
            let outer_h = client_height_px.saturating_add(frame_h);
            let Ok(wp_len) = u32::try_from(std::mem::size_of::<WindowPlacement>()) else {
                return;
            };
            let mut wp = WindowPlacement {
                length: wp_len,
                ..Default::default()
            };
            // SAFETY: `wp.length` is set to `size_of::<WindowPlacement>()`.
            if unsafe { GetWindowPlacement(hwnd, &raw mut wp) } != 0 {
                let left = x_px.saturating_sub(offset.left);
                let top = y_px.saturating_sub(offset.top);
                wp.rc_normal_position = Rect {
                    left,
                    top,
                    right: left.saturating_add(outer_w),
                    bottom: top.saturating_add(outer_h),
                };
                if initial_maximized {
                    wp.show_cmd = SW_SHOWMAXIMIZED;
                }
                // SAFETY: `wp` is initialized with valid workspace coords for `hwnd`.
                unsafe {
                    let _ = SetWindowPlacement(hwnd, &raw const wp);
                }
            }
        }
        if initial_maximized {
            sanitize_maximized_normal_placement(hwnd, normal);
        }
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
        if !super::is_normal_placement_polluted(
            cur_width,
            cur_height,
            work_width_px,
            work_height_px,
        ) {
            return;
        }
        // `normal` is already in physical pixels; pass scale 1.0 to avoid double-scaling on high-DPI.
        let (target_width, target_height) = compute_clamped_normal_size(
            work_width_px,
            work_height_px,
            normal.width,
            normal.height,
            1.0,
        );
        wp.rc_normal_position = compute_workspace_centered_placement(
            mi.rc_work,
            workspace_offset(mi.rc_work, mi.rc_monitor),
            target_width,
            target_height,
        );
        // SAFETY: `wp` preserves `show_cmd == SW_SHOWMAXIMIZED` while updating only `rcNormalPosition`.
        unsafe {
            SetWindowPlacement(hwnd, &raw const wp);
        }
    }

    // Workspace units exclude only the taskbar/appbar inset, not the monitor's virtual origin.
    pub(super) const fn workspace_offset(work: Rect, monitor: Rect) -> Rect {
        Rect {
            left: work.left - monitor.left,
            top: work.top - monitor.top,
            right: 0,
            bottom: 0,
        }
    }

    pub(super) const fn compute_workspace_centered_placement(
        monitor_work: Rect,
        offset: Rect,
        target_width: i32,
        target_height: i32,
    ) -> Rect {
        let work_width_px = monitor_work.right - monitor_work.left;
        let work_height_px = monitor_work.bottom - monitor_work.top;
        let left = (monitor_work.left - offset.left) + (work_width_px - target_width) / 2;
        let top = (monitor_work.top - offset.top) + (work_height_px - target_height) / 2;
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

    fn capture_numpad_keydown(wparam: usize, lparam: isize) {
        let Some(code) = super::classify_win32_numpad_key(wparam, lparam) else {
            return;
        };
        // SAFETY: `GetKeyState` safely queries the current thread's modifier state.
        let (ctrl, shift, alt) = unsafe {
            (
                (GetKeyState(VK_CONTROL).cast_unsigned() & 0x8000) != 0,
                (GetKeyState(VK_SHIFT).cast_unsigned() & 0x8000) != 0,
                (GetKeyState(VK_MENU).cast_unsigned() & 0x8000) != 0,
            )
        };
        let packed = super::pack_win32_numpad_chord(code, ctrl, shift, alt);
        if let Ok(mut guard) = numpad_chords_slot().lock()
            && guard.len() < 64
        {
            guard.push(packed);
        }
    }

    unsafe extern "system" fn detached_numpad_subclass_proc(
        hwnd: isize,
        msg: u32,
        wparam: usize,
        lparam: isize,
        uid_subclass: usize,
        _dw_ref_data: usize,
    ) -> isize {
        if msg == WM_NCDESTROY {
            // SAFETY: `comctl32` requires subclass callbacks to remove themselves on `WM_NCDESTROY`
            // and forward via `DefSubclassProc` so outer/inner subclasses tear down cleanly.
            let removed =
                unsafe { RemoveWindowSubclass(hwnd, detached_numpad_subclass_proc, uid_subclass) };
            if removed != 0 {
                ACTIVE_DETACHED_SUBCLASS_COUNT.fetch_sub(1, Ordering::AcqRel);
            }
            // SAFETY: Forwards `WM_NCDESTROY` down the `comctl32` subclass chain.
            return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
        }
        if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
            capture_numpad_keydown(wparam, lparam);
        }
        // SAFETY: Forwards all messages through `DefSubclassProc`.
        unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
    }

    #[allow(clippy::too_many_lines)]
    unsafe extern "system" fn caption_subclass_proc(
        hwnd: isize,
        msg: u32,
        wparam: usize,
        lparam: isize,
        uid_subclass: usize,
        _dw_ref_data: usize,
    ) -> isize {
        if msg == WM_NCDESTROY {
            let _ = sync_global_hotkeys(hwnd, false);
            // SAFETY: `comctl32` requires subclass callbacks to remove themselves on `WM_NCDESTROY`
            // and forward via `DefSubclassProc` so outer/inner subclasses tear down cleanly.
            let removed =
                unsafe { RemoveWindowSubclass(hwnd, caption_subclass_proc, uid_subclass) };
            if removed != 0 && ACTIVE_SUBCLASS_COUNT.fetch_sub(1, Ordering::AcqRel) == 1 {
                MODAL_CAPTION_BLOCKED.store(false, Ordering::Release);
                reset_fast_play_on_destroy();
            }
            // SAFETY: Forwards `WM_NCDESTROY` down the `comctl32` subclass chain.
            return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
        }
        if msg == WM_NCCALCSIZE && wparam != 0 {
            // SAFETY: `IsIconic` queries minimized state of `hwnd`.
            if unsafe { IsIconic(hwnd) } == 0 {
                let nccsp = lparam as *mut NcCalcSizeParams;
                // SAFETY: Win32 guarantees `lparam` points to `NCCALCSIZE_PARAMS` when `wparam != 0`.
                let orig_top = unsafe { (*nccsp).rgrc[0].top };
                // SAFETY: Let `DefSubclassProc` compute exact DPI-aware left/right/bottom borders.
                let ret = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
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
                if let Some(hit) = super::classify_caption_hit_with_height(
                    x,
                    y,
                    origin.x,
                    origin.y,
                    origin.x + client_rc.right,
                    origin.y + client_rc.bottom,
                    scale,
                    zoomed,
                    blocked,
                    super::live_caption_height_logical(),
                ) {
                    return hit;
                }
            }
            // SAFETY: Forwards hit-test outside custom caption strip through `DefSubclassProc`.
            let hit = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            if blocked
                && super::is_blocked_modal_hit_for(hit, MODAL_CLOSE_ALLOWED.load(Ordering::Acquire))
            {
                return super::HTNOWHERE;
            }
            return hit;
        } else if msg == WM_LBUTTONDOWN {
            handle_fast_play_lbuttondown(lparam);
        } else if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
            capture_numpad_keydown(wparam, lparam);
        } else if msg == WM_DISPLAYCHANGE {
            DISPLAY_CHANGED.store(true, Ordering::Release);
        } else if msg == WM_HOTKEY
            && GLOBAL_HOTKEYS_ENABLED.load(Ordering::Acquire)
            && let Some(cmd) = super::classify_win32_global_hotkey_id(wparam)
        {
            if let Ok(mut guard) = global_hotkey_commands_slot().lock()
                && guard.len() < 32
            {
                guard.push(cmd);
            }
            return 0;
        } else if MODAL_CAPTION_BLOCKED.load(Ordering::Acquire) {
            match msg {
                WM_NCLBUTTONDOWN | WM_NCLBUTTONUP | WM_NCLBUTTONDBLCLK | WM_NCRBUTTONDOWN =>
                {
                    #[allow(clippy::cast_possible_wrap)]
                    if super::is_blocked_modal_hit_for(
                        wparam as isize,
                        MODAL_CLOSE_ALLOWED.load(Ordering::Acquire),
                    ) {
                        return 0;
                    }
                }
                WM_SYSCOMMAND => {
                    let cmd = wparam & 0xFFF0;
                    if super::is_close_syscommand(cmd) {
                        // W20: route Alt+F4 / system-menu Close to the app's close handler, which
                        // dismisses a Preferences draft like Cancel or says why it cannot close.
                        // SAFETY: Posts a parameterless `WM_CLOSE` to our own live window.
                        unsafe {
                            let _ = PostMessageW(hwnd, WM_CLOSE, 0, 0);
                        }
                        return 0;
                    }
                    if super::is_blocked_modal_syscommand(cmd) {
                        return 0;
                    }
                }
                _ => {}
            }
        }
        // SAFETY: Forwards unhandled messages through `DefSubclassProc`.
        unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
    }

    /// Installs the `comctl32` Win32 caption-button subclass once per `hwnd` and extends the DWM
    /// frame 1 px into the top client edge so Windows 11 rounded corners and drop shadow remain
    /// intact without locking a `Mutex` on every message.
    pub fn install_caption_subclass(hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        let mut ref_data = 0usize;
        // SAFETY: Checks whether `(caption_subclass_proc, CAPTION_SUBCLASS_ID)` is already attached.
        if unsafe {
            GetWindowSubclass(
                hwnd,
                caption_subclass_proc,
                CAPTION_SUBCLASS_ID,
                &raw mut ref_data,
            )
        } != 0
        {
            return;
        }
        // SAFETY: Called on the UI thread owning `hwnd`; attaches `comctl32` subclass safely.
        let installed =
            unsafe { SetWindowSubclass(hwnd, caption_subclass_proc, CAPTION_SUBCLASS_ID, 0) };
        if installed != 0 {
            ACTIVE_SUBCLASS_COUNT.fetch_add(1, Ordering::AcqRel);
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

    /// Detaches the `comctl32` Win32 caption subclass from `hwnd` if currently installed.
    pub fn remove_caption_subclass(hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        // SAFETY: Removes only our `(caption_subclass_proc, CAPTION_SUBCLASS_ID)` entry safely.
        let removed =
            unsafe { RemoveWindowSubclass(hwnd, caption_subclass_proc, CAPTION_SUBCLASS_ID) };
        if removed != 0 && ACTIVE_SUBCLASS_COUNT.fetch_sub(1, Ordering::AcqRel) == 1 {
            MODAL_CAPTION_BLOCKED.store(false, Ordering::Release);
            reset_fast_play_on_destroy();
        }
    }

    /// Installs the lightweight `comctl32` Win32 numpad-key capture subclass once per detached
    /// video `hwnd` so Numpad / Medusa hotkeys work while the detached video window has focus (`N-21`).
    pub fn install_detached_numpad_subclass(hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        let mut ref_data = 0usize;
        // SAFETY: Checks whether `(detached_numpad_subclass_proc, DETACHED_NUMPAD_SUBCLASS_ID)` is already attached.
        if unsafe {
            GetWindowSubclass(
                hwnd,
                detached_numpad_subclass_proc,
                DETACHED_NUMPAD_SUBCLASS_ID,
                &raw mut ref_data,
            )
        } != 0
        {
            return;
        }
        // SAFETY: Called on the UI thread owning `hwnd`; attaches `comctl32` subclass safely.
        let installed = unsafe {
            SetWindowSubclass(
                hwnd,
                detached_numpad_subclass_proc,
                DETACHED_NUMPAD_SUBCLASS_ID,
                0,
            )
        };
        if installed != 0 {
            ACTIVE_DETACHED_SUBCLASS_COUNT.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Detaches the `comctl32` Win32 detached-video numpad subclass from `hwnd` if currently installed.
    pub fn remove_detached_numpad_subclass(hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        // SAFETY: Removes only our `(detached_numpad_subclass_proc, DETACHED_NUMPAD_SUBCLASS_ID)` entry safely.
        let removed = unsafe {
            RemoveWindowSubclass(
                hwnd,
                detached_numpad_subclass_proc,
                DETACHED_NUMPAD_SUBCLASS_ID,
            )
        };
        if removed != 0 {
            ACTIVE_DETACHED_SUBCLASS_COUNT.fetch_sub(1, Ordering::AcqRel);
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
    /// `close_allowed` keeps Close enabled while the only open modals are ones a close request
    /// dismisses itself (Preferences draft discarded like Cancel, W20).
    pub fn sync_modal_caption_state(
        hwnd: isize,
        blocked: bool,
        close_allowed: bool,
        is_dark: bool,
    ) {
        MODAL_CAPTION_BLOCKED.store(blocked, Ordering::Release);
        MODAL_CLOSE_ALLOWED.store(blocked && close_allowed, Ordering::Release);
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
                let flag = if blocked && !close_allowed {
                    MF_GRAYED
                } else {
                    MF_ENABLED
                };
                EnableMenuItem(hmenu, SC_CLOSE, MF_BYCOMMAND | flag);
                DrawMenuBar(hwnd);
            }
        }
    }

    /// Native "cannot do that now" feedback when a close request is refused because a modal
    /// dialog holds user input (W20): the default system sound plus a short taskbar / frame flash,
    /// like Windows does for a click on the owner of a native modal dialog.
    pub fn signal_close_blocked(hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        let info = FlashWindowInfo {
            cb_size: u32::try_from(std::mem::size_of::<FlashWindowInfo>()).unwrap_or(0),
            hwnd,
            dw_flags: FLASHW_ALL,
            u_count: 3,
            dw_timeout: 0,
        };
        // SAFETY: `MessageBeep` takes a plain sound id; `FlashWindowEx` reads a fully initialised
        // stack `FLASHWINFO` for our own live top-level window.
        unsafe {
            let _ = MessageBeep(MB_OK);
            let _ = FlashWindowEx(&raw const info);
        }
    }

    #[cfg(test)]
    pub(super) fn read_embedded_manifest() -> Option<String> {
        const CREATEPROCESS_MANIFEST_RESOURCE_ID: usize = 1;
        const RT_MANIFEST: usize = 24;
        // SAFETY: Queries the current module's embedded `RT_MANIFEST` resource (#1).
        unsafe {
            let hmod = GetModuleHandleW(std::ptr::null());
            let hrsrc = FindResourceW(
                hmod,
                CREATEPROCESS_MANIFEST_RESOURCE_ID as *const u16,
                RT_MANIFEST as *const u16,
            );
            if hrsrc == 0 {
                return None;
            }
            let hdata = LoadResource(hmod, hrsrc);
            if hdata == 0 {
                return None;
            }
            let size = SizeofResource(hmod, hrsrc) as usize;
            let ptr = LockResource(hdata);
            if ptr.is_null() || size == 0 {
                return None;
            }
            let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), size);
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
    }

    #[cfg(test)]
    pub(super) fn active_subclass_count() -> usize {
        ACTIVE_SUBCLASS_COUNT.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn active_detached_subclass_count() -> usize {
        ACTIVE_DETACHED_SUBCLASS_COUNT.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn run_nested_subclass_and_height_tests() {
        test_helpers::run_all();
    }

    #[cfg(test)]
    pub(super) fn run_detached_numpad_subclass_tests() {
        test_helpers::run_detached_numpad_tests();
    }

    #[cfg(test)]
    mod test_helpers {
        use super::*;
        use std::sync::atomic::AtomicUsize;

        #[repr(C)]
        struct WndClassExW {
            cb_size: u32,
            style: u32,
            lpfn_wnd_proc: Option<unsafe extern "system" fn(isize, u32, usize, isize) -> isize>,
            cb_cls_extra: i32,
            cb_wnd_extra: i32,
            h_instance: isize,
            h_icon: isize,
            h_cursor: isize,
            hbr_background: isize,
            lpsz_menu_name: *const u16,
            lpsz_class_name: *const u16,
            h_icon_sm: isize,
        }

        #[link(name = "user32")]
        unsafe extern "system" {
            fn DefWindowProcW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;
            fn RegisterClassExW(lpwcx: *const WndClassExW) -> u16;
            fn CreateWindowExW(
                dw_ex_style: u32,
                lp_class_name: *const u16,
                lp_window_name: *const u16,
                dw_style: u32,
                x: i32,
                y: i32,
                n_width: i32,
                n_height: i32,
                hwnd_parent: isize,
                h_menu: isize,
                h_instance: isize,
                lp_param: *const c_void,
            ) -> isize;
            fn DestroyWindow(hwnd: isize) -> i32;
            fn SendMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;
        }

        unsafe extern "system" fn base_wnd_proc(
            hwnd: isize,
            msg: u32,
            wparam: usize,
            lparam: isize,
        ) -> isize {
            // SAFETY: Delegates all messages to `DefWindowProcW`.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        unsafe extern "system" fn extra_subclass_proc(
            hwnd: isize,
            msg: u32,
            wparam: usize,
            lparam: isize,
            uid_subclass: usize,
            dw_ref_data: usize,
        ) -> isize {
            if msg == WM_NCDESTROY {
                let counter = dw_ref_data as *const AtomicUsize;
                if !counter.is_null() {
                    // SAFETY: `counter` points to stack-pinned `AtomicUsize` valid until after `DestroyWindow`.
                    unsafe {
                        (*counter).fetch_add(1, Ordering::Relaxed);
                        let _ = RemoveWindowSubclass(hwnd, extra_subclass_proc, uid_subclass);
                    }
                }
            }
            // SAFETY: Forwards all messages along `comctl32` subclass chain.
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }

        fn register_test_class(class_name: &[u16]) {
            // SAFETY: Registers a test window class once in this process.
            unsafe {
                let hinst = GetModuleHandleW(std::ptr::null());
                let wcx = WndClassExW {
                    cb_size: u32::try_from(std::mem::size_of::<WndClassExW>()).unwrap_or(0),
                    style: 0,
                    lpfn_wnd_proc: Some(base_wnd_proc),
                    cb_cls_extra: 0,
                    cb_wnd_extra: 0,
                    h_instance: hinst,
                    h_icon: 0,
                    h_cursor: 0,
                    hbr_background: 0,
                    lpsz_menu_name: std::ptr::null(),
                    lpsz_class_name: class_name.as_ptr(),
                    h_icon_sm: 0,
                };
                let _ = RegisterClassExW(&raw const wcx);
            }
        }

        fn test_nested_subclass_teardown(class_name: &[u16], title: &[u16]) {
            let baseline_count = active_subclass_count();
            let outer_destroyed = AtomicUsize::new(0);
            let inner_destroyed = AtomicUsize::new(0);

            // SAFETY: Creates a hidden test window (no WS_VISIBLE) and tests `comctl32` subclass chain.
            let hwnd = unsafe {
                let hinst = GetModuleHandleW(std::ptr::null());
                CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    title.as_ptr(),
                    WS_OVERLAPPEDWINDOW_U32,
                    40,
                    40,
                    640,
                    480,
                    0,
                    0,
                    hinst,
                    std::ptr::null(),
                )
            };
            assert_ne!(hwnd, 0, "CreateWindowExW test window must succeed");
            // SAFETY: Attaches outer and inner test subclasses around `install_caption_subclass`.
            unsafe {
                assert_ne!(
                    SetWindowSubclass(
                        hwnd,
                        extra_subclass_proc,
                        1,
                        (&raw const outer_destroyed) as usize,
                    ),
                    0
                );
            }
            install_caption_subclass(hwnd);
            // SAFETY: Attaches inner subclass after caption subclass.
            unsafe {
                assert_ne!(
                    SetWindowSubclass(
                        hwnd,
                        extra_subclass_proc,
                        2,
                        (&raw const inner_destroyed) as usize,
                    ),
                    0
                );
            }
            assert_eq!(active_subclass_count(), baseline_count + 1);
            // SAFETY: Destroying `hwnd` must invoke WM_NCDESTROY on inner, caption, and outer subclasses.
            unsafe {
                assert_ne!(DestroyWindow(hwnd), 0);
            }
            assert_eq!(outer_destroyed.load(Ordering::Relaxed), 1);
            assert_eq!(inner_destroyed.load(Ordering::Relaxed), 1);
            assert_eq!(active_subclass_count(), baseline_count);
        }

        #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
        fn test_two_round_height_preservation(class_name: &[u16], title: &[u16]) {
            const SM_CXMAXTRACK: i32 = 59;
            const SM_CYMAXTRACK: i32 = 60;

            let work = super::super::primary_work_area();
            // SAFETY: `GetSystemMetrics` queries the OS window max-track limits so tests on
            // headless 1024x768 CI runners never exceed `SM_CYMAXTRACK`.
            let (max_track_x, max_track_y) = unsafe {
                (
                    GetSystemMetrics(SM_CXMAXTRACK),
                    GetSystemMetrics(SM_CYMAXTRACK),
                )
            };
            let cap_w = (max_track_x - 32).max(400) as f32;
            let cap_h = (max_track_y - 48).max(300) as f32;
            let normal_w = (work.width * 0.55).round().clamp(360.0, 960.0).min(cap_w);
            let normal_h = (work.height * 0.65).round().clamp(280.0, 700.0).min(cap_h);
            let snap_w = (work.width * 0.5).floor().clamp(340.0, cap_w);
            let snap_h = work.height.min(cap_h);

            for (start_w, start_h, expected_x, expected_y) in [
                (normal_w, normal_h, work.x + 40.0, work.y + 30.0),
                (snap_w, snap_h, work.x - 7.0, work.y),
            ] {
                let mut normal = NormalWindowRect {
                    x: expected_x,
                    y: expected_y,
                    width: start_w,
                    height: start_h,
                };
                for round in 0..2 {
                    // SAFETY: Queries DPI-aware outer window frame delta using Win32 test rect.
                    let (init_outer_w, init_outer_h) = unsafe {
                        let mut rc = Rect {
                            left: 0,
                            top: 0,
                            right: normal.width.round() as i32,
                            bottom: normal.height.round() as i32,
                        };
                        let dpi = GetDpiForSystem().max(96);
                        let _ = AdjustWindowRectExForDpi(
                            &raw mut rc,
                            WS_OVERLAPPEDWINDOW_U32,
                            0,
                            0,
                            dpi,
                        );
                        (rc.right - rc.left, rc.bottom - rc.top)
                    };
                    // SAFETY: Hidden test window simulating restart round.
                    let h = unsafe {
                        let hinst = GetModuleHandleW(std::ptr::null());
                        CreateWindowExW(
                            0,
                            class_name.as_ptr(),
                            title.as_ptr(),
                            WS_OVERLAPPEDWINDOW_U32,
                            normal.x.round() as i32,
                            normal.y.round() as i32,
                            init_outer_w,
                            init_outer_h,
                            0,
                            0,
                            hinst,
                            std::ptr::null(),
                        )
                    };
                    assert_ne!(h, 0);
                    install_caption_subclass(h);
                    apply_initial_window_placement(h, normal, false);
                    let (ox, oy, cw, ch, _, _) =
                        capture_window_physical_geometry(h).expect("capture physical geometry");
                    assert!(
                        (ch - start_h).abs() <= 1.0 && (cw - start_w).abs() <= 1.0,
                        "round {round}: expected exact client size {start_w}x{start_h} without +31px growth, got {cw}x{ch}"
                    );
                    let prefs = super::super::UiStatePrefs {
                        window_x: Some(ox),
                        window_y: Some(oy),
                        window_width: Some(cw),
                        window_height: Some(ch),
                        window_maximized: false,
                        ..super::super::UiStatePrefs::default()
                    };
                    assert!(
                        !super::super::is_polluted_geometry_on_monitors(&prefs, &[work], work),
                        "round {round}: captured placement ({ox}, {oy}, {cw}x{ch}) must remain unpolluted"
                    );
                    normal.x = ox;
                    normal.y = oy;
                    normal.width = cw;
                    normal.height = ch;
                    // SAFETY: Clean up hidden test window.
                    unsafe {
                        let _ = DestroyWindow(h);
                    }
                }
            }
        }

        pub(super) fn run_all() {
            let class_name = to_wide_null("HlouisW14TestWindowClass");
            let title = to_wide_null("HlouisW14Test");
            register_test_class(&class_name);
            test_nested_subclass_teardown(&class_name, &title);
            test_two_round_height_preservation(&class_name, &title);
        }

        pub(super) fn run_detached_numpad_tests() {
            let class_name = to_wide_null("HlouisW19DetachedNumpadTestClass");
            let title = to_wide_null("HlouisW19DetachedNumpadTest");
            register_test_class(&class_name);
            let baseline = active_detached_subclass_count();
            let _ = drain_win32_numpad_chords();

            // SAFETY: Creates a hidden test window (no WS_VISIBLE) to verify detached numpad subclass.
            let hwnd = unsafe {
                let hinst = GetModuleHandleW(std::ptr::null());
                CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    title.as_ptr(),
                    WS_OVERLAPPEDWINDOW_U32,
                    40,
                    40,
                    320,
                    240,
                    0,
                    0,
                    hinst,
                    std::ptr::null(),
                )
            };
            assert_ne!(hwnd, 0, "CreateWindowExW hidden test window must succeed");

            install_detached_numpad_subclass(hwnd);
            assert_eq!(active_detached_subclass_count(), baseline + 1);
            // Idempotent re-install must not double-attach or double-increment count.
            install_detached_numpad_subclass(hwnd);
            assert_eq!(active_detached_subclass_count(), baseline + 1);

            // SAFETY: Sends synthetic key messages directly to our hidden test window.
            unsafe {
                let _ = SendMessageW(hwnd, WM_KEYDOWN, 0x61, 0); // VK_NUMPAD1 -> 301
                let _ = SendMessageW(hwnd, WM_SYSKEYDOWN, 0x6B, 0); // VK_ADD -> 311
                let _ = SendMessageW(hwnd, WM_KEYDOWN, 0x0D, 1 << 24); // Extended Enter -> 310
                let _ = SendMessageW(hwnd, WM_KEYDOWN, 0x0D, 0); // Standard Enter -> ignored
                let _ = SendMessageW(hwnd, WM_KEYDOWN, usize::from(b'A'), 0); // 'A' -> ignored
            }
            let chords = drain_win32_numpad_chords();
            let codes: Vec<u16> = chords
                .into_iter()
                .map(|p| u16::try_from(p & 0xFFFF).expect("masked u16"))
                .collect();
            assert_eq!(
                codes,
                vec![301, 311, 310],
                "N-21: detached video subclass must capture numpad/extended-Enter chords only"
            );

            // Explicit removal stops capturing and decrements active count cleanly.
            remove_detached_numpad_subclass(hwnd);
            assert_eq!(active_detached_subclass_count(), baseline);
            // SAFETY: Hidden test window is still alive until DestroyWindow.
            unsafe {
                let _ = SendMessageW(hwnd, WM_KEYDOWN, 0x62, 0);
            }
            assert!(
                drain_win32_numpad_chords().is_empty(),
                "N-21: removed detached subclass must no longer capture keys"
            );

            // Re-install and destroy window -> WM_NCDESTROY must self-remove cleanly.
            install_detached_numpad_subclass(hwnd);
            assert_eq!(active_detached_subclass_count(), baseline + 1);
            // SAFETY: Destroys hidden test window, invoking WM_NCDESTROY self-cleanup.
            unsafe {
                assert_ne!(DestroyWindow(hwnd), 0);
            }
            assert_eq!(active_detached_subclass_count(), baseline);
        }
    }
}

#[cfg(windows)]
pub use native::{
    all_monitor_work_areas, apply_initial_window_placement, attach_parent_console_if_present,
    capture_window_physical_geometry, drain_win32_global_hotkey_commands,
    drain_win32_numpad_chords, find_detached_video_hwnd_with_title, find_main_hwnd,
    harden_dll_search_order, install_caption_subclass, install_detached_numpad_subclass,
    is_window_iconic, is_window_maximized, minimize_window, place_detached_video,
    primary_work_area, remove_caption_subclass, remove_detached_numpad_subclass,
    set_fast_play_control, show_crash_recovery_message_box, signal_close_blocked,
    sync_fast_play_target, sync_global_hotkeys, sync_modal_caption_state, take_display_changed,
    toggle_maximize_restore, window_dpi_scale,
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
    pub const fn harden_dll_search_order() -> bool {
        true
    }

    /// No-op on non-Windows hosts.
    pub const fn attach_parent_console_if_present() {}

    /// No-op on non-Windows hosts.
    pub const fn show_crash_recovery_message_box(_hwnd: isize, _title: &str, _body: &str) {}

    /// No-op on non-Windows hosts.
    #[must_use]
    pub const fn find_main_hwnd() -> isize {
        0
    }

    /// No-op on non-Windows hosts (`H05-02`).
    #[must_use]
    pub const fn find_detached_video_hwnd_with_title(
        _main_hwnd: isize,
        _expected_title: &str,
    ) -> isize {
        0
    }

    /// No-op on non-Windows hosts (`H14-08`).
    #[must_use]
    pub const fn take_display_changed() -> bool {
        false
    }

    /// No-op on non-Windows hosts.
    #[must_use]
    pub const fn is_window_iconic(_hwnd: isize) -> bool {
        false
    }

    /// No-op on non-Windows hosts.
    #[must_use]
    pub const fn window_dpi_scale(_hwnd: isize) -> f32 {
        1.0
    }

    /// No-op on non-Windows hosts.
    #[must_use]
    pub const fn capture_window_physical_geometry(
        _hwnd: isize,
    ) -> Option<(f32, f32, f32, f32, bool, bool)> {
        None
    }

    /// No-op on non-Windows hosts.
    pub const fn apply_initial_window_placement(
        _hwnd: isize,
        _normal: NormalWindowRect,
        _initial_maximized: bool,
    ) {
    }

    /// No-op on non-Windows hosts.
    pub const fn install_caption_subclass(_hwnd: isize) {}

    /// No-op on non-Windows hosts.
    pub const fn remove_caption_subclass(_hwnd: isize) {}

    /// No-op on non-Windows hosts (`N-21`).
    pub const fn install_detached_numpad_subclass(_hwnd: isize) {}

    /// No-op on non-Windows hosts (`N-21`).
    pub const fn remove_detached_numpad_subclass(_hwnd: isize) {}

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
    pub const fn sync_modal_caption_state(
        _hwnd: isize,
        _blocked: bool,
        _close_allowed: bool,
        _is_dark: bool,
    ) {
    }

    /// No-op on non-Windows hosts (W20).
    pub const fn signal_close_blocked(_hwnd: isize) {}

    /// No-op on non-Windows hosts (`#61-app`).
    #[must_use]
    pub const fn drain_win32_numpad_chords() -> Vec<u32> {
        Vec::new()
    }

    /// No-op on non-Windows hosts (`H05-09`).
    #[must_use]
    pub const fn drain_win32_global_hotkey_commands() -> Vec<&'static str> {
        Vec::new()
    }

    /// No-op on non-Windows hosts (`H05-09`).
    pub const fn sync_global_hotkeys(_hwnd: isize, _enabled: bool) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(not(windows))]
pub use stub::{
    all_monitor_work_areas, apply_initial_window_placement, attach_parent_console_if_present,
    capture_window_physical_geometry, drain_win32_global_hotkey_commands,
    drain_win32_numpad_chords, find_detached_video_hwnd_with_title, find_main_hwnd,
    harden_dll_search_order, install_caption_subclass, install_detached_numpad_subclass,
    is_window_iconic, is_window_maximized, minimize_window, primary_work_area,
    remove_caption_subclass, remove_detached_numpad_subclass, set_fast_play_control,
    show_crash_recovery_message_box, signal_close_blocked, sync_fast_play_target,
    sync_global_hotkeys, sync_modal_caption_state, take_display_changed, toggle_maximize_restore,
    window_dpi_scale,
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
        // Draggable left/middle caption area (below 6 px resize strip, above 32 px at 100% DPI).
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
        // W17b-01 (`+3%`): `CAPTION_HEIGHT_LOGICAL = 31.5 * 1.03 = 32.445` -> `32 px` at 100% DPI (`rel_y = 31` hits, `32` delegates).
        assert_eq!(
            classify_caption_hit(1080, 131, 100, 100, 1100, 800, 1.0, false, false),
            Some(HTCLIENT)
        );
        assert_eq!(
            classify_caption_hit(350, 131, 100, 100, 1100, 800, 1.0, false, false),
            Some(HTCAPTION)
        );
        assert_eq!(
            classify_caption_hit(1080, 132, 100, 100, 1100, 800, 1.0, false, false),
            None
        );

        // Maximized at 150% DPI (`scale = 1.5`): top-right corner pixel hits HTCLIENT (Fitts's Law).
        // `buttons_w_px = 3 * round(46 * 1.5) = 3 * 69 = 207`, `caption_h_px = round(32.445 * 1.5) = 49`.
        assert_eq!(
            classify_caption_hit(1919, 0, 0, 0, 1920, 1032, 1.5, true, false),
            Some(HTCLIENT)
        );
        assert_eq!(
            classify_caption_hit(1920 - 207, 48, 0, 0, 1920, 1032, 1.5, true, false),
            Some(HTCLIENT)
        );
        assert_eq!(
            classify_caption_hit(1920 - 207, 49, 0, 0, 1920, 1032, 1.5, true, false),
            None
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
    fn dynamic_caption_height_updates_hit_test_boundary() {
        let prev = live_caption_height_logical();
        set_live_caption_height_logical(21.0);
        assert!((live_caption_height_logical() - 21.0).abs() < f32::EPSILON);
        assert_eq!(
            classify_caption_hit_with_height(
                350,
                120,
                100,
                100,
                1100,
                800,
                1.0,
                false,
                false,
                live_caption_height_logical(),
            ),
            Some(HTCAPTION)
        );
        assert_eq!(
            classify_caption_hit_with_height(
                350,
                121,
                100,
                100,
                1100,
                800,
                1.0,
                false,
                false,
                live_caption_height_logical(),
            ),
            None
        );
        set_live_caption_height_logical(prev);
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

    #[cfg(windows)]
    #[test]
    fn w19_workspace_coordinates_keep_virtual_origin_and_use_only_target_insets() {
        let monitor = native::Rect {
            left: -1920,
            top: -220,
            right: 0,
            bottom: 860,
        };
        let work = native::Rect {
            left: -1872,
            top: -196,
            ..monitor
        };
        let inset = native::workspace_offset(work, monitor);
        assert_eq!((inset.left, inset.top), (48, 24));
        let placed = native::compute_workspace_centered_placement(work, inset, 1280, 720);
        assert_eq!((placed.left, placed.top), (-1624, -52));
        let no_inset = native::workspace_offset(monitor, monitor);
        assert_eq!((no_inset.left, no_inset.top), (0, 0));
    }

    #[test]
    fn w14_mixed_dpi_1_0_and_2_0_monitors_preserve_physical_coordinates() {
        // Case 1: Primary 4K@200% (0..3840 x 0..2080) + Secondary 1080p@100% right (3840..5760 x 0..1040).
        let mon_4k = WorkArea {
            x: 0.0,
            y: 0.0,
            width: 3840.0,
            height: 2080.0,
            scale: 2.0,
        };
        let mon_1080p = WorkArea {
            x: 3840.0,
            y: 0.0,
            width: 1920.0,
            height: 1040.0,
            scale: 1.0,
        };
        let monitors = [mon_4k, mon_1080p];
        let mut prefs_on_1080p = UiStatePrefs {
            window_x: Some(4000.0),
            window_y: Some(100.0),
            window_width: Some(1280.0),
            window_height: Some(720.0),
            window_maximized: false,
            ..UiStatePrefs::default()
        };
        assert!(!is_polluted_geometry_on_monitors(
            &prefs_on_1080p,
            &monitors,
            mon_4k
        ));
        let kept = sanitize_loaded_geometry_on_monitors(&mut prefs_on_1080p, &monitors, mon_4k);
        assert_eq!(kept.x, 4000.0);
        assert_eq!(kept.y, 100.0);
        assert_eq!(kept.width, 1280.0);
        assert_eq!(kept.height, 720.0);

        // Case 2: Primary 1080p@100% (0..1920 x 0..1040) + Secondary 4K@200% (1920..5760 x 0..2080),
        // including Win+Left snapped normal window with 14px DWM border (`2.0 * 7px`).
        let monitors_rev = [
            WorkArea {
                x: 0.0,
                y: 0.0,
                width: 1920.0,
                height: 1040.0,
                scale: 1.0,
            },
            WorkArea {
                x: 1920.0,
                y: 0.0,
                width: 3840.0,
                height: 2080.0,
                scale: 2.0,
            },
        ];
        let mut snapped_on_4k = UiStatePrefs {
            window_x: Some(1920.0 - 14.0),
            window_y: Some(0.0),
            window_width: Some(1920.0),
            window_height: Some(2080.0),
            window_maximized: false,
            ..UiStatePrefs::default()
        };
        assert!(!is_polluted_geometry_on_monitors(
            &snapped_on_4k,
            &monitors_rev,
            monitors_rev[0]
        ));
        let kept_4k = sanitize_loaded_geometry_on_monitors(
            &mut snapped_on_4k,
            &monitors_rev,
            monitors_rev[0],
        );
        assert_eq!(kept_4k.x, 1906.0);
        assert_eq!(kept_4k.height, 2080.0);

        // Fallback on 4K@200% centers comfortably inside 4K bounds (`~2720x1640`).
        let centered_4k = centered_normal_rect_physical(mon_4k);
        assert!(centered_4k.width > 1920.0 && centered_4k.width <= mon_4k.width * 0.84 + 1.0);
        assert!(centered_4k.height > 1080.0 && centered_4k.height <= mon_4k.height * 0.84 + 1.0);
    }

    #[cfg(windows)]
    #[test]
    fn w14_dll_hardening_manifest_nested_subclass_and_height_preservation() {
        assert!(
            harden_dll_search_order(),
            "DLL search order hardening must succeed on Windows"
        );
        // `shcore.dll` System32 pinned load via `LoadLibraryExW` works after hardening.
        assert_ne!(all_monitor_work_areas(), []);

        let manifest = native::read_embedded_manifest()
            .expect("hlouis-sub-edit binary must embed Windows application manifest");
        assert!(
            manifest.contains("longPathAware") && manifest.contains(">true</longPathAware>"),
            "unexpected embedded manifest: {manifest}"
        );
        assert!(manifest.contains("PerMonitorV2"));
        assert!(manifest.contains("{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"));
        assert!(manifest.contains("asInvoker"));

        native::run_nested_subclass_and_height_tests();
    }

    static NUMPAD_TEST_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn w14_numpad_classify_and_drain_preserves_vk_numpad_and_extended_enter() {
        let _guard = NUMPAD_TEST_GUARD
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for digit in 0..=9usize {
            assert_eq!(
                classify_win32_numpad_key(0x60 + digit, 0),
                Some(300 + u16::try_from(digit).expect("digit"))
            );
        }
        assert_eq!(classify_win32_numpad_key(0x6B, 0), Some(311)); // VK_ADD
        assert_eq!(classify_win32_numpad_key(0x6D, 0), Some(312)); // VK_SUBTRACT
        assert_eq!(classify_win32_numpad_key(0x6A, 0), Some(313)); // VK_MULTIPLY
        assert_eq!(classify_win32_numpad_key(0x6F, 0), Some(314)); // VK_DIVIDE
        assert_eq!(classify_win32_numpad_key(0x6E, 0), Some(315)); // VK_DECIMAL
        // Extended Enter (lparam bit 24) => Numpad Enter (310); standard Enter => None.
        assert_eq!(classify_win32_numpad_key(0x0D, 1 << 24), Some(310));
        assert_eq!(classify_win32_numpad_key(0x0D, 0), None);
        assert_eq!(classify_win32_numpad_key(usize::from(b'A'), 0), None);
        let _ = drain_win32_numpad_chords();
    }

    #[test]
    fn w19_n21_detached_numpad_tracker_and_chord_packing() {
        assert_eq!(pack_win32_numpad_chord(301, false, false, false), 301);
        assert_eq!(
            pack_win32_numpad_chord(310, true, true, false),
            (0b011 << 16) | 0x0136
        );
        assert_eq!(
            pack_win32_numpad_chord(315, true, false, true),
            (0b101 << 16) | 0x013b
        );

        let mut tracker = DetachedNumpadSubclassTracker::default();
        assert_eq!(tracker.attached_hwnd(), 0);
        // Zero / main_hwnd must never install a duplicate detached subclass.
        assert_eq!(tracker.sync(100, 0), (0, 0));
        assert_eq!(tracker.sync(100, 100), (0, 0));
        assert_eq!(tracker.attached_hwnd(), 0);

        // New detached HWND attaches once, then steady frames are zero-work no-ops.
        assert_eq!(tracker.sync(100, 200), (0, 200));
        assert_eq!(tracker.attached_hwnd(), 200);
        assert_eq!(tracker.sync(100, 200), (0, 0));

        // Recreated detached HWND swaps cleanly: removes old, installs new.
        assert_eq!(tracker.sync(100, 300), (200, 300));
        assert_eq!(tracker.attached_hwnd(), 300);

        // Re-docking / closing detaches the tracked handle.
        assert_eq!(tracker.sync(100, 0), (300, 0));
        assert_eq!(tracker.attached_hwnd(), 0);
        assert_eq!(tracker.sync(100, 0), (0, 0));

        // Teardown take_attached clears tracked handle and returns it once.
        assert_eq!(tracker.sync(100, 400), (0, 400));
        assert_eq!(tracker.take_attached(), 400);
        assert_eq!(tracker.take_attached(), 0);
    }

    #[cfg(windows)]
    #[test]
    fn w19_n21_detached_numpad_subclass_captures_and_cleans_up_on_destroy() {
        let _guard = NUMPAD_TEST_GUARD
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        native::run_detached_numpad_subclass_tests();
    }

    #[test]
    fn w20_close_allowed_unblocks_only_close_hit_and_routes_sc_close() {
        // Close allowed (Preferences only): the close hit is live, every other caption control
        // stays blocked exactly as before.
        assert!(!is_blocked_modal_hit_for(HTCLOSE, true));
        assert!(is_blocked_modal_hit_for(HTCLOSE, false));
        for hit in [
            HTCAPTION,
            HTSYSMENU,
            HTMINBUTTON,
            HTMAXBUTTON,
            HTLEFT,
            HTTOP,
            HTBOTTOMRIGHT,
        ] {
            assert!(
                is_blocked_modal_hit_for(hit, true),
                "hit {hit} stays blocked"
            );
        }
        assert!(!is_blocked_modal_hit_for(HTCLIENT, false));
        // Alt+F4 / system-menu Close is routed to the app's close handler, nothing else is.
        assert!(is_close_syscommand(0xF060));
        for cmd in [0xF000, 0xF010, 0xF020, 0xF030, 0xF100, 0xF120] {
            assert!(!is_close_syscommand(cmd));
        }
    }

    #[test]
    fn w17_win32_modal_borders_syscommands_aero_snap_and_vi_title_match() {
        assert!((CAPTION_HEIGHT_LOGICAL - 31.5 * 1.03).abs() < 1e-4);

        // H05-06: resize borders & Alt+Space / SC_MOVE / SC_SIZE are all blocked while modal open.
        for hit in [
            HTLEFT,
            HTRIGHT,
            HTTOP,
            HTTOPLEFT,
            HTTOPRIGHT,
            HTBOTTOM,
            HTBOTTOMLEFT,
            HTBOTTOMRIGHT,
            HTCAPTION,
            HTMINBUTTON,
            HTMAXBUTTON,
            HTCLOSE,
            HTSYSMENU,
        ] {
            assert!(is_blocked_modal_hit(hit), "hit {hit} must be blocked");
        }
        assert!(!is_blocked_modal_hit(HTCLIENT));
        assert!(is_blocked_modal_syscommand(0xF100)); // SC_KEYMENU (Alt+Space)
        assert!(is_blocked_modal_syscommand(0xF010)); // SC_MOVE
        assert!(is_blocked_modal_syscommand(0xF000)); // SC_SIZE
        assert!(is_blocked_modal_syscommand(0xF060)); // SC_CLOSE
        // W22 (owner): minimize / maximize / restore stay live while a modal is open.
        assert!(!is_blocked_modal_syscommand(0xF020)); // SC_MINIMIZE
        assert!(!is_blocked_modal_syscommand(0xF030)); // SC_MAXIMIZE
        assert!(!is_blocked_modal_syscommand(0xF120)); // SC_RESTORE

        // H05-05: Aero Snap left half (960x1032 on 1920x1032) is preserved, whereas full bleed is polluted.
        assert!(!is_normal_placement_polluted(960, 1032, 1920, 1032));
        assert!(is_normal_placement_polluted(1920, 1032, 1920, 1032));
        assert!(is_normal_placement_polluted(0, 500, 1920, 1032));

        // H05-02: Unicode UTF-16 detached title encoding matches Vietnamese "Cửa sổ video".
        let (buf_vi, len_vi) = encode_title_utf16_stack("Cửa sổ video");
        let expected_vi: Vec<u16> = "Cửa sổ video".encode_utf16().collect();
        assert_eq!(&buf_vi[..len_vi], expected_vi.as_slice());

        // H14-08: stub/initial take_display_changed resets cleanly.
        assert!(!take_display_changed());

        // H05-09: global hotkey ID classification & stub sync/drain safety.
        assert_eq!(
            classify_win32_global_hotkey_id(100),
            Some("audio/play/toggle")
        );
        assert_eq!(classify_win32_global_hotkey_id(101), Some("audio/stop"));
        assert_eq!(classify_win32_global_hotkey_id(102), Some("grid/line/prev"));
        assert_eq!(classify_win32_global_hotkey_id(103), Some("grid/line/next"));
        assert_eq!(
            classify_win32_global_hotkey_id(104),
            Some("audio/play/toggle")
        );
        assert_eq!(classify_win32_global_hotkey_id(999), None);
        assert!(sync_global_hotkeys(0, true).is_ok());
        assert!(sync_global_hotkeys(0, false).is_ok());
        let _ = drain_win32_global_hotkey_commands();
    }

    #[test]
    fn opus19_is_polluted_geometry_preserves_aero_snapped_window_when_maximized() {
        let work = WorkArea {
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1032.0,
            scale: 1.0,
        };
        // Win+Left Aero Snap half-screen + invisible DWM ~7px resize borders -> maximized later.
        let prefs = UiStatePrefs {
            window_x: Some(-7.0),
            window_y: Some(0.0),
            window_width: Some(work.width * 0.5 + 14.0),
            window_height: Some(work.height + 7.0),
            window_maximized: true,
            ..Default::default()
        };
        assert!(
            !is_polluted_geometry_on_monitors(&prefs, &[work], work),
            "Aero-snapped normal rect must survive startup sanitization when closed maximized"
        );
    }
}
