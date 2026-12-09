//! File Explorer's stack: the folders a click on its dock icon fans out.
//!
//! The folders are Explorer's own Quick access list, read from the shell
//! the way Explorer's Home page shows it (pinned folders first, then the
//! ones Windows has noticed being used). Where that cannot be read, the
//! user's standard folders stand in.
//!
//! A click opens the stack at once; a second click within the
//! double-click time folds it away again and opens Explorer instead. The
//! folders are read ahead of time and kept, so opening never waits on
//! the shell.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::core::{w, GUID};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{
    BHID_EnumItems, IEnumShellItems, IShellItem, SHCreateItemFromParsingName, SHGetKnownFolderPath, FOLDERID_Desktop,
    FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Music, FOLDERID_Pictures, FOLDERID_Videos, KNOWN_FOLDER_FLAG,
    SIGDN_FILESYSPATH, SIGDN_NORMALDISPLAY,
};

use windows::Win32::System::SystemServices::{SFGAO_FILESYSTEM, SFGAO_FOLDER};

use super::dock_popover::StackItem;

/// Most folders the stack shows.
const MAX_FOLDERS: usize = 24;

/// The standard folders shown when Quick access cannot be read.
const FALLBACK_FOLDERS: [GUID; 6] =
    [FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Pictures, FOLDERID_Music, FOLDERID_Videos];

/// Whether a dock entry is File Explorer, from its windows' executable or
/// its pinned shortcut.
pub(crate) fn is_explorer_parts(exe: Option<&str>, launch: Option<&Path>) -> bool {
    let exe_match = exe.is_some_and(|e| e.eq_ignore_ascii_case("explorer.exe"));
    let launch_match = launch
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("File Explorer.lnk") || n.eq_ignore_ascii_case("explorer.exe"));
    exe_match || launch_match
}

/// Whether `app` is File Explorer.
pub(crate) fn is_explorer(app: &super::dock::DockApp) -> bool {
    let exe = app.windows.first().and_then(|&h| groveshell_window_model::describe(h)).and_then(|w| w.exe_name);
    is_explorer_parts(exe.as_deref(), app.launch_path.as_deref())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum GateResult {
    /// A first click: wait to see whether a second follows.
    Wait,
    /// The second click of a double click.
    Double,
}

/// Tells a single click from a double click on one icon.
#[derive(Default)]
pub(crate) struct ClickGate {
    first: Option<Instant>,
}

impl ClickGate {
    pub(crate) fn on_click(&mut self, now: Instant, window: Duration) -> GateResult {
        match self.first.take() {
            Some(first) if now.duration_since(first) <= window => GateResult::Double,
            _ => {
                self.first = Some(now);
                GateResult::Wait
            }
        }
    }
}

thread_local! {
    static GATE: std::cell::RefCell<ClickGate> = std::cell::RefCell::new(ClickGate::default());
}

/// Whether a click on File Explorer's icon is the second of a double
/// click.
pub(crate) fn is_double_click() -> bool {
    GATE.with(|g| g.borrow_mut().on_click(Instant::now(), double_click_window())) == GateResult::Double
}

thread_local! {
    /// The folders as last read, so a click shows them at once.
    static CACHE: std::cell::RefCell<Option<Vec<StackItem>>> = const { std::cell::RefCell::new(None) };
}

/// The stack's folders: as last read, re-read in a moment so the next
/// opening is current. The first time, read now.
pub(crate) fn cached_folders() -> Vec<StackItem> {
    let cached = CACHE.with(|c| c.borrow().clone());
    match cached {
        Some(folders) => {
            prefetch(std::time::Duration::from_millis(300));
            folders
        }
        None => {
            let folders = pinned_folders();
            CACHE.with(|c| *c.borrow_mut() = Some(folders.clone()));
            folders
        }
    }
}

/// Reads the folders (and their icons) `after` from now, off the click
/// path.
pub(crate) fn prefetch(after: std::time::Duration) {
    super::dock_popover::run_after(
        after,
        Box::new(|| {
            let folders = pinned_folders();
            CACHE.with(|c| *c.borrow_mut() = Some(folders));
        }),
    );
}

/// The system double-click time.
pub(crate) fn double_click_window() -> Duration {
    // SAFETY: a plain query.
    Duration::from_millis(unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime() } as u64)
}

fn folder_item(path: PathBuf, label: String) -> StackItem {
    let icon = path.to_str().and_then(super::app_icons::for_parsing_name);
    StackItem { label, path, icon }
}

/// The folders in Explorer's Quick access, or the standard ones when it
/// cannot be read.
pub(crate) fn pinned_folders() -> Vec<StackItem> {
    let folders = quick_access_folders();
    if folders.is_empty() {
        fallback_folders()
    } else {
        folders
    }
}

fn quick_access_folders() -> Vec<StackItem> {
    let mut folders = Vec::new();
    // SAFETY: COM is initialised on the UI thread. Every string the shell
    // returns is copied and then freed; interfaces release on drop.
    unsafe {
        let Ok(home) = SHCreateItemFromParsingName::<_, _, IShellItem>(
            w!("shell:::{679f85cb-0220-4080-b29b-5540cc05aab6}"),
            None,
        ) else {
            return folders;
        };
        let Ok(items) = home.BindToHandler::<_, IEnumShellItems>(None, &BHID_EnumItems) else {
            return folders;
        };
        while folders.len() < MAX_FOLDERS {
            let mut batch = [None];
            let mut fetched = 0u32;
            if items.Next(&mut batch, Some(&mut fetched)).is_err() || fetched == 0 {
                break;
            }
            let Some(item) = batch[0].take() else { break };
            let wanted = SFGAO_FOLDER | SFGAO_FILESYSTEM;
            if item.GetAttributes(wanted).map_or(true, |a| a & wanted != wanted) {
                continue;
            }
            let take = |sigdn| {
                item.GetDisplayName(sigdn).ok().map(|p| {
                    let s = p.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(p.0 as *const _));
                    s
                })
            };
            if let (Some(path), Some(label)) = (take(SIGDN_FILESYSPATH), take(SIGDN_NORMALDISPLAY)) {
                if !path.is_empty() {
                    folders.push(folder_item(PathBuf::from(path), label));
                }
            }
        }
    }
    folders
}

fn fallback_folders() -> Vec<StackItem> {
    FALLBACK_FOLDERS
        .iter()
        .filter_map(|id| {
            // SAFETY: the returned string is freed once copied.
            let path = unsafe {
                let raw = SHGetKnownFolderPath(id, KNOWN_FOLDER_FLAG(0), None).ok()?;
                let text = raw.to_string().ok();
                CoTaskMemFree(Some(raw.0 as *const _));
                PathBuf::from(text?)
            };
            if !path.is_dir() {
                return None;
            }
            let label = path.file_name()?.to_string_lossy().into_owned();
            Some(folder_item(path, label))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_explorer_matches_exe_and_shortcut() {
        assert!(is_explorer_parts(Some("Explorer.EXE"), None));
        assert!(is_explorer_parts(None, Some(Path::new(r"C:\Users\a\Start Menu\File Explorer.lnk"))));
        assert!(is_explorer_parts(None, Some(Path::new(r"C:\Windows\explorer.exe"))));
        assert!(!is_explorer_parts(Some("notepad.exe"), Some(Path::new(r"C:\x\Notepad.lnk"))));
        assert!(!is_explorer_parts(None, None));
    }

    #[test]
    fn click_gate_second_click_inside_window_is_double() {
        let mut gate = ClickGate::default();
        let t = Instant::now();
        let window = Duration::from_millis(500);
        assert_eq!(gate.on_click(t, window), GateResult::Wait);
        assert_eq!(gate.on_click(t + Duration::from_millis(300), window), GateResult::Double);
        // The pair is spent: a third click starts over.
        assert_eq!(gate.on_click(t + Duration::from_millis(350), window), GateResult::Wait);
    }

    #[test]
    fn click_gate_slow_second_click_waits_again() {
        let mut gate = ClickGate::default();
        let t = Instant::now();
        let window = Duration::from_millis(500);
        gate.on_click(t, window);
        assert_eq!(gate.on_click(t + Duration::from_millis(900), window), GateResult::Wait);
    }

    #[test]
    fn fallback_order_is_desktop_documents_downloads_pictures_music_videos() {
        use windows::Win32::UI::Shell::{
            FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Music, FOLDERID_Pictures,
            FOLDERID_Videos,
        };
        assert_eq!(
            FALLBACK_FOLDERS,
            [FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Pictures, FOLDERID_Music, FOLDERID_Videos]
        );
    }
}
