//! D3D11VA setup helpers and display memory budget tracking in Rust.
//!
//! Pure calculations (`sws_colorspace`, `validate_d3d11_frame`, `compute_headroom`,
//! `compute_display_budget`) compile and are tested on all platforms; Win32 named-mutex
//! peer slot management compiles on Windows.

#![allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]

use std::os::raw::c_int;

// FFmpeg `AVColorSpace` enum values (`libavutil/pixfmt.h`, stable ABI).
const AVCOL_SPC_BT709: c_int = 1;
const AVCOL_SPC_FCC: c_int = 4;
const AVCOL_SPC_BT470BG: c_int = 5;
const AVCOL_SPC_SMPTE170M: c_int = 6;
const AVCOL_SPC_SMPTE240M: c_int = 7;
const AVCOL_SPC_BT2020_NCL: c_int = 9;
const AVCOL_SPC_BT2020_CL: c_int = 10;

// FFmpeg `SWS_CS_*` constants (`libswscale/swscale.h`, stable ABI).
const SWS_CS_ITU709: c_int = 1;
const SWS_CS_FCC: c_int = 4;
const SWS_CS_ITU601: c_int = 5;
const SWS_CS_SMPTE240M: c_int = 7;
const SWS_CS_BT2020: c_int = 9;

// FFmpeg `AVPixelFormat` values used for D3D11VA validation (`libavutil/pixfmt.h`).
const AV_PIX_FMT_YUV420P: c_int = 0;
const AV_PIX_FMT_YUVJ420P: c_int = 12;
const AV_PIX_FMT_NV12: c_int = 23;
const AV_PIX_FMT_YUV420P10LE: c_int = 62;
const AV_PIX_FMT_P010LE: c_int = 158;

// `D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION` from `<d3d11.h>`.
const D3D11_MAX_TEXTURE_DIM: c_int = 16384;

/// Maps an `FFmpeg` `AVColorSpace` + frame height to the corresponding `SWS_CS_*` matrix.
#[unsafe(no_mangle)]
pub extern "C" fn bs_rust_sws_colorspace(colorspace: c_int, height: c_int) -> c_int {
    match colorspace {
        AVCOL_SPC_BT709 => SWS_CS_ITU709,
        AVCOL_SPC_FCC => SWS_CS_FCC,
        AVCOL_SPC_BT470BG | AVCOL_SPC_SMPTE170M => SWS_CS_ITU601,
        AVCOL_SPC_SMPTE240M => SWS_CS_SMPTE240M,
        AVCOL_SPC_BT2020_NCL | AVCOL_SPC_BT2020_CL => SWS_CS_BT2020,
        _ => {
            if height > 576 {
                SWS_CS_ITU709
            } else {
                SWS_CS_ITU601
            }
        }
    }
}

/// Returns `1` when `n` immediately follows `prev_frame` during sequential playback.
#[unsafe(no_mangle)]
pub extern "C" fn bs_rust_is_sequential_display_frame(prev_frame: i64, n: i64) -> c_int {
    c_int::from(prev_frame >= 0 && n.checked_sub(1) == Some(prev_frame))
}

/// Validates that a D3D11VA readback frame matches the software index entry in PTS, size,
/// and semiplanar/planar pixel format correspondence. Returns `1` if valid, `0` otherwise.
#[unsafe(no_mangle)]
pub extern "C" fn bs_rust_validate_d3d11_frame(
    frame_pts: i64,
    indexed_pts: i64,
    frame_width: c_int,
    frame_height: c_int,
    indexed_width: c_int,
    indexed_height: c_int,
    frame_format: c_int,
    indexed_format: c_int,
) -> c_int {
    if frame_pts != indexed_pts
        || frame_width <= 0
        || frame_height <= 0
        || frame_width != indexed_width
        || frame_height != indexed_height
    {
        return 0;
    }
    let valid_format = matches!(
        (frame_format, indexed_format),
        (AV_PIX_FMT_NV12, AV_PIX_FMT_YUV420P | AV_PIX_FMT_YUVJ420P)
            | (AV_PIX_FMT_P010LE, AV_PIX_FMT_YUV420P10LE)
    );
    c_int::from(valid_format)
}

/// Computes local VRAM headroom as `(budget - current_usage) / 8`, saturated at 0.
#[must_use]
pub(crate) const fn compute_headroom(budget: u64, current_usage: u64) -> u64 {
    budget.saturating_sub(current_usage) / 8
}

/// Computes the per-decoder lookahead memory budget in bytes for a display frame.
#[must_use]
pub(crate) fn compute_display_budget(
    width: c_int,
    height: c_int,
    is_p010: bool,
    headroom: u64,
    peers: u32,
) -> u64 {
    if width <= 0 || height <= 0 || width > D3D11_MAX_TEXTURE_DIM || height > D3D11_MAX_TEXTURE_DIM
    {
        return 0;
    }
    let peers = peers.max(1);
    if peers == 1 {
        return headroom;
    }
    let w = width as u64;
    let h = height as u64;
    let sample_bytes = if is_p010 { 2u64 } else { 1u64 };
    let frame_bytes = (w * h + w.div_ceil(2) * 2 * h.div_ceil(2)) * sample_bytes;
    let peer_count = u64::from(peers);
    let frame_budget = frame_bytes.saturating_mul(4) / peer_count;
    (headroom / peer_count).min(frame_budget)
}

const SLOT_COUNT: u32 = 8;
const PEER_HINT_INDEX: u32 = SLOT_COUNT;
const POLL_INTERVAL_MS: u64 = 500;

/// Stateful D3D11 display memory budget tracker with Win32 named-mutex peer accounting.
pub struct DisplayBudget {
    luid_high: i32,
    luid_low: u32,
    has_adapter_id: bool,
    #[cfg(windows)]
    slot: *mut std::os::raw::c_void,
    #[cfg(windows)]
    peer_hint: *mut std::os::raw::c_void,
    slot_index: u32,
    next_poll: u64,
    headroom: u64,
    peers: u32,
}

#[cfg(windows)]
mod win32 {
    use std::os::raw::c_void;

    pub const ERROR_FILE_NOT_FOUND: u32 = 2;
    pub const ERROR_ALREADY_EXISTS: u32 = 183;
    pub const SYNCHRONIZE: u32 = 0x0010_0000;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn CreateMutexW(
            lp_mutex_attributes: *const c_void,
            b_initial_owner: i32,
            lp_name: *const u16,
        ) -> *mut c_void;
        pub fn OpenMutexW(
            dw_desired_access: u32,
            b_inherit_handle: i32,
            lp_name: *const u16,
        ) -> *mut c_void;
        pub fn CloseHandle(h_object: *mut c_void) -> i32;
        pub fn GetLastError() -> u32;
        pub fn GetTickCount64() -> u64;
    }
}

impl DisplayBudget {
    fn new() -> Self {
        Self {
            luid_high: 0,
            luid_low: 0,
            has_adapter_id: false,
            #[cfg(windows)]
            slot: std::ptr::null_mut(),
            #[cfg(windows)]
            peer_hint: std::ptr::null_mut(),
            slot_index: 0,
            next_poll: 0,
            headroom: 0,
            peers: 1,
        }
    }

    fn reset(&mut self) {
        #[cfg(windows)]
        {
            if !self.slot.is_null() {
                // SAFETY: `self.slot` is a live mutex handle owned by this struct.
                unsafe { win32::CloseHandle(self.slot) };
                self.slot = std::ptr::null_mut();
            }
            if !self.peer_hint.is_null() {
                // SAFETY: `self.peer_hint` is a live mutex handle owned by this struct.
                unsafe { win32::CloseHandle(self.peer_hint) };
                self.peer_hint = std::ptr::null_mut();
            }
        }
        self.luid_high = 0;
        self.luid_low = 0;
        self.has_adapter_id = false;
        self.slot_index = 0;
        self.next_poll = 0;
        self.headroom = 0;
        self.peers = 1;
    }

    #[cfg(windows)]
    fn slot_name(&self, index: u32) -> Vec<u16> {
        let high = self.luid_high as u32;
        format!(
            "Local\\hlouis-d3d11-{high:08x}-{:08x}-{index}",
            self.luid_low
        )
        .encode_utf16()
        .chain([0])
        .collect()
    }

    #[cfg(windows)]
    fn has_slot(&self, index: u32) -> bool {
        let name = self.slot_name(index);
        // SAFETY: `name` is NUL-terminated UTF-16; no ownership is acquired.
        let other = unsafe { win32::OpenMutexW(win32::SYNCHRONIZE, 0, name.as_ptr()) };
        if !other.is_null() {
            // SAFETY: `other` is a valid handle returned by `OpenMutexW`.
            unsafe { win32::CloseHandle(other) };
            return true;
        }
        // SAFETY: Reads thread-local Win32 error set by `OpenMutexW`.
        unsafe { win32::GetLastError() != win32::ERROR_FILE_NOT_FOUND }
    }

    #[cfg(windows)]
    fn promote_if_alone(&mut self) {
        if self.slot.is_null() || self.slot_index == 0 || self.has_slot(0) {
            return;
        }
        let name = self.slot_name(0);
        // SAFETY: `name` is NUL-terminated UTF-16.
        let primary = unsafe { win32::CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if primary.is_null() {
            return;
        }
        // SAFETY: Reads thread-local Win32 error set by `CreateMutexW`.
        if unsafe { win32::GetLastError() } == win32::ERROR_ALREADY_EXISTS {
            // SAFETY: `primary` is a valid handle.
            unsafe { win32::CloseHandle(primary) };
        } else {
            // SAFETY: `self.slot` and optional `self.peer_hint` are owned handles.
            unsafe {
                win32::CloseHandle(self.slot);
                if !self.peer_hint.is_null() {
                    win32::CloseHandle(self.peer_hint);
                }
            }
            self.slot = primary;
            self.slot_index = 0;
            self.peer_hint = std::ptr::null_mut();
        }
    }

    #[cfg(windows)]
    fn register(&mut self) {
        for i in 0..SLOT_COUNT {
            let name = self.slot_name(i);
            // SAFETY: `name` is NUL-terminated UTF-16.
            let candidate = unsafe { win32::CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
            if candidate.is_null() {
                continue;
            }
            // SAFETY: Reads thread-local Win32 error set by `CreateMutexW`.
            if unsafe { win32::GetLastError() } != win32::ERROR_ALREADY_EXISTS {
                self.slot = candidate;
                self.slot_index = i;
                break;
            }
            // SAFETY: `candidate` is a valid handle.
            unsafe { win32::CloseHandle(candidate) };
        }
        if (self.slot.is_null() || self.slot_index != 0) && self.peer_hint.is_null() {
            let name = self.slot_name(PEER_HINT_INDEX);
            // SAFETY: `name` is NUL-terminated UTF-16.
            self.peer_hint = unsafe { win32::CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        } else if !self.slot.is_null() && self.slot_index == 0 && !self.peer_hint.is_null() {
            // SAFETY: `self.peer_hint` is an owned handle.
            unsafe { win32::CloseHandle(self.peer_hint) };
            self.peer_hint = std::ptr::null_mut();
        }
    }

    fn set_adapter_luid(&mut self, high: i32, low: u32) {
        self.reset();
        self.luid_high = high;
        self.luid_low = low;
        self.has_adapter_id = true;
        #[cfg(windows)]
        self.register();
    }

    fn should_poll(&mut self) -> bool {
        #[cfg(windows)]
        let now = {
            // SAFETY: `GetTickCount64` has no preconditions.
            unsafe { win32::GetTickCount64() }
        };
        #[cfg(not(windows))]
        let now = self.next_poll;

        if now >= self.next_poll {
            self.next_poll = now.saturating_add(POLL_INTERVAL_MS);
            true
        } else {
            false
        }
    }

    fn record_poll(&mut self, has_vram_info: bool, vram_budget: u64, vram_usage: u64) {
        if has_vram_info {
            self.headroom = compute_headroom(vram_budget, vram_usage);
        }
        #[cfg(windows)]
        if self.has_adapter_id {
            if self.slot.is_null() {
                self.register();
            }
            self.promote_if_alone();
            self.peers = if self.slot.is_null() { SLOT_COUNT } else { 1 };
            if !self.slot.is_null() && (self.slot_index != 0 || self.has_slot(PEER_HINT_INDEX)) {
                for i in 0..SLOT_COUNT {
                    if i != self.slot_index && self.has_slot(i) {
                        self.peers += 1;
                    }
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (SLOT_COUNT, PEER_HINT_INDEX);
        }
    }

    fn query(&self, width: c_int, height: c_int, is_p010: bool) -> u64 {
        compute_display_budget(width, height, is_p010, self.headroom, self.peers)
    }
}

impl Drop for DisplayBudget {
    fn drop(&mut self) {
        self.reset();
    }
}

/// Allocates a new Rust-managed [`DisplayBudget`] instance.
#[unsafe(no_mangle)]
pub extern "C" fn bs_rust_display_budget_new() -> *mut DisplayBudget {
    Box::into_raw(Box::new(DisplayBudget::new()))
}

/// Frees a [`DisplayBudget`] allocated by [`bs_rust_display_budget_new`].
///
/// # Safety
/// `budget` must be null or a pointer previously returned by [`bs_rust_display_budget_new`]
/// that has not yet been freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bs_rust_display_budget_free(budget: *mut DisplayBudget) {
    if !budget.is_null() {
        // SAFETY: `budget` was created via `Box::into_raw` and is uniquely owned here.
        unsafe { drop(Box::from_raw(budget)) };
    }
}

/// Resets adapter state and releases any held named-mutex slots.
///
/// # Safety
/// `budget` must be null or a live [`DisplayBudget`] pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bs_rust_display_budget_reset(budget: *mut DisplayBudget) {
    if let Some(b) = unsafe { budget.as_mut() } {
        b.reset();
    }
}

/// Registers the DXGI adapter LUID and claims a peer slot.
///
/// # Safety
/// `budget` must be null or a live [`DisplayBudget`] pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bs_rust_display_budget_set_luid(
    budget: *mut DisplayBudget,
    luid_high: i32,
    luid_low: u32,
) {
    if let Some(b) = unsafe { budget.as_mut() } {
        b.set_adapter_luid(luid_high, luid_low);
    }
}

/// Returns `1` when the 500 ms poll interval has elapsed and C++ should query DXGI VRAM info.
///
/// # Safety
/// `budget` must be null or a live [`DisplayBudget`] pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bs_rust_display_budget_should_poll(budget: *mut DisplayBudget) -> c_int {
    let Some(b) = (unsafe { budget.as_mut() }) else {
        return 0;
    };
    c_int::from(b.should_poll())
}

/// Records freshly polled DXGI VRAM usage and updates Win32 peer slot count.
///
/// # Safety
/// `budget` must be null or a live [`DisplayBudget`] pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bs_rust_display_budget_record_poll(
    budget: *mut DisplayBudget,
    has_vram_info: c_int,
    vram_budget: u64,
    vram_usage: u64,
) {
    if let Some(b) = unsafe { budget.as_mut() } {
        b.record_poll(has_vram_info != 0, vram_budget, vram_usage);
    }
}

/// Computes the current lookahead memory budget for a display frame.
///
/// # Safety
/// `budget` must be null or a live [`DisplayBudget`] pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bs_rust_display_budget_query(
    budget: *const DisplayBudget,
    width: c_int,
    height: c_int,
    is_p010: c_int,
) -> u64 {
    let Some(b) = (unsafe { budget.as_ref() }) else {
        return 0;
    };
    b.query(width, height, is_p010 != 0)
}
