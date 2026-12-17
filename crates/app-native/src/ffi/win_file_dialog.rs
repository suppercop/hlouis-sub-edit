//! Native Windows COM `IFileOpenDialog` / `IFileSaveDialog` pickers with RAII cleanup,
//! `FOS_DONTADDTORECENT`, `RPC_E_CHANGED_MODE` tolerance, and `>260`-character path support.

use super::file_dialog_path::{
    build_filter_pattern, first_default_extension, normalize_dialog_result_path,
    path_to_shell_parsing_string, sanitize_suggested_file_name,
};
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::{
    E_INVALIDARG, E_POINTER, ERROR_CANCELLED, HWND, RPC_E_CHANGED_MODE, S_FALSE, S_OK,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FILEOPENDIALOGOPTIONS, FOS_ALLOWMULTISELECT, FOS_DONTADDTORECENT, FOS_FILEMUSTEXIST,
    FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_OVERWRITEPROMPT, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS,
    FileOpenDialog, FileSaveDialog, IFileDialog, IFileOpenDialog, IFileSaveDialog, IShellItem,
    SHCreateItemFromParsingName, SHCreateItemFromRelativeName, SIGDN_FILESYSPATH,
};
use windows::core::{Error, HRESULT, PCWSTR, PWSTR, Result};

/// Determines whether `CoInitializeEx` acquired an STA initialization that must be balanced by
/// `CoUninitialize` (`Ok(true)`), observed an existing MTA apartment (`Ok(false)`), or failed.
pub(crate) fn com_init_should_uninitialize(hr: HRESULT) -> Result<bool> {
    if hr == S_OK || hr == S_FALSE {
        Ok(true)
    } else if hr == RPC_E_CHANGED_MODE {
        Ok(false)
    } else {
        hr.ok()?;
        Ok(false)
    }
}

/// RAII COM STA apartment guard for Win32 common file dialogs.
pub(crate) struct DialogApartment {
    should_uninit: bool,
}

impl DialogApartment {
    pub(crate) fn enter() -> Result<Self> {
        // SAFETY: Reserved pointer is null (`None`). Only `S_OK` / `S_FALSE` balance with
        // `CoUninitialize`; `RPC_E_CHANGED_MODE` leaves the caller's existing MTA intact.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        let should_uninit = com_init_should_uninitialize(hr)?;
        Ok(Self { should_uninit })
    }
}

impl Drop for DialogApartment {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Balanced on the entering thread after all local COM objects have dropped.
            unsafe { CoUninitialize() };
        }
    }
}

struct ShellDisplayName(PWSTR);

impl Drop for ShellDisplayName {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `IShellItem::GetDisplayName` transfers task-allocator ownership of `PWSTR`.
            unsafe { CoTaskMemFree(Some(self.0.0.cast())) };
        }
    }
}

fn wide_nul(value: &str) -> Result<Vec<u16>> {
    if value.as_bytes().contains(&0) {
        return Err(Error::from(E_INVALIDARG));
    }
    Ok(value.encode_utf16().chain([0]).collect())
}

pub(crate) fn open_dialog_options(
    defaults: FILEOPENDIALOGOPTIONS,
    allow_multi: bool,
) -> FILEOPENDIALOGOPTIONS {
    let base = (defaults
        | FOS_DONTADDTORECENT
        | FOS_FORCEFILESYSTEM
        | FOS_NOCHANGEDIR
        | FOS_PATHMUSTEXIST
        | FOS_FILEMUSTEXIST)
        & !FOS_PICKFOLDERS;
    if allow_multi {
        base | FOS_ALLOWMULTISELECT
    } else {
        base & !FOS_ALLOWMULTISELECT
    }
}

pub(crate) fn folder_dialog_options(defaults: FILEOPENDIALOGOPTIONS) -> FILEOPENDIALOGOPTIONS {
    (defaults
        | FOS_DONTADDTORECENT
        | FOS_FORCEFILESYSTEM
        | FOS_NOCHANGEDIR
        | FOS_PATHMUSTEXIST
        | FOS_PICKFOLDERS)
        & !FOS_ALLOWMULTISELECT
}

pub(crate) fn save_dialog_options(
    defaults: FILEOPENDIALOGOPTIONS,
    prompt_overwrite: bool,
) -> FILEOPENDIALOGOPTIONS {
    let base =
        defaults | FOS_DONTADDTORECENT | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR | FOS_PATHMUSTEXIST;
    if prompt_overwrite {
        base | FOS_OVERWRITEPROMPT
    } else {
        super::fonts_zip_picker::path_picker_options(base)
    }
}

fn resolve_shell_folder_item(dir: &Path) -> Option<IShellItem> {
    let shell_str = path_to_shell_parsing_string(dir)?;
    if let Ok(wide) = wide_nul(&shell_str)
        // SAFETY: `wide` is NUL-terminated UTF-16 and `pbc` is `None`.
        && let Ok(item) = unsafe {
            SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(wide.as_ptr()), None)
        }
    {
        return Some(item);
    }

    // Long (>260 char) folders can exceed direct `SHCreateItemFromParsingName` limits when
    // Windows `LongPathsEnabled` is unset; resolve the deepest reachable ancestor and step
    // down relative segments via `SHCreateItemFromRelativeName`.
    let mut suffix_segments: Vec<String> = Vec::new();
    let mut cursor = Path::new(&shell_str);
    while let Some(parent) = cursor.parent() {
        if let Some(name) = cursor.file_name().and_then(|s| s.to_str()) {
            suffix_segments.push(name.to_owned());
        }
        let Ok(parent_wide) = wide_nul(&parent.to_string_lossy()) else {
            cursor = parent;
            continue;
        };
        // SAFETY: `parent_wide` is a live NUL-terminated UTF-16 buffer.
        if let Ok(mut item) = unsafe {
            SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(parent_wide.as_ptr()), None)
        } {
            for seg in suffix_segments.into_iter().rev() {
                let Ok(seg_wide) = wide_nul(&seg) else {
                    break;
                };
                // SAFETY: `item` is a valid directory `IShellItem` and `seg_wide` is NUL-terminated.
                let Ok(child) = (unsafe {
                    SHCreateItemFromRelativeName::<_, _, _, IShellItem>(
                        &item,
                        PCWSTR(seg_wide.as_ptr()),
                        None,
                    )
                }) else {
                    break;
                };
                item = child;
            }
            return Some(item);
        }
        cursor = parent;
    }
    None
}

fn prepare_filter_buffers(filters: &[(&str, &[&str])]) -> Result<Vec<(Vec<u16>, Vec<u16>)>> {
    filters
        .iter()
        .map(|(label, exts)| {
            let pattern = build_filter_pattern(exts);
            Ok((wide_nul(label)?, wide_nul(&pattern)?))
        })
        .collect()
}

type FilterBuffers = Vec<(Vec<u16>, Vec<u16>)>;

fn apply_common_setup(
    dialog: &IFileDialog,
    title: &str,
    dir: Option<&Path>,
    suggested_name: Option<&str>,
    filters: &[(&str, &[&str])],
) -> Result<FilterBuffers> {
    let wide_title = wide_nul(title)?;
    let filter_buffers = prepare_filter_buffers(filters)?;
    let specs: Vec<COMDLG_FILTERSPEC> = filter_buffers
        .iter()
        .map(|(label, pattern)| COMDLG_FILTERSPEC {
            pszName: PCWSTR(label.as_ptr()),
            pszSpec: PCWSTR(pattern.as_ptr()),
        })
        .collect();
    let default_ext = first_default_extension(filters).map(wide_nul).transpose()?;
    let clean_name = suggested_name
        .map(sanitize_suggested_file_name)
        .filter(|s| !s.is_empty());
    let wide_name = clean_name.map(wide_nul).transpose()?;

    // SAFETY: All `PCWSTR` buffers are NUL-terminated UTF-16 and live across each setter call.
    unsafe {
        dialog.SetTitle(PCWSTR(wide_title.as_ptr()))?;
        if !specs.is_empty() {
            dialog.SetFileTypes(&specs)?;
        }
        if let Some(ref ext) = default_ext {
            dialog.SetDefaultExtension(PCWSTR(ext.as_ptr()))?;
        }
        if let Some(ref name) = wide_name {
            dialog.SetFileName(PCWSTR(name.as_ptr()))?;
        }
        if let Some(folder_item) = dir.and_then(resolve_shell_folder_item) {
            let _ = dialog.SetFolder(&folder_item);
        }
    }
    Ok(filter_buffers)
}

fn show_modal_dialog(dialog: &IFileDialog, owner: isize) -> Result<bool> {
    let hwnd = (owner != 0).then_some(HWND(owner as *mut std::ffi::c_void));
    // SAFETY: Caller enters via `FileModal::begin`, keeping owner & sibling state valid for `Show`.
    match unsafe { dialog.Show(hwnd) } {
        Ok(()) => Ok(true),
        Err(err) if err.code() == HRESULT::from_win32(ERROR_CANCELLED.0) => Ok(false),
        Err(err) => Err(err),
    }
}

fn read_shell_item_path(item: &IShellItem) -> Result<PathBuf> {
    // SAFETY: `GetDisplayName` allocates a task-owned UTF-16 path released by `ShellDisplayName`.
    let name = ShellDisplayName(unsafe { item.GetDisplayName(SIGDN_FILESYSPATH)? });
    if name.0.is_null() {
        return Err(Error::from(E_POINTER));
    }
    // SAFETY: Non-null task-allocated string stays valid until copied into `OsString`.
    let raw = OsString::from_wide(unsafe { name.0.as_wide() });
    Ok(normalize_dialog_result_path(PathBuf::from(raw)))
}

pub(crate) fn pick_open_file(
    owner: isize,
    title: &str,
    dir: Option<&Path>,
    filters: &[(&str, &[&str])],
) -> Result<Option<PathBuf>> {
    let _apartment = DialogApartment::enter()?;
    // SAFETY: STA/MTA COM apartment is active and `FileOpenDialog` is an in-proc shell class.
    let dialog: IFileOpenDialog =
        unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)? };
    // SAFETY: `dialog` derefs to a live `IFileDialog`; options stay within valid shell flags.
    unsafe {
        let current = dialog.GetOptions()?;
        dialog.SetOptions(open_dialog_options(current, false))?;
    }
    let _filter_buffers = apply_common_setup(&dialog, title, dir, None, filters)?;
    if !show_modal_dialog(&dialog, owner)? {
        return Ok(None);
    }
    // SAFETY: `Show` succeeded so `GetResult` returns the chosen `IShellItem`.
    let item = unsafe { dialog.GetResult()? };
    read_shell_item_path(&item).map(Some)
}

pub(crate) fn pick_open_files(
    owner: isize,
    title: &str,
    dir: Option<&Path>,
    filters: &[(&str, &[&str])],
) -> Result<Vec<PathBuf>> {
    let _apartment = DialogApartment::enter()?;
    // SAFETY: COM apartment is active and `FileOpenDialog` is an in-proc shell class.
    let dialog: IFileOpenDialog =
        unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)? };
    // SAFETY: Preserves shell defaults while enabling `FOS_ALLOWMULTISELECT | FOS_DONTADDTORECENT`.
    unsafe {
        let current = dialog.GetOptions()?;
        dialog.SetOptions(open_dialog_options(current, true))?;
    }
    let _filter_buffers = apply_common_setup(&dialog, title, dir, None, filters)?;
    if !show_modal_dialog(&dialog, owner)? {
        return Ok(Vec::new());
    }
    // SAFETY: Retrieve full `IShellItemArray` so >260-char multi-select lists never truncate on
    // legacy fixed-length filename edit buffers.
    let items = unsafe { dialog.GetResults()? };
    // SAFETY: `items` is a valid `IShellItemArray`.
    let count = unsafe { items.GetCount()? };
    let mut paths = Vec::with_capacity(usize::try_from(count).unwrap_or(0));
    for idx in 0..count {
        // SAFETY: `idx < count` within the live `IShellItemArray`.
        let item = unsafe { items.GetItemAt(idx)? };
        paths.push(read_shell_item_path(&item)?);
    }
    Ok(paths)
}

pub(crate) fn pick_folder(
    owner: isize,
    title: &str,
    dir: Option<&Path>,
) -> Result<Option<PathBuf>> {
    let _apartment = DialogApartment::enter()?;
    // SAFETY: COM apartment is active and `FileOpenDialog` is an in-proc shell class.
    let dialog: IFileOpenDialog =
        unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)? };
    // SAFETY: Adds `FOS_PICKFOLDERS | FOS_DONTADDTORECENT` without wiping default shell flags.
    unsafe {
        let current = dialog.GetOptions()?;
        dialog.SetOptions(folder_dialog_options(current))?;
    }
    let _filter_buffers = apply_common_setup(&dialog, title, dir, None, &[])?;
    if !show_modal_dialog(&dialog, owner)? {
        return Ok(None);
    }
    // SAFETY: `Show` succeeded so `GetResult` yields the chosen directory `IShellItem`.
    let item = unsafe { dialog.GetResult()? };
    read_shell_item_path(&item).map(Some)
}

pub(crate) fn pick_save_file(
    owner: isize,
    title: &str,
    dir: Option<&Path>,
    suggested_name: Option<&str>,
    filters: &[(&str, &[&str])],
    prompt_overwrite: bool,
) -> Result<Option<PathBuf>> {
    let _apartment = DialogApartment::enter()?;
    // SAFETY: COM apartment is active and `FileSaveDialog` is an in-proc shell class.
    let dialog: IFileSaveDialog =
        unsafe { CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)? };
    // SAFETY: Preserves native defaults + `FOS_DONTADDTORECENT`, toggling only `FOS_OVERWRITEPROMPT`.
    unsafe {
        let current = dialog.GetOptions()?;
        dialog.SetOptions(save_dialog_options(current, prompt_overwrite))?;
    }
    let _filter_buffers = apply_common_setup(&dialog, title, dir, suggested_name, filters)?;
    if !show_modal_dialog(&dialog, owner)? {
        return Ok(None);
    }
    // SAFETY: `Show` succeeded so `GetResult` returns the selected destination `IShellItem`.
    let item = unsafe { dialog.GetResult()? };
    read_shell_item_path(&item).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::E_OUTOFMEMORY;

    #[test]
    fn item_b_option_builders_preserve_defaults_and_set_dontaddtorecent() {
        let defaults = FOS_NOCHANGEDIR | FOS_PATHMUSTEXIST;
        let open_single = open_dialog_options(defaults | FOS_PICKFOLDERS, false);
        assert!(open_single.contains(FOS_DONTADDTORECENT));
        assert!(open_single.contains(FOS_FILEMUSTEXIST));
        assert!(open_single.contains(FOS_FORCEFILESYSTEM));
        assert!(open_single.contains(FOS_NOCHANGEDIR));
        assert!(!open_single.contains(FOS_ALLOWMULTISELECT));
        assert!(!open_single.contains(FOS_PICKFOLDERS));

        let open_multi = open_dialog_options(defaults, true);
        assert!(open_multi.contains(FOS_ALLOWMULTISELECT));
        assert!(open_multi.contains(FOS_DONTADDTORECENT));

        let folder = folder_dialog_options(defaults | FOS_ALLOWMULTISELECT);
        assert!(folder.contains(FOS_PICKFOLDERS));
        assert!(folder.contains(FOS_DONTADDTORECENT));
        assert!(!folder.contains(FOS_ALLOWMULTISELECT));

        let save_prompt = save_dialog_options(defaults, true);
        assert!(save_prompt.contains(FOS_OVERWRITEPROMPT));
        assert!(save_prompt.contains(FOS_DONTADDTORECENT));

        let save_path_only = save_dialog_options(defaults | FOS_OVERWRITEPROMPT, false);
        assert!(!save_path_only.contains(FOS_OVERWRITEPROMPT));
        assert!(save_path_only.contains(FOS_DONTADDTORECENT));
    }

    #[test]
    fn item_b_com_init_decision_handles_ok_false_changed_mode_and_errors() {
        assert!(com_init_should_uninitialize(S_OK).expect("S_OK"));
        assert!(com_init_should_uninitialize(S_FALSE).expect("S_FALSE"));
        assert!(!com_init_should_uninitialize(RPC_E_CHANGED_MODE).expect("RPC_E_CHANGED_MODE"));
        assert!(com_init_should_uninitialize(E_OUTOFMEMORY).is_err());
    }
}
