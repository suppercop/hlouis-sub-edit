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

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(hwnd_new_owner: isize) -> i32;
        fn CloseClipboard() -> i32;
        fn GetClipboardData(u_format: u32) -> isize;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalLock(h_mem: isize) -> *const c_void;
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
