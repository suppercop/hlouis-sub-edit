use std::io;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, FILETIME, STILL_ACTIVE};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// Read the Windows creation time only while the specified process is live.
pub(crate) fn live_start_time(pid: u32) -> io::Result<Option<u64>> {
    // SAFETY: OpenProcess returns a new handle for the requested PID and access.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        return if matches!(
            error.raw_os_error().map(i32::cast_unsigned),
            Some(ERROR_INVALID_PARAMETER)
        ) {
            // Only ERROR_INVALID_PARAMETER indicates the PID does not exist; ERROR_ACCESS_DENIED
            // means a live (e.g. elevated) process owns the PID and must not be treated as stale.
            Ok(None)
        } else {
            Err(error)
        };
    }
    // SAFETY: the non-null handle is newly owned by this function.
    let process = unsafe { OwnedHandle::from_raw_handle(handle) };
    let handle = process.as_raw_handle();
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: the handle has query access and all four output pointers are writable.
    if unsafe {
        GetProcessTimes(
            handle,
            &raw mut created,
            &raw mut exited,
            &raw mut kernel,
            &raw mut user,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut exit_code = 0;
    // SAFETY: the same query handle is valid and the exit status is writable.
    if unsafe { GetExitCodeProcess(handle, &raw mut exit_code) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((exit_code == STILL_ACTIVE.cast_unsigned())
        .then_some((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime)))
}
