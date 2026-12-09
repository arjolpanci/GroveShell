//! The fixed items at the end of the desktop dock, after its apps: the
//! Downloads stack and the Recycle Bin. Only the desktop dock has them;
//! the Activities dash is for apps.

use std::path::PathBuf;
use std::rc::Rc;
use std::time::SystemTime;

use groveshell_config::DockConfig;

use super::app_icons::AppIcon;
use super::dock_popover::StackItem;

/// Newest downloads the fan shows.
const DOWNLOADS_SHOWN: usize = 10;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Extra {
    Downloads,
    RecycleBin,
}

/// The extras a dock shows, in order: none on the dash (`desktop`
/// false), and on the desktop dock whichever are switched on.
pub(crate) fn extras(features: &DockConfig, desktop: bool) -> Vec<Extra> {
    if !desktop {
        return Vec::new();
    }
    let mut out = Vec::new();
    if features.show_downloads {
        out.push(Extra::Downloads);
    }
    if features.show_recycle_bin {
        out.push(Extra::RecycleBin);
    }
    out
}

/// The `limit` most recently modified of `entries`, newest first.
pub(crate) fn newest_entries(mut entries: Vec<(PathBuf, SystemTime)>, limit: usize) -> Vec<PathBuf> {
    entries.sort_by_key(|e| std::cmp::Reverse(e.1));
    entries.into_iter().take(limit).map(|(path, _)| path).collect()
}

/// The user's Downloads folder.
pub(crate) fn downloads_dir() -> Option<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{SHGetKnownFolderPath, FOLDERID_Downloads, KNOWN_FOLDER_FLAG};
    // SAFETY: the returned string is freed once copied.
    unsafe {
        let raw = SHGetKnownFolderPath(&FOLDERID_Downloads, KNOWN_FOLDER_FLAG(0), None).ok()?;
        let text = raw.to_string().ok();
        CoTaskMemFree(Some(raw.0 as *const _));
        text.map(PathBuf::from)
    }
}

/// An extra's icon on the dock.
pub(crate) fn icon(extra: Extra) -> Option<Rc<AppIcon>> {
    match extra {
        Extra::Downloads => downloads_dir().and_then(|d| d.to_str().and_then(super::app_icons::for_parsing_name)),
        Extra::RecycleBin => super::app_icons::for_stock(bin_stock_icon(recycle_bin_full())),
    }
}

/// The Recycle Bin's stock icon, full or empty.
pub(crate) fn bin_stock_icon(full: bool) -> windows::Win32::UI::Shell::SHSTOCKICONID {
    use windows::Win32::UI::Shell::{SIID_RECYCLER, SIID_RECYCLERFULL};
    if full {
        SIID_RECYCLERFULL
    } else {
        SIID_RECYCLER
    }
}

/// Whether the Recycle Bin holds anything, across every drive.
pub(crate) fn recycle_bin_full() -> bool {
    use windows::Win32::UI::Shell::{SHQueryRecycleBinW, SHQUERYRBINFO};
    let mut info = SHQUERYRBINFO { cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32, ..Default::default() };
    // SAFETY: `info` outlives the call; a null root means every drive.
    unsafe { SHQueryRecycleBinW(windows::core::PCWSTR::null(), &mut info).is_ok() && info.i64NumItems > 0 }
}

/// Empties the Recycle Bin. Windows asks the user to confirm first, with
/// `owner` as the dialog's parent.
pub(crate) fn empty_recycle_bin(owner: windows::Win32::Foundation::HWND) {
    // SAFETY: a null root empties every drive's bin; with no flags the
    // system shows its own confirmation and progress.
    unsafe {
        let _ = windows::Win32::UI::Shell::SHEmptyRecycleBinW(owner, windows::core::PCWSTR::null(), 0);
    }
}

/// The Downloads fan, nearest the icon first: the newest files and
/// folders there, then, at the top, the folder itself.
pub(crate) fn downloads_items() -> Vec<StackItem> {
    let Some(dir) = downloads_dir() else { return Vec::new() };
    let entries: Vec<(PathBuf, SystemTime)> = std::fs::read_dir(&dir)
        .map(|read| {
            read.filter_map(|e| e.ok())
                .filter(|e| !e.file_name().to_string_lossy().eq_ignore_ascii_case("desktop.ini"))
                .filter_map(|e| Some((e.path(), e.metadata().ok()?.modified().ok()?)))
                .collect()
        })
        .unwrap_or_default();
    let mut items: Vec<StackItem> = newest_entries(entries, DOWNLOADS_SHOWN)
        .into_iter()
        .map(|path| {
            let is_dir = path.is_dir();
            let ext = path.extension().and_then(|e| e.to_str()).map(str::to_string);
            let icon = super::app_icons::for_file_type(ext.as_deref(), is_dir);
            let label = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            StackItem { label, path, icon }
        })
        .collect();
    let icon = dir.to_str().and_then(super::app_icons::for_parsing_name);
    items.push(StackItem { label: "Open Downloads".to_string(), path: dir, icon });
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn extras_only_on_desktop_dock() {
        let features = DockConfig::default();
        assert!(extras(&features, false).is_empty());
        assert_eq!(extras(&features, true), vec![Extra::Downloads, Extra::RecycleBin]);
    }

    #[test]
    fn extras_respect_switches() {
        let mut features = DockConfig::default();
        features.show_downloads = false;
        assert_eq!(extras(&features, true), vec![Extra::RecycleBin]);
        features.show_recycle_bin = false;
        assert!(extras(&features, true).is_empty());
    }

    #[test]
    fn newest_entries_sorts_desc_and_limits() {
        let t = SystemTime::UNIX_EPOCH;
        let entries = vec![
            (PathBuf::from("a"), t + Duration::from_secs(1)),
            (PathBuf::from("b"), t + Duration::from_secs(3)),
            (PathBuf::from("c"), t + Duration::from_secs(2)),
        ];
        assert_eq!(newest_entries(entries, 2), vec![PathBuf::from("b"), PathBuf::from("c")]);
    }

    #[test]
    fn a_full_bin_shows_the_full_icon() {
        use windows::Win32::UI::Shell::{SIID_RECYCLER, SIID_RECYCLERFULL};
        assert_eq!(bin_stock_icon(true), SIID_RECYCLERFULL);
        assert_eq!(bin_stock_icon(false), SIID_RECYCLER);
    }
}
