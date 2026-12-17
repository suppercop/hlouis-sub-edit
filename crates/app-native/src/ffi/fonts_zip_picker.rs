//! Windows path-only save pickers. Their callers own overwrite and publication policy.

#[cfg(test)]
use super::win_file_dialog::DialogApartment;
use std::path::PathBuf;
use windows::Win32::UI::Shell::{FILEOPENDIALOGOPTIONS, FOS_OVERWRITEPROMPT};
use windows::core::Result;

pub(crate) fn path_picker_options(defaults: FILEOPENDIALOGOPTIONS) -> FILEOPENDIALOGOPTIONS {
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
    super::win_file_dialog::pick_save_file(owner, title, None, suggested_name, filters, false)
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
