//! Which *app* a window belongs to, for windows whose process says
//! nothing useful.
//!
//! Every UWP app's top-level window is an `ApplicationFrameWindow` owned
//! by `ApplicationFrameHost.exe`: Settings, Calculator and the rest all
//! report the same executable, and the frame answers neither
//! `WM_GETICON` nor `GCLP_HICON`. Grouping by exe therefore folded them
//! into one dock entry with no icon at all — a gap with dots under it.
//!
//! The shell's answer is the window's AppUserModelID, which the frame
//! does carry, and which names an item in `shell:AppsFolder` that can
//! render the app's real icon (see `app_icons`).

use std::ffi::c_void;

use windows::core::{BSTR, PROPVARIANT};
use windows::Win32::Foundation::HWND;
use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};

/// Window class of the frame that hosts every UWP app's view.
pub(crate) const UWP_FRAME_CLASS: &str = "ApplicationFrameWindow";

/// The AppUserModelID the shell has on record for `hwnd`, if any.
pub(crate) fn window_aumid(hwnd: HWND) -> Option<String> {
    // SAFETY: `hwnd` is a top-level window handle; a stale one makes the
    // call fail rather than misbehave. The store and the variant are
    // released by their wrappers.
    unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(hwnd).ok()?;
        let value: PROPVARIANT = store.GetValue(&PKEY_AppUserModel_ID).ok()?;
        let id = BSTR::try_from(&value).ok()?.to_string();
        (!id.is_empty()).then_some(id)
    }
}

/// The key windows are grouped under in the dock: the AUMID for a UWP
/// frame, the lowercased executable name for everything else.
pub(crate) fn group_key(class: &str, exe_name: Option<&str>, hwnd: isize) -> Option<String> {
    if class == UWP_FRAME_CLASS {
        if let Some(id) = window_aumid(HWND(hwnd as *mut c_void)) {
            return Some(id.to_lowercase());
        }
    }
    exe_name.map(str::to_lowercase)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_key_falls_back_to_the_exe_for_ordinary_windows() {
        assert_eq!(group_key("Notepad", Some("Notepad.EXE"), 0), Some("notepad.exe".to_string()));
        assert_eq!(group_key("Notepad", None, 0), None);
    }
}
