//! The only `unsafe` in this crate:
//! - Process / thread CPU accounting for latency & CPU reports.
//! - Querying the default WASAPI render endpoint's `WAVEFORMATEXTENSIBLE::dwChannelMask`.
//! - Windows Spatial Audio (`ISpatialAudioClient`) rendering for surround sources (Windows Sonic /
//!   Dolby Atmos) with graceful fallback to standard WASAPI.

use crate::engine::{Engine, Shared};
use crate::layout::{
    ChannelLayout, MAX_MIX_CHANNELS, SPATIAL_BED_5POINT1_BACK, SPATIAL_BED_5POINT1_SIDE,
    SPATIAL_OBJ_FRONT_LEFT, SPATIAL_OBJ_FRONT_RIGHT, spatial_bed_candidates, spatial_object_mask,
};
use crate::source::PcmSource;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle, E_NOINTERFACE, FILETIME, HANDLE, S_OK, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Media::Audio::{
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows_sys::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetCurrentThread, GetProcessTimes, SetEvent,
    SetThreadPriority, THREAD_PRIORITY_NORMAL, THREAD_PRIORITY_TIME_CRITICAL,
    WaitForMultipleObjects,
};
use windows_sys::Win32::System::WindowsProgramming::{QueryProcessCycleTime, QueryThreadCycleTime};
use windows_sys::core::{GUID, HRESULT};

const fn filetime_100ns(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64
}

/// Total user + kernel CPU time consumed by this process so far (scheduler-tick accounting,
/// ~15.6 ms granularity; prefer [`process_cpu_cycles`] for short or bursty measurements).
#[must_use]
pub fn process_cpu_time() -> Option<Duration> {
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut creation, mut exit, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: `GetCurrentProcess` returns a pseudo-handle that is always valid for the current
    // process and needs no closing; the four out-pointers reference live, writable FILETIME
    // locals for the duration of the call.
    let ok = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &raw mut creation,
            &raw mut exit,
            &raw mut kernel,
            &raw mut user,
        )
    };
    if ok == 0 {
        return None;
    }
    let total_100ns = filetime_100ns(kernel).saturating_add(filetime_100ns(user));
    Some(Duration::from_nanos(total_100ns.saturating_mul(100)))
}

/// CPU cycles consumed by all threads of this process so far (precise, not tick-sampled).
#[must_use]
pub fn process_cpu_cycles() -> Option<u64> {
    let mut cycles = 0u64;
    // SAFETY: pseudo-handle for the current process (always valid, never closed); `cycles` is a
    // live, writable local.
    let ok = unsafe { QueryProcessCycleTime(GetCurrentProcess(), &raw mut cycles) };
    (ok != 0).then_some(cycles)
}

fn thread_cpu_cycles() -> Option<u64> {
    let mut cycles = 0u64;
    // SAFETY: pseudo-handle for the current thread (always valid, never closed); `cycles` is a
    // live, writable local.
    let ok = unsafe { QueryThreadCycleTime(GetCurrentThread(), &raw mut cycles) };
    (ok != 0).then_some(cycles)
}

/// Estimates the cycle-counter rate used by [`process_cpu_cycles`] by spinning the calling
/// thread for `spin` (cycles counted while running / wall time). Used to turn cycles into
/// "% of one core".
#[must_use]
pub fn cycles_per_second(spin: Duration) -> Option<f64> {
    let c0 = thread_cpu_cycles()?;
    let t0 = Instant::now();
    while t0.elapsed() < spin {
        std::hint::spin_loop();
    }
    let c1 = thread_cpu_cycles()?;
    let secs = t0.elapsed().as_secs_f64();
    (secs > 0.0).then(|| c1.saturating_sub(c0) as f64 / secs)
}

// ---------------------------------------------------------------------------
// Minimal COM vtable bindings for WASAPI channel-mask query & Spatial Audio
// ---------------------------------------------------------------------------

const E_RENDER: i32 = 0;
const E_CONSOLE: i32 = 0;
const AUDIO_CATEGORY_MOVIE: i32 = 10;
const AUDIO_CATEGORY_MEDIA: i32 = 11;
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;
const VT_BLOB: u16 = 65;
const AUDCLNT_BUFFERFLAGS_SILENT: u32 = 0x2;
const RPC_E_CHANGED_MODE: HRESULT = 0x8001_0106_u32.cast_signed();

pub(crate) fn signal_event_handle(raw: usize) {
    if raw != 0 {
        // SAFETY: callers clear the stored handle before closing it under the same mutex.
        unsafe { SetEvent(raw as HANDLE) };
    }
}

static KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID = GUID {
    data1: 0x0000_0003,
    data2: 0x0000,
    data3: 0x0010,
    data4: [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
};

const fn guid_eq(a: GUID, b: GUID) -> bool {
    a.data1 == b.data1
        && a.data2 == b.data2
        && a.data3 == b.data3
        && a.data4[0] == b.data4[0]
        && a.data4[1] == b.data4[1]
        && a.data4[2] == b.data4[2]
        && a.data4[3] == b.data4[3]
        && a.data4[4] == b.data4[4]
        && a.data4[5] == b.data4[5]
        && a.data4[6] == b.data4[6]
        && a.data4[7] == b.data4[7]
}

static CLSID_MM_DEVICE_ENUMERATOR: GUID = GUID {
    data1: 0xBCDE_0395,
    data2: 0xE52F,
    data3: 0x467C,
    data4: [0x8E, 0x3D, 0xC4, 0x57, 0x92, 0x91, 0x69, 0x2E],
};
static IID_IMM_DEVICE_ENUMERATOR: GUID = GUID {
    data1: 0xA956_64D2,
    data2: 0x9614,
    data3: 0x4F35,
    data4: [0xA7, 0x46, 0xDE, 0x8D, 0xB6, 0x36, 0x17, 0xE6],
};
static IID_IAUDIO_CLIENT: GUID = GUID {
    data1: 0x1CB9_AD4C,
    data2: 0xDBFA,
    data3: 0x4C32,
    data4: [0xB1, 0x78, 0xC2, 0xF5, 0x68, 0xA7, 0x03, 0xB2],
};
static IID_IAUDIO_CLIENT3: GUID = GUID {
    data1: 0x7ED4_EE07,
    data2: 0x8E67,
    data3: 0x4CD4,
    data4: [0x8C, 0x1A, 0x2B, 0x7A, 0x59, 0x87, 0xAD, 0x42],
};
static IID_IAUDIO_RENDER_CLIENT: GUID = GUID {
    data1: 0xF294_ACFC,
    data2: 0x3146,
    data3: 0x4483,
    data4: [0xA7, 0xBF, 0xAD, 0xDC, 0xA7, 0xC2, 0x60, 0xE2],
};
static IID_ISPATIAL_AUDIO_CLIENT: GUID = GUID {
    data1: 0xBBF8_E066,
    data2: 0xAAAA,
    data3: 0x49BE,
    data4: [0x9A, 0x4D, 0xFD, 0x2A, 0x85, 0x8E, 0xA2, 0x7F],
};
static IID_ISPATIAL_AUDIO_OBJECT_RENDER_STREAM: GUID = GUID {
    data1: 0xBAB5_F473,
    data2: 0xB423,
    data3: 0x477B,
    data4: [0x85, 0xF5, 0xB5, 0xA3, 0x32, 0xA0, 0x41, 0x53],
};
static IID_IUNKNOWN: GUID = GUID {
    data1: 0x0000_0000,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};
static IID_IMM_NOTIFICATION_CLIENT: GUID = GUID {
    data1: 0x7991_EEC9,
    data2: 0x7E89,
    data3: 0x4D85,
    data4: [0x83, 0x90, 0x6C, 0x70, 0x3C, 0xEC, 0x60, 0xC0],
};

#[repr(C)]
#[derive(Clone, Copy)]
struct PropertyKey {
    fmtid: GUID,
    pid: u32,
}

#[repr(C)]
struct IUnknownVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

#[repr(C)]
struct IMMNotificationClientVtbl {
    base: IUnknownVtbl,
    on_device_state_changed:
        unsafe extern "system" fn(*mut IMMNotificationClient, *const u16, u32) -> HRESULT,
    on_device_added: unsafe extern "system" fn(*mut IMMNotificationClient, *const u16) -> HRESULT,
    on_device_removed: unsafe extern "system" fn(*mut IMMNotificationClient, *const u16) -> HRESULT,
    on_default_device_changed:
        unsafe extern "system" fn(*mut IMMNotificationClient, i32, i32, *const u16) -> HRESULT,
    on_property_value_changed:
        unsafe extern "system" fn(*mut IMMNotificationClient, *const u16, PropertyKey) -> HRESULT,
}

#[repr(C)]
struct IMMNotificationClient {
    lp_vtbl: *const IMMNotificationClientVtbl,
    ref_count: AtomicU32,
    spatial_reprobe: Arc<AtomicBool>,
    default_changed: Arc<AtomicBool>,
    render_id: AtomicU64,
    probe: Option<std::thread::Thread>,
}

impl IMMNotificationClient {
    fn request_probe(&self) {
        self.spatial_reprobe.store(true, Ordering::Release);
        if let Some(worker) = &self.probe {
            worker.unpark();
        }
    }
}

#[repr(C)]
struct IMMDeviceEnumeratorVtbl {
    base: IUnknownVtbl,
    enum_audio_endpoints: *const c_void,
    get_default_audio_endpoint: unsafe extern "system" fn(
        *mut IMMDeviceEnumerator,
        i32,
        i32,
        *mut *mut IMMDevice,
    ) -> HRESULT,
    get_device: *const c_void,
    register_endpoint_notification_callback:
        unsafe extern "system" fn(*mut IMMDeviceEnumerator, *mut IMMNotificationClient) -> HRESULT,
    unregister_endpoint_notification_callback:
        unsafe extern "system" fn(*mut IMMDeviceEnumerator, *mut IMMNotificationClient) -> HRESULT,
}

#[repr(C)]
struct IMMDeviceEnumerator {
    lp_vtbl: *const IMMDeviceEnumeratorVtbl,
}

#[repr(C)]
struct IMMDeviceVtbl {
    base: IUnknownVtbl,
    activate: unsafe extern "system" fn(
        *mut IMMDevice,
        *const GUID,
        u32,
        *mut c_void,
        *mut *mut c_void,
    ) -> HRESULT,
    open_property_store: *const c_void,
    get_id: unsafe extern "system" fn(*mut IMMDevice, *mut *mut u16) -> HRESULT,
}

#[repr(C)]
struct IMMDevice {
    lp_vtbl: *const IMMDeviceVtbl,
}

#[repr(C)]
struct IAudioClientVtbl {
    base: IUnknownVtbl,
    initialize: *const c_void,
    get_buffer_size: *const c_void,
    get_stream_latency: *const c_void,
    get_current_padding: *const c_void,
    is_format_supported: *const c_void,
    get_mix_format: unsafe extern "system" fn(*mut IAudioClient, *mut *mut WAVEFORMATEX) -> HRESULT,
}

#[repr(C)]
struct IAudioClient {
    lp_vtbl: *const IAudioClientVtbl,
}

#[repr(C)]
struct IAudioClient3Vtbl {
    base: IUnknownVtbl,
    initialize: *const c_void,
    get_buffer_size: unsafe extern "system" fn(*mut IAudioClient3, *mut u32) -> HRESULT,
    get_stream_latency: *const c_void,
    get_current_padding: unsafe extern "system" fn(*mut IAudioClient3, *mut u32) -> HRESULT,
    is_format_supported: *const c_void,
    get_mix_format:
        unsafe extern "system" fn(*mut IAudioClient3, *mut *mut WAVEFORMATEX) -> HRESULT,
    get_device_period: *const c_void,
    start: unsafe extern "system" fn(*mut IAudioClient3) -> HRESULT,
    stop: unsafe extern "system" fn(*mut IAudioClient3) -> HRESULT,
    reset: unsafe extern "system" fn(*mut IAudioClient3) -> HRESULT,
    set_event_handle: unsafe extern "system" fn(*mut IAudioClient3, HANDLE) -> HRESULT,
    get_service:
        unsafe extern "system" fn(*mut IAudioClient3, *const GUID, *mut *mut c_void) -> HRESULT,
    is_offload_capable: *const c_void,
    set_client_properties: *const c_void,
    get_buffer_size_limits: *const c_void,
    get_shared_mode_engine_period: unsafe extern "system" fn(
        *mut IAudioClient3,
        *const WAVEFORMATEX,
        *mut u32,
        *mut u32,
        *mut u32,
        *mut u32,
    ) -> HRESULT,
    get_current_shared_mode_engine_period: *const c_void,
    initialize_shared_audio_stream: unsafe extern "system" fn(
        *mut IAudioClient3,
        u32,
        u32,
        *const WAVEFORMATEX,
        *const GUID,
    ) -> HRESULT,
}

#[repr(C)]
struct IAudioClient3 {
    lp_vtbl: *const IAudioClient3Vtbl,
}

#[repr(C)]
struct IAudioRenderClientVtbl {
    base: IUnknownVtbl,
    get_buffer: unsafe extern "system" fn(*mut IAudioRenderClient, u32, *mut *mut u8) -> HRESULT,
    release_buffer: unsafe extern "system" fn(*mut IAudioRenderClient, u32, u32) -> HRESULT,
}

#[repr(C)]
struct IAudioRenderClient {
    lp_vtbl: *const IAudioRenderClientVtbl,
}

#[repr(C)]
struct IAudioFormatEnumeratorVtbl {
    base: IUnknownVtbl,
    get_count: unsafe extern "system" fn(*mut IAudioFormatEnumerator, *mut u32) -> HRESULT,
    get_format: unsafe extern "system" fn(
        *mut IAudioFormatEnumerator,
        u32,
        *mut *mut WAVEFORMATEX,
    ) -> HRESULT,
}

#[repr(C)]
struct IAudioFormatEnumerator {
    lp_vtbl: *const IAudioFormatEnumeratorVtbl,
}

#[repr(C)]
struct ISpatialAudioClientVtbl {
    base: IUnknownVtbl,
    get_static_object_position: *const c_void,
    get_native_static_object_type_mask:
        unsafe extern "system" fn(*mut ISpatialAudioClient, *mut u32) -> HRESULT,
    get_max_dynamic_object_count:
        unsafe extern "system" fn(*mut ISpatialAudioClient, *mut u32) -> HRESULT,
    get_supported_audio_object_format_enumerator: unsafe extern "system" fn(
        *mut ISpatialAudioClient,
        *mut *mut IAudioFormatEnumerator,
    ) -> HRESULT,
    get_max_frame_count: unsafe extern "system" fn(
        *mut ISpatialAudioClient,
        *const WAVEFORMATEX,
        *mut u32,
    ) -> HRESULT,
    is_audio_object_format_supported:
        unsafe extern "system" fn(*mut ISpatialAudioClient, *const WAVEFORMATEX) -> HRESULT,
    is_spatial_audio_stream_available:
        unsafe extern "system" fn(*mut ISpatialAudioClient, *const GUID, *const c_void) -> HRESULT,
    activate_spatial_audio_stream: unsafe extern "system" fn(
        *mut ISpatialAudioClient,
        *const PropVariantBlob,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT,
}

#[repr(C)]
struct ISpatialAudioClient {
    lp_vtbl: *const ISpatialAudioClientVtbl,
}

#[repr(C)]
struct ISpatialAudioObjectRenderStreamVtbl {
    base: IUnknownVtbl,
    get_available_dynamic_object_count: *const c_void,
    get_service: *const c_void,
    start: unsafe extern "system" fn(*mut ISpatialAudioObjectRenderStream) -> HRESULT,
    stop: unsafe extern "system" fn(*mut ISpatialAudioObjectRenderStream) -> HRESULT,
    reset: unsafe extern "system" fn(*mut ISpatialAudioObjectRenderStream) -> HRESULT,
    begin_updating_audio_objects: unsafe extern "system" fn(
        *mut ISpatialAudioObjectRenderStream,
        *mut u32,
        *mut u32,
    ) -> HRESULT,
    end_updating_audio_objects:
        unsafe extern "system" fn(*mut ISpatialAudioObjectRenderStream) -> HRESULT,
    activate_spatial_audio_object: unsafe extern "system" fn(
        *mut ISpatialAudioObjectRenderStream,
        u32,
        *mut *mut ISpatialAudioObject,
    ) -> HRESULT,
}

#[repr(C)]
struct ISpatialAudioObjectRenderStream {
    lp_vtbl: *const ISpatialAudioObjectRenderStreamVtbl,
}

#[repr(C)]
struct ISpatialAudioObjectVtbl {
    base: IUnknownVtbl,
    get_buffer:
        unsafe extern "system" fn(*mut ISpatialAudioObject, *mut *mut u8, *mut u32) -> HRESULT,
    set_end_of_stream: *const c_void,
    is_active: *const c_void,
    get_audio_object_type: *const c_void,
    set_position: *const c_void,
    set_volume: *const c_void,
}

#[repr(C)]
struct ISpatialAudioObject {
    lp_vtbl: *const ISpatialAudioObjectVtbl,
}

#[repr(C)]
struct SpatialAudioObjectRenderStreamActivationParams {
    object_format: *const WAVEFORMATEX,
    static_object_type_mask: u32,
    min_dynamic_object_count: u32,
    max_dynamic_object_count: u32,
    category: i32,
    event_handle: HANDLE,
    notify_object: *mut c_void,
}

/// 64-bit Windows `PROPVARIANT` with `vt = VT_BLOB`.
#[repr(C)]
struct PropVariantBlob {
    vt: u16,
    reserved1: u16,
    reserved2: u16,
    reserved3: u16,
    cb_size: u32,
    _pad: u32,
    p_blob_data: *mut u8,
}

pub(crate) struct ComGuard {
    should_uninit: bool,
}

pub(crate) fn init_mta_guard() -> Option<ComGuard> {
    ComGuard::init_mta().ok()
}

struct StaGuardForTest {
    should_uninit: bool,
}

impl Drop for StaGuardForTest {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: balanced with `CoInitializeEx(..., COINIT_APARTMENTTHREADED)` on the same thread.
            unsafe { CoUninitialize() };
        }
    }
}

#[doc(hidden)]
#[must_use]
pub fn enter_sta_apartment_for_test() -> Option<impl Drop> {
    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    // SAFETY: initializes COM STA on caller thread for unit testing; balanced in `Drop`.
    let hr = unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED) };
    if hr >= 0 {
        Some(StaGuardForTest {
            should_uninit: true,
        })
    } else if hr == RPC_E_CHANGED_MODE {
        Some(StaGuardForTest {
            should_uninit: false,
        })
    } else {
        None
    }
}

#[doc(hidden)]
#[must_use]
pub fn assert_current_thread_accepts_mta_for_test() -> bool {
    // SAFETY: probes whether caller thread can enter COM-MTA without `RPC_E_CHANGED_MODE`.
    let hr = unsafe { CoInitializeEx(null(), COINIT_MULTITHREADED.cast_unsigned()) };
    if hr >= 0 {
        // SAFETY: balanced with probing `CoInitializeEx` on the same thread.
        unsafe { CoUninitialize() };
        true
    } else {
        false
    }
}

unsafe extern "system" fn notif_query_interface(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_NOINTERFACE;
    }
    // SAFETY: `ppv` is non-null writable COM out-pointer.
    unsafe { *ppv = null_mut() };
    if this.is_null() || riid.is_null() {
        return E_NOINTERFACE;
    }
    // SAFETY: `riid` points to a readable GUID passed by COM caller.
    let guid = unsafe { *riid };
    if guid_eq(guid, IID_IUNKNOWN) || guid_eq(guid, IID_IMM_NOTIFICATION_CLIENT) {
        // SAFETY: `this` is a live `IMMNotificationClient` created via `Box::into_raw`.
        unsafe {
            let obj = &*(this.cast::<IMMNotificationClient>());
            obj.ref_count.fetch_add(1, Ordering::Relaxed);
            *ppv = this;
        }
        S_OK
    } else {
        E_NOINTERFACE
    }
}

unsafe extern "system" fn notif_add_ref(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: `this` is a live `IMMNotificationClient` until final `Release`.
    let obj = unsafe { &*(this.cast::<IMMNotificationClient>()) };
    obj.ref_count
        .fetch_add(1, Ordering::Relaxed)
        .saturating_add(1)
}

unsafe extern "system" fn notif_release(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: `this` is a live `IMMNotificationClient`; when refcount drops to 0 we reclaim the Box.
    let prev = unsafe {
        let obj = &*(this.cast::<IMMNotificationClient>());
        obj.ref_count.fetch_sub(1, Ordering::Release)
    };
    if prev == 1 {
        std::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: final COM reference dropped; exclusive ownership passes back to `Box::from_raw`.
        drop(unsafe { Box::from_raw(this.cast::<IMMNotificationClient>()) });
        0
    } else {
        prev.saturating_sub(1)
    }
}

// Only an event filter, not an identity/security boundary: a collision causes one extra
// off-thread probe. Zero means unknown, so a failed GetId never suppresses a real change.
unsafe fn endpoint_key(mut id: *const u16) -> u64 {
    use std::hash::{DefaultHasher, Hasher};
    if id.is_null() {
        return 0;
    }
    let mut hash = DefaultHasher::new();
    loop {
        // SAFETY: the caller supplies a live, NUL-terminated Windows endpoint string.
        let unit = unsafe { *id };
        if unit == 0 {
            return hash.finish();
        }
        hash.write_u16(unit);
        // SAFETY: the terminator is still ahead.
        id = unsafe { id.add(1) };
    }
}

fn default_render_key() -> u64 {
    let Some(device) = default_render_device() else {
        return 0;
    };
    let mut id = null_mut();
    // SAFETY: GetId writes a task-allocated NUL-terminated wide string on success.
    // Hash it before freeing it and release our device reference on either return path.
    unsafe {
        let hr = ((*(*device).lp_vtbl).get_id)(device, &raw mut id);
        release_com(device);
        if hr < 0 || id.is_null() {
            return 0;
        }
        let key = endpoint_key(id);
        CoTaskMemFree(id.cast());
        key
    }
}

unsafe extern "system" fn notif_on_device_state_changed(
    this: *mut IMMNotificationClient,
    _device_id: *const u16,
    _new_state: u32,
) -> HRESULT {
    if !this.is_null() {
        // SAFETY: `this` is alive for the duration of the COM notification callback.
        let obj = unsafe { &*this };
        obj.request_probe();
    }
    S_OK
}

unsafe extern "system" fn notif_on_device_added(
    this: *mut IMMNotificationClient,
    _device_id: *const u16,
) -> HRESULT {
    if !this.is_null() {
        // SAFETY: `this` is alive for the duration of the COM notification callback.
        let obj = unsafe { &*this };
        obj.request_probe();
    }
    S_OK
}

unsafe extern "system" fn notif_on_device_removed(
    this: *mut IMMNotificationClient,
    _device_id: *const u16,
) -> HRESULT {
    if !this.is_null() {
        // SAFETY: `this` is alive for the duration of the COM notification callback.
        let obj = unsafe { &*this };
        obj.request_probe();
    }
    S_OK
}

unsafe extern "system" fn notif_on_default_device_changed(
    this: *mut IMMNotificationClient,
    flow: i32,
    role: i32,
    default_device_id: *const u16,
) -> HRESULT {
    if !this.is_null() && flow == E_RENDER && role == E_CONSOLE {
        // SAFETY: `this` is alive for the duration of the COM notification callback.
        let obj = unsafe { &*this };
        // SAFETY: the endpoint ID is NUL-terminated or null when no default exists.
        obj.render_id.store(
            unsafe { endpoint_key(default_device_id) },
            Ordering::Release,
        );
        obj.default_changed.store(true, Ordering::Release);
        // Standalone pumps act on default_changed directly; no probe is necessary.
        if obj.probe.is_none() {
            obj.request_probe();
        }
    }
    S_OK
}

unsafe extern "system" fn notif_on_property_value_changed(
    this: *mut IMMNotificationClient,
    device_id: *const u16,
    _key: PropertyKey,
) -> HRESULT {
    if !this.is_null() {
        // SAFETY: `this` is alive for the duration of the COM notification callback.
        let obj = unsafe { &*this };
        let current = obj.render_id.load(Ordering::Acquire);
        // SAFETY: the callback supplies a live NUL-terminated endpoint ID.
        if current == 0 || device_id.is_null() || unsafe { endpoint_key(device_id) } == current {
            obj.request_probe();
        }
    }
    S_OK
}

static IMM_NOTIFICATION_CLIENT_VTBL: IMMNotificationClientVtbl = IMMNotificationClientVtbl {
    base: IUnknownVtbl {
        query_interface: notif_query_interface,
        add_ref: notif_add_ref,
        release: notif_release,
    },
    on_device_state_changed: notif_on_device_state_changed,
    on_device_added: notif_on_device_added,
    on_device_removed: notif_on_device_removed,
    on_default_device_changed: notif_on_default_device_changed,
    on_property_value_changed: notif_on_property_value_changed,
};

struct EndpointNotifyGuard {
    enumerator: *mut IMMDeviceEnumerator,
    client: *mut IMMNotificationClient,
}

impl EndpointNotifyGuard {
    fn register(
        spatial_reprobe: Arc<AtomicBool>,
        default_changed: Arc<AtomicBool>,
        probe: Option<std::thread::Thread>,
    ) -> Option<Self> {
        let mut enumerator: *mut IMMDeviceEnumerator = null_mut();
        // SAFETY: creating `IMMDeviceEnumerator` on a COM-initialized thread.
        let hr = unsafe {
            CoCreateInstance(
                &raw const CLSID_MM_DEVICE_ENUMERATOR,
                null_mut(),
                CLSCTX_ALL,
                &raw const IID_IMM_DEVICE_ENUMERATOR,
                (&raw mut enumerator).cast::<*mut c_void>(),
            )
        };
        if hr < 0 || enumerator.is_null() {
            return None;
        }
        let client = Box::into_raw(Box::new(IMMNotificationClient {
            lp_vtbl: &raw const IMM_NOTIFICATION_CLIENT_VTBL,
            ref_count: AtomicU32::new(1),
            spatial_reprobe,
            default_changed,
            render_id: AtomicU64::new(default_render_key()),
            probe,
        }));
        // SAFETY: `enumerator` and `client` are valid COM pointers with matching lifetimes.
        let reg_hr = unsafe {
            ((*(*enumerator).lp_vtbl).register_endpoint_notification_callback)(enumerator, client)
        };
        if reg_hr < 0 {
            // SAFETY: balance creation refcount=1 and release `enumerator` cleanly on failure.
            unsafe {
                release_com(client);
                release_com(enumerator);
            }
            return None;
        }
        Some(Self { enumerator, client })
    }
}

impl Drop for EndpointNotifyGuard {
    fn drop(&mut self) {
        // SAFETY: unregister callback, then release both local references on same thread.
        unsafe {
            let _ = ((*(*self.enumerator).lp_vtbl).unregister_endpoint_notification_callback)(
                self.enumerator,
                self.client,
            );
            release_com(self.client);
            release_com(self.enumerator);
        }
    }
}

impl ComGuard {
    fn init_mta() -> Result<Self, HRESULT> {
        // SAFETY: `CoInitializeEx` initializes COM on the calling thread; `null()` is required
        // for the reserved parameter.
        let hr = unsafe { CoInitializeEx(null(), COINIT_MULTITHREADED.cast_unsigned()) };
        if hr >= 0 {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(hr)
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: balanced with a successful `CoInitializeEx` on the same thread.
            unsafe { CoUninitialize() };
        }
    }
}

unsafe fn release_com<T>(ptr: *mut T) {
    if !ptr.is_null() {
        // SAFETY: `ptr` is a valid non-null COM interface pointer whose first field is a vtable
        // starting with `IUnknownVtbl`.
        unsafe {
            let vtbl = *(ptr.cast::<*const IUnknownVtbl>());
            ((*vtbl).release)(ptr.cast::<c_void>());
        }
    }
}

fn default_render_device() -> Option<*mut IMMDevice> {
    let mut enumerator: *mut IMMDeviceEnumerator = null_mut();
    // SAFETY: `CoCreateInstance` writes a valid `IMMDeviceEnumerator*` on `S_OK`; GUID pointers
    // reference static constants.
    let hr = unsafe {
        CoCreateInstance(
            &raw const CLSID_MM_DEVICE_ENUMERATOR,
            null_mut(),
            CLSCTX_ALL,
            &raw const IID_IMM_DEVICE_ENUMERATOR,
            (&raw mut enumerator).cast::<*mut c_void>(),
        )
    };
    if hr < 0 || enumerator.is_null() {
        return None;
    }
    let mut device: *mut IMMDevice = null_mut();
    // SAFETY: `enumerator` is a live COM object from `CoCreateInstance`; `device` is a writable
    // out-pointer.
    let hr = unsafe {
        ((*(*enumerator).lp_vtbl).get_default_audio_endpoint)(
            enumerator,
            E_RENDER,
            E_CONSOLE,
            &raw mut device,
        )
    };
    // SAFETY: releasing our temporary reference to `enumerator`.
    unsafe { release_com(enumerator) };
    if hr < 0 || device.is_null() {
        return None;
    }
    Some(device)
}

/// Queries the default WASAPI render endpoint's `WAVEFORMATEXTENSIBLE::dwChannelMask` so
/// multichannel pass-through distinguishes e.g. `5.1(back)` (`0x3F`) vs `5.1(side)` (`0x60F`)
/// vs `7.1` (`0x63F`). Returns `None` if unavailable, non-extensible, or zero.
#[must_use]
pub(crate) fn default_device_channel_mask() -> Option<u32> {
    let _com = ComGuard::init_mta().ok()?;
    let device = default_render_device()?;
    let mut client: *mut IAudioClient = null_mut();
    // SAFETY: `device` is a live `IMMDevice*`; `IID_IAUDIO_CLIENT` is static.
    let hr = unsafe {
        ((*(*device).lp_vtbl).activate)(
            device,
            &raw const IID_IAUDIO_CLIENT,
            CLSCTX_ALL,
            null_mut(),
            (&raw mut client).cast::<*mut c_void>(),
        )
    };
    // SAFETY: releasing `device` after `Activate`.
    unsafe { release_com(device) };
    if hr < 0 || client.is_null() {
        return None;
    }
    let mut fmt_ptr: *mut WAVEFORMATEX = null_mut();
    // SAFETY: `client` is a live `IAudioClient*`; `GetMixFormat` allocates `fmt_ptr` with
    // `CoTaskMemAlloc`.
    let hr = unsafe { ((*(*client).lp_vtbl).get_mix_format)(client, &raw mut fmt_ptr) };
    // SAFETY: releasing `client` after `GetMixFormat`.
    unsafe { release_com(client) };
    if hr < 0 || fmt_ptr.is_null() {
        return None;
    }
    // SAFETY: `fmt_ptr` was returned by `GetMixFormat` and is readable for at least
    // `size_of::<WAVEFORMATEX>()` bytes; if `wFormatTag == WAVE_FORMAT_EXTENSIBLE` and
    // `cbSize >= 22`, it is a `WAVEFORMATEXTENSIBLE`.
    unsafe {
        let fmt = *fmt_ptr;
        let result = if fmt.wFormatTag == WAVE_FORMAT_EXTENSIBLE_TAG && fmt.cbSize >= 22 {
            let ext = *(fmt_ptr.cast::<WAVEFORMATEXTENSIBLE>());
            (ext.dwChannelMask != 0).then_some(ext.dwChannelMask)
        } else {
            None
        };
        CoTaskMemFree(fmt_ptr.cast::<c_void>());
        result
    }
}

/// Queries whether Windows Spatial Sound (`ISpatialAudioClient` — Windows Sonic or Dolby
/// Atmos) is currently enabled on the default render endpoint (`max_dynamic > 0`).
#[cfg(windows)]
#[must_use]
pub(crate) fn is_spatial_audio_enabled() -> bool {
    let Ok(_com) = ComGuard::init_mta() else {
        return false;
    };
    let Some((client, _native_mask, _max_dynamic, _formats)) = open_enabled_spatial_client() else {
        return false;
    };
    // SAFETY: `client` was returned live from `open_enabled_spatial_client` with refcount >= 1.
    unsafe { release_com(client) };
    true
}

#[cfg(not(windows))]
#[must_use]
pub(crate) fn is_spatial_audio_enabled() -> bool {
    false
}

/// Active Windows Spatial Audio (`ISpatialAudioClient`) render stream running on a dedicated
/// event-driven thread.
pub(crate) struct SpatialAudioStream {
    stop: Arc<AtomicBool>,
    shared: Arc<Shared>,
    event_raw: Arc<Mutex<usize>>,
    thread: Option<JoinHandle<()>>,
}

pub(crate) struct SpatialStreamInfo {
    pub device_name: String,
    pub device_rate: u32,
    pub device_channels: u16,
    pub spatial_audio: bool,
}

#[derive(Clone, Copy)]
enum ObjectFormat {
    Simple(WAVEFORMATEX),
    Extensible(WAVEFORMATEXTENSIBLE),
}

impl ObjectFormat {
    const fn as_ptr(&self) -> *const WAVEFORMATEX {
        match self {
            Self::Simple(w) => &raw const *w,
            Self::Extensible(ext) => &raw const ext.Format,
        }
    }

    const fn sample_rate(&self) -> u32 {
        match self {
            Self::Simple(w) => w.nSamplesPerSec,
            Self::Extensible(ext) => ext.Format.nSamplesPerSec,
        }
    }
}

struct ActivatedSpatialStream {
    stream: *mut ISpatialAudioObjectRenderStream,
    event: HANDLE,
    wake_event: HANDLE,
    object_types: &'static [u32],
    dev_rate: u32,
    bed_layout: crate::layout::ChannelLayout,
    max_frames: u32,
    engine: Engine,
}

const SPATIAL_BED_STEREO: &[u32] = &[SPATIAL_OBJ_FRONT_LEFT, SPATIAL_OBJ_FRONT_RIGHT];
const STEREO_BED_CANDIDATES: &[(ChannelLayout, &[u32])] = &[
    (ChannelLayout::Stereo, SPATIAL_BED_STEREO),
    (ChannelLayout::Layout5Point1Side, SPATIAL_BED_5POINT1_SIDE),
    (ChannelLayout::Layout5Point1, SPATIAL_BED_5POINT1_BACK),
];

fn spatial_client_bed_candidates(
    src_layout: ChannelLayout,
) -> &'static [(ChannelLayout, &'static [u32])] {
    if src_layout.channels() == 2 {
        STEREO_BED_CANDIDATES
    } else {
        spatial_bed_candidates(src_layout)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct SpatialBedSelection {
    bed_layout: ChannelLayout,
    object_types: &'static [u32],
    use_surround_downmix: bool,
    bed_gain: f32,
}

fn choose_spatial_bed_and_source(
    src_layout: ChannelLayout,
    levels: crate::layout::DownmixLevels,
    native_mask: u32,
    max_dynamic: u32,
    fallback_gain: f32,
) -> Option<SpatialBedSelection> {
    for &(bed_layout, object_types) in spatial_client_bed_candidates(src_layout) {
        let mask = spatial_object_mask(object_types);
        if (native_mask & mask) == mask {
            let bed_gain = if src_layout.is_surround() {
                crate::layout::spatial_bed_gain_for_client(bed_layout, levels, max_dynamic)
            } else {
                fallback_gain
            };
            return Some(SpatialBedSelection {
                bed_layout,
                object_types,
                use_surround_downmix: false,
                bed_gain,
            });
        }
    }
    if src_layout.is_surround() {
        for &(bed_layout, object_types) in STEREO_BED_CANDIDATES {
            let mask = spatial_object_mask(object_types);
            if (native_mask & mask) == mask {
                return Some(SpatialBedSelection {
                    bed_layout,
                    object_types,
                    use_surround_downmix: true,
                    bed_gain: fallback_gain,
                });
            }
        }
    }
    None
}

impl SpatialAudioStream {
    /// Attempts to open a Windows Spatial Audio static-bed stream for `source` (`2`-ch stereo or
    /// surround). Stores un-wrapped `raw_source` + `options` so runtime recovery re-evaluates
    /// `select_wasapi_fallback_source` dynamically when Spatial Sound toggles.
    pub(crate) fn try_open(
        source: Arc<dyn PcmSource>,
        raw_source: Arc<dyn PcmSource>,
        options: crate::OutputOptions,
        shared: Arc<Shared>,
        bed_gain: f32,
    ) -> Option<(Self, SpatialStreamInfo)> {
        let src_layout = source.channel_layout();
        if src_layout.channels() != 2 && !src_layout.is_surround() {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let shared_thread = Arc::clone(&shared);
        let event_raw = Arc::new(Mutex::new(0usize));
        let event_thread = Arc::clone(&event_raw);
        let (init_tx, init_rx) = mpsc::sync_channel::<Option<SpatialStreamInfo>>(1);

        let thread = std::thread::Builder::new()
            .name("hlouis-spatial-audio".into())
            .spawn(move || {
                run_spatial_thread(
                    source,
                    raw_source,
                    options,
                    shared_thread,
                    bed_gain,
                    stop_thread,
                    event_thread,
                    init_tx,
                );
            })
            .ok()?;

        if let Ok(Some(info)) = init_rx.recv() {
            Some((
                Self {
                    stop,
                    shared,
                    event_raw,
                    thread: Some(thread),
                },
                info,
            ))
        } else {
            let _ = thread.join();
            None
        }
    }
}

impl Drop for SpatialAudioStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.shared.signal_wake();
        {
            let guard = self
                .event_raw
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let raw = *guard;
            if raw != 0 {
                // SAFETY: `event_raw` holds a live Win32 event `HANDLE` guarded by the mutex so it
                // cannot be closed concurrently before `SetEvent` finishes.
                unsafe { SetEvent(raw as HANDLE) };
            }
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[inline]
const fn should_allow_spatial_client(
    dyn_hr: i32,
    mask_hr: i32,
    max_dynamic: u32,
    native_mask: u32,
) -> bool {
    dyn_hr >= 0 && mask_hr >= 0 && native_mask != 0 && max_dynamic > 0
}

fn try_activate_bed_stream(
    client: *mut ISpatialAudioClient,
    object_mask: u32,
    fmt: &ObjectFormat,
    max_frames: u32,
) -> Option<(*mut ISpatialAudioObjectRenderStream, HANDLE)> {
    // SAFETY: creates an unnamed auto-reset unsignaled Win32 event handle.
    let event = unsafe { CreateEventW(null(), 0, 0, null()) };
    if event.is_null() {
        return None;
    }

    for category in [AUDIO_CATEGORY_MEDIA, AUDIO_CATEGORY_MOVIE] {
        let mut params = SpatialAudioObjectRenderStreamActivationParams {
            object_format: fmt.as_ptr(),
            static_object_type_mask: object_mask,
            min_dynamic_object_count: 0,
            max_dynamic_object_count: 0,
            category,
            event_handle: event,
            notify_object: null_mut(),
        };
        #[allow(clippy::cast_possible_truncation)]
        let prop = PropVariantBlob {
            vt: VT_BLOB,
            reserved1: 0,
            reserved2: 0,
            reserved3: 0,
            cb_size: std::mem::size_of::<SpatialAudioObjectRenderStreamActivationParams>() as u32,
            _pad: 0,
            p_blob_data: (&raw mut params).cast::<u8>(),
        };

        let mut stream: *mut ISpatialAudioObjectRenderStream = null_mut();
        // SAFETY: `client` is live; `prop`, `params`, and `fmt` stay valid across the call.
        let act_hr = unsafe {
            ((*(*client).lp_vtbl).activate_spatial_audio_stream)(
                client,
                &raw const prop,
                &raw const IID_ISPATIAL_AUDIO_OBJECT_RENDER_STREAM,
                (&raw mut stream).cast::<*mut c_void>(),
            )
        };
        if act_hr >= 0 && !stream.is_null() {
            // SAFETY: `stream` is a live `ISpatialAudioObjectRenderStream*`.
            let start_hr = unsafe { ((*(*stream).lp_vtbl).start)(stream) };
            if start_hr >= 0 && max_frames > 0 {
                return Some((stream, event));
            }
            // SAFETY: `stream` was activated but failed `Start`; release before next attempt.
            unsafe { release_com(stream) };
        }
    }

    // SAFETY: closing unused event handle after failed stream activation attempts.
    unsafe { CloseHandle(event) };
    None
}

fn open_enabled_spatial_client() -> Option<(*mut ISpatialAudioClient, u32, u32, Vec<ObjectFormat>)>
{
    let device = default_render_device()?;
    let mut client: *mut ISpatialAudioClient = null_mut();
    // SAFETY: `device` is a live `IMMDevice*`; `IID_ISPATIAL_AUDIO_CLIENT` is static.
    let hr = unsafe {
        ((*(*device).lp_vtbl).activate)(
            device,
            &raw const IID_ISPATIAL_AUDIO_CLIENT,
            CLSCTX_ALL,
            null_mut(),
            (&raw mut client).cast::<*mut c_void>(),
        )
    };
    // SAFETY: releasing `device` after `Activate`.
    unsafe { release_com(device) };
    if hr < 0 || client.is_null() {
        return None;
    }

    // SAFETY: `client` is a live `ISpatialAudioClient*`.
    let avail_hr = unsafe {
        ((*(*client).lp_vtbl).is_spatial_audio_stream_available)(
            client,
            &raw const IID_ISPATIAL_AUDIO_OBJECT_RENDER_STREAM,
            null(),
        )
    };
    if avail_hr < 0 {
        // SAFETY: releasing `client` on unavailable spatial stream.
        unsafe { release_com(client) };
        return None;
    }

    let mut max_dynamic = 0u32;
    // SAFETY: `client` is live; `max_dynamic` is a writable stack local.
    let dyn_hr = unsafe {
        ((*(*client).lp_vtbl).get_max_dynamic_object_count)(client, &raw mut max_dynamic)
    };
    let mut native_mask = 0u32;
    // SAFETY: `client` is live; `native_mask` is a writable local.
    let mask_hr = unsafe {
        ((*(*client).lp_vtbl).get_native_static_object_type_mask)(client, &raw mut native_mask)
    };

    // Never bypass `max_dynamic == 0`: endpoints with Windows Spatial Sound OFF must route
    // through low-latency WASAPI even when OEM speaker drivers expose non-zero `native_mask`.
    if !should_allow_spatial_client(dyn_hr, mask_hr, max_dynamic, native_mask) {
        // SAFETY: releasing `client` when Spatial Sound is disabled or unsupported.
        unsafe { release_com(client) };
        return None;
    }

    let formats = query_supported_f32_object_formats(client);
    if formats.is_empty() {
        // SAFETY: releasing `client` when no mono f32 object format is exposed.
        unsafe { release_com(client) };
        return None;
    }

    Some((client, native_mask, max_dynamic, formats))
}

fn try_activate_spatial_bed_from_candidates(
    client: *mut ISpatialAudioClient,
    native_mask: u32,
    formats: &[ObjectFormat],
    active_source: &Arc<dyn PcmSource>,
    candidates: &[(ChannelLayout, &'static [u32])],
    bed_gain: f32,
) -> Option<ActivatedSpatialStream> {
    let active_layout = active_source.channel_layout();
    for &(bed_layout, object_types) in candidates {
        let object_mask = spatial_object_mask(object_types);
        if (native_mask & object_mask) != object_mask {
            continue;
        }
        for fmt in formats {
            let mut max_frames = 0u32;
            // SAFETY: `client` is live; `fmt.as_ptr()` points to a valid `WAVEFORMATEX(TENSIBLE)`.
            let max_hr = unsafe {
                ((*(*client).lp_vtbl).get_max_frame_count)(
                    client,
                    fmt.as_ptr(),
                    &raw mut max_frames,
                )
            };
            if max_hr < 0 || max_frames == 0 {
                continue;
            }
            if let Some((stream, event)) =
                try_activate_bed_stream(client, object_mask, fmt, max_frames)
            {
                let dev_rate = fmt.sample_rate().max(1);
                // SAFETY: creates an auto-reset unsignaled wake event handle for instant play onset.
                let wake_event = unsafe { CreateEventW(null(), 0, 0, null()) };
                if !wake_event.is_null()
                    && let Ok(mut engine) = Engine::new_with_layouts(
                        Arc::clone(active_source),
                        dev_rate,
                        bed_layout.channels(),
                        active_layout,
                        bed_layout,
                    )
                {
                    engine.set_end_fade_enabled(true);
                    engine.set_bed_gain(bed_gain);
                    return Some(ActivatedSpatialStream {
                        stream,
                        event,
                        wake_event,
                        object_types,
                        dev_rate,
                        bed_layout,
                        max_frames,
                        engine,
                    });
                }
                if !wake_event.is_null() {
                    // SAFETY: `wake_event` was created above but Engine setup failed.
                    unsafe { CloseHandle(wake_event) };
                }
                // SAFETY: engine/event creation failed after activating `stream`; release cleanly.
                unsafe {
                    let _ = ((*(*stream).lp_vtbl).stop)(stream);
                    release_com(stream);
                    CloseHandle(event);
                }
            }
        }
    }
    None
}

fn spatial_client_has_bed_support(
    client: *mut ISpatialAudioClient,
    native_mask: u32,
    formats: &[ObjectFormat],
    src_layout: ChannelLayout,
) -> bool {
    let probe_group = |candidates: &[(ChannelLayout, &'static [u32])]| -> bool {
        for &(_, object_types) in candidates {
            let object_mask = spatial_object_mask(object_types);
            if (native_mask & object_mask) != object_mask {
                continue;
            }
            for fmt in formats {
                let mut max_frames = 0u32;
                // SAFETY: `client` is live; `fmt.as_ptr()` points to a valid `WAVEFORMATEX(TENSIBLE)`.
                let max_hr = unsafe {
                    ((*(*client).lp_vtbl).get_max_frame_count)(
                        client,
                        fmt.as_ptr(),
                        &raw mut max_frames,
                    )
                };
                if max_hr >= 0 && max_frames > 0 {
                    return true;
                }
            }
        }
        false
    };
    probe_group(spatial_client_bed_candidates(src_layout))
        || (src_layout.is_surround() && probe_group(STEREO_BED_CANDIDATES))
}

fn is_spatial_primary_available(src_layout: ChannelLayout) -> bool {
    let Some((client, native_mask, _max_dynamic, formats)) = open_enabled_spatial_client() else {
        return false;
    };
    let ok = spatial_client_has_bed_support(client, native_mask, &formats, src_layout);
    // SAFETY: `client` was opened strictly to check bed capability without starting a stream.
    unsafe { release_com(client) };
    ok
}

fn try_activate_spatial_client(
    source: &Arc<dyn PcmSource>,
    bed_gain: f32,
) -> Option<ActivatedSpatialStream> {
    let (client, native_mask, max_dynamic, formats) = open_enabled_spatial_client()?;
    let src_layout = source.channel_layout();
    let downmix = source.downmix_levels();

    // Try direct multichannel static bed first for surround sources (`H15-02`); fall back to
    // calibrated stereo downmix ONLY if the endpoint supports no multichannel bed for `src_layout`.
    let activated = if let Some(choice) =
        choose_spatial_bed_and_source(src_layout, downmix, native_mask, max_dynamic, bed_gain)
    {
        if choice.use_surround_downmix {
            let stereo_src = crate::wrap_calibrated_surround_downmix(Arc::clone(source), 1.0);
            try_activate_spatial_bed_from_candidates(
                client,
                native_mask,
                &formats,
                &stereo_src,
                STEREO_BED_CANDIDATES,
                choice.bed_gain,
            )
        } else {
            let direct = try_activate_spatial_bed_from_candidates(
                client,
                native_mask,
                &formats,
                source,
                spatial_client_bed_candidates(src_layout),
                choice.bed_gain,
            );
            if direct.is_some() {
                direct
            } else if src_layout.is_surround() {
                let stereo_src = crate::wrap_calibrated_surround_downmix(Arc::clone(source), 1.0);
                try_activate_spatial_bed_from_candidates(
                    client,
                    native_mask,
                    &formats,
                    &stereo_src,
                    STEREO_BED_CANDIDATES,
                    bed_gain,
                )
            } else {
                None
            }
        }
    } else {
        None
    };

    // SAFETY: release `client` whether activation succeeded or failed.
    unsafe { release_com(client) };
    activated
}

unsafe fn release_spatial_resources(
    act: &mut ActivatedSpatialStream,
    active_objects: &mut [*mut ISpatialAudioObject; MAX_MIX_CHANNELS],
    event_raw: &Mutex<usize>,
    shared: &Shared,
) {
    shared.set_wake_event(0);
    {
        let mut guard = event_raw.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = 0;
    }
    // SAFETY: called only on the spatial worker thread that owns `act` and `active_objects`.
    unsafe {
        if !act.stream.is_null() {
            let _ = ((*(*act.stream).lp_vtbl).stop)(act.stream);
        }
        for obj in active_objects.iter_mut() {
            release_com(*obj);
            *obj = null_mut();
        }
        release_com(act.stream);
        act.stream = null_mut();
        if !act.event.is_null() {
            CloseHandle(act.event);
            act.event = null_mut();
        }
        if !act.wake_event.is_null() {
            CloseHandle(act.wake_event);
            act.wake_event = null_mut();
        }
    }
}

#[inline]
const fn spatial_period_ns(frames: usize, dev_rate: u32) -> u64 {
    let rate = if dev_rate == 0 { 1 } else { dev_rate };
    (frames as u64).saturating_mul(1_000_000_000) / (rate as u64)
}

#[allow(clippy::too_many_arguments)]
fn render_spatial_pass(
    act: &mut ActivatedSpatialStream,
    active_objects: &mut [*mut ISpatialAudioObject; MAX_MIX_CHANNELS],
    interleaved: &mut [f32],
    shared: &Shared,
    frames: usize,
) {
    let bed_ch_usize = usize::from(act.bed_layout.channels());
    let needed = frames * bed_ch_usize;
    if frames > 0 && needed <= interleaved.len() {
        let buf = &mut interleaved[..needed];
        let period_ns = spatial_period_ns(frames, act.dev_rate);
        let now = shared.now_ns();
        act.engine.render(shared, buf, now, period_ns);

        for (ch_idx, &obj_type) in act.object_types.iter().enumerate().take(MAX_MIX_CHANNELS) {
            let slot = &mut active_objects[ch_idx];
            if slot.is_null() {
                // SAFETY: `act.stream` is inside a `BeginUpdatingAudioObjects` pass and `obj_type`
                // belongs to `static_object_type_mask`.
                let obj_hr = unsafe {
                    ((*(*act.stream).lp_vtbl).activate_spatial_audio_object)(
                        act.stream,
                        obj_type,
                        &raw mut *slot,
                    )
                };
                if obj_hr < 0 {
                    *slot = null_mut();
                    continue;
                }
            }
            if slot.is_null() {
                continue;
            }

            let mut raw_buf: *mut u8 = null_mut();
            let mut byte_len = 0u32;
            // SAFETY: `*slot` is a live `ISpatialAudioObject*` kept alive across passes.
            let mut buf_hr = unsafe {
                ((*(*(*slot)).lp_vtbl).get_buffer)(*slot, &raw mut raw_buf, &raw mut byte_len)
            };
            if buf_hr < 0 {
                // SAFETY: object invalidated by engine; release and re-activate inside the pass.
                unsafe {
                    release_com(*slot);
                    *slot = null_mut();
                    let react_hr = ((*(*act.stream).lp_vtbl).activate_spatial_audio_object)(
                        act.stream,
                        obj_type,
                        &raw mut *slot,
                    );
                    if react_hr >= 0 && !slot.is_null() {
                        buf_hr = ((*(*(*slot)).lp_vtbl).get_buffer)(
                            *slot,
                            &raw mut raw_buf,
                            &raw mut byte_len,
                        );
                    }
                }
            }
            if buf_hr >= 0 && !raw_buf.is_null() {
                let dst_frames = (byte_len as usize / std::mem::size_of::<f32>()).min(frames);
                // SAFETY: `raw_buf` is a valid 4-byte aligned f32 buffer of `byte_len` bytes.
                #[allow(clippy::cast_ptr_alignment)]
                let dst =
                    unsafe { std::slice::from_raw_parts_mut(raw_buf.cast::<f32>(), dst_frames) };
                for (f, dst_sample) in dst.iter_mut().enumerate() {
                    *dst_sample = buf[f * bed_ch_usize + ch_idx];
                }
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RecoveryOutcome<T> {
    Primary(T),
    Stopped,
}

fn sleep_interruptible(stop: &AtomicBool, total: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < total {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        let rem = total.saturating_sub(start.elapsed());
        std::thread::sleep(rem.min(Duration::from_millis(10)));
    }
    !stop.load(Ordering::Acquire)
}

fn recover_with_backoff<T, F>(
    stop: &AtomicBool,
    shared: &Shared,
    mut try_primary: impl FnMut() -> Option<T>,
    mut should_probe_primary: impl FnMut() -> bool,
    mut should_replace_fallback: impl FnMut(&F) -> bool,
    mut try_fallback: impl FnMut(Arc<AtomicBool>) -> Result<F, crate::AudioOutError>,
    mut wait: impl FnMut(&AtomicBool, Duration) -> bool,
) -> RecoveryOutcome<T> {
    const INITIAL_BACKOFF: Duration = Duration::from_millis(20);
    const MAX_BACKOFF: Duration = Duration::from_millis(250);
    const FALLBACK_POLL: Duration = Duration::from_millis(25);
    const MAX_PRIMARY_TRIES: usize = 5;

    let fallback_err = Arc::new(AtomicBool::new(false));
    loop {
        let mut backoff = INITIAL_BACKOFF;
        for _ in 0..MAX_PRIMARY_TRIES {
            if !wait(stop, backoff) {
                return RecoveryOutcome::Stopped;
            }
            if let Some(reopened) = try_primary() {
                return RecoveryOutcome::Primary(reopened);
            }
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }

        fallback_err.store(false, Ordering::Release);
        match try_fallback(Arc::clone(&fallback_err)) {
            Ok(fallback_stream) => {
                let replace = loop {
                    if stop.load(Ordering::Acquire) {
                        shared.set_offline(true);
                        return RecoveryOutcome::Stopped;
                    }
                    if fallback_err.load(Ordering::Acquire) {
                        break false;
                    }
                    if should_probe_primary() && should_replace_fallback(&fallback_stream) {
                        break true;
                    }
                    if !wait(stop, FALLBACK_POLL) {
                        shared.set_offline(true);
                        return RecoveryOutcome::Stopped;
                    }
                };
                // The clock must stop before either fallback is released, even if
                // the replacement primary fails and we enter another backoff.
                shared.set_offline(true);
                drop(fallback_stream);
                if stop.load(Ordering::Acquire) {
                    return RecoveryOutcome::Stopped;
                }
                if replace && let Some(reopened) = try_primary() {
                    return RecoveryOutcome::Primary(reopened);
                }
                if !wait(stop, INITIAL_BACKOFF) {
                    return RecoveryOutcome::Stopped;
                }
            }
            Err(_) => {
                if !wait(stop, MAX_BACKOFF) {
                    return RecoveryOutcome::Stopped;
                }
            }
        }
    }
}

enum SpatialFallbackStream {
    #[allow(dead_code)]
    LowLatency(WasapiLowLatencyStream, LowLatencyStreamInfo),
    #[allow(dead_code)]
    Cpal(cpal::Stream),
}

impl SpatialFallbackStream {
    fn needs_reopen(&self, options: crate::OutputOptions) -> bool {
        matches!(self, Self::LowLatency(_, info) if info.endpoint_changed(Some(options)))
    }
}

enum ActiveSpatialBackend {
    Primary(Box<ActivatedSpatialStream>),
    Fallback {
        #[allow(dead_code)]
        stream: SpatialFallbackStream,
        err_flag: Arc<AtomicBool>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpatialFallbackPollAction {
    Stopped,
    PromoteToPrimary,
    ReopenFallback,
    Continue,
}

const SPATIAL_FALLBACK_POLL: Duration = Duration::from_millis(25);

fn step_spatial_fallback_poll(
    stop: &AtomicBool,
    fallback_err: &AtomicBool,
    spatial_reprobe: &AtomicBool,
    default_changed: &AtomicBool,
    mut is_primary_available: impl FnMut() -> bool,
    fallback_changed: impl FnOnce() -> bool,
) -> SpatialFallbackPollAction {
    if stop.load(Ordering::Acquire) {
        return SpatialFallbackPollAction::Stopped;
    }
    let err_fired = fallback_err.swap(false, Ordering::AcqRel);
    let reprobe = spatial_reprobe.swap(false, Ordering::AcqRel);
    let dev_changed = default_changed.swap(false, Ordering::AcqRel);
    if (err_fired || reprobe || dev_changed) && is_primary_available() {
        return SpatialFallbackPollAction::PromoteToPrimary;
    }
    if err_fired || dev_changed || (reprobe && fallback_changed()) {
        return SpatialFallbackPollAction::ReopenFallback;
    }
    SpatialFallbackPollAction::Continue
}

fn open_spatial_fallback_stream(
    raw_source: &Arc<dyn PcmSource>,
    options: crate::OutputOptions,
    shared: &Arc<Shared>,
    err_flag: Arc<AtomicBool>,
) -> Result<(SpatialFallbackStream, SpatialStreamInfo), crate::AudioOutError> {
    let src_rate = raw_source.sample_rate().max(1);
    if let Some((low_lat, linfo)) = WasapiLowLatencyStream::try_open_with_error_flag(
        Arc::clone(raw_source),
        options,
        Arc::clone(shared),
        Arc::clone(&err_flag),
    ) {
        let info = SpatialStreamInfo {
            device_name: "Windows WASAPI Low-Latency".to_owned(),
            device_rate: linfo.device_rate,
            device_channels: linfo.device_channels,
            spatial_audio: linfo.hlouis_spatial,
        };
        shared.set_live_output_info(crate::OutputInfo {
            device_name: info.device_name.clone(),
            device_rate: info.device_rate,
            device_channels: info.device_channels,
            sample_format: "f32".to_owned(),
            source_rate: src_rate,
            resampling: src_rate != info.device_rate,
            spatial_audio: info.spatial_audio,
        });
        shared.set_offline(false);
        return Ok((SpatialFallbackStream::LowLatency(low_lat, linfo), info));
    }
    let (fallback_source, hlouis_spatial) = crate::select_wasapi_fallback_source_with_kind(
        Arc::clone(raw_source),
        options,
        is_spatial_audio_enabled,
    );
    let (stream, cpal_info) = crate::open_default_cpal_with_error_flag(
        fallback_source,
        hlouis_spatial,
        shared,
        err_flag,
    )?;
    let info = SpatialStreamInfo {
        device_name: cpal_info.device_name,
        device_rate: cpal_info.device_rate,
        device_channels: cpal_info.device_channels,
        spatial_audio: cpal_info.spatial_audio,
    };
    shared.set_offline(false);
    Ok((SpatialFallbackStream::Cpal(stream), info))
}

fn publish_primary_spatial_info(
    shared: &Shared,
    event_raw: &Mutex<usize>,
    act: &ActivatedSpatialStream,
    src_rate: u32,
    interleaved: &mut Vec<f32>,
) -> SpatialStreamInfo {
    interleaved.resize(
        (act.max_frames as usize).saturating_mul(usize::from(act.bed_layout.channels())),
        0.0,
    );
    let info = SpatialStreamInfo {
        device_name: "Windows Spatial Audio".to_owned(),
        device_rate: act.dev_rate,
        device_channels: act.bed_layout.channels(),
        spatial_audio: true,
    };
    shared.set_live_output_info(crate::OutputInfo {
        device_name: info.device_name.clone(),
        device_rate: info.device_rate,
        device_channels: info.device_channels,
        sample_format: "f32".to_owned(),
        source_rate: src_rate,
        resampling: src_rate != info.device_rate,
        spatial_audio: true,
    });
    shared.set_wake_event(act.wake_event as usize);
    shared.set_offline(false);
    {
        let mut guard = event_raw.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = act.event as usize;
    }
    info
}

#[allow(clippy::too_many_arguments)]
fn recover_spatial_stream(
    source: &Arc<dyn PcmSource>,
    raw_source: &Arc<dyn PcmSource>,
    options: crate::OutputOptions,
    shared: &Arc<Shared>,
    bed_gain: f32,
    stop: &AtomicBool,
    spatial_reprobe: &AtomicBool,
    event_raw: &Mutex<usize>,
    interleaved: &mut Vec<f32>,
) -> Option<ActivatedSpatialStream> {
    shared.set_offline(true);
    spatial_reprobe.store(false, Ordering::Release);
    let src_rate = raw_source.sample_rate().max(1);
    let src_layout = source.channel_layout();
    match recover_with_backoff(
        stop,
        shared,
        || try_activate_spatial_client(source, bed_gain),
        || spatial_reprobe.swap(false, Ordering::AcqRel),
        |stream: &SpatialFallbackStream| {
            is_spatial_primary_available(src_layout) || stream.needs_reopen(options)
        },
        |err_flag| {
            open_spatial_fallback_stream(raw_source, options, shared, err_flag)
                .map(|(stream, _info)| stream)
        },
        sleep_interruptible,
    ) {
        RecoveryOutcome::Primary(reopened) => {
            let _ =
                publish_primary_spatial_info(shared, event_raw, &reopened, src_rate, interleaved);
            Some(reopened)
        }
        RecoveryOutcome::Stopped => None,
    }
}

fn pump_spatial_pass(
    act: &mut ActivatedSpatialStream,
    active_objects: &mut [*mut ISpatialAudioObject; MAX_MIX_CHANNELS],
    interleaved: &mut [f32],
    shared: &Shared,
) -> bool {
    let t0 = Instant::now();
    let mut avail_dyn = 0u32;
    let mut frame_count = 0u32;
    // SAFETY: `act.stream` is live; out-pointers reference stack locals.
    let begin_hr = unsafe {
        ((*(*act.stream).lp_vtbl).begin_updating_audio_objects)(
            act.stream,
            &raw mut avail_dyn,
            &raw mut frame_count,
        )
    };
    if begin_hr < 0 {
        return true;
    }
    let frames = (frame_count as usize).min(act.max_frames as usize);
    render_spatial_pass(act, active_objects, interleaved, shared, frames);
    // SAFETY: balanced with `BeginUpdatingAudioObjects`.
    let end_hr = unsafe { ((*(*act.stream).lp_vtbl).end_updating_audio_objects)(act.stream) };
    let busy = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
    shared.record_callback(busy, frames as u64);
    end_hr < 0
}

const SPATIAL_MAX_CONSECUTIVE_TIMEOUTS: u32 = 5;

#[derive(Debug, PartialEq, Eq)]
enum SpatialWaitAction {
    Pump,
    Wake,
    Timeout { lost: bool },
}

fn classify_spatial_wait(wait_res: u32, consecutive_timeouts: &mut u32) -> SpatialWaitAction {
    if wait_res == WAIT_OBJECT_0 {
        *consecutive_timeouts = 0;
        SpatialWaitAction::Pump
    } else if wait_res == WAIT_OBJECT_0 + 1 {
        *consecutive_timeouts = 0;
        SpatialWaitAction::Wake
    } else if wait_res == WAIT_TIMEOUT {
        *consecutive_timeouts = consecutive_timeouts.saturating_add(1);
        SpatialWaitAction::Timeout {
            lost: *consecutive_timeouts >= SPATIAL_MAX_CONSECUTIVE_TIMEOUTS,
        }
    } else {
        SpatialWaitAction::Timeout { lost: true }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SpatialPrimaryPollAction {
    Stopped,
    Pump,
    Wake,
    Continue,
    SwitchToFallback,
    RecoverPrimary,
}

fn step_spatial_primary_poll(
    stop: &AtomicBool,
    spatial_reprobe: &AtomicBool,
    default_changed: &AtomicBool,
    wait_res: u32,
    consecutive_timeouts: &mut u32,
    mut is_primary_available: impl FnMut() -> bool,
) -> SpatialPrimaryPollAction {
    if stop.load(Ordering::Acquire) {
        return SpatialPrimaryPollAction::Stopped;
    }
    // Check with cheap Acquire loads first so steady-state 10 ms audio passes execute zero RMW ops.
    let dev_changed =
        default_changed.load(Ordering::Acquire) && default_changed.swap(false, Ordering::AcqRel);
    let reprobe =
        spatial_reprobe.load(Ordering::Acquire) && spatial_reprobe.swap(false, Ordering::AcqRel);
    if reprobe || dev_changed {
        if !is_primary_available() {
            *consecutive_timeouts = 0;
            return SpatialPrimaryPollAction::SwitchToFallback;
        }
        if dev_changed {
            *consecutive_timeouts = 0;
            return SpatialPrimaryPollAction::RecoverPrimary;
        }
    }
    match classify_spatial_wait(wait_res, consecutive_timeouts) {
        SpatialWaitAction::Pump => SpatialPrimaryPollAction::Pump,
        SpatialWaitAction::Wake => SpatialPrimaryPollAction::Wake,
        SpatialWaitAction::Timeout { lost: false } => SpatialPrimaryPollAction::Continue,
        SpatialWaitAction::Timeout { lost: true } => {
            *consecutive_timeouts = 0;
            if is_primary_available() {
                SpatialPrimaryPollAction::RecoverPrimary
            } else {
                SpatialPrimaryPollAction::SwitchToFallback
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_spatial_primary_loss<C, P, F, B>(
    ctx: &mut C,
    direct_fallback: bool,
    stop: &AtomicBool,
    shared: &Shared,
    backend: &mut Option<B>,
    release_primary: impl FnOnce(&mut C, B),
    open_fallback: impl FnOnce(&mut C) -> Option<F>,
    recover_primary: impl FnOnce(&mut C) -> Option<P>,
    wrap_primary: impl FnOnce(P) -> B,
    wrap_fallback: impl FnOnce(F) -> B,
) -> bool {
    if stop.load(Ordering::Acquire) {
        return false;
    }
    shared.set_offline(true);
    if let Some(old) = backend.take() {
        release_primary(ctx, old);
    }
    if stop.load(Ordering::Acquire) {
        return false;
    }
    if direct_fallback && let Some(fb) = open_fallback(ctx) {
        *backend = Some(wrap_fallback(fb));
        return true;
    }
    if let Some(reopened) = recover_primary(ctx) {
        *backend = Some(wrap_primary(reopened));
        true
    } else {
        false
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_spatial_fallback_transition<C, P, F, B>(
    ctx: &mut C,
    action: SpatialFallbackPollAction,
    shared: &Shared,
    backend: &mut Option<B>,
    open_primary: impl FnOnce(&mut C) -> Option<P>,
    open_fallback: impl FnOnce(&mut C) -> Option<F>,
    recover_primary: impl FnOnce(&mut C) -> Option<P>,
    wrap_primary: impl FnOnce(P) -> B,
    wrap_fallback: impl FnOnce(F) -> B,
) -> bool {
    match action {
        SpatialFallbackPollAction::Stopped => false,
        SpatialFallbackPollAction::Continue => true,
        SpatialFallbackPollAction::PromoteToPrimary => {
            // Mark offline BEFORE dropping the outgoing stream so position/health readers never
            // see an online stream while no hardware backend is attached, and drop strictly before
            // activating `ISpatialAudioClient` so two streams never contend on the same endpoint.
            shared.set_offline(true);
            drop(backend.take());
            if let Some(reopened) = open_primary(ctx).or_else(|| recover_primary(ctx)) {
                *backend = Some(wrap_primary(reopened));
                true
            } else {
                false
            }
        }
        SpatialFallbackPollAction::ReopenFallback => {
            shared.set_offline(true);
            drop(backend.take());
            if let Some(new_fallback) = open_fallback(ctx) {
                *backend = Some(wrap_fallback(new_fallback));
                true
            } else if let Some(reopened) = recover_primary(ctx) {
                *backend = Some(wrap_primary(reopened));
                true
            } else {
                false
            }
        }
    }
}

// Only raise priority for the actual render loop. Device discovery, COM recovery
// and the (sleeping) fallback supervisor always run at normal priority.
fn set_pump_active(active: bool) {
    let priority = if active {
        THREAD_PRIORITY_TIME_CRITICAL
    } else {
        THREAD_PRIORITY_NORMAL
    };
    // SAFETY: the pseudo-handle refers to the calling, dedicated audio thread.
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), priority);
    }
}

struct SpatialLoopEnv<'a> {
    source: &'a Arc<dyn PcmSource>,
    raw_source: &'a Arc<dyn PcmSource>,
    options: crate::OutputOptions,
    shared: &'a Arc<Shared>,
    bed_gain: f32,
    stop: &'a AtomicBool,
    spatial_reprobe: &'a AtomicBool,
    default_changed: &'a AtomicBool,
    event_raw: &'a Mutex<usize>,
    src_rate: u32,
    src_layout: ChannelLayout,
    active_objects: &'a mut [*mut ISpatialAudioObject; MAX_MIX_CHANNELS],
    interleaved: &'a mut Vec<f32>,
    consecutive_timeouts: &'a mut u32,
}

impl SpatialLoopEnv<'_> {
    fn recover_primary(&mut self) -> Option<Box<ActivatedSpatialStream>> {
        recover_spatial_stream(
            self.source,
            self.raw_source,
            self.options,
            self.shared,
            self.bed_gain,
            self.stop,
            self.spatial_reprobe,
            self.event_raw,
            self.interleaved,
        )
        .map(Box::new)
    }

    fn step_primary(&mut self, backend: &mut Option<ActiveSpatialBackend>) -> bool {
        let handles = match backend.as_ref() {
            Some(ActiveSpatialBackend::Primary(act)) => [act.event, act.wake_event],
            _ => return false,
        };
        // SAFETY: both `HANDLE`s are live Win32 events owned by `act` until loop exit / release.
        let wait_res = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, 100) };
        let src_layout = self.src_layout;
        // Check `spatial_reprobe` / `default_changed` immediately so toggling Spatial Sound
        // ON -> OFF switches directly to WASAPI fallback without waiting ~500 ms for timeouts
        // or burning ~550 ms in `recover_primary` retries.
        let direct_fallback = match step_spatial_primary_poll(
            self.stop,
            self.spatial_reprobe,
            self.default_changed,
            wait_res,
            self.consecutive_timeouts,
            || is_spatial_primary_available(src_layout),
        ) {
            SpatialPrimaryPollAction::Stopped => return false,
            SpatialPrimaryPollAction::Wake | SpatialPrimaryPollAction::Continue => return true,
            SpatialPrimaryPollAction::Pump => {
                let invalidated = if let Some(ActiveSpatialBackend::Primary(act)) = backend.as_mut()
                {
                    pump_spatial_pass(act, self.active_objects, self.interleaved, self.shared)
                } else {
                    return false;
                };
                if !invalidated {
                    return true;
                }
                if self.stop.load(Ordering::Acquire) {
                    return false;
                }
                !is_spatial_primary_available(self.src_layout)
            }
            SpatialPrimaryPollAction::SwitchToFallback => true,
            SpatialPrimaryPollAction::RecoverPrimary => false,
        };
        set_pump_active(false);
        let stop = self.stop;
        let shared = self.shared;
        let alive = apply_spatial_primary_loss(
            self,
            direct_fallback,
            stop,
            shared,
            backend,
            |env, old| {
                if let ActiveSpatialBackend::Primary(mut act) = old {
                    // SAFETY: owns all COM/Win32 resources released here before fallback/recovery.
                    unsafe {
                        release_spatial_resources(
                            &mut act,
                            env.active_objects,
                            env.event_raw,
                            env.shared,
                        );
                    }
                }
            },
            |env| {
                let next_err = Arc::new(AtomicBool::new(false));
                let (new_stream, _) = open_spatial_fallback_stream(
                    env.raw_source,
                    env.options,
                    env.shared,
                    Arc::clone(&next_err),
                )
                .ok()?;
                *env.consecutive_timeouts = 0;
                Some((new_stream, next_err))
            },
            |env| {
                let reopened = env.recover_primary()?;
                *env.consecutive_timeouts = 0;
                Some(reopened)
            },
            ActiveSpatialBackend::Primary,
            |(stream, err_flag)| ActiveSpatialBackend::Fallback { stream, err_flag },
        );
        if alive && matches!(backend, Some(ActiveSpatialBackend::Primary(_))) {
            set_pump_active(true);
        }
        alive
    }

    fn step_fallback(
        &mut self,
        backend: &mut Option<ActiveSpatialBackend>,
        err_flag: &AtomicBool,
    ) -> bool {
        if !sleep_interruptible(self.stop, SPATIAL_FALLBACK_POLL) {
            return false;
        }
        let action = step_spatial_fallback_poll(
            self.stop,
            err_flag,
            self.spatial_reprobe,
            self.default_changed,
            || is_spatial_primary_available(self.src_layout),
            || matches!(backend, Some(ActiveSpatialBackend::Fallback { stream, .. }) if stream.needs_reopen(self.options)),
        );
        let shared = self.shared;
        apply_spatial_fallback_transition(
            self,
            action,
            shared,
            backend,
            |env| {
                let reopened = try_activate_spatial_client(env.source, env.bed_gain)?;
                let _ = publish_primary_spatial_info(
                    env.shared,
                    env.event_raw,
                    &reopened,
                    env.src_rate,
                    env.interleaved,
                );
                *env.consecutive_timeouts = 0;
                Some(Box::new(reopened))
            },
            |env| {
                let next_err = Arc::new(AtomicBool::new(false));
                let (new_stream, _) = open_spatial_fallback_stream(
                    env.raw_source,
                    env.options,
                    env.shared,
                    Arc::clone(&next_err),
                )
                .ok()?;
                Some((new_stream, next_err))
            },
            |env| {
                let reopened = env.recover_primary()?;
                *env.consecutive_timeouts = 0;
                Some(reopened)
            },
            ActiveSpatialBackend::Primary,
            |(stream, err_flag)| ActiveSpatialBackend::Fallback { stream, err_flag },
        )
    }
}

// Thread entry point: it owns its Arcs / sender for the whole render loop, so by-value is intended.
#[allow(clippy::needless_pass_by_value, clippy::too_many_arguments)]
fn run_spatial_thread(
    source: Arc<dyn PcmSource>,
    raw_source: Arc<dyn PcmSource>,
    options: crate::OutputOptions,
    shared: Arc<Shared>,
    bed_gain: f32,
    stop: Arc<AtomicBool>,
    event_raw: Arc<Mutex<usize>>,
    init_tx: mpsc::SyncSender<Option<SpatialStreamInfo>>,
) {
    let Ok(_com) = ComGuard::init_mta() else {
        let _ = init_tx.send(None);
        return;
    };

    let spatial_reprobe = Arc::new(AtomicBool::new(false));
    let default_changed = Arc::new(AtomicBool::new(false));
    let _notify_guard = EndpointNotifyGuard::register(
        Arc::clone(&spatial_reprobe),
        Arc::clone(&default_changed),
        None,
    );

    let src_rate = raw_source.sample_rate().max(1);
    let src_layout = source.channel_layout();
    let mut interleaved = Vec::new();
    let (mut backend, info) = if let Some(act) = try_activate_spatial_client(&source, bed_gain) {
        let info =
            publish_primary_spatial_info(&shared, &event_raw, &act, src_rate, &mut interleaved);
        (ActiveSpatialBackend::Primary(Box::new(act)), info)
    } else {
        // Spatial Sound is currently OFF or unsupported: keep a supervisory fallback stream open
        // so turning Spatial Sound ON later hot-upgrades to `ISpatialAudioClient` without restart.
        let err_flag = Arc::new(AtomicBool::new(false));
        let Ok((stream, info)) =
            open_spatial_fallback_stream(&raw_source, options, &shared, Arc::clone(&err_flag))
        else {
            let _ = init_tx.send(None);
            return;
        };
        (ActiveSpatialBackend::Fallback { stream, err_flag }, info)
    };

    // Keep static `ISpatialAudioObject` COM instances alive across passes so the spatializer does
    // not tear down and re-ramp objects every 10 ms.
    let mut active_objects: [*mut ISpatialAudioObject; MAX_MIX_CHANNELS] =
        [null_mut(); MAX_MIX_CHANNELS];
    if init_tx.send(Some(info)).is_err() {
        // SAFETY: caller dropped before receiving; release active primary or fallback stream cleanly.
        if let ActiveSpatialBackend::Primary(ref mut act) = backend {
            unsafe {
                release_spatial_resources(act, &mut active_objects, &event_raw, &shared);
            }
        }
        return;
    }

    if matches!(backend, ActiveSpatialBackend::Primary(_)) {
        set_pump_active(true);
    }
    let mut backend: Option<ActiveSpatialBackend> = Some(backend);
    let mut consecutive_timeouts = 0u32;
    let mut env = SpatialLoopEnv {
        source: &source,
        raw_source: &raw_source,
        options,
        shared: &shared,
        bed_gain,
        stop: &stop,
        spatial_reprobe: &spatial_reprobe,
        default_changed: &default_changed,
        event_raw: &event_raw,
        src_rate,
        src_layout,
        active_objects: &mut active_objects,
        interleaved: &mut interleaved,
        consecutive_timeouts: &mut consecutive_timeouts,
    };

    while !stop.load(Ordering::Acquire) {
        match backend.as_ref() {
            Some(ActiveSpatialBackend::Primary(_)) => {
                if !env.step_primary(&mut backend) {
                    break;
                }
            }
            Some(ActiveSpatialBackend::Fallback { err_flag, .. }) => {
                let flag = Arc::clone(err_flag);
                if !env.step_fallback(&mut backend, &flag) {
                    break;
                }
                if matches!(backend, Some(ActiveSpatialBackend::Primary(_))) {
                    set_pump_active(true);
                }
            }
            None => break,
        }
    }

    if let Some(ActiveSpatialBackend::Primary(mut act)) = backend.take() {
        set_pump_active(false);
        // SAFETY: stopping and releasing all COM/Win32 resources on the thread that created them.
        unsafe { release_spatial_resources(&mut act, &mut active_objects, &event_raw, &shared) };
    }
}

fn query_supported_f32_object_formats(client: *mut ISpatialAudioClient) -> Vec<ObjectFormat> {
    let mut enumerator: *mut IAudioFormatEnumerator = null_mut();
    // SAFETY: `client` is a live `ISpatialAudioClient*`.
    let hr = unsafe {
        ((*(*client).lp_vtbl).get_supported_audio_object_format_enumerator)(
            client,
            &raw mut enumerator,
        )
    };
    if hr < 0 || enumerator.is_null() {
        return Vec::new();
    }

    let mut count = 0u32;
    // SAFETY: `enumerator` is live.
    let count_hr = unsafe { ((*(*enumerator).lp_vtbl).get_count)(enumerator, &raw mut count) };
    let mut simple = Vec::new();
    let mut extensible = Vec::new();
    if count_hr >= 0 {
        for i in 0..count {
            let mut fmt_ptr: *mut WAVEFORMATEX = null_mut();
            // SAFETY: `enumerator` is live and `i < count`.
            let fmt_hr =
                unsafe { ((*(*enumerator).lp_vtbl).get_format)(enumerator, i, &raw mut fmt_ptr) };
            if fmt_hr >= 0 && !fmt_ptr.is_null() {
                // SAFETY: `fmt_ptr` is owned by `enumerator` and readable for `WAVEFORMATEX`
                // (plus >= 22 extra bytes when `wFormatTag == WAVE_FORMAT_EXTENSIBLE && cbSize >= 22`).
                unsafe {
                    let fmt = *fmt_ptr;
                    if fmt.nChannels == 1 && fmt.wBitsPerSample == 32 {
                        if fmt.wFormatTag == WAVE_FORMAT_IEEE_FLOAT_TAG {
                            let mut clean = fmt;
                            clean.cbSize = 0;
                            simple.push(ObjectFormat::Simple(clean));
                        } else if fmt.wFormatTag == WAVE_FORMAT_EXTENSIBLE_TAG && fmt.cbSize >= 22 {
                            let ext = *(fmt_ptr.cast::<WAVEFORMATEXTENSIBLE>());
                            if guid_eq(ext.SubFormat, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT) {
                                extensible.push(ObjectFormat::Extensible(ext));
                            }
                        }
                    }
                }
            }
        }
    }
    // SAFETY: releasing `enumerator` after copying chosen formats by value.
    unsafe { release_com(enumerator) };
    simple.extend(extensible);
    simple
}

// ---------------------------------------------------------------------------
// Event-driven IAudioClient3 low-latency WASAPI shared-mode stream (no idle backlog)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub(crate) struct LowLatencyStreamInfo {
    pub device_rate: u32,
    pub device_channels: u16,
    pub hlouis_spatial: bool,
    os_spatial: bool,
}

impl LowLatencyStreamInfo {
    fn endpoint_changed(self, options: Option<crate::OutputOptions>) -> bool {
        let spatial = tracked_spatial_enabled(options);
        should_recover_on_endpoint_change(
            options,
            self.os_spatial,
            self.device_rate,
            self.device_channels,
            spatial,
            probe_default_endpoint_format_and_availability(),
        )
    }
}

pub(crate) struct WasapiLowLatencyStream {
    stop: Arc<AtomicBool>,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

struct ActivatedLowLatency {
    client: *mut IAudioClient3,
    render_client: *mut IAudioRenderClient,
    audio_event: HANDLE,
    wake_event: HANDLE,
    buffer_frames: u32,
    period_frames: u32,
    dev_rate: u32,
    dev_channels: u16,
    dev_ch_usize: usize,
    engine: Engine,
    last_cmd_seq: u64,
    last_cmd_version: u64,
}

impl WasapiLowLatencyStream {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn try_open(
        source: Arc<dyn PcmSource>,
        shared: Arc<Shared>,
    ) -> Option<(Self, LowLatencyStreamInfo)> {
        Self::try_open_inner(source, None, shared, None)
    }

    pub(crate) fn try_open_with_options(
        raw_source: Arc<dyn PcmSource>,
        options: crate::OutputOptions,
        shared: Arc<Shared>,
    ) -> Option<(Self, LowLatencyStreamInfo)> {
        Self::try_open_inner(raw_source, Some(options), shared, None)
    }

    pub(crate) fn try_open_with_error_flag(
        raw_source: Arc<dyn PcmSource>,
        options: crate::OutputOptions,
        shared: Arc<Shared>,
        error_flag: Arc<AtomicBool>,
    ) -> Option<(Self, LowLatencyStreamInfo)> {
        Self::try_open_inner(raw_source, Some(options), shared, Some(error_flag))
    }

    fn try_open_inner(
        raw_source: Arc<dyn PcmSource>,
        options: Option<crate::OutputOptions>,
        shared: Arc<Shared>,
        fallback_error: Option<Arc<AtomicBool>>,
    ) -> Option<(Self, LowLatencyStreamInfo)> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let shared_thread = Arc::clone(&shared);
        let (init_tx, init_rx) = mpsc::sync_channel::<Option<LowLatencyStreamInfo>>(1);

        let thread = std::thread::Builder::new()
            .name("hlouis-wasapi-ll".into())
            .spawn(move || {
                run_low_latency_thread(
                    raw_source,
                    options,
                    shared_thread,
                    stop_thread,
                    fallback_error,
                    init_tx,
                );
            })
            .ok()?;

        if let Ok(Some(info)) = init_rx.recv() {
            Some((
                Self {
                    stop,
                    shared,
                    thread: Some(thread),
                },
                info,
            ))
        } else {
            let _ = thread.join();
            None
        }
    }
}

impl Drop for WasapiLowLatencyStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.shared.signal_wake();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn activate_audio_client3(device: *mut IMMDevice) -> *mut IAudioClient3 {
    let mut client: *mut IAudioClient3 = null_mut();
    // SAFETY: `device` is a live `IMMDevice*`; `IID_IAUDIO_CLIENT3` is static.
    let hr = unsafe {
        ((*(*device).lp_vtbl).activate)(
            device,
            &raw const IID_IAUDIO_CLIENT3,
            CLSCTX_ALL,
            null_mut(),
            (&raw mut client).cast::<*mut c_void>(),
        )
    };
    if hr < 0 { null_mut() } else { client }
}

fn parse_mix_format_f32(fmt_ptr: *const WAVEFORMATEX) -> Option<(u16, u32, Option<u32>)> {
    if fmt_ptr.is_null() {
        return None;
    }
    // SAFETY: `fmt_ptr` was allocated by `IAudioClient::GetMixFormat` and holds at least
    // `WAVEFORMATEX` (and `WAVEFORMATEXTENSIBLE` when `wFormatTag == 0xFFFE && cbSize >= 22`).
    let (fmt, dev_mask, is_float) = unsafe {
        let f = *fmt_ptr;
        if f.wBitsPerSample != 32 || f.nChannels == 0 || f.nSamplesPerSec == 0 {
            return None;
        }
        if f.wFormatTag == WAVE_FORMAT_IEEE_FLOAT_TAG {
            (f, None, true)
        } else if f.wFormatTag == WAVE_FORMAT_EXTENSIBLE_TAG && f.cbSize >= 22 {
            let ext = *(fmt_ptr.cast::<WAVEFORMATEXTENSIBLE>());
            let mask = (ext.dwChannelMask != 0).then_some(ext.dwChannelMask);
            (
                f,
                mask,
                guid_eq(ext.SubFormat, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT),
            )
        } else {
            return None;
        }
    };
    is_float.then_some((fmt.nChannels, fmt.nSamplesPerSec, dev_mask))
}

unsafe fn close_low_latency_resources(act: &mut ActivatedLowLatency, shared: &Shared) {
    shared.set_wake_event(0);
    if !act.client.is_null() {
        // SAFETY: stopping and releasing `IAudioClient3*` on the owning thread.
        unsafe {
            let _ = ((*(*act.client).lp_vtbl).stop)(act.client);
        }
    }
    // SAFETY: releasing COM pointers and Win32 handles owned exclusively by `act`.
    unsafe {
        release_com(act.render_client);
        act.render_client = null_mut();
        release_com(act.client);
        act.client = null_mut();
        if !act.audio_event.is_null() {
            CloseHandle(act.audio_event);
            act.audio_event = null_mut();
        }
        if !act.wake_event.is_null() {
            CloseHandle(act.wake_event);
            act.wake_event = null_mut();
        }
    }
}

/// # Safety
/// Every non-null COM pointer or Win32 event handle must be exclusively owned by the caller.
unsafe fn release_low_latency_raw(
    render_client: *mut IAudioRenderClient,
    client: *mut IAudioClient3,
    audio_event: HANDLE,
    wake_event: HANDLE,
) {
    // SAFETY: caller guarantees exclusive ownership of non-null COM pointers and event handles.
    unsafe {
        release_com(render_client);
        release_com(client);
        if !audio_event.is_null() {
            CloseHandle(audio_event);
        }
        if !wake_event.is_null() {
            CloseHandle(wake_event);
        }
    }
}

fn open_initialized_audio_client3() -> Option<(*mut IAudioClient3, u32, u16, u32, Option<u32>)> {
    let device = default_render_device()?;
    let mut client = activate_audio_client3(device);
    if client.is_null() {
        // SAFETY: releasing `device` when `IAudioClient3` is unavailable.
        unsafe { release_com(device) };
        return None;
    }

    let mut fmt_ptr: *mut WAVEFORMATEX = null_mut();
    // SAFETY: `client` is a live `IAudioClient3*`.
    let fmt_hr = unsafe { ((*(*client).lp_vtbl).get_mix_format)(client, &raw mut fmt_ptr) };
    let parsed = if fmt_hr >= 0 {
        parse_mix_format_f32(fmt_ptr)
    } else {
        None
    };
    let Some((dev_channels, dev_rate, dev_mask)) = parsed else {
        // SAFETY: freeing `fmt_ptr` if non-null and releasing COM pointers on failure.
        unsafe {
            if !fmt_ptr.is_null() {
                CoTaskMemFree(fmt_ptr.cast::<c_void>());
            }
            release_com(client);
            release_com(device);
        }
        return None;
    };

    let (mut default_period, mut fundamental, mut min_period, mut max_period) =
        (0u32, 0u32, 0u32, 0u32);
    // SAFETY: `client` is live and `fmt_ptr` is readable until freed below.
    let per_hr = unsafe {
        ((*(*client).lp_vtbl).get_shared_mode_engine_period)(
            client,
            fmt_ptr,
            &raw mut default_period,
            &raw mut fundamental,
            &raw mut min_period,
            &raw mut max_period,
        )
    };
    if per_hr < 0 || default_period == 0 {
        // SAFETY: cleanup COM format & objects on unsupported period query.
        unsafe {
            CoTaskMemFree(fmt_ptr.cast::<c_void>());
            release_com(client);
            release_com(device);
        }
        return None;
    }

    let periods = if min_period > 0 && min_period != default_period {
        [min_period, default_period]
    } else {
        [default_period, 0]
    };

    let mut chosen_period = 0u32;
    for (idx, &period) in periods.iter().enumerate() {
        if period == 0 {
            continue;
        }
        if idx > 0 {
            // Re-activate a clean client if the minimum period attempt was rejected.
            // SAFETY: releasing failed `client` before activating a fresh `IAudioClient3`.
            unsafe { release_com(client) };
            client = activate_audio_client3(device);
            if client.is_null() {
                break;
            }
        }
        // CRITICAL: Never pass AUDCLNT_STREAMOPTIONS_RAW so endpoint APO/spatializer processing
        // matches W6 baseline LUFS/RMS on Stereo and Mono streams.
        // SAFETY: `client` and `fmt_ptr` are valid; null session GUID selects default session.
        let init_hr = unsafe {
            ((*(*client).lp_vtbl).initialize_shared_audio_stream)(
                client,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                period,
                fmt_ptr,
                null(),
            )
        };
        if init_hr >= 0 {
            chosen_period = period;
            break;
        }
    }

    // SAFETY: finished with `fmt_ptr` and `device`.
    unsafe {
        CoTaskMemFree(fmt_ptr.cast::<c_void>());
        release_com(device);
    }
    if chosen_period == 0 || client.is_null() {
        // SAFETY: releasing `client` on failed stream initialization.
        unsafe { release_com(client) };
        return None;
    }

    Some((client, chosen_period, dev_channels, dev_rate, dev_mask))
}

fn prime_and_start_low_latency_stream(
    client: *mut IAudioClient3,
    render_client: *mut IAudioRenderClient,
    buffer_frames: u32,
    chosen_period: u32,
) -> bool {
    // Prime exactly one minimum hardware period of silence before Start() to satisfy WASAPI's
    // event-driven contract without creating a 50-100 ms silence backlog.
    let prefill = chosen_period.min(buffer_frames);
    if prefill > 0 {
        let mut raw_buf: *mut u8 = null_mut();
        // SAFETY: `render_client` is valid; requesting `prefill <= buffer_frames`.
        let gb_hr = unsafe {
            ((*(*render_client).lp_vtbl).get_buffer)(render_client, prefill, &raw mut raw_buf)
        };
        if gb_hr < 0 {
            return false;
        }
        // SAFETY: balanced with `GetBuffer(prefill)`.
        let rb_hr = unsafe {
            ((*(*render_client).lp_vtbl).release_buffer)(
                render_client,
                prefill,
                AUDCLNT_BUFFERFLAGS_SILENT,
            )
        };
        if rb_hr < 0 {
            return false;
        }
    }
    // SAFETY: `client` is initialized, primed, and bound to `audio_event`.
    let start_hr = unsafe { ((*(*client).lp_vtbl).start)(client) };
    start_hr >= 0
}

fn try_activate_low_latency(source: &Arc<dyn PcmSource>) -> Option<ActivatedLowLatency> {
    let (client, chosen_period, dev_channels, dev_rate, dev_mask) =
        open_initialized_audio_client3()?;

    let mut buffer_frames = 0u32;
    // SAFETY: `client` is initialized.
    let buf_hr = unsafe { ((*(*client).lp_vtbl).get_buffer_size)(client, &raw mut buffer_frames) };
    // SAFETY: creating two auto-reset unsignaled Win32 event handles.
    let audio_event = unsafe { CreateEventW(null(), 0, 0, null()) };
    // SAFETY: creating auto-reset unsignaled wake event handle.
    let wake_event = unsafe { CreateEventW(null(), 0, 0, null()) };
    if buf_hr < 0 || buffer_frames == 0 || audio_event.is_null() || wake_event.is_null() {
        // SAFETY: releasing incomplete stream handles cleanly.
        unsafe { release_low_latency_raw(null_mut(), client, audio_event, wake_event) };
        return None;
    }

    // SAFETY: `client` is initialized with `AUDCLNT_STREAMFLAGS_EVENTCALLBACK`.
    let evt_hr = unsafe { ((*(*client).lp_vtbl).set_event_handle)(client, audio_event) };
    let mut render_client: *mut IAudioRenderClient = null_mut();
    // SAFETY: `client` is live; `IID_IAUDIO_RENDER_CLIENT` is static.
    let svc_hr = unsafe {
        ((*(*client).lp_vtbl).get_service)(
            client,
            &raw const IID_IAUDIO_RENDER_CLIENT,
            (&raw mut render_client).cast::<*mut c_void>(),
        )
    };
    if evt_hr < 0 || svc_hr < 0 || render_client.is_null() {
        // SAFETY: releasing handles on `SetEventHandle` / `GetService` failure.
        unsafe { release_low_latency_raw(render_client, client, audio_event, wake_event) };
        return None;
    }

    let dev_layout = crate::layout::negotiate_endpoint_layout(dev_channels, dev_mask);
    let Ok(mut engine) = Engine::new_with_layouts(
        Arc::clone(source),
        dev_rate,
        dev_channels,
        source.channel_layout(),
        dev_layout,
    ) else {
        // SAFETY: releasing stream resources if resampler/engine setup fails.
        unsafe { release_low_latency_raw(render_client, client, audio_event, wake_event) };
        return None;
    };
    engine.set_end_fade_enabled(true);

    if !prime_and_start_low_latency_stream(client, render_client, buffer_frames, chosen_period) {
        // SAFETY: cleanup on prefill or Start() failure.
        unsafe { release_low_latency_raw(render_client, client, audio_event, wake_event) };
        return None;
    }

    Some(ActivatedLowLatency {
        client,
        render_client,
        audio_event,
        wake_event,
        buffer_frames,
        period_frames: chosen_period,
        dev_rate,
        dev_channels,
        dev_ch_usize: usize::from(dev_channels),
        engine,
        last_cmd_seq: 0,
        last_cmd_version: 0,
    })
}

fn should_flush_low_latency(
    cmd_seq: u64,
    last_cmd_seq: u64,
    cmd_ver: u64,
    last_cmd_ver: u64,
    play_req: bool,
    engine_actively_playing: bool,
) -> bool {
    // Immediate Stop->Reset->Render on:
    // 1. New `play()` cue (`cmd_seq != last_cmd_seq && play_req`) so previously queued audio
    //    never overlaps a newly triggered playhead.
    // 2. Active `stop()` (`cmd_ver != last_cmd_ver && !play_req && engine_actively_playing`) so
    //    buffered audio stops within 1 hardware period instead of lingering ~20 ms.
    (play_req && cmd_seq != last_cmd_seq)
        || (!play_req && cmd_ver != last_cmd_ver && engine_actively_playing)
}

fn should_sync_low_latency_when_want_zero(
    want: u32,
    cmd_seq: u64,
    last_cmd_seq: u64,
    cmd_ver: u64,
    last_cmd_ver: u64,
) -> bool {
    want == 0 && (cmd_ver != last_cmd_ver || cmd_seq != last_cmd_seq)
}

fn tracked_spatial_enabled(options: Option<crate::OutputOptions>) -> bool {
    options.is_some_and(|o| o.effective_spatial_mode() != crate::SpatialMode::Off)
        && is_spatial_audio_enabled()
}

// Snapshot the OS mode once, before starting the stream. The wrapper and the
// notification baseline must describe the same endpoint state.
fn activate_selected_low_latency(
    raw_source: &Arc<dyn PcmSource>,
    options: Option<crate::OutputOptions>,
) -> Option<(ActivatedLowLatency, LowLatencyStreamInfo)> {
    let os_spatial = tracked_spatial_enabled(options);
    let (source, hlouis_spatial) = match options {
        Some(opts) => {
            crate::select_wasapi_fallback_source_with_kind(Arc::clone(raw_source), opts, || {
                os_spatial
            })
        }
        None => (Arc::clone(raw_source), false),
    };
    let act = try_activate_low_latency(&source)?;
    let info = LowLatencyStreamInfo {
        device_rate: act.dev_rate,
        device_channels: act.dev_channels,
        hlouis_spatial,
        os_spatial,
    };
    Some((act, info))
}

fn probe_default_endpoint_format_and_availability() -> Option<(u32, u16)> {
    let device = default_render_device()?;
    let client = activate_audio_client3(device);
    if client.is_null() {
        // SAFETY: releasing `device` when `IAudioClient3` is unavailable.
        unsafe { release_com(device) };
        return None;
    }

    let mut fmt_ptr: *mut WAVEFORMATEX = null_mut();
    // SAFETY: `client` is a live `IAudioClient3*`.
    let fmt_hr = unsafe { ((*(*client).lp_vtbl).get_mix_format)(client, &raw mut fmt_ptr) };
    let parsed = if fmt_hr >= 0 {
        parse_mix_format_f32(fmt_ptr)
    } else {
        None
    };

    let mut period_ok = false;
    if let Some((_ch, _rate, _mask)) = parsed {
        let (mut default_period, mut fundamental, mut min_period, mut max_period) =
            (0u32, 0u32, 0u32, 0u32);
        // SAFETY: `client` and `fmt_ptr` are valid until cleanup below.
        let per_hr = unsafe {
            ((*(*client).lp_vtbl).get_shared_mode_engine_period)(
                client,
                fmt_ptr,
                &raw mut default_period,
                &raw mut fundamental,
                &raw mut min_period,
                &raw mut max_period,
            )
        };
        period_ok = per_hr >= 0 && default_period > 0 && max_period >= min_period;
    }

    // SAFETY: releasing temporary COM probe handles without starting an audio stream.
    unsafe {
        if !fmt_ptr.is_null() {
            CoTaskMemFree(fmt_ptr.cast::<c_void>());
        }
        release_com(client);
        release_com(device);
    }
    if period_ok {
        parsed.map(|(ch, rate, _)| (rate, ch))
    } else {
        None
    }
}

fn recover_low_latency_stream(
    raw_source: &Arc<dyn PcmSource>,
    options: Option<crate::OutputOptions>,
    shared: &Arc<Shared>,
    stop: &AtomicBool,
    act: &mut ActivatedLowLatency,
) -> Option<LowLatencyStreamInfo> {
    shared.set_offline(true);
    // Recovery itself runs at normal priority and can probe on demand while using CPAL.
    let endpoint_changed = Arc::new(AtomicBool::new(false));
    let _guard = EndpointNotifyGuard::register(
        Arc::clone(&endpoint_changed),
        Arc::clone(&endpoint_changed),
        None,
    );
    let src_rate = raw_source.sample_rate().max(1);
    // SAFETY: release old client and clear `wake_event` on `Shared` before recreating.
    unsafe { close_low_latency_resources(act, shared) };
    match recover_with_backoff(
        stop,
        shared,
        || activate_selected_low_latency(raw_source, options),
        || endpoint_changed.swap(false, Ordering::AcqRel),
        |_| probe_default_endpoint_format_and_availability().is_some(),
        |err_flag| {
            let (fallback_source, hlouis_spatial) = match options {
                Some(opts) => crate::select_wasapi_fallback_source_with_kind(
                    Arc::clone(raw_source),
                    opts,
                    is_spatial_audio_enabled,
                ),
                None => (Arc::clone(raw_source), false),
            };
            let (stream, _) = crate::open_default_cpal_with_error_flag(
                fallback_source,
                hlouis_spatial,
                shared,
                err_flag,
            )?;
            shared.set_offline(false);
            Ok(stream)
        },
        sleep_interruptible,
    ) {
        RecoveryOutcome::Primary((reopened, info)) => {
            *act = reopened;
            shared.set_live_output_info(crate::OutputInfo {
                device_name: "Windows WASAPI Low-Latency".to_owned(),
                device_rate: act.dev_rate,
                device_channels: act.dev_channels,
                sample_format: "f32".to_owned(),
                source_rate: src_rate,
                resampling: src_rate != act.dev_rate,
                spatial_audio: info.hlouis_spatial,
            });
            shared.set_wake_event(act.wake_event as usize);
            shared.set_offline(false);
            Some(info)
        }
        RecoveryOutcome::Stopped => None,
    }
}

fn flush_idle_and_start(
    act: &mut ActivatedLowLatency,
    shared: &Shared,
    cmd_seq: u64,
    cmd_ver: u64,
    t0: Instant,
) -> bool {
    // SAFETY: `act.client` is a live `IAudioClient3*`; Stop -> Reset clears queued audio
    // before filling a fresh buffer and restarting the stream.
    let stop_hr = unsafe { ((*(*act.client).lp_vtbl).stop)(act.client) };
    if stop_hr < 0 {
        return false;
    }
    // SAFETY: `act.client` is stopped; Reset resets padding to 0.
    let reset_hr = unsafe { ((*(*act.client).lp_vtbl).reset)(act.client) };
    if reset_hr < 0 {
        return false;
    }
    let fill_frames = if shared.play_requested() {
        act.period_frames.saturating_mul(2)
    } else {
        act.period_frames
    }
    .min(act.buffer_frames);
    if fill_frames > 0 {
        let mut raw_buf: *mut u8 = null_mut();
        // SAFETY: `act.render_client` is live; padding is 0 after Reset, and fill_frames <= buffer_frames.
        let gb_hr = unsafe {
            ((*(*act.render_client).lp_vtbl).get_buffer)(
                act.render_client,
                fill_frames,
                &raw mut raw_buf,
            )
        };
        if gb_hr < 0 || raw_buf.is_null() {
            return false;
        }
        let sample_len = (fill_frames as usize).saturating_mul(act.dev_ch_usize);
        // SAFETY: WASAPI `GetBuffer` returns an `f32`-aligned float render buffer for IEEE float
        // mix formats covering `fill_frames * nChannels` floats.
        #[allow(clippy::cast_ptr_alignment)]
        let dst = unsafe { std::slice::from_raw_parts_mut(raw_buf.cast::<f32>(), sample_len) };
        let now = shared.now_ns();
        act.engine.render(shared, dst, now, 0);
        act.last_cmd_seq = cmd_seq;
        act.last_cmd_version = cmd_ver;
        // SAFETY: balanced with `GetBuffer(fill_frames)`.
        let rb_hr = unsafe {
            ((*(*act.render_client).lp_vtbl).release_buffer)(act.render_client, fill_frames, 0)
        };
        if rb_hr < 0 {
            return false;
        }
        let busy = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
        shared.record_callback(busy, u64::from(fill_frames));
    } else {
        act.last_cmd_seq = cmd_seq;
        act.last_cmd_version = cmd_ver;
    }
    // SAFETY: `act.client` has freshly rendered audio/silence and is ready to resume.
    let start_hr = unsafe { ((*(*act.client).lp_vtbl).start)(act.client) };
    start_hr >= 0
}

fn pump_low_latency_period(
    act: &mut ActivatedLowLatency,
    shared: &Shared,
    cmd_seq: u64,
    cmd_ver: u64,
    t0: Instant,
) -> bool {
    let mut padding = 0u32;
    // SAFETY: `act.client` is a live `IAudioClient3*`.
    let pad_hr =
        unsafe { ((*(*act.client).lp_vtbl).get_current_padding)(act.client, &raw mut padding) };
    if pad_hr < 0 {
        return true;
    }
    let avail = act.buffer_frames.saturating_sub(padding);
    let active = cmd_seq != act.last_cmd_seq || act.engine.is_actively_playing();
    // Zero-silence-backlog rule: when idle, cap queued silence at 1 minimum period; when
    // playing or starting playback, keep up to 2 periods queued for low latency with headroom.
    let target_queued = if active {
        act.period_frames.saturating_mul(2).min(act.buffer_frames)
    } else {
        act.period_frames.min(act.buffer_frames)
    };
    let want = target_queued.saturating_sub(padding).min(avail);
    let lat_ns = (u64::from(padding) * 1_000_000_000) / u64::from(act.dev_rate.max(1));
    if want == 0 {
        if should_sync_low_latency_when_want_zero(
            want,
            cmd_seq,
            act.last_cmd_seq,
            cmd_ver,
            act.last_cmd_version,
        ) {
            act.engine
                .sync_commands_and_publish(shared, shared.now_ns(), lat_ns);
            act.last_cmd_seq = cmd_seq;
            act.last_cmd_version = cmd_ver;
        }
        return false;
    }
    let mut raw_buf: *mut u8 = null_mut();
    // SAFETY: `act.render_client` is live; `want <= avail = buffer_frames - padding`.
    let gb_hr = unsafe {
        ((*(*act.render_client).lp_vtbl).get_buffer)(act.render_client, want, &raw mut raw_buf)
    };
    if gb_hr < 0 || raw_buf.is_null() {
        return true;
    }
    let sample_len = (want as usize).saturating_mul(act.dev_ch_usize);
    // SAFETY: WASAPI `GetBuffer` returns an `f32`-aligned float render buffer for
    // IEEE float mix formats covering `want * nChannels` floats.
    #[allow(clippy::cast_ptr_alignment)]
    let dst = unsafe { std::slice::from_raw_parts_mut(raw_buf.cast::<f32>(), sample_len) };
    let now = shared.now_ns();
    act.engine.render(shared, dst, now, lat_ns);
    act.last_cmd_seq = cmd_seq;
    act.last_cmd_version = cmd_ver;
    // SAFETY: balanced with `GetBuffer(want)`.
    let rb_hr =
        unsafe { ((*(*act.render_client).lp_vtbl).release_buffer)(act.render_client, want, 0) };
    let busy = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
    shared.record_callback(busy, u64::from(want));
    rb_hr < 0
}

const LOW_LATENCY_MAX_CONSECUTIVE_TIMEOUTS: u32 = SPATIAL_MAX_CONSECUTIVE_TIMEOUTS;

#[derive(Debug, PartialEq, Eq)]
enum LowLatencyWaitAction {
    AudioEvent,
    WakeEvent,
    Timeout,
    StreamLost,
}

fn should_recover_on_endpoint_change(
    options: Option<crate::OutputOptions>,
    cur_os_spatial: bool,
    cur_dev_rate: u32,
    cur_dev_channels: u16,
    now_os_spatial: bool,
    now_format: Option<(u32, u16)>,
) -> bool {
    let tracks_spatial = options.is_some_and(|o| {
        matches!(
            o.effective_spatial_mode(),
            crate::SpatialMode::Auto | crate::SpatialMode::System | crate::SpatialMode::HLouis
        )
    });
    if tracks_spatial && now_os_spatial != cur_os_spatial {
        return true;
    }
    matches!(now_format, Some((r, ch)) if r != cur_dev_rate || ch != cur_dev_channels)
}

fn classify_low_latency_wait(
    wait_res: u32,
    consecutive_timeouts: &mut u32,
    endpoint_spatial_or_format_changed: bool,
) -> LowLatencyWaitAction {
    if endpoint_spatial_or_format_changed {
        *consecutive_timeouts = 0;
        return LowLatencyWaitAction::StreamLost;
    }
    if wait_res == WAIT_OBJECT_0 {
        *consecutive_timeouts = 0;
        LowLatencyWaitAction::AudioEvent
    } else if wait_res == WAIT_OBJECT_0 + 1 {
        *consecutive_timeouts = 0;
        LowLatencyWaitAction::WakeEvent
    } else if wait_res == WAIT_TIMEOUT {
        *consecutive_timeouts = consecutive_timeouts.saturating_add(1);
        if *consecutive_timeouts >= LOW_LATENCY_MAX_CONSECUTIVE_TIMEOUTS {
            LowLatencyWaitAction::StreamLost
        } else {
            LowLatencyWaitAction::Timeout
        }
    } else {
        // `WAIT_FAILED` (0xFFFF_FFFF) or abandoned wait: NEVER busy-spin with 0ms sleep on a
        // `TIME_CRITICAL` thread; treat immediately as stream loss so recovery runs.
        LowLatencyWaitAction::StreamLost
    }
}

/// One parked normal-priority worker per standalone stream. COM notifications coalesce
/// in pending. Dropping a stream joins its worker before activating a new generation.
struct EndpointProbe {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl EndpointProbe {
    fn spawn(
        pending: Arc<AtomicBool>,
        changed: Arc<AtomicBool>,
        probe: impl Fn() -> bool + Send + 'static,
    ) -> Option<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("hlouis-wasapi-probe".into())
            .spawn(move || {
                let com = ComGuard::init_mta();
                while !stopping.load(Ordering::Acquire) {
                    if !pending.swap(false, Ordering::AcqRel) {
                        std::thread::park();
                    } else if com.is_err() || probe() {
                        // If COM startup failed, fail open on events rather than lose them.
                        changed.store(true, Ordering::Release);
                    }
                }
            })
            .ok()?;
        Some(Self {
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for EndpointProbe {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.handle.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

fn step_low_latency_wait(
    act: &mut ActivatedLowLatency,
    shared: &Shared,
    wait_res: u32,
    consecutive_timeouts: &mut u32,
    endpoint_changed: &AtomicBool,
) -> bool {
    let ep_spatial_or_fmt_changed = endpoint_changed.swap(false, Ordering::AcqRel);
    let t0 = Instant::now();
    match classify_low_latency_wait(wait_res, consecutive_timeouts, ep_spatial_or_fmt_changed) {
        LowLatencyWaitAction::StreamLost => true,
        LowLatencyWaitAction::AudioEvent
        | LowLatencyWaitAction::WakeEvent
        | LowLatencyWaitAction::Timeout => {
            let (cmd_seq, cmd_ver) = shared.command_seq_and_version();
            let play_req = shared.play_requested();
            if should_flush_low_latency(
                cmd_seq,
                act.last_cmd_seq,
                cmd_ver,
                act.last_cmd_version,
                play_req,
                act.engine.is_actively_playing(),
            ) {
                !flush_idle_and_start(act, shared, cmd_seq, cmd_ver, t0)
            } else {
                pump_low_latency_period(act, shared, cmd_seq, cmd_ver, t0)
            }
        }
    }
}

fn pump_low_latency_stream(
    act: &mut ActivatedLowLatency,
    shared: &Shared,
    stop: &AtomicBool,
    standalone: bool,
    info: LowLatencyStreamInfo,
    options: Option<crate::OutputOptions>,
) -> bool {
    let changed = Arc::new(AtomicBool::new(false));
    let _watch = standalone.then(|| {
        let pending = Arc::new(AtomicBool::new(false));
        let worker = EndpointProbe::spawn(Arc::clone(&pending), Arc::clone(&changed), move || {
            info.endpoint_changed(options)
        });
        let thread = worker
            .as_ref()
            .and_then(|w| w.handle.as_ref())
            .map(|h| h.thread().clone());
        let signal = if thread.is_some() {
            pending
        } else {
            Arc::clone(&changed)
        };
        let guard = EndpointNotifyGuard::register(signal, Arc::clone(&changed), thread);
        (guard, worker)
    });
    let mut timeouts = 0;
    let mut invalidated = false;
    set_pump_active(true);
    while !stop.load(Ordering::Acquire) {
        let handles = [act.audio_event, act.wake_event];
        // SAFETY: both handles are live events owned by act until loop exit.
        let waited = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, 100) };
        if stop.load(Ordering::Acquire) {
            break;
        }
        if step_low_latency_wait(act, shared, waited, &mut timeouts, &changed) {
            invalidated = true;
            break;
        }
    }
    set_pump_active(false);
    invalidated && !stop.load(Ordering::Acquire)
}

#[allow(clippy::needless_pass_by_value)]
fn run_low_latency_thread(
    raw_source: Arc<dyn PcmSource>,
    options: Option<crate::OutputOptions>,
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    fallback_error: Option<Arc<AtomicBool>>,
    init_tx: mpsc::SyncSender<Option<LowLatencyStreamInfo>>,
) {
    let Ok(_com) = ComGuard::init_mta() else {
        let _ = init_tx.send(None);
        return;
    };

    let Some((mut act, mut info)) = activate_selected_low_latency(&raw_source, options) else {
        let _ = init_tx.send(None);
        return;
    };
    shared.set_wake_event(act.wake_event as usize);
    if init_tx.send(Some(info)).is_err() {
        // SAFETY: caller dropped before receiving; release cleanly.
        unsafe { close_low_latency_resources(&mut act, &shared) };
        return;
    }

    while !stop.load(Ordering::Acquire) {
        // A spatial fallback is already watched by its normal-priority supervisor.
        let standalone = fallback_error.is_none();
        if !pump_low_latency_stream(&mut act, &shared, &stop, standalone, info, options) {
            break;
        }
        if let Some(ref flag) = fallback_error {
            // SAFETY: release owned resources before signaling spatial recovery.
            unsafe { close_low_latency_resources(&mut act, &shared) };
            flag.store(true, Ordering::Release);
            return;
        }
        let Some(reopened) =
            recover_low_latency_stream(&raw_source, options, &shared, &stop, &mut act)
        else {
            return;
        };
        info = reopened;
    }

    // SAFETY: stopping and releasing all COM/Win32 handles on the thread that created them.
    unsafe { close_low_latency_resources(&mut act, &shared) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    #[test]
    fn shared_wake_event_signaled_on_play_and_cleared_on_unregister() {
        let shared = Shared::new();
        // SAFETY: unnamed auto-reset unsignaled event handle created for test and closed below.
        let event = unsafe { CreateEventW(null(), 0, 0, null()) };
        assert!(!event.is_null());

        shared.set_wake_event(event as usize);
        shared.play(10, 200);
        // SAFETY: `event` is live and should be signaled immediately by `Shared::play`.
        let wait_signaled = unsafe { WaitForSingleObject(event, 0) };
        assert_eq!(wait_signaled, WAIT_OBJECT_0);

        // Clearing the wake handle prevents signaling after release.
        shared.set_wake_event(0);
        shared.play(20, 300);
        // SAFETY: auto-reset event was consumed by previous wait and must remain unsignaled.
        let wait_cleared = unsafe { WaitForSingleObject(event, 0) };
        assert_eq!(wait_cleared, WAIT_TIMEOUT);

        // SAFETY: closing test event handle after `set_wake_event(0)`.
        unsafe { CloseHandle(event) };
    }

    #[test]
    fn wasapi_low_latency_stream_opens_or_errors_cleanly_on_headless() {
        use crate::layout::ChannelLayout;
        use crate::source::LayoutPcmSource;
        use audio_cache::{AudioCache, AudioCacheConfig};

        let cfg = AudioCacheConfig::new(48_000, 2, 48_000, 1024 * 1024);
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("audio cache"));
        cache
            .put_block(0, vec![0i16; 65_536 * 2].into_boxed_slice())
            .expect("silent block");
        let source: Arc<dyn PcmSource> =
            Arc::new(LayoutPcmSource::new(cache, ChannelLayout::Stereo));
        let shared = Arc::new(Shared::new());

        if let Some((stream, info)) = WasapiLowLatencyStream::try_open(source, Arc::clone(&shared))
        {
            assert!(info.device_rate >= 8_000);
            assert!(info.device_channels >= 1);
            shared.play(0, 480);
            std::thread::sleep(Duration::from_millis(5));
            shared.stop();
            drop(stream);
        }
    }

    #[test]
    fn spatial_bed_candidates_cover_stereo_and_preserve_surround_while_excluding_mono() {
        let stereo_candidates = spatial_client_bed_candidates(ChannelLayout::Stereo);
        assert_eq!(
            stereo_candidates.first(),
            Some(&(ChannelLayout::Stereo, SPATIAL_BED_STEREO))
        );
        assert_eq!(stereo_candidates[1].0, ChannelLayout::Layout5Point1Side);
        assert_eq!(stereo_candidates[2].0, ChannelLayout::Layout5Point1);
        for &(_layout, objs) in stereo_candidates {
            assert_eq!(objs[0], SPATIAL_OBJ_FRONT_LEFT);
            assert_eq!(objs[1], SPATIAL_OBJ_FRONT_RIGHT);
        }
        assert_ne!(
            spatial_client_bed_candidates(ChannelLayout::Layout5Point1Side),
            []
        );
        assert_eq!(spatial_client_bed_candidates(ChannelLayout::Mono), []);
    }

    #[test]
    fn spatial_stream_wake_registration_and_release_clears_wake_handle() {
        use crate::layout::ChannelLayout;

        let shared = Shared::new();
        // SAFETY: dummy Win32 events for verifying wake registration and cleanup without COM.
        let dummy_event = unsafe { CreateEventW(null(), 0, 0, null()) };
        // SAFETY: auto-reset event registered as `wake_event` on `Shared`.
        let wake_event = unsafe { CreateEventW(null(), 0, 0, null()) };
        assert!(!dummy_event.is_null() && !wake_event.is_null());

        let cache = Arc::new(
            audio_cache::AudioCache::<i16>::new(audio_cache::AudioCacheConfig::new(
                48_000,
                2,
                48_000,
                1024 * 1024,
            ))
            .expect("cache"),
        );
        let src: Arc<dyn PcmSource> = Arc::new(crate::source::LayoutPcmSource::new(
            cache,
            ChannelLayout::Stereo,
        ));
        let engine =
            Engine::new_with_layouts(src, 48_000, 2, ChannelLayout::Stereo, ChannelLayout::Stereo)
                .expect("engine");
        let mut act = ActivatedSpatialStream {
            stream: null_mut(),
            event: dummy_event,
            wake_event,
            object_types: SPATIAL_BED_STEREO,
            dev_rate: 48_000,
            bed_layout: ChannelLayout::Stereo,
            max_frames: 480,
            engine,
        };
        let mut objects: [*mut ISpatialAudioObject; MAX_MIX_CHANNELS] =
            [null_mut(); MAX_MIX_CHANNELS];
        let event_raw = Mutex::new(dummy_event as usize);

        shared.set_wake_event(act.wake_event as usize);
        shared.play(0, 480);
        // SAFETY: `wake_event` is live and signaled by `Shared::play`.
        assert_eq!(unsafe { WaitForSingleObject(wake_event, 0) }, WAIT_OBJECT_0);

        // SAFETY: `act.stream` is null (guarded cleanly); `event_raw`, `shared`, and both events are cleared.
        unsafe { release_spatial_resources(&mut act, &mut objects, &event_raw, &shared) };
        assert!(act.event.is_null());
        assert!(act.wake_event.is_null());
        assert_eq!(*event_raw.lock().unwrap_or_else(PoisonError::into_inner), 0);
        shared.play(10, 480);
    }

    #[test]
    fn spatial_client_gate_rejects_max_dynamic_zero_even_with_surround_native_mask() {
        let oem_speaker_mask = spatial_object_mask(SPATIAL_BED_5POINT1_SIDE);
        assert!(!should_allow_spatial_client(0, 0, 0, oem_speaker_mask));
        assert!(!should_allow_spatial_client(0, 0, 128, 0));
        assert!(!should_allow_spatial_client(-1, 0, 128, oem_speaker_mask));
        assert!(!should_allow_spatial_client(0, -1, 128, oem_speaker_mask));
        assert!(should_allow_spatial_client(0, 0, 128, oem_speaker_mask));
    }

    #[test]
    fn recover_with_backoff_retries_primary_and_reenters_on_fallback_error() {
        // 1) Transient failure x3, then primary succeeds on 4th attempt with exponential backoff.
        let stop = AtomicBool::new(false);
        let mut primary_attempts = 0usize;
        let mut waits = Vec::new();
        let outcome = recover_with_backoff(
            &stop,
            &Shared::new(),
            || {
                primary_attempts += 1;
                if primary_attempts >= 4 {
                    Some(42u32)
                } else {
                    None
                }
            },
            || false,
            |()| true,
            |_| Err::<(), _>(crate::AudioOutError::NoDevice),
            |s, d| {
                waits.push(d);
                !s.load(Ordering::Acquire)
            },
        );
        assert_eq!(outcome, RecoveryOutcome::Primary(42));
        assert_eq!(primary_attempts, 4);
        assert_eq!(
            waits,
            vec![
                Duration::from_millis(20),
                Duration::from_millis(40),
                Duration::from_millis(80),
                Duration::from_millis(160),
            ]
        );

        // 2) Exhausted primary -> opens fallback -> fallback errors -> drops fallback and
        //    re-enters recovery until primary comes back on the next cycle.
        let stop2 = AtomicBool::new(false);
        let mut attempts2 = 0usize;
        let mut fb_polls = 0usize;
        let mut fb_opened = 0usize;
        let fb_err_ref: std::cell::RefCell<Option<Arc<AtomicBool>>> = std::cell::RefCell::new(None);
        let outcome2 = recover_with_backoff(
            &stop2,
            &Shared::new(),
            || {
                attempts2 += 1;
                if attempts2 == 7 { Some(77u32) } else { None }
            },
            || false,
            |()| true,
            |err_flag| {
                fb_opened += 1;
                *fb_err_ref.borrow_mut() = Some(Arc::clone(&err_flag));
                Ok::<(), crate::AudioOutError>(())
            },
            |s, _| {
                fb_polls += 1;
                if let Some(ref f) = *fb_err_ref.borrow()
                    && fb_polls >= 8
                {
                    f.store(true, Ordering::Release);
                }
                !s.load(Ordering::Acquire)
            },
        );
        assert_eq!(outcome2, RecoveryOutcome::Primary(77));
        assert_eq!(fb_opened, 1);

        // 3) Stop flag interrupts recovery cleanly without hanging.
        let stop4 = AtomicBool::new(true);
        let outcome4 = recover_with_backoff(
            &stop4,
            &Shared::new(),
            || None::<u32>,
            || false,
            |()| false,
            |_| Err::<(), _>(crate::AudioOutError::NoDevice),
            |s, _| !s.load(Ordering::Acquire),
        );
        assert_eq!(outcome4, RecoveryOutcome::Stopped);
    }

    #[test]
    fn w19_recovery_stops_clock_before_fallback_drop_and_through_failed_retry() {
        struct Watch<'a>(&'a Shared);
        impl Drop for Watch<'_> {
            fn drop(&mut self) {
                assert!(self.0.is_offline(), "fallback dropped while still online");
            }
        }

        for reprobe in [false, true] {
            let shared = Shared::new();
            shared.set_offline(true);
            let mut attempts = 0;
            let outcome = recover_with_backoff(
                &AtomicBool::new(false),
                &shared,
                || {
                    assert!(shared.is_offline(), "online during primary backoff");
                    attempts += 1;
                    if attempts == 7 {
                        shared.set_offline(false);
                        Some(())
                    } else {
                        None
                    }
                },
                || reprobe,
                |_| true,
                |err| {
                    shared.set_offline(false);
                    err.store(!reprobe, Ordering::Release);
                    Ok(Watch(&shared))
                },
                |_, delay| {
                    assert_ne!(delay, Duration::from_millis(25), "unexpected poll");
                    assert!(shared.is_offline());
                    true
                },
            );
            assert_eq!(outcome, RecoveryOutcome::Primary(()));
            assert!(!shared.is_offline());
        }
    }

    #[test]
    fn recover_drops_fallback_strictly_before_starting_primary_and_skips_idle_com_polling() {
        struct DropGuard(Arc<Mutex<Vec<&'static str>>>);
        impl Drop for DropGuard {
            fn drop(&mut self) {
                self.0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push("drop_fallback");
            }
        }
        let stop = AtomicBool::new(false);
        let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let mut primary_attempts = 0usize;
        let mut polls = 0usize;
        let notify = AtomicBool::new(false);
        let outcome = recover_with_backoff(
            &stop,
            &Shared::new(),
            || {
                primary_attempts += 1;
                if primary_attempts >= 6 {
                    events
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push("primary_start");
                    Some(99u32)
                } else {
                    None
                }
            },
            || notify.swap(false, Ordering::AcqRel),
            |_| true,
            |_err_flag| {
                events
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push("fallback_open");
                Ok::<_, crate::AudioOutError>(DropGuard(Arc::clone(&events)))
            },
            |s, _| {
                polls += 1;
                // Wait 40 fallback polls cleanly without any spurious COM primary probes before
                // an explicit endpoint notification arrives.
                if polls == 45 {
                    notify.store(true, Ordering::Release);
                }
                !s.load(Ordering::Acquire)
            },
        );
        assert_eq!(outcome, RecoveryOutcome::Primary(99));
        assert_eq!(
            primary_attempts, 6,
            "fallback must NOT poll COM when no endpoint notification fired"
        );
        let log = events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert_eq!(log, vec!["fallback_open", "drop_fallback", "primary_start"]);
    }

    #[test]
    fn spatial_consecutive_wait_timeouts_signal_stream_loss() {
        let mut timeouts = 0u32;
        for _ in 0..(SPATIAL_MAX_CONSECUTIVE_TIMEOUTS - 1) {
            assert_eq!(
                classify_spatial_wait(WAIT_TIMEOUT, &mut timeouts),
                SpatialWaitAction::Timeout { lost: false }
            );
        }
        assert_eq!(
            classify_spatial_wait(WAIT_TIMEOUT, &mut timeouts),
            SpatialWaitAction::Timeout { lost: true }
        );
        assert_eq!(
            classify_spatial_wait(WAIT_OBJECT_0, &mut timeouts),
            SpatialWaitAction::Pump
        );
        assert_eq!(timeouts, 0);
    }

    #[test]
    fn low_latency_cmd_version_flushes_on_play_or_stop_and_syncs_set_end_when_want_zero() {
        // Active `play` cue restart (`cmd_seq != last_cmd_seq`) must flush queued old PCM even if active.
        assert!(should_flush_low_latency(2, 1, 5, 4, true, true));
        // Active `stop` (`!play_req`, version advanced while playing) must flush queued tail immediately.
        assert!(should_flush_low_latency(2, 2, 6, 5, false, true));
        // `set_end()` (`play_req`, `cmd_seq == last_cmd_seq`, `cmd_ver != last_cmd_ver`) must NOT flush queued audio,
        // yet MUST trigger command sync even when `want == 0`.
        assert!(!should_flush_low_latency(2, 2, 7, 5, true, true));
        assert!(should_sync_low_latency_when_want_zero(0, 2, 2, 7, 5));
        assert!(!should_sync_low_latency_when_want_zero(0, 2, 2, 5, 5));
    }

    #[test]
    fn dynamic_fallback_source_reevaluation_drops_spatial_wrapper_when_spatial_turns_off() {
        use crate::layout::ChannelLayout;
        use crate::source::LayoutPcmSource;
        use audio_cache::{AudioCache, AudioCacheConfig};

        let mut cfg = AudioCacheConfig::new(48_000, 2, 16, 1 << 20);
        cfg.block_frames = 16;
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));
        let raw: Arc<dyn PcmSource> = Arc::new(LayoutPcmSource::new(cache, ChannelLayout::Stereo));

        let sys_opts = crate::OutputOptions::from_mode(crate::SpatialMode::System);
        let on = crate::select_wasapi_fallback_source(Arc::clone(&raw), sys_opts, || true);
        let off = crate::select_wasapi_fallback_source(Arc::clone(&raw), sys_opts, || false);
        assert!(Arc::ptr_eq(&off, &raw));
        assert!(!Arc::ptr_eq(&on, &raw));

        let auto_opts = crate::OutputOptions::from_mode(crate::SpatialMode::Auto);
        let auto_hlouis =
            crate::select_wasapi_fallback_source(Arc::clone(&raw), auto_opts, || false);
        assert!(!Arc::ptr_eq(&auto_hlouis, &raw));
    }

    #[test]
    fn w14_p2_spatial_period_ns_uses_actual_pass_frames_not_max_frames() {
        assert_eq!(spatial_period_ns(240, 48_000), 5_000_000);
        assert_eq!(spatial_period_ns(480, 48_000), 10_000_000);
    }

    #[test]
    fn w19_t09_normal_worker_probes_only_after_a_notification() {
        let pending = Arc::new(AtomicBool::new(false));
        let changed = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let worker = EndpointProbe::spawn(Arc::clone(&pending), Arc::clone(&changed), move || {
            tx.send(std::thread::current().id()).expect("receiver");
            true
        })
        .expect("probe thread");
        let handle = worker.handle.as_ref().expect("worker").thread();
        let obj = IMMNotificationClient {
            lp_vtbl: &raw const IMM_NOTIFICATION_CLIENT_VTBL,
            ref_count: AtomicU32::new(1),
            spatial_reprobe: pending,
            default_changed: Arc::new(AtomicBool::new(false)),
            render_id: AtomicU64::new(0),
            probe: Some(handle.clone()),
        };
        assert!(rx.try_recv().is_err());
        obj.request_probe();
        let probed = rx.recv_timeout(Duration::from_secs(2)).expect("probe");
        assert_eq!(probed, handle.id());
        assert_ne!(probed, std::thread::current().id());
        drop(worker);
        assert!(changed.load(Ordering::Acquire));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn w19_t09_supervisor_reopens_fallback_on_verified_format_change() {
        assert_eq!(
            step_spatial_fallback_poll(
                &AtomicBool::new(false),
                &AtomicBool::new(false),
                &AtomicBool::new(true),
                &AtomicBool::new(false),
                || false,
                || true,
            ),
            SpatialFallbackPollAction::ReopenFallback
        );
    }

    #[test]
    fn w19_t09_property_notifications_track_only_the_current_render_endpoint() {
        let mut obj = IMMNotificationClient {
            lp_vtbl: &raw const IMM_NOTIFICATION_CLIENT_VTBL,
            ref_count: AtomicU32::new(1),
            spatial_reprobe: Arc::new(AtomicBool::new(false)),
            default_changed: Arc::new(AtomicBool::new(false)),
            render_id: AtomicU64::new(0),
            probe: None,
        };
        let a = [65u16, 0];
        let b = [66u16, 0];
        let key = PropertyKey {
            fmtid: IID_IUNKNOWN,
            pid: 1,
        };
        for (current, other) in [(a, b), (b, a)] {
            // SAFETY: obj and both NUL-terminated strings are live for each synchronous call.
            unsafe {
                notif_on_default_device_changed(
                    &raw mut obj,
                    E_RENDER,
                    E_CONSOLE,
                    current.as_ptr(),
                );
                assert!(obj.default_changed.swap(false, Ordering::AcqRel));
                assert!(obj.spatial_reprobe.swap(false, Ordering::AcqRel));
                notif_on_property_value_changed(&raw mut obj, other.as_ptr(), key);
                assert!(!obj.spatial_reprobe.load(Ordering::Acquire));
                notif_on_property_value_changed(&raw mut obj, current.as_ptr(), key);
                assert!(obj.spatial_reprobe.swap(false, Ordering::AcqRel));
            }
        }
    }

    #[test]
    fn h15_01_low_latency_wait_handles_timeouts_wait_failed_and_endpoint_changes() {
        let mut timeouts = 0u32;
        for _ in 0..(LOW_LATENCY_MAX_CONSECUTIVE_TIMEOUTS - 1) {
            assert_eq!(
                classify_low_latency_wait(WAIT_TIMEOUT, &mut timeouts, false),
                LowLatencyWaitAction::Timeout
            );
        }
        assert_eq!(
            classify_low_latency_wait(WAIT_TIMEOUT, &mut timeouts, false),
            LowLatencyWaitAction::StreamLost
        );
        // Normal event resets consecutive timeouts.
        assert_eq!(
            classify_low_latency_wait(WAIT_OBJECT_0, &mut timeouts, false),
            LowLatencyWaitAction::AudioEvent
        );
        assert_eq!(timeouts, 0);

        // WAIT_FAILED (0xFFFF_FFFF) NEVER returns Timeout/continue; it triggers immediate loss!
        assert_eq!(
            classify_low_latency_wait(0xFFFF_FFFF, &mut timeouts, false),
            LowLatencyWaitAction::StreamLost
        );

        // Endpoint spatial/format transition triggers immediate StreamLost recovery.
        assert_eq!(
            classify_low_latency_wait(WAIT_OBJECT_0, &mut timeouts, true),
            LowLatencyWaitAction::StreamLost
        );

        // Dolby Atmos / Windows Sonic toggling under Auto/System/HLouis recovers, whereas
        // unrelated endpoint notifications with unchanged spatial/format do not.
        for mode in [
            crate::SpatialMode::Auto,
            crate::SpatialMode::System,
            crate::SpatialMode::HLouis,
        ] {
            let opts = Some(crate::OutputOptions::from_mode(mode));
            assert!(should_recover_on_endpoint_change(
                opts,
                false,
                48_000,
                2,
                true,
                Some((48_000, 2)),
            ));
            assert!(!should_recover_on_endpoint_change(
                opts,
                false,
                48_000,
                2,
                false,
                Some((48_000, 2)),
            ));
        }
        assert!(!should_recover_on_endpoint_change(
            Some(crate::OutputOptions::from_mode(crate::SpatialMode::Off)),
            false,
            48_000,
            2,
            true,
            Some((48_000, 2)),
        ));
        assert!(should_recover_on_endpoint_change(
            None,
            false,
            48_000,
            2,
            false,
            Some((96_000, 2)),
        ));
    }

    #[test]
    fn h15_02_51_source_selects_6_object_static_bed_when_supported_else_falls_back_to_stereo() {
        let levels = crate::layout::DownmixLevels::default();
        let mask_51_side = spatial_object_mask(SPATIAL_BED_5POINT1_SIDE);
        let sel_6obj = choose_spatial_bed_and_source(
            ChannelLayout::Layout5Point1Side,
            levels,
            mask_51_side,
            128,
            crate::SURROUND_SPATIAL_BED_GAIN,
        )
        .expect("6-object static bed");
        assert_eq!(sel_6obj.bed_layout, ChannelLayout::Layout5Point1Side);
        assert_eq!(sel_6obj.object_types.len(), 6);
        assert!(!sel_6obj.use_surround_downmix);
        assert!(
            (sel_6obj.bed_gain
                - crate::layout::spatial_bed_gain_for_client(
                    ChannelLayout::Layout5Point1Side,
                    levels,
                    128
                ))
            .abs()
                < 1e-6
        );

        let stereo_only_mask = spatial_object_mask(SPATIAL_BED_STEREO);
        let sel_fallback = choose_spatial_bed_and_source(
            ChannelLayout::Layout5Point1Side,
            levels,
            stereo_only_mask,
            128,
            crate::SURROUND_SPATIAL_BED_GAIN,
        )
        .expect("stereo bed fallback");
        assert_eq!(sel_fallback.bed_layout, ChannelLayout::Stereo);
        assert_eq!(sel_fallback.object_types, SPATIAL_BED_STEREO);
        assert!(sel_fallback.use_surround_downmix);
        assert!((sel_fallback.bed_gain - crate::SURROUND_SPATIAL_BED_GAIN).abs() < 1e-6);
    }

    #[test]
    fn h15_03_recover_keeps_fallback_uninterrupted_when_unrelated_probe_finds_no_primary() {
        struct TrackedFallback(Arc<Mutex<Vec<&'static str>>>);
        impl Drop for TrackedFallback {
            fn drop(&mut self) {
                self.0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push("drop_fallback");
            }
        }
        let stop = AtomicBool::new(false);
        let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let mut attempts = 0usize;
        let mut polls = 0usize;
        let notify = AtomicBool::new(false);
        let available = AtomicBool::new(false);

        let outcome = recover_with_backoff(
            &stop,
            &Shared::new(),
            || {
                attempts += 1;
                if available.load(Ordering::Acquire) {
                    events
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push("primary_start");
                    Some(123u32)
                } else {
                    None
                }
            },
            || notify.swap(false, Ordering::AcqRel),
            |_| {
                events
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push("probe_avail");
                available.load(Ordering::Acquire)
            },
            |_| {
                events
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push("fallback_open");
                Ok::<_, crate::AudioOutError>(TrackedFallback(Arc::clone(&events)))
            },
            |s, _| {
                polls += 1;
                if matches!(polls, 10 | 20 | 30) {
                    // Unrelated mic/BT property events while primary is still unavailable.
                    notify.store(true, Ordering::Release);
                } else if polls == 40 {
                    available.store(true, Ordering::Release);
                    notify.store(true, Ordering::Release);
                }
                !s.load(Ordering::Acquire)
            },
        );
        assert_eq!(outcome, RecoveryOutcome::Primary(123));
        assert_eq!(attempts, 6);
        let log = events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert_eq!(
            log,
            vec![
                "fallback_open",
                "probe_avail",
                "probe_avail",
                "probe_avail",
                "probe_avail",
                "drop_fallback",
                "primary_start",
            ],
            "fallback must stay open and uninterrupted across unavailable property probes"
        );
    }

    #[test]
    fn opus29_spatial_fallback_supervisor_promotes_on_off_to_on_transition() {
        let stop = AtomicBool::new(false);
        let fallback_err = AtomicBool::new(false);
        let spatial_reprobe = AtomicBool::new(false);
        let default_changed = AtomicBool::new(false);
        let mut spatial_on = false;
        let mut probe_calls = 0usize;

        // 1) Idle fallback ticks do not probe COM or churn the fallback stream.
        assert_eq!(
            step_spatial_fallback_poll(
                &stop,
                &fallback_err,
                &spatial_reprobe,
                &default_changed,
                || {
                    probe_calls += 1;
                    spatial_on
                },
                || false,
            ),
            SpatialFallbackPollAction::Continue
        );
        assert_eq!(probe_calls, 0);

        // 2) Unrelated property notification while Spatial is still OFF stays in fallback.
        spatial_reprobe.store(true, Ordering::Release);
        assert_eq!(
            step_spatial_fallback_poll(
                &stop,
                &fallback_err,
                &spatial_reprobe,
                &default_changed,
                || {
                    probe_calls += 1;
                    spatial_on
                },
                || false,
            ),
            SpatialFallbackPollAction::Continue
        );
        assert_eq!(probe_calls, 1);

        // 3) Default device change while Spatial is OFF reopens fallback cleanly.
        default_changed.store(true, Ordering::Release);
        assert_eq!(
            step_spatial_fallback_poll(
                &stop,
                &fallback_err,
                &spatial_reprobe,
                &default_changed,
                || {
                    probe_calls += 1;
                    spatial_on
                },
                || false,
            ),
            SpatialFallbackPollAction::ReopenFallback
        );

        // 4) Windows Spatial Sound transitions OFF -> ON (`reprobe` or inner `fallback_err`
        //    from `WasapiLowLatencyStream`): supervisor promotes live to `ISpatialAudioClient`.
        spatial_on = true;
        fallback_err.store(true, Ordering::Release);
        assert_eq!(
            step_spatial_fallback_poll(
                &stop,
                &fallback_err,
                &spatial_reprobe,
                &default_changed,
                || {
                    probe_calls += 1;
                    spatial_on
                },
                || false,
            ),
            SpatialFallbackPollAction::PromoteToPrimary
        );

        // 5) Stop always takes priority cleanly.
        stop.store(true, Ordering::Release);
        assert_eq!(
            step_spatial_fallback_poll(
                &stop,
                &fallback_err,
                &spatial_reprobe,
                &default_changed,
                || true,
                || false,
            ),
            SpatialFallbackPollAction::Stopped
        );
    }

    #[test]
    fn w19_t20_primary_reprobe_switches_directly_to_fallback_without_timeout() {
        let stop = AtomicBool::new(false);
        let spatial_reprobe = AtomicBool::new(false);
        let default_changed = AtomicBool::new(false);
        let mut timeouts = 0u32;
        let mut probe_calls = 0usize;

        // 1) Steady-state audio pump never probes COM.
        assert_eq!(
            step_spatial_primary_poll(
                &stop,
                &spatial_reprobe,
                &default_changed,
                WAIT_OBJECT_0,
                &mut timeouts,
                || {
                    probe_calls += 1;
                    true
                },
            ),
            SpatialPrimaryPollAction::Pump
        );
        assert_eq!(probe_calls, 0);

        // 2) Unrelated endpoint notification while Spatial Sound stays ON keeps pumping.
        spatial_reprobe.store(true, Ordering::Release);
        assert_eq!(
            step_spatial_primary_poll(
                &stop,
                &spatial_reprobe,
                &default_changed,
                WAIT_OBJECT_0,
                &mut timeouts,
                || {
                    probe_calls += 1;
                    true
                },
            ),
            SpatialPrimaryPollAction::Pump
        );
        assert_eq!(probe_calls, 1);
        assert!(!spatial_reprobe.load(Ordering::Acquire));

        // 3) Spatial Sound toggled ON -> OFF: immediate SwitchToFallback on the very first
        //    WAIT_TIMEOUT (zero 500 ms consecutive-timeout stall!).
        spatial_reprobe.store(true, Ordering::Release);
        assert_eq!(
            step_spatial_primary_poll(
                &stop,
                &spatial_reprobe,
                &default_changed,
                WAIT_TIMEOUT,
                &mut timeouts,
                || {
                    probe_calls += 1;
                    false
                },
            ),
            SpatialPrimaryPollAction::SwitchToFallback
        );
        assert_eq!(probe_calls, 2);
        assert_eq!(timeouts, 0);
        assert!(!spatial_reprobe.load(Ordering::Acquire));

        // 4) Default device change to a non-Spatial device switches directly to fallback,
        //    whereas a Spatial-capable new default triggers RecoverPrimary.
        default_changed.store(true, Ordering::Release);
        assert_eq!(
            step_spatial_primary_poll(
                &stop,
                &spatial_reprobe,
                &default_changed,
                WAIT_OBJECT_0,
                &mut timeouts,
                || false,
            ),
            SpatialPrimaryPollAction::SwitchToFallback
        );
        default_changed.store(true, Ordering::Release);
        assert_eq!(
            step_spatial_primary_poll(
                &stop,
                &spatial_reprobe,
                &default_changed,
                WAIT_OBJECT_0,
                &mut timeouts,
                || true,
            ),
            SpatialPrimaryPollAction::RecoverPrimary
        );
    }

    #[test]
    fn w19_t20_primary_direct_fallback_skips_recover_backoff_and_falls_back_on_error() {
        let stop = AtomicBool::new(false);
        let shared = Shared::new();
        let mut backend: Option<&'static str> = Some("primary");
        let mut log: Vec<&'static str> = Vec::new();
        let mut recover_calls = 0usize;
        let alive = apply_spatial_primary_loss(
            &mut log,
            true,
            &stop,
            &shared,
            &mut backend,
            |events, old| {
                assert_eq!(old, "primary");
                assert!(
                    shared.is_offline(),
                    "shared must be offline before releasing primary"
                );
                events.push("release_primary");
            },
            |events| {
                events.push("open_fallback");
                shared.set_offline(false);
                Some("fallback")
            },
            |events| {
                recover_calls += 1;
                events.push("recover_primary");
                Some("primary_reopened")
            },
            std::convert::identity,
            std::convert::identity,
        );
        assert!(alive);
        assert_eq!(backend, Some("fallback"));
        assert_eq!(recover_calls, 0);
        assert!(!shared.is_offline());
        assert_eq!(log, vec!["release_primary", "open_fallback"]);

        // If direct fallback open fails (e.g. no audio device), falls back to recover_primary.
        let mut backend2: Option<&'static str> = Some("primary");
        let mut log2: Vec<&'static str> = Vec::new();
        let alive2 = apply_spatial_primary_loss(
            &mut log2,
            true,
            &stop,
            &shared,
            &mut backend2,
            |events, _| events.push("release_primary"),
            |events| {
                events.push("open_fallback_err");
                None::<&'static str>
            },
            |events| {
                events.push("recover_primary");
                Some("primary_reopened")
            },
            std::convert::identity,
            std::convert::identity,
        );
        assert!(alive2);
        assert_eq!(backend2, Some("primary_reopened"));
        assert_eq!(
            log2,
            vec!["release_primary", "open_fallback_err", "recover_primary"]
        );
    }

    #[test]
    fn w19_t20_promote_and_reopen_fallback_mark_shared_offline_before_dropping_stream() {
        struct DropObserver {
            shared: Arc<Shared>,
            was_offline_on_drop: Arc<AtomicBool>,
        }
        impl Drop for DropObserver {
            fn drop(&mut self) {
                self.was_offline_on_drop
                    .store(self.shared.is_offline(), Ordering::Release);
            }
        }

        for action in [
            SpatialFallbackPollAction::PromoteToPrimary,
            SpatialFallbackPollAction::ReopenFallback,
        ] {
            let shared = Arc::new(Shared::new());
            shared.set_offline(false);
            let offline_on_drop = Arc::new(AtomicBool::new(false));
            let mut backend = Some(DropObserver {
                shared: Arc::clone(&shared),
                was_offline_on_drop: Arc::clone(&offline_on_drop),
            });
            let mut ctx = ();
            let alive = apply_spatial_fallback_transition(
                &mut ctx,
                action,
                &shared,
                &mut backend,
                |()| {
                    assert!(
                        shared.is_offline(),
                        "shared must remain offline while activating primary"
                    );
                    shared.set_offline(false);
                    Some(DropObserver {
                        shared: Arc::clone(&shared),
                        was_offline_on_drop: Arc::new(AtomicBool::new(false)),
                    })
                },
                |()| {
                    assert!(
                        shared.is_offline(),
                        "shared must remain offline while reopening fallback"
                    );
                    shared.set_offline(false);
                    Some(DropObserver {
                        shared: Arc::clone(&shared),
                        was_offline_on_drop: Arc::new(AtomicBool::new(false)),
                    })
                },
                |()| None,
                std::convert::identity,
                std::convert::identity,
            );
            assert!(alive);
            assert!(
                offline_on_drop.load(Ordering::Acquire),
                "shared.set_offline(true) must happen strictly BEFORE dropping old stream"
            );
            assert!(!shared.is_offline());
            assert!(backend.is_some());
        }
    }
}
