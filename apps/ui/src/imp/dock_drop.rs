//! Dropping files on desktop dock icons: on an app to open them there, on
//! the Recycle Bin to delete them.
//!
//! The dock window is an OLE drop target. While files are dragged over
//! it, the icon under the pointer magnifies as if hovered and says
//! whether it will take them; an icon that has no way to open files
//! (nothing to launch, no packaged app id) refuses.
//!
//! Desktop apps get the files as arguments to their shortcut or
//! executable. Packaged (Store) apps ignore arguments, so they are asked
//! to open the files through `IApplicationActivationManager`, which is
//! what Explorer's "Open with" does for them.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::path::{Path, PathBuf};

use windows::core::{implement, w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, POINTL};
use windows::Win32::System::Com::{CoCreateInstance, IDataObject, CLSCTX_ALL, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Ole::{
    IDropTarget, IDropTarget_Impl, RegisterDragDrop, RevokeDragDrop, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_MOVE,
    DROPEFFECT_NONE,
};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Shell::{
    ApplicationActivationManager, FileOperation, IApplicationActivationManager, IFileOperation, IShellItemArray,
    SHCreateShellItemArrayFromDataObject, ShellExecuteW, FOFX_RECYCLEONDELETE, FOF_ALLOWUNDO, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

/// What lies under the pointer during a drag over the dock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DropTarget {
    /// An app: its shortcut or executable, and its packaged app id if it
    /// is a Store app.
    App { launch: Option<PathBuf>, aumid: Option<String> },
    RecycleBin,
    None,
}

/// What a drop on `target` would do, as the cursor shows it.
pub(crate) fn drop_effect(target: &DropTarget) -> DROPEFFECT {
    match target {
        DropTarget::App { launch: None, aumid: None } | DropTarget::None => DROPEFFECT_NONE,
        DropTarget::App { .. } => DROPEFFECT_COPY,
        DropTarget::RecycleBin => DROPEFFECT_MOVE,
    }
}

/// `files` as one argument string, each path quoted.
pub(crate) fn command_line(files: &[PathBuf]) -> String {
    files.iter().map(|f| format!("\"{}\"", f.display())).collect::<Vec<_>>().join(" ")
}

/// `id` if it names a packaged app (`Family!App`), which is the only kind
/// `IApplicationActivationManager` can activate.
pub(crate) fn packaged_id(id: Option<String>) -> Option<String> {
    id.filter(|id| id.contains('!'))
}

/// The AppUserModelID a shortcut carries, if any.
pub(super) fn shortcut_aumid(path: &Path) -> Option<String> {
    use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
    use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreFromParsingName, GPS_DEFAULT};
    // SAFETY: the path outlives the call; the store and the value are
    // released by their wrappers.
    unsafe {
        let store: IPropertyStore =
            SHGetPropertyStoreFromParsingName(&HSTRING::from(path.as_os_str()), None, GPS_DEFAULT).ok()?;
        let value = store.GetValue(&PKEY_AppUserModel_ID).ok()?;
        let id = windows::core::BSTR::try_from(&value).ok()?.to_string();
        (!id.is_empty()).then_some(id)
    }
}

/// The executable behind a window, for a running app the dock has no
/// shortcut for.
pub(super) fn exe_path_of(hwnd: isize) -> Option<PathBuf> {
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
    let mut pid = 0u32;
    // SAFETY: plain queries; the process handle is closed before returning.
    unsafe {
        GetWindowThreadProcessId(HWND(hwnd as *mut c_void), Some(&mut pid));
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buffer = [0u16; 1024];
        let mut len = buffer.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, windows::core::PWSTR(buffer.as_mut_ptr()), &mut len);
        let _ = windows::Win32::Foundation::CloseHandle(process);
        ok.ok()?;
        Some(PathBuf::from(String::from_utf16_lossy(&buffer[..len as usize])))
    }
}

/// How `app` takes dropped files.
pub(crate) fn target_for(app: &super::dock::DockApp) -> DropTarget {
    let window = app.windows.first().copied();
    let aumid = packaged_id(app.launch_path.as_deref().and_then(shortcut_aumid)).or_else(|| {
        packaged_id(window.and_then(|h| super::app_identity::window_aumid(HWND(h as *mut c_void))))
    });
    let launch = app.launch_path.clone().or_else(|| window.and_then(exe_path_of));
    DropTarget::App { launch, aumid }
}

fn file_paths(items: &IShellItemArray) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    // SAFETY: each string the shell returns is copied, then freed.
    unsafe {
        let count = items.GetCount().unwrap_or(0);
        for i in 0..count {
            let Ok(item) = items.GetItemAt(i) else { continue };
            if let Ok(p) = item.GetDisplayName(SIGDN_FILESYSPATH) {
                if let Ok(s) = p.to_string() {
                    paths.push(PathBuf::from(s));
                }
                windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const c_void));
            }
        }
    }
    paths
}

/// Carries out a drop of `items` on `target`.
pub(super) fn perform(target: &DropTarget, items: &IShellItemArray) {
    // SAFETY: COM is initialised on the UI thread; every interface is
    // released on drop, and every string passed outlives its call.
    unsafe {
        match target {
            DropTarget::App { aumid: Some(id), .. } => {
                if let Ok(manager) =
                    CoCreateInstance::<_, IApplicationActivationManager>(&ApplicationActivationManager, None, CLSCTX_ALL)
                {
                    let _ = manager.ActivateForFile(&HSTRING::from(id.as_str()), items, w!("open"));
                }
            }
            DropTarget::App { launch: Some(launch), .. } => {
                let files = file_paths(items);
                if files.is_empty() {
                    return;
                }
                let exe = HSTRING::from(launch.as_os_str());
                let args = HSTRING::from(command_line(&files));
                let _ = ShellExecuteW(None, w!("open"), &exe, &args, PCWSTR::null(), SW_SHOWNORMAL);
            }
            DropTarget::RecycleBin => {
                if let Ok(op) = CoCreateInstance::<_, IFileOperation>(&FileOperation, None, CLSCTX_INPROC_SERVER) {
                    let _ = op.SetOperationFlags(FOF_ALLOWUNDO | FOFX_RECYCLEONDELETE);
                    if op.DeleteItems(items).is_ok() {
                        let _ = op.PerformOperations();
                    }
                }
            }
            DropTarget::App { .. } | DropTarget::None => {}
        }
    }
}

/// What a drag over the desktop dock is over, as the dock reports it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum DropSlot {
    /// App `index`, with what `target_for` needs to know about it.
    App { index: usize, launch: Option<PathBuf>, windows: Vec<isize> },
    RecycleBin,
    Nothing,
}

#[implement(IDropTarget)]
struct DockDropTarget {
    dock: isize,
    /// The dragged files, read once when the drag arrives.
    items: RefCell<Option<IShellItemArray>>,
    /// The slot last under the pointer and what it takes, so the shell is
    /// asked about an app once per icon rather than on every move.
    slot: RefCell<Option<DropSlot>>,
    target: RefCell<DropTarget>,
    effect: Cell<DROPEFFECT>,
}

impl DockDropTarget {
    /// Works out what is under `pt` and reports it through `effect`.
    fn track(&self, pt: &POINTL, effect: *mut DROPEFFECT) {
        let enabled = super::state::dock_features().file_drop && self.items.borrow().is_some();
        let slot = if enabled {
            super::desktop_dock::drop_slot_at(HWND(self.dock as *mut c_void), pt.x, pt.y)
        } else {
            DropSlot::Nothing
        };
        if self.slot.borrow().as_ref() != Some(&slot) {
            let target = match &slot {
                DropSlot::App { launch, windows, .. } => target_for(&super::dock::DockApp {
                    icon: None,
                    name: String::new(),
                    launch_path: launch.clone(),
                    windows: windows.clone(),
                }),
                DropSlot::RecycleBin => DropTarget::RecycleBin,
                DropSlot::Nothing => DropTarget::None,
            };
            *self.target.borrow_mut() = target;
            *self.slot.borrow_mut() = Some(slot);
        }
        let target = self.target.borrow().clone();
        let chosen = drop_effect(&target);
        self.effect.set(chosen);
        if !effect.is_null() {
            // SAFETY: OLE hands a valid out-pointer for the effect.
            unsafe { *effect = chosen };
        }
    }

    fn finish(&self) {
        super::desktop_dock::end_drop_hover(HWND(self.dock as *mut c_void));
        *self.items.borrow_mut() = None;
        *self.slot.borrow_mut() = None;
        *self.target.borrow_mut() = DropTarget::None;
    }
}

impl IDropTarget_Impl for DockDropTarget_Impl {
    fn DragEnter(
        &self,
        data: Option<&IDataObject>,
        _keys: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        // SAFETY: `data` is the live drag source object for this call.
        let items = data.and_then(|d| unsafe { SHCreateShellItemArrayFromDataObject::<_, IShellItemArray>(d) }.ok());
        *self.items.borrow_mut() = items;
        self.track(pt, effect);
        Ok(())
    }

    fn DragOver(&self, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> windows::core::Result<()> {
        self.track(pt, effect);
        Ok(())
    }

    fn DragLeave(&self) -> windows::core::Result<()> {
        self.finish();
        Ok(())
    }

    fn Drop(
        &self,
        _data: Option<&IDataObject>,
        _keys: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        self.track(pt, effect);
        let target = self.target.borrow().clone();
        let items = self.items.borrow().clone();
        self.finish();
        if let Some(items) = items {
            perform(&target, &items);
        }
        Ok(())
    }
}

/// Makes the desktop dock window `dock` take dropped files.
pub(crate) fn register(dock: HWND) {
    let target: IDropTarget = DockDropTarget {
        dock: dock.0 as isize,
        items: RefCell::new(None),
        slot: RefCell::new(None),
        target: RefCell::new(DropTarget::None),
        effect: Cell::new(DROPEFFECT_NONE),
    }
    .into();
    // SAFETY: OLE needs initialising on this thread before a window can
    // be a drop target; on a thread already in COM's single-threaded
    // apartment that is a no-op success. `dock` is a live window of ours.
    unsafe {
        let _ = windows::Win32::System::Ole::OleInitialize(None);
        if let Err(e) = RegisterDragDrop(dock, &target) {
            tracing::warn!(error = ?e, "the dock could not take dropped files");
        }
    }
}

/// Undoes [`register`]; call before the window is destroyed.
pub(crate) fn revoke(dock: HWND) {
    // SAFETY: revoking a registration this module made, or none.
    unsafe {
        let _ = RevokeDragDrop(dock);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_effect_refuses_app_without_launch_or_aumid() {
        assert_eq!(drop_effect(&DropTarget::App { launch: None, aumid: None }), DROPEFFECT_NONE);
        assert_eq!(drop_effect(&DropTarget::None), DROPEFFECT_NONE);
        assert_eq!(drop_effect(&DropTarget::App { launch: Some(PathBuf::from("a.exe")), aumid: None }), DROPEFFECT_COPY);
        assert_eq!(drop_effect(&DropTarget::App { launch: None, aumid: Some("P!App".into()) }), DROPEFFECT_COPY);
    }

    #[test]
    fn drop_on_recycle_bin_moves() {
        assert_eq!(drop_effect(&DropTarget::RecycleBin), DROPEFFECT_MOVE);
    }

    #[test]
    fn command_line_quotes_paths_with_spaces() {
        let files = [PathBuf::from(r"C:\My Files\a b.txt"), PathBuf::from(r"C:\x.txt")];
        assert_eq!(command_line(&files), r#""C:\My Files\a b.txt" "C:\x.txt""#);
    }

    #[test]
    fn only_packaged_ids_count_as_aumids() {
        assert_eq!(packaged_id(Some("Microsoft.WindowsNotepad_8wekyb3d8bbwe!App".into())).as_deref(), Some("Microsoft.WindowsNotepad_8wekyb3d8bbwe!App"));
        assert_eq!(packaged_id(Some("Microsoft.Windows.Explorer".into())), None);
        assert_eq!(packaged_id(None), None);
    }
}
