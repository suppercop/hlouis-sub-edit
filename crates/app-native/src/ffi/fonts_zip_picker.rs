//! Windows path-only save pickers. Their callers own overwrite and publication policy.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt as _;
use std::path::PathBuf;
use windows::Win32::Foundation::{E_INVALIDARG, E_POINTER, ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FILEOPENDIALOGOPTIONS, FOS_OVERWRITEPROMPT, FileSaveDialog, IFileSaveDialog, SIGDN_FILESYSPATH,
};
use windows::core::{Error, HRESULT, PCWSTR, PWSTR, Result};

struct DialogApartment;

impl DialogApartment {
    fn enter() -> Result<Self> {
        // SAFETY: The reserved pointer is null. On success, Drop balances this thread's COM
        // initialization, including S_FALSE if the thread already had an STA.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).ok()?;
        }
        Ok(Self)
    }
}

impl Drop for DialogApartment {
    fn drop(&mut self) {
        // SAFETY: This private guard is kept on the entering thread, after all COM objects
        // in the picker have been dropped.
        unsafe { CoUninitialize() };
    }
}

struct ShellDisplayName(PWSTR);

impl Drop for ShellDisplayName {
    fn drop(&mut self) {
        // SAFETY: IShellItem::GetDisplayName transfers this string's task-allocator ownership.
        unsafe { CoTaskMemFree(Some(self.0.0.cast())) };
    }
}

fn wide_nul(value: &str) -> Result<Vec<u16>> {
    if value.as_bytes().contains(&0) {
        return Err(Error::from(E_INVALIDARG));
    }
    Ok(value.encode_utf16().chain([0]).collect())
}

fn path_picker_options(defaults: FILEOPENDIALOGOPTIONS) -> FILEOPENDIALOGOPTIONS {
    // Fonts publishes a numbered sibling; Export obtains separate app consent.
    // Leave all other native options alone. Ordinary Save still uses its original picker.
    defaults & !FOS_OVERWRITEPROMPT
}

pub(crate) fn pick_fonts_zip_destination(
    owner: isize,
    title: &str,
    suggested_name: &str,
    filter_label: &str,
) -> Result<Option<PathBuf>> {
    pick_save_path_only(
        owner,
        title,
        Some(suggested_name),
        &[(filter_label, &["zip"])],
    )
}

pub(crate) fn pick_save_path_only(
    owner: isize,
    title: &str,
    suggested_name: Option<&str>,
    filters: &[(&str, &[&str])],
) -> Result<Option<PathBuf>> {
    let _apartment = DialogApartment::enter()?;
    let title = wide_nul(title)?;
    let filename = suggested_name.map(wide_nul).transpose()?;
    let default_extension = filters
        .first()
        .and_then(|(_, extensions)| extensions.first())
        .map(|ext| wide_nul(ext))
        .transpose()?;
    let filter_storage: Vec<(Vec<u16>, Vec<u16>)> = filters
        .iter()
        .map(|(label, extensions)| {
            let pattern = extensions
                .iter()
                .map(|extension| format!("*.{extension}"))
                .collect::<Vec<_>>()
                .join(";");
            Ok((wide_nul(label)?, wide_nul(&pattern)?))
        })
        .collect::<Result<_>>()?;
    let specs: Vec<_> = filter_storage
        .iter()
        .map(|(label, pattern)| COMDLG_FILTERSPEC {
            pszName: PCWSTR(label.as_ptr()),
            pszSpec: PCWSTR(pattern.as_ptr()),
        })
        .collect();

    // SAFETY: COM STA is live on this thread; FileSaveDialog is a registered class, and we do
    // not aggregate it into another COM object.
    let dialog: IFileSaveDialog =
        unsafe { CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)? };
    // SAFETY: All pointers point to live, NUL-terminated UTF-16 strings. The filter storage
    // and dialog stay alive until after Show. Retain the native defaults except the Replace prompt.
    unsafe {
        dialog.SetOptions(path_picker_options(dialog.GetOptions()?))?;
        dialog.SetTitle(PCWSTR(title.as_ptr()))?;
        if !specs.is_empty() {
            dialog.SetFileTypes(&specs)?;
        }
        if let Some(extension) = &default_extension {
            dialog.SetDefaultExtension(PCWSTR(extension.as_ptr()))?;
        }
        if let Some(name) = &filename {
            dialog.SetFileName(PCWSTR(name.as_ptr()))?;
        }
    }

    let owner = (owner != 0).then_some(HWND(owner as *mut std::ffi::c_void));
    // SAFETY: The existing FileModal helper validates the owner and keeps its sibling modal
    // for the entire call; this stays on the UI thread.
    match unsafe { dialog.Show(owner) } {
        Ok(()) => {}
        Err(error) if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) => return Ok(None),
        Err(error) => return Err(error),
    }

    // SAFETY: Show succeeded and the dialog stays alive while retrieving the owned shell item
    // and its task-allocated, NUL-terminated Win32 filesystem path.
    let name = ShellDisplayName(unsafe { dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)? });
    if name.0.is_null() {
        return Err(Error::from(E_POINTER));
    }
    // SAFETY: A successful GetDisplayName returned a live, non-null UTF-16 path; the guard
    // owns it until after OsString copies the code units (without a lossy UTF-8 conversion).
    let path = OsString::from_wide(unsafe { name.0.as_wide() });
    Ok(Some(PathBuf::from(path)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Shell::{FOS_NOCHANGEDIR, FOS_NOREADONLYRETURN, FOS_PATHMUSTEXIST};

    #[test]
    fn ass05_zip_picker_clears_only_the_replace_prompt() {
        let other = FOS_NOCHANGEDIR | FOS_NOREADONLYRETURN | FOS_PATHMUSTEXIST;
        assert_eq!(path_picker_options(other | FOS_OVERWRITEPROMPT), other);
        assert_eq!(path_picker_options(other), other);
    }

    #[test]
    fn item_b_com_apartment_tolerates_preexisting_mta_thread() {
        use windows::Win32::Foundation::{S_FALSE, S_OK};
        use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

        let entered_on_mta = std::thread::spawn(|| {
            // SAFETY: Fresh worker thread with no prior COM apartment; balanced below if OK/S_FALSE.
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            assert!(
                hr == S_OK || hr == S_FALSE,
                "expected MTA COM init on test worker thread, got {hr:?}"
            );
            let guard = DialogApartment::enter();
            let ok = guard.is_ok();
            drop(guard);
            // SAFETY: Balances this thread's own COINIT_MULTITHREADED initialization cleanly.
            unsafe { CoUninitialize() };
            ok
        })
        .join()
        .expect("MTA COM worker thread join");
        assert!(
            entered_on_mta,
            "COM dialog apartment guard must tolerate RPC_E_CHANGED_MODE without failing"
        );
    }
}
