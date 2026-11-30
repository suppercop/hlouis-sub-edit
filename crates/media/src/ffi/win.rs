//! Small Win32 helpers: thread priority for background indexing, process CPU time for benches.

use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetVolumePathNameW,
    OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    DEVICE_SEEK_PENALTY_DESCRIPTOR, IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery,
    STORAGE_PROPERTY_QUERY, StorageDeviceSeekPenaltyProperty,
};
use windows_sys::Win32::System::ProcessStatus::{
    K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, GetProcessTimes, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
    ProcessPowerThrottling, SetProcessInformation, SetThreadInformation, SetThreadPriority,
    THREAD_POWER_THROTTLING_CURRENT_VERSION, THREAD_POWER_THROTTLING_EXECUTION_SPEED,
    THREAD_POWER_THROTTLING_STATE, THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_IDLE,
    ThreadPowerThrottling,
};

/// Scheduling class for a background worker thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadPriority {
    BelowNormal,
    Idle,
}

/// Lowers the calling thread's priority. Returns `false` if Windows refused.
///
/// Note: threads that `FFmpeg` spawns for frame/slice decoding do not inherit this; their count is
/// bounded separately (see `background_decode_threads`).
#[must_use]
pub fn set_current_thread_priority(p: ThreadPriority) -> bool {
    let level = match p {
        ThreadPriority::BelowNormal => THREAD_PRIORITY_BELOW_NORMAL,
        ThreadPriority::Idle => THREAD_PRIORITY_IDLE,
    };
    // SAFETY: `GetCurrentThread` returns a pseudo-handle that is always valid for the caller and
    // needs no closing; `SetThreadPriority` only reads it.
    unsafe { SetThreadPriority(GetCurrentThread(), level) != 0 }
}

/// Requests `EcoQoS` for the calling background thread, or `HighQoS` for the calling UI thread.
#[must_use]
pub fn set_current_thread_eco_qos(eco: bool) -> bool {
    let state = THREAD_POWER_THROTTLING_STATE {
        Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: if eco {
            THREAD_POWER_THROTTLING_EXECUTION_SPEED
        } else {
            0
        },
    };
    // SAFETY: the current thread pseudo-handle is valid and the state lives through the call.
    unsafe {
        SetThreadInformation(
            GetCurrentThread(),
            ThreadPowerThrottling,
            (&raw const state).cast(),
            u32::try_from(std::mem::size_of_val(&state)).unwrap_or(0),
        ) != 0
    }
}

pub(crate) fn enter_process_background() -> std::io::Result<()> {
    use windows_sys::Win32::System::Threading::{PROCESS_MODE_BACKGROUND_BEGIN, SetPriorityClass};
    // SAFETY: this pseudo-handle is valid for the current (helper) process.
    if unsafe { SetPriorityClass(GetCurrentProcess(), PROCESS_MODE_BACKGROUND_BEGIN) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    allow_decoder_working_set()?;
    set_process_eco_qos(true)
}

pub(crate) fn leave_process_background() -> std::io::Result<()> {
    use windows_sys::Win32::System::Threading::{
        BELOW_NORMAL_PRIORITY_CLASS, PROCESS_MODE_BACKGROUND_END, SetPriorityClass,
    };
    // SAFETY: the pseudo-handle is valid for the current helper process.
    let changed = unsafe {
        SetPriorityClass(GetCurrentProcess(), PROCESS_MODE_BACKGROUND_END) != 0
            && SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS) != 0
    };
    if !changed {
        return Err(std::io::Error::last_os_error());
    }
    set_process_eco_qos(false)
}

pub(crate) fn process_affinity() -> std::io::Result<usize> {
    use windows_sys::Win32::System::Threading::GetProcessAffinityMask;
    let (mut process, mut system) = (0, 0);
    // SAFETY: the pseudo-handle is valid and both masks are writable.
    if unsafe { GetProcessAffinityMask(GetCurrentProcess(), &raw mut process, &raw mut system) }
        == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(process)
}

pub(crate) fn set_process_affinity(mask: usize) -> std::io::Result<()> {
    use windows_sys::Win32::System::Threading::SetProcessAffinityMask;
    // SAFETY: the pseudo-handle is valid and the mask is a subset of the original mask.
    if unsafe { SetProcessAffinityMask(GetCurrentProcess(), mask) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn power_source() -> crate::verify_scheduler::PowerSource {
    use crate::verify_scheduler::PowerSource;
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    let mut status = SYSTEM_POWER_STATUS::default();
    // SAFETY: status is writable for the duration of the call.
    if unsafe { GetSystemPowerStatus(&raw mut status) } != 0 && status.ACLineStatus == 1 {
        PowerSource::Ac
    } else {
        PowerSource::Battery
    }
}

fn allow_decoder_working_set() -> std::io::Result<()> {
    use windows_sys::Win32::System::Memory::{
        GetProcessWorkingSetSizeEx, QUOTA_LIMITS_HARDWS_MAX_DISABLE,
        QUOTA_LIMITS_HARDWS_MAX_ENABLE, SetProcessWorkingSetSizeEx,
    };
    let (mut min, mut max, mut flags) = (0, 0, 0);
    // SAFETY: the pseudo-handle is valid and the output pointers are live.
    if unsafe {
        GetProcessWorkingSetSizeEx(
            GetCurrentProcess(),
            &raw mut min,
            &raw mut max,
            &raw mut flags,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    if flags & QUOTA_LIMITS_HARDWS_MAX_ENABLE != 0 {
        // Background mode can impose a 32 MiB hard limit. A 4K decoder cannot
        // keep even its reference frames resident in that space. Keep the
        // advisory bounds and background CPU/I/O priorities and let Windows
        // manage the working set normally.
        let flags = (flags & !QUOTA_LIMITS_HARDWS_MAX_ENABLE) | QUOTA_LIMITS_HARDWS_MAX_DISABLE;
        // SAFETY: the pseudo-handle is valid and the bounds were returned by Windows.
        if unsafe { SetProcessWorkingSetSizeEx(GetCurrentProcess(), min, max, flags) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Requests `HighQoS` for the application's process. Individual worker threads can opt into `EcoQoS`.
#[must_use]
pub fn set_current_process_high_qos() -> bool {
    set_process_eco_qos(false).is_ok()
}

fn set_process_eco_qos(eco: bool) -> std::io::Result<()> {
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: if eco {
            PROCESS_POWER_THROTTLING_EXECUTION_SPEED
        } else {
            0
        },
    };
    // SAFETY: the process pseudo-handle and state are live through the call.
    let ok = unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&raw const state).cast(),
            u32::try_from(std::mem::size_of_val(&state)).unwrap_or(0),
        ) != 0
    };
    if ok {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Allow concurrent sequential reads only if Windows reports no seek penalty on the volume.
pub(crate) fn has_no_seek_penalty(path: &Path) -> bool {
    const SLASH: u16 = b'\\' as u16;
    const COLON: u16 = b':' as u16;
    const QUESTION: u16 = b'?' as u16;
    // An unsupported volume, a network path or an unreadable property uses serial indexing.
    let Ok(path) = path.canonicalize() else {
        return false;
    };
    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut root = [0_u16; 260];
    // SAFETY: both buffers are live, and the input is NUL-terminated.
    if unsafe { GetVolumePathNameW(path.as_ptr(), root.as_mut_ptr(), 260) } == 0 {
        return false;
    }
    let root = &root[..root.iter().position(|&c| c == 0).unwrap_or(root.len())];
    let drive = match root {
        [letter, COLON, SLASH] | [SLASH, SLASH, QUESTION, SLASH, letter, COLON, SLASH] => *letter,
        _ => return false,
    };
    let volume = [SLASH, SLASH, u16::from(b'.'), SLASH, drive, COLON, 0]; // \\.\X:
    // SAFETY: volume is NUL-terminated. Zero access suffices for a storage property query.
    let handle = unsafe {
        CreateFileW(
            volume.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return false;
    }
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceSeekPenaltyProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    let mut result = DEVICE_SEEK_PENALTY_DESCRIPTOR::default();
    let mut written = 0;
    let size = u32::try_from(std::mem::size_of_val(&result)).unwrap_or(0);
    // SAFETY: handle and all buffers are valid for this synchronous IOCTL. Close our handle
    // exactly once after the call returns.
    let ok = unsafe {
        let ok = DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&raw const query).cast(),
            u32::try_from(std::mem::size_of_val(&query)).unwrap_or(0),
            (&raw mut result).cast(),
            size,
            &raw mut written,
            std::ptr::null_mut(),
        );
        CloseHandle(handle);
        ok
    };
    ok != 0 && written >= size && !result.IncursSeekPenalty
}

fn filetime_100ns(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

/// Total user + kernel CPU time consumed by this process so far.
#[must_use]
pub fn process_cpu_time() -> std::time::Duration {
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut c, mut e, mut k, mut u) = (zero, zero, zero, zero);
    // SAFETY: the pseudo-handle from `GetCurrentProcess` is always valid; the four out pointers
    // reference live stack `FILETIME`s.
    let ok = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &raw mut c,
            &raw mut e,
            &raw mut k,
            &raw mut u,
        )
    };
    if ok == 0 {
        return std::time::Duration::ZERO;
    }
    std::time::Duration::from_nanos((filetime_100ns(k) + filetime_100ns(u)) * 100)
}

/// Current private commit bytes and OS-reported peak commit bytes for this process.
#[must_use]
pub fn process_memory_bytes() -> Option<(u64, u64)> {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
    let cb = u32::try_from(std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>()).ok()?;
    let ptr: *mut PROCESS_MEMORY_COUNTERS = (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>();
    // SAFETY: `GetCurrentProcess` returns a valid pseudo-handle and `counters` is a live
    // `PROCESS_MEMORY_COUNTERS_EX` struct whose `cb` size matches.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), ptr, cb) };
    if ok == 0 {
        return None;
    }
    Some((
        u64::try_from(counters.PrivateUsage).unwrap_or(0),
        u64::try_from(counters.PeakPagefileUsage).unwrap_or(0),
    ))
}
