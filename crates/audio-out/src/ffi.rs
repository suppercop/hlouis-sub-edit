//! The only `unsafe` in this crate:
//! - Process / thread CPU accounting for latency & CPU reports.
//! - Querying the default WASAPI render endpoint's `WAVEFORMATEXTENSIBLE::dwChannelMask`.
//! - Windows Spatial Audio (`ISpatialAudioClient`) rendering for surround sources (Windows Sonic /
//!   Dolby Atmos) with graceful fallback to standard WASAPI.

use crate::engine::{Engine, Shared};
use crate::layout::{
    MAX_MIX_CHANNELS, SpatialAudioDecision, select_spatial_bed_with_dynamic_count,
};
use crate::source::PcmSource;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::Media::Audio::{WAVEFORMATEX, WAVEFORMATEXTENSIBLE};
use windows_sys::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetCurrentThread, GetProcessTimes, SetEvent,
    WaitForSingleObject,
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
const AUDIO_CATEGORY_MEDIA: i32 = 11;
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;
const VT_BLOB: u16 = 65;
const RPC_E_CHANGED_MODE: HRESULT = 0x8001_0106_u32.cast_signed();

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

#[repr(C)]
struct IUnknownVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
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

struct ComGuard {
    should_uninit: bool,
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

/// Active Windows Spatial Audio (`ISpatialAudioClient`) render stream running on a dedicated
/// event-driven thread.
pub(crate) struct SpatialAudioStream {
    stop: Arc<AtomicBool>,
    event_raw: usize,
    thread: Option<JoinHandle<()>>,
}

pub(crate) struct SpatialStreamInfo {
    pub device_rate: u32,
    pub device_channels: u16,
}

impl SpatialAudioStream {
    /// Attempts to open a Windows Spatial Audio static-bed stream for `source`.
    ///
    /// Returns `None` cleanly whenever Windows Sonic / Dolby Atmos is disabled in Windows Sound
    /// settings, the source is not surround, or the spatial audio API rejects activation, so the
    /// caller can fall back to standard WASAPI (`cpal`).
    pub(crate) fn try_open(
        source: Arc<dyn PcmSource>,
        shared: Arc<Shared>,
    ) -> Option<(Self, SpatialStreamInfo)> {
        let src_layout = source.channel_layout();
        if !src_layout.is_surround() {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let (init_tx, init_rx) = mpsc::sync_channel::<Option<(usize, SpatialStreamInfo)>>(1);

        let thread = std::thread::Builder::new()
            .name("hlouis-spatial-audio".into())
            .spawn(move || {
                run_spatial_thread(source, shared, stop_thread, init_tx);
            })
            .ok()?;

        if let Ok(Some((event_raw, info))) = init_rx.recv() {
            Some((
                Self {
                    stop,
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
        if self.event_raw != 0 {
            // SAFETY: `event_raw` is a live Win32 event `HANDLE` closed only after the render
            // thread exits (below), so signaling it wakes `WaitForSingleObject` safely.
            unsafe { SetEvent(self.event_raw as HANDLE) };
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

// Thread entry point: it owns its Arcs / sender for the whole render loop, so by-value is intended.
#[allow(clippy::too_many_lines, clippy::needless_pass_by_value)]
fn run_spatial_thread(
    source: Arc<dyn PcmSource>,
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    init_tx: mpsc::SyncSender<Option<(usize, SpatialStreamInfo)>>,
) {
    let Ok(_com) = ComGuard::init_mta() else {
        let _ = init_tx.send(None);
        return;
    };

    let Some(device) = default_render_device() else {
        let _ = init_tx.send(None);
        return;
    };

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
        let _ = init_tx.send(None);
        return;
    }

    // Check if Windows spatial audio (Windows Sonic / Dolby Atmos) is actually enabled on this
    // endpoint. `IsSpatialAudioStreamAvailable` can return S_OK even when Spatial Sound is OFF;
    // `GetMaxDynamicObjectCount` returns 0 when Spatial Sound is OFF in Windows Settings.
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
        let _ = init_tx.send(None);
        return;
    }

    let mut max_dynamic = 0u32;
    // SAFETY: `client` is live; `max_dynamic` is a writable stack local.
    let dyn_hr = unsafe {
        ((*(*client).lp_vtbl).get_max_dynamic_object_count)(client, &raw mut max_dynamic)
    };
    if dyn_hr < 0 || max_dynamic == 0 {
        // SAFETY: releasing `client` when Windows Spatial Sound is disabled.
        unsafe { release_com(client) };
        let _ = init_tx.send(None);
        return;
    }

    let mut native_mask = 0u32;
    // SAFETY: `client` is live; `native_mask` is a writable local.
    let mask_hr = unsafe {
        ((*(*client).lp_vtbl).get_native_static_object_type_mask)(client, &raw mut native_mask)
    };
    if mask_hr < 0 {
        // SAFETY: releasing `client` on error.
        unsafe { release_com(client) };
        let _ = init_tx.send(None);
        return;
    }

    let src_layout = source.channel_layout();
    let SpatialAudioDecision::UseSpatial {
        bed_layout,
        object_types,
        object_mask,
    } = select_spatial_bed_with_dynamic_count(src_layout, true, native_mask, max_dynamic)
    else {
        // SAFETY: releasing `client` when bed selection falls back.
        unsafe { release_com(client) };
        let _ = init_tx.send(None);
        return;
    };

    let Some(obj_fmt) = query_preferred_f32_object_format(client) else {
        // SAFETY: releasing `client` when no mono f32 object format is available.
        unsafe { release_com(client) };
        let _ = init_tx.send(None);
        return;
    };

    let mut max_frames = 0u32;
    // SAFETY: `client` is live; `obj_fmt` is a valid `WAVEFORMATEX` local.
    let max_hr = unsafe {
        ((*(*client).lp_vtbl).get_max_frame_count)(client, &raw const obj_fmt, &raw mut max_frames)
    };
    if max_hr < 0 || max_frames == 0 {
        // SAFETY: releasing `client` on error.
        unsafe { release_com(client) };
        let _ = init_tx.send(None);
        return;
    }

    // SAFETY: creates an unnamed auto-reset unsignaled Win32 event handle.
    let event = unsafe { CreateEventW(null(), 0, 0, null()) };
    if event.is_null() {
        // SAFETY: releasing `client` on event creation failure.
        unsafe { release_com(client) };
        let _ = init_tx.send(None);
        return;
    }

    let mut params = SpatialAudioObjectRenderStreamActivationParams {
        object_format: &raw const obj_fmt,
        static_object_type_mask: object_mask,
        min_dynamic_object_count: 0,
        max_dynamic_object_count: 0,
        category: AUDIO_CATEGORY_MEDIA,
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
    // SAFETY: `client` is live; `prop` points to `params` (and `obj_fmt`) which live across the
    // synchronous `ActivateSpatialAudioStream` call.
    let act_hr = unsafe {
        ((*(*client).lp_vtbl).activate_spatial_audio_stream)(
            client,
            &raw const prop,
            &raw const IID_ISPATIAL_AUDIO_OBJECT_RENDER_STREAM,
            (&raw mut stream).cast::<*mut c_void>(),
        )
    };
    // SAFETY: `client` is no longer needed once the stream is activated.
    unsafe { release_com(client) };
    if act_hr < 0 || stream.is_null() {
        // SAFETY: closing `event` handle on activation failure.
        unsafe { CloseHandle(event) };
        let _ = init_tx.send(None);
        return;
    }

    let dev_rate = obj_fmt.nSamplesPerSec.max(1);
    let bed_ch = bed_layout.channels();
    // Apply the same `libswresample` (`rematrix_maxval = 1.0`) normalization scale that stereo
    // downmix uses so Windows Sonic / Dolby Atmos matches Spatial OFF and Aegisub loudness.
    let spatial_bed_gain = crate::layout::stereo_downmix_norm(src_layout, source.downmix_levels());
    let Ok(mut engine) = Engine::new_with_layouts(source, dev_rate, bed_ch, src_layout, bed_layout)
    else {
        // SAFETY: releasing `stream` and closing `event` on engine init failure.
        unsafe {
            release_com(stream);
            CloseHandle(event);
        }
        let _ = init_tx.send(None);
        return;
    };

    // SAFETY: `stream` is a live `ISpatialAudioObjectRenderStream*`.
    let start_hr = unsafe { ((*(*stream).lp_vtbl).start)(stream) };
    if start_hr < 0 {
        // SAFETY: releasing `stream` and closing `event` on start failure.
        unsafe {
            release_com(stream);
            CloseHandle(event);
        }
        let _ = init_tx.send(None);
        return;
    }

    let bed_ch_usize = usize::from(bed_ch);
    let mut interleaved = vec![0.0f32; (max_frames as usize).saturating_mul(bed_ch_usize)];
    let period_ns = (u64::from(max_frames) * 1_000_000_000) / u64::from(dev_rate);

    let info = SpatialStreamInfo {
        device_rate: dev_rate,
        device_channels: bed_ch,
    };
    if init_tx.send(Some((event as usize, info))).is_err() {
        // SAFETY: caller dropped before receiving; stop and release cleanly.
        unsafe {
            let _ = ((*(*stream).lp_vtbl).stop)(stream);
            release_com(stream);
            CloseHandle(event);
        }
        return;
    }

    // Keep static `ISpatialAudioObject` COM instances alive across passes so the spatializer
    // does not tear down and re-ramp objects every 10 ms (which causes loudness loss and L/R
    // channel imbalance). Only re-activate if `GetBuffer` reports resource invalidation.
    let mut active_objects: [*mut ISpatialAudioObject; MAX_MIX_CHANNELS] =
        [null_mut(); MAX_MIX_CHANNELS];

    while !stop.load(Ordering::Acquire) {
        // SAFETY: `event` is a live Win32 event handle owned by this thread until exit.
        let wait_res = unsafe { WaitForSingleObject(event, 100) };
        if stop.load(Ordering::Acquire) {
            break;
        }
        if wait_res != WAIT_OBJECT_0 {
            continue;
        }

        let t0 = Instant::now();
        let mut avail_dyn = 0u32;
        let mut frame_count = 0u32;
        // SAFETY: `stream` is live; out-pointers reference stack locals.
        let begin_hr = unsafe {
            ((*(*stream).lp_vtbl).begin_updating_audio_objects)(
                stream,
                &raw mut avail_dyn,
                &raw mut frame_count,
            )
        };
        if begin_hr < 0 {
            break;
        }

        let frames = (frame_count as usize).min(max_frames as usize);
        let needed = frames * bed_ch_usize;
        if frames > 0 && needed <= interleaved.len() {
            let buf = &mut interleaved[..needed];
            let now = shared.now_ns();
            engine.render(&shared, buf, now, period_ns);

            for (ch_idx, &obj_type) in object_types.iter().enumerate().take(MAX_MIX_CHANNELS) {
                let slot = &mut active_objects[ch_idx];
                if slot.is_null() {
                    // SAFETY: `stream` is inside a `BeginUpdatingAudioObjects` pass and `obj_type`
                    // was included in `static_object_type_mask`.
                    let obj_hr = unsafe {
                        ((*(*stream).lp_vtbl).activate_spatial_audio_object)(
                            stream,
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
                    // Object was invalidated by the audio engine: release and re-activate once.
                    // SAFETY: releasing invalidated `ISpatialAudioObject*` and re-activating it
                    // inside the current `BeginUpdatingAudioObjects` pass.
                    unsafe {
                        release_com(*slot);
                        *slot = null_mut();
                        let react_hr = ((*(*stream).lp_vtbl).activate_spatial_audio_object)(
                            stream,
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
                    // SAFETY: `raw_buf` is a valid, 4-byte-aligned float32 buffer of `byte_len`
                    // bytes owned by the spatial audio stream until `EndUpdatingAudioObjects`.
                    #[allow(clippy::cast_ptr_alignment)]
                    let dst = unsafe {
                        std::slice::from_raw_parts_mut(raw_buf.cast::<f32>(), dst_frames)
                    };
                    for (f, dst_sample) in dst.iter_mut().enumerate() {
                        *dst_sample = buf[f * bed_ch_usize + ch_idx] * spatial_bed_gain;
                    }
                }
            }
        }

        // SAFETY: balanced with `BeginUpdatingAudioObjects`.
        let end_hr = unsafe { ((*(*stream).lp_vtbl).end_updating_audio_objects)(stream) };
        let busy = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
        shared.record_callback(busy, frames as u64);
        if end_hr < 0 {
            break;
        }
    }

    // SAFETY: stopping and releasing all COM/Win32 resources on the thread that created them.
    unsafe {
        let _ = ((*(*stream).lp_vtbl).stop)(stream);
        for obj in &mut active_objects {
            release_com(*obj);
            *obj = null_mut();
        }
        release_com(stream);
        CloseHandle(event);
    }
}

fn query_preferred_f32_object_format(client: *mut ISpatialAudioClient) -> Option<WAVEFORMATEX> {
    let mut enumerator: *mut IAudioFormatEnumerator = null_mut();
    // SAFETY: `client` is a live `ISpatialAudioClient*`.
    let hr = unsafe {
        ((*(*client).lp_vtbl).get_supported_audio_object_format_enumerator)(
            client,
            &raw mut enumerator,
        )
    };
    if hr < 0 || enumerator.is_null() {
        return None;
    }

    let mut count = 0u32;
    // SAFETY: `enumerator` is live.
    let count_hr = unsafe { ((*(*enumerator).lp_vtbl).get_count)(enumerator, &raw mut count) };
    let mut chosen = None;
    if count_hr >= 0 {
        for i in 0..count {
            let mut fmt_ptr: *mut WAVEFORMATEX = null_mut();
            // SAFETY: `enumerator` is live and `i < count`.
            let fmt_hr =
                unsafe { ((*(*enumerator).lp_vtbl).get_format)(enumerator, i, &raw mut fmt_ptr) };
            if fmt_hr >= 0 && !fmt_ptr.is_null() {
                // SAFETY: `fmt_ptr` is owned by `enumerator` and readable for `WAVEFORMATEX`.
                let fmt = unsafe { *fmt_ptr };
                if fmt.nChannels == 1
                    && fmt.wBitsPerSample == 32
                    && (fmt.wFormatTag == WAVE_FORMAT_IEEE_FLOAT_TAG
                        || fmt.wFormatTag == WAVE_FORMAT_EXTENSIBLE_TAG)
                {
                    chosen = Some(fmt);
                    break;
                }
            }
        }
    }
    // SAFETY: releasing `enumerator` after copying the chosen `WAVEFORMATEX` by value.
    unsafe { release_com(enumerator) };
    chosen
}
