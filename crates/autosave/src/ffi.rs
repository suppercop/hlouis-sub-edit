use std::io;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::path::{Component, Path, Prefix};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, ERROR_INVALID_PARAMETER,
    FILETIME, STILL_ACTIVE, SYSTEMTIME,
};
use windows_sys::Win32::Globalization::GetACP;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ID_INFO, FileIdInfo, GetFileInformationByHandleEx, MoveFileExW,
    REPLACEFILE_IGNORE_ACL_ERRORS, REPLACEFILE_IGNORE_MERGE_ERRORS, ReplaceFileW,
};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

/// Returns the unique volume and full 128-bit file ID for an already opened target.
pub(crate) fn export_file_identity(file: &std::fs::File) -> io::Result<(u64, [u8; 16])> {
    let mut info = FILE_ID_INFO::default();
    let size = u32::try_from(std::mem::size_of::<FILE_ID_INFO>()).map_err(io::Error::other)?;
    // SAFETY: the file handle stays owned by the caller and info is writable for the stated size.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&raw mut info).cast(),
            size,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if info.VolumeSerialNumber == 0 || info.FileId.Identifier == [0; 16] {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "destination file identity is unavailable",
        ));
    }
    Ok((info.VolumeSerialNumber, info.FileId.Identifier))
}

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

/// Returns `true` only when Windows confirms `pid` no longer exists (`ERROR_INVALID_PARAMETER`)
/// or has terminated (`GetExitCodeProcess` != `STILL_ACTIVE`).
///
/// Any `ERROR_ACCESS_DENIED` (5) or ambiguous failure returns `false` so live or elevated
/// processes' temporary files are never deleted. `OwnedHandle` guarantees `CloseHandle` runs.
pub(crate) fn is_pid_confirmed_dead(pid: u32) -> bool {
    if pid == 0 || pid == std::process::id() {
        return false;
    }
    // SAFETY: `OpenProcess` requests query-only inspection for `pid` without handle inheritance.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        let err = io::Error::last_os_error();
        // Only `ERROR_INVALID_PARAMETER` (87) proves the PID does not exist;
        // `ERROR_ACCESS_DENIED` (5) indicates an elevated/protected live process.
        return matches!(
            err.raw_os_error().map(i32::cast_unsigned),
            Some(ERROR_INVALID_PARAMETER)
        );
    }
    // SAFETY: `handle` is a newly owned handle from `OpenProcess`; `OwnedHandle` calls
    // `CloseHandle` deterministically on drop.
    let process = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut exit_code: u32 = 0;
    // SAFETY: `process` holds `PROCESS_QUERY_LIMITED_INFORMATION` and `exit_code` is writable.
    if unsafe { GetExitCodeProcess(process.as_raw_handle(), &raw mut exit_code) } == 0 {
        return false;
    }
    exit_code != STILL_ACTIVE.cast_unsigned()
}

/// Returns `true` when an OS error code is `ERROR_ACCESS_DENIED` (5), indicating a protected or
/// higher-privilege live process exists at that PID even though this process cannot inspect it.
#[inline]
pub(crate) fn is_access_denied_err(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error().map(i32::cast_unsigned),
        Some(ERROR_ACCESS_DENIED)
    )
}

/// Converts Unix epoch seconds (UTC) into local calendar components `(year, month, day, hour, minute, second)`
/// using the current Windows timezone and DST rules.
pub(crate) fn unix_secs_to_local_parts(unix_secs: u64) -> Option<(i64, u32, u32, u64, u64, u64)> {
    // 11644473600 seconds between 1601-01-01 and 1970-01-01; FILETIME is in 100-ns intervals.
    let ticks = unix_secs
        .checked_add(11_644_473_600)?
        .checked_mul(10_000_000)?;
    let ft = FILETIME {
        dwLowDateTime: (ticks & 0xFFFF_FFFF) as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc_st = SYSTEMTIME::default();
    // SAFETY: `ft` and `utc_st` are valid stack-allocated Win32 structs.
    if unsafe { FileTimeToSystemTime(&raw const ft, &raw mut utc_st) } == 0 {
        return None;
    }
    let mut local_st = SYSTEMTIME::default();
    // SAFETY: `None`/null timezone selects the active system timezone; both `SYSTEMTIME` pointers are valid.
    if unsafe {
        SystemTimeToTzSpecificLocalTime(std::ptr::null(), &raw const utc_st, &raw mut local_st)
    } == 0
    {
        return None;
    }
    Some((
        i64::from(local_st.wYear),
        u32::from(local_st.wMonth),
        u32::from(local_st.wDay),
        u64::from(local_st.wHour),
        u64::from(local_st.wMinute),
        u64::from(local_st.wSecond),
    ))
}

/// Returns the active Windows ANSI code page identifier (`GetACP()`).
pub(crate) fn active_ansi_codepage() -> Option<u32> {
    // SAFETY: `GetACP` takes no parameters and returns the current system ANSI code page ID.
    let acp = unsafe { GetACP() };
    (acp != 0).then_some(acp)
}

fn encode_wide_null(path: &Path) -> io::Result<Vec<u16>> {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains interior NUL byte",
        ));
    }
    wide.push(0);
    Ok(wide)
}

fn encode_move_path(path: &Path) -> io::Result<Vec<u16>> {
    let wide = encode_wide_null(path)?;
    let verbatim = |p: &Path| matches!(p.components().next(), Some(Component::Prefix(prefix)) if prefix.kind().is_verbatim());
    // Common File picker paths are already absolute and below the native path limit.
    if verbatim(path) || (path.is_absolute() && wide.len() <= 260) {
        return Ok(wide);
    }
    // Resolve relative/DOS syntax with Win32's normal path rules before using a long prefix.
    let full = std::path::absolute(path)?;
    let wide = encode_wide_null(&full)?;
    if verbatim(&full) || wide.len() <= 260 {
        return Ok(wide);
    }
    match full.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(_) => Ok(r"\\?\".encode_utf16().chain(wide).collect()),
            Prefix::UNC(..) => Ok(r"\\?\UNC\"
                .encode_utf16()
                .chain(wide.into_iter().skip(2))
                .collect()),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsupported long path prefix",
            )),
        },
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an absolute move path",
        )),
    }
}

pub(crate) fn is_destination_already_present(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::AlreadyExists
        || matches!(
            error.raw_os_error().map(i32::cast_unsigned),
            Some(ERROR_FILE_EXISTS | ERROR_ALREADY_EXISTS)
        )
}

pub(crate) fn rename_no_replace(source: &Path, dest: &Path) -> io::Result<()> {
    let source = encode_move_path(source)?;
    let dest = encode_move_path(dest)?;
    // SAFETY: both UTF-16 buffers are owned, terminated, and live until the call returns.
    // No REPLACE_EXISTING and no COPY_ALLOWED: one same-volume rename or an error, no fallback.
    if unsafe { MoveFileExW(source.as_ptr(), dest.as_ptr(), 0) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Atomically replaces an existing `dest` with `replacement` using `ReplaceFileW` when
/// `MoveFileExW`/`fs::rename` encounters a transient sharing/permission lock on an existing file.
pub(crate) fn replace_file_fallback(dest: &Path, replacement: &Path) -> io::Result<()> {
    let dest_w = encode_wide_null(dest)?;
    let repl_w = encode_wide_null(replacement)?;
    // SAFETY: Both pointers are valid null-terminated UTF-16 strings for the duration of the call,
    // and backup/exclude/reserved pointers are explicitly null as allowed by `ReplaceFileW`.
    let ok = unsafe {
        ReplaceFileW(
            dest_w.as_ptr(),
            repl_w.as_ptr(),
            std::ptr::null(),
            REPLACEFILE_IGNORE_MERGE_ERRORS | REPLACEFILE_IGNORE_ACL_ERRORS,
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
