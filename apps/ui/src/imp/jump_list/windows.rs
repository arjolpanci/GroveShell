//! Windows publishes a reader for recent documents, but only a writer for
//! custom Jump Lists. Query the Windows 10/11 reader by its exact IID.
//! ABI references: Open-Shell JumpLists.cpp and System Informer appresolverp.h.
//! Never edit the Jump List, load a cache file or reconstruct command lines.
use super::Window;
use crate::imp::dock_drop;
use std::{ffi::c_void, path::Path, ptr::null_mut};
use windows::core::{
    IUnknown, IUnknown_Vtbl, Interface, BSTR, GUID, HRESULT, HSTRING, PCSTR, PCWSTR, PWSTR,
};
use windows::Win32::{
    Foundation::{BOOL, HWND},
    Storage::EnhancedStorage::PKEY_Title,
    System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER},
    UI::{
        Shell::{Common::IObjectArray, PropertiesSystem::IPropertyStore, *},
        WindowsAndMessaging::*,
    },
};

type Raw = *mut c_void;
windows_core::imp::define_interface!(
    Resolver,
    ResolverTable,
    0xde25675a_72de_44b4_9373_05170450c140
);
const RESOLVER: GUID = GUID::from_u128(0x660b90c8_73a9_4b58_8cae_355b7f55341b);
#[repr(C)]
pub struct ResolverTable {
    base: IUnknown_Vtbl,
    shortcut: unsafe extern "system" fn(Raw, Raw, *mut PWSTR) -> HRESULT,
    shortcut_object: usize,
    window: unsafe extern "system" fn(
        Raw,
        HWND,
        *mut PWSTR,
        *mut BOOL,
        *mut BOOL,
        *mut BOOL,
    ) -> HRESULT,
    other: [usize; 3],
    path: unsafe extern "system" fn(Raw, PCWSTR, *mut Raw, *mut PWSTR) -> HRESULT,
}

windows_core::imp::define_interface!(
    Destinations,
    DestinationTable,
    0x507101cd_f6ad_46c8_8e20_eeb9e6bac47f
);
#[repr(C)]
pub struct DestinationTable {
    base: IUnknown_Vtbl,
    min_items: usize,
    set: unsafe extern "system" fn(Raw, PCWSTR) -> HRESULT,
    slots: usize,
    count: unsafe extern "system" fn(Raw, *mut u32) -> HRESULT,
    category: unsafe extern "system" fn(Raw, u32, i32, *mut Category) -> HRESULT,
    delete: usize,
    items: unsafe extern "system" fn(Raw, u32, *const GUID, *mut Raw) -> HRESULT,
}

#[repr(C)]
#[derive(Default)]
struct Category {
    kind: i32,
    // CoTaskMem string for kind 0, integer subtype for kind 1.
    value: usize,
    count: u32,
    reserved: [u32; 10],
}

// SAFETY: p must be a Windows task-allocated, terminated string or null.
unsafe fn take(p: PWSTR) -> Option<String> {
    if p.is_null() {
        return None;
    }
    let text = p.to_string().ok();
    CoTaskMemFree(Some(p.0.cast()));
    text.filter(|s| !s.is_empty())
}

pub(super) fn identity(path: Option<&Path>, window: Option<Window>) -> Option<String> {
    if let Some(id) = path.and_then(dock_drop::shortcut_aumid) {
        return Some(id);
    }
    // SAFETY: COM is initialized on the lookup thread. The IID fixes the
    // vtable layout. Inputs outlive the calls, optional outputs are null.
    unsafe {
        let resolver = CoCreateInstance::<_, Resolver>(&RESOLVER, None, CLSCTX_INPROC_SERVER).ok();
        if let Some(r) = &resolver {
            if let Some(path) = path {
                let name = HSTRING::from(path.as_os_str());
                let mut id = PWSTR::null();
                if path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
                {
                    if (r.vtable().path)(r.as_raw(), PCWSTR(name.as_ptr()), null_mut(), &mut id)
                        .is_ok()
                    {
                        if let Some(s) = take(id) {
                            return Some(s);
                        }
                    }
                } else if let Ok(item) =
                    SHCreateItemFromParsingName::<_, _, IShellItem>(&name, None)
                {
                    if (r.vtable().shortcut)(r.as_raw(), item.as_raw(), &mut id).is_ok() {
                        if let Some(s) = take(id) {
                            return Some(s);
                        }
                    }
                }
            }
        }
        let win = window.filter(|w| w.live())?;
        if let Some(id) = crate::imp::app_identity::window_aumid(win.hwnd()) {
            return Some(id);
        }
        let r = resolver?;
        let mut id = PWSTR::null();
        (r.vtable().window)(
            r.as_raw(),
            win.hwnd(),
            &mut id,
            null_mut(),
            null_mut(),
            null_mut(),
        )
        .ok()
        .ok()?;
        take(id)
    }
}

pub(super) struct Entry {
    pub group: String,
    pub title: String,
    object: IUnknown,
}

fn localized(s: String) -> String {
    if !s.starts_with('@') {
        return s;
    }
    let mut buffer = [0; 512];
    // SAFETY: shell receives the actual length of this local buffer.
    if unsafe { SHLoadIndirectString(&HSTRING::from(&s), &mut buffer, None) }.is_ok() {
        return String::from_utf16_lossy(
            &buffer[..buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len())],
        );
    }
    String::new()
}

fn label(obj: &IUnknown) -> Option<String> {
    // SAFETY: only query typed properties and owned display strings.
    unsafe {
        if let Ok(store) = obj.cast::<IPropertyStore>() {
            if let Ok(value) = store.GetValue(&PKEY_Title) {
                if let Ok(title) = BSTR::try_from(&value) {
                    if !title.is_empty() {
                        return Some(localized(title.to_string()));
                    }
                }
            }
        }
        take(
            obj.cast::<IShellItem>()
                .ok()?
                .GetDisplayName(SIGDN_NORMALDISPLAY)
                .ok()?,
        )
    }
}

fn append(entries: &mut Vec<Entry>, group: &str, list: &IObjectArray, limit: usize) {
    // SAFETY: entries retain strong references in the original apartment.
    let count = unsafe { list.GetCount() }.unwrap_or(0);
    for i in 0..count.min(64) {
        if entries.len() >= limit {
            break;
        }
        let Ok(object) = (unsafe { list.GetAt::<IUnknown>(i) }) else {
            continue;
        };
        let Some(title) = label(&object) else {
            continue;
        };
        if title.trim().is_empty() {
            continue;
        }
        entries.push(Entry {
            group: group.to_owned(),
            title,
            object,
        });
    }
}

fn custom(id: &HSTRING, entries: &mut Vec<Entry>) -> Option<i32> {
    // SAFETY: the exact reader IID determines the signatures. Count and
    // category records are local. Only named groups own a string. Each
    // successful enumeration transfers one COM reference to IObjectArray.
    unsafe {
        let d: Destinations =
            CoCreateInstance(&DestinationList, None, CLSCTX_INPROC_SERVER).ok()?;
        let v = d.vtable();
        (v.set)(d.as_raw(), PCWSTR(id.as_ptr())).ok().ok()?;
        let mut n = 0;
        (v.count)(d.as_raw(), &mut n).ok().ok()?;
        let mut standard = None;
        let mut groups = Vec::new();
        for index in 0..n.min(32) {
            let mut c = Category::default();
            if (v.category)(d.as_raw(), index, 1, &mut c).is_err() {
                continue;
            }
            let name = match c.kind {
                0 => localized(take(PWSTR(c.value as _)).unwrap_or_default()),
                1 => {
                    standard = Some(c.value as i32);
                    continue;
                }
                2 => "Tasks".into(),
                _ => continue,
            };
            groups.push((c.kind, index, name));
        }
        groups.sort_by_key(|(kind, ..)| *kind != 2);
        for (_, index, name) in groups {
            let mut ptr = null_mut();
            if (v.items)(d.as_raw(), index, &IObjectArray::IID, &mut ptr).is_ok() && !ptr.is_null()
            {
                let list = IObjectArray::from_raw(ptr);
                append(
                    entries,
                    if name.is_empty() { "Shortcuts" } else { &name },
                    &list,
                    16,
                );
            }
        }
        standard
    }
}

pub(super) fn read(id: &str) -> Vec<Entry> {
    let id = HSTRING::from(id);
    let mut entries = Vec::new();
    let frequent = custom(&id, &mut entries) == Some(1);
    let (kind, group) = if frequent {
        (ADLT_FREQUENT, "Frequent")
    } else {
        (ADLT_RECENT, "Recent")
    };
    // SAFETY: this documented API returns an owned array for just this app.
    unsafe {
        if let Ok(docs) = CoCreateInstance::<_, IApplicationDocumentLists>(
            &ApplicationDocumentLists,
            None,
            CLSCTX_INPROC_SERVER,
        ) {
            if docs.SetAppID(&id).is_ok() {
                if let Ok(list) = docs.GetList::<IObjectArray>(kind, 6) {
                    append(&mut entries, group, &list, 20);
                }
            }
        }
    }
    entries
}

impl Entry {
    fn default_verb(&self, action: impl FnOnce(IContextMenu, u32)) -> bool {
        let Ok(context) = self.object.cast::<IContextMenu>() else {
            return false;
        };
        // SAFETY: the menu lives through the callback. Offsets are relative
        // to the first requested command ID (1).
        unsafe {
            let Ok(menu) = CreatePopupMenu() else {
                return false;
            };
            let found = context
                .QueryContextMenu(menu, 0, 1, 1000, CMF_DEFAULTONLY)
                .is_ok()
                && {
                    let id = GetMenuDefaultItem(menu, 0, Default::default());
                    if (1..=1000).contains(&id) {
                        action(context, id - 1);
                        true
                    } else {
                        false
                    }
                };
            let _ = DestroyMenu(menu);
            found
        }
    }

    #[cfg(test)]
    pub(super) fn has_task_verb(&self) -> bool {
        self.object.cast::<IShellLinkW>().is_ok() && self.default_verb(|_, _| {})
    }

    pub fn invoke(&self, target: &dock_drop::DropTarget) {
        if self.object.cast::<IShellLinkW>().is_ok() {
            self.default_verb(|context, offset| {
                let cmd = CMINVOKECOMMANDINFO {
                    cbSize: std::mem::size_of::<CMINVOKECOMMANDINFO>() as u32,
                    lpVerb: PCSTR(offset as usize as _),
                    nShow: SW_SHOWNORMAL.0,
                    ..Default::default()
                };
                // SAFETY: shell command offset from this same context menu.
                if let Err(error) = unsafe { context.InvokeCommand(&cmd) } {
                    tracing::warn!(?error, "Windows could not run the Jump List task");
                }
            });
        } else if let Ok(item) = self.object.cast::<IShellItem>() {
            // SAFETY: the returned array owns the item during dispatch.
            if let Ok(items) = unsafe { SHCreateShellItemArrayFromShellItem(&item) } {
                dock_drop::perform(target, &items);
            }
        }
    }
}
