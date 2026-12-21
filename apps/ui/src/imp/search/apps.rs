//! Installed apps: Start-menu shortcuts and packaged (Store) apps.
//!
//! The list is built on a background thread, which then waits on change
//! notifications for both Start-menu folders and rebuilds when something
//! is installed or removed (and every ten minutes regardless, for
//! packaged apps, whose installs touch no Start-menu folder). A keystroke
//! only ever reads the latest finished list: enumerating the apps folder
//! takes long enough to be felt, and it must never happen under typing.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use groveshell_search_core::query::{fold, MatchKind, Query};
use groveshell_search_core::rank::{score, Kind, UsageHistory};

use super::{match_folded_title, usage_id, Hit, Target};

#[derive(Clone, Debug)]
pub(crate) struct AppItem {
    pub(crate) name: String,
    pub(crate) source: AppSource,
}

#[derive(Clone, Debug)]
pub(crate) enum AppSource {
    /// A `.lnk` under a Start-menu Programs folder.
    Shortcut(PathBuf),
    /// A packaged app's AppUserModelID.
    Packaged(String),
}

static APPS: Mutex<Option<Arc<Vec<AppItem>>>> = Mutex::new(None);
static STARTED: Once = Once::new();
/// How long to wait for a change before rebuilding anyway.
const REFRESH_EVERY: Duration = Duration::from_secs(600);

/// Starts the background enumeration, once. Safe to call repeatedly.
pub(crate) fn start() {
    STARTED.call_once(|| {
        let spawned = std::thread::Builder::new().name("search-apps".into()).spawn(watch_loop);
        if let Err(e) = spawned {
            tracing::warn!(error = ?e, "could not start the app list thread");
        }
    });
}

/// Apps matching `query`, best first. Empty until the first enumeration
/// finishes (a fraction of a second after startup).
pub(crate) fn app_hits(query: &Query, usage: &UsageHistory, now: u64) -> Vec<Hit> {
    start();
    let list = APPS.lock().ok().and_then(|g| g.clone()).unwrap_or_default();
    rank_apps(&list, query, usage, now)
}

// App names often appear with different spacing in the Start menu and
// in product branding. Keep significant punctuation such as C++ and .NET.
fn app_separator(c: char) -> bool {
    c.is_whitespace() || matches!(c, '-' | '_')
}

/// Match a joined query at a word boundary only. For example, "insightsh"
/// can start at "Insights Hub", but "tsh" should not bridge those words.
fn joined_match(name: &str, joined: &str, compact: &mut String) -> Option<MatchKind> {
    if joined.is_empty() || joined.len() > name.len() {
        return None;
    }
    compact.clear();
    compact.extend(name.chars().filter(|&c| !app_separator(c)));
    if compact.as_str() == joined {
        return Some(MatchKind::Whole);
    }
    if compact.starts_with(joined) {
        return Some(MatchKind::Prefix);
    }
    let mut offset = 0;
    for word in name.split(app_separator).filter(|w| !w.is_empty()) {
        offset += word.len();
        if compact[offset..].starts_with(joined) {
            return Some(MatchKind::WordStart);
        }
    }
    None
}

/// Ranks `list` against `query`. An app that has both a shortcut and a
/// packaged entry under the same name appears once, as the shortcut.
pub(crate) fn rank_apps(list: &[AppItem], query: &Query, usage: &UsageHistory, now: u64) -> Vec<Hit> {
    let joined: String = query.words.iter()
        .flat_map(|w| w.chars())
        .filter(|&c| !app_separator(c))
        .collect();
    // Reuse the scratch space across the entire catalog on each keystroke.
    let mut compact = String::new();
    let mut seen = HashSet::new();
    let shortcuts = list.iter().filter(|a| matches!(a.source, AppSource::Shortcut(_)));
    let packaged = list.iter().filter(|a| matches!(a.source, AppSource::Packaged(_)));
    let mut hits: Vec<Hit> = shortcuts
        .chain(packaged)
        .filter_map(|app| {
            let name = fold(&app.name);
            let quality = match_folded_title(&app.name, &name, query)
                .max(joined_match(&name, &joined, &mut compact))?;
            if !seen.insert(name) {
                return None;
            }
            let (target, icon_key) = match &app.source {
                AppSource::Shortcut(p) => (Target::Launch(p.clone()), p.to_string_lossy().into_owned()),
                AppSource::Packaged(id) => (Target::AppsFolder(id.clone()), format!(r"shell:AppsFolder\{id}")),
            };
            let boost = usage_id(&target).map(|id| usage.boost(&id, now)).unwrap_or(0.0);
            Some(Hit {
                kind: Kind::App,
                title: app.name.clone(),
                subtitle: "App".to_string(),
                score: score(Kind::App, quality, boost, 0.0),
                target,
                icon_key: Some(icon_key),
            })
        })
        .collect();
    hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.title.cmp(&b.title)));
    hits
}

/// Every `.lnk` under `dir`, recursively, named by its file stem.
pub(crate) fn collect_shortcuts(dir: &Path, out: &mut Vec<AppItem>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_shortcuts(&path, out);
        } else if path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("lnk")) {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                out.push(AppItem { name: stem.to_string(), source: AppSource::Shortcut(path.clone()) });
            }
        }
    }
}

fn start_menu_dirs() -> Vec<PathBuf> {
    ["APPDATA", "ProgramData"]
        .iter()
        .filter_map(|var| std::env::var_os(var))
        .map(|base| PathBuf::from(base).join(r"Microsoft\Windows\Start Menu\Programs"))
        .collect()
}

fn enumerate() -> Vec<AppItem> {
    let mut apps = Vec::new();
    for dir in start_menu_dirs() {
        collect_shortcuts(&dir, &mut apps);
    }
    apps.extend(packaged_apps());
    apps
}

/// Packaged apps from `shell:AppsFolder`: the items whose parsing name is
/// an AppUserModelID (`Package_publisher!App`). The folder also lists
/// desktop apps, but those are the Start-menu shortcuts already found.
fn packaged_apps() -> Vec<AppItem> {
    use windows::core::w;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{
        BHID_EnumItems, IEnumShellItems, IShellItem, SHCreateItemFromParsingName, SIGDN_NORMALDISPLAY,
        SIGDN_PARENTRELATIVEPARSING,
    };

    let mut apps = Vec::new();
    // SAFETY: COM is initialised on this thread by `watch_loop`. Every
    // string the shell returns is copied and then freed with
    // `CoTaskMemFree`; interfaces release themselves on drop.
    unsafe {
        let Ok(folder) = SHCreateItemFromParsingName::<_, _, IShellItem>(w!("shell:AppsFolder"), None) else {
            return apps;
        };
        let Ok(items) = folder.BindToHandler::<_, IEnumShellItems>(None, &BHID_EnumItems) else {
            return apps;
        };
        loop {
            let mut batch = [None];
            let mut fetched = 0u32;
            if items.Next(&mut batch, Some(&mut fetched)).is_err() || fetched == 0 {
                break;
            }
            let Some(item) = batch[0].take() else { break };
            let take = |sigdn| {
                item.GetDisplayName(sigdn).ok().map(|p| {
                    let s = p.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(p.0 as *const _));
                    s
                })
            };
            let (Some(name), Some(id)) = (take(SIGDN_NORMALDISPLAY), take(SIGDN_PARENTRELATIVEPARSING)) else {
                continue;
            };
            if id.contains('!') && !name.is_empty() {
                apps.push(AppItem { name, source: AppSource::Packaged(id) });
            }
        }
    }
    apps
}

fn watch_loop() {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HANDLE, WAIT_TIMEOUT};
    use windows::Win32::Storage::FileSystem::{
        FindFirstChangeNotificationW, FindNextChangeNotification,
        FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
    };
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
    use windows::Win32::System::Threading::WaitForMultipleObjects;

    // SAFETY: COM for this thread only, for the apps-folder enumeration.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    // SAFETY: each path is nul-terminated and outlives its call. The
    // handles live as long as this thread, which is the process.
    let handles: Vec<HANDLE> = start_menu_dirs()
        .iter()
        .filter_map(|dir| {
            let wide: Vec<u16> = dir.as_os_str().to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
            unsafe {
                FindFirstChangeNotificationW(
                    PCWSTR(wide.as_ptr()),
                    true,
                    FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME,
                )
                .ok()
            }
        })
        .collect();

    loop {
        let list = enumerate();
        tracing::debug!(apps = list.len(), "app list rebuilt");
        if let Ok(mut slot) = APPS.lock() {
            *slot = Some(Arc::new(list));
        }
        if handles.is_empty() {
            std::thread::sleep(REFRESH_EVERY);
            continue;
        }
        // SAFETY: `handles` are valid change-notification handles.
        let woke = unsafe { WaitForMultipleObjects(&handles, false, REFRESH_EVERY.as_millis() as u32) };
        if woke != WAIT_TIMEOUT {
            // An install writes several shortcuts in a burst; let it settle,
            // then re-arm every handle (re-arming an unsignalled one is
            // harmless).
            std::thread::sleep(Duration::from_secs(2));
            for &h in &handles {
                // SAFETY: as above.
                unsafe {
                    let _ = FindNextChangeNotification(h);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use groveshell_search_core::query::Query;
    use groveshell_search_core::rank::UsageHistory;
    use std::path::PathBuf;

    fn lnk(name: &str) -> AppItem {
        AppItem { name: name.into(), source: AppSource::Shortcut(PathBuf::from(format!(r"C:\Start\{name}.lnk"))) }
    }

    fn pkg(name: &str) -> AppItem {
        AppItem { name: name.into(), source: AppSource::Packaged(format!("{name}_x!App")) }
    }

    #[test]
    fn joined_app_names_match_as_whole_names_prefixes_and_later_words() {
        let list = [lnk("My F1 Insights Hub"), pkg("F1 Insights Hub Pro"), lnk("F1 Insights Hub")];
        for text in ["F1InsightsHub", "f1insights", "F1Insights H", "f1-insights_hub"] {
            let hits = rank_apps(&list, &Query::parse(text), &UsageHistory::default(), 0);
            let titles: Vec<_> = hits.iter().map(|h| h.title.as_str()).collect();
            assert_eq!(titles, ["F1 Insights Hub", "F1 Insights Hub Pro", "My F1 Insights Hub"], "{text}");
            assert!(matches!(hits[0].target, Target::Launch(_)));
            assert!(matches!(hits[1].target, Target::AppsFolder(_)));
            assert!(hits[1].score > hits[2].score);
            if text == "F1InsightsHub" {
                assert!(hits[0].score > hits[1].score);
            }
        }
    }

    #[test]
    fn joined_search_preserves_symbols_filters_and_existing_word_matching() {
        let list = [lnk("F1 Insights Hub"), lnk("C++ Builder"), lnk("C Builder")];
        let search = |text| rank_apps(&list, &Query::parse(text), &UsageHistory::default(), 0);
        for text in ["", "ext:lnk", r"C:\Start", "F1Insights missing", "1insights", "_"] {
            assert!(search(text).is_empty(), "{text}");
        }
        assert_eq!(search("hub f1")[0].title, "F1 Insights Hub");
        let hits = search("c++builder");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "C++ Builder");
    }

    #[test]
    fn shortcut_beats_duplicate_appsfolder_item() {
        let hits = rank_apps(&[pkg("Firefox"), lnk("Firefox")], &Query::parse("fire"), &UsageHistory::default(), 0);
        assert_eq!(hits.len(), 1);
        assert!(matches!(hits[0].target, Target::Launch(_)));
    }

    #[test]
    fn used_apps_rank_first_among_equals() {
        let mut usage = UsageHistory::default();
        usage.record(r"app:c:\start\calendar.lnk", 0);
        let hits = rank_apps(&[lnk("Calculator"), lnk("Calendar")], &Query::parse("cal"), &usage, 0);
        assert_eq!(hits[0].title, "Calendar");
    }

    #[test]
    fn initials_find_an_app() {
        let hits = rank_apps(&[lnk("Visual Studio Code"), lnk("Notepad")], &Query::parse("vsc"), &UsageHistory::default(), 0);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Visual Studio Code");
    }

    #[test]
    fn packaged_apps_open_through_the_apps_folder() {
        let hits = rank_apps(&[pkg("Settings")], &Query::parse("sett"), &UsageHistory::default(), 0);
        assert!(matches!(&hits[0].target, Target::AppsFolder(id) if id == "Settings_x!App"));
        assert_eq!(hits[0].icon_key.as_deref(), Some(r"shell:AppsFolder\Settings_x!App"));
    }

    #[test]
    fn shortcuts_in_the_start_menu_are_collected() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("Tools")).unwrap();
        std::fs::write(dir.path().join("Tools").join("Paint.lnk"), b"").unwrap();
        std::fs::write(dir.path().join("readme.txt"), b"").unwrap();
        let mut found = Vec::new();
        collect_shortcuts(dir.path(), &mut found);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "Paint");
    }
}
