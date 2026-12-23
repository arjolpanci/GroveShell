//! Installed apps: Start-menu shortcuts and registered Windows apps.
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

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use groveshell_search_core::query::{fold, MatchKind, Query};
use groveshell_search_core::rank::{score, Kind, UsageHistory};

use super::{match_folded_title, usage_id, Hit, Target};

#[derive(Clone, Debug)]
pub(crate) struct AppItem {
    pub(crate) name: String,
    pub(crate) source: AppSource,
    folded: String,
    compact: String,
}

impl AppItem {
    fn new(name: String, source: AppSource) -> Self {
        let folded = fold(&name);
        let compact = folded.chars().filter(|&c| !app_separator(c)).collect();
        Self { name, source, folded, compact }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum AppSource {
    /// A `.lnk` under a Start-menu Programs folder.
    Shortcut(PathBuf),
    /// A desktop or packaged app's parsing name relative to AppsFolder.
    AppsFolder(String),
}

static APPS: Mutex<Option<Arc<Vec<AppItem>>>> = Mutex::new(None);
static STARTED: Once = Once::new();
/// How long to wait for a change before rebuilding anyway.
const REFRESH_EVERY: Duration = Duration::from_secs(600);

pub(crate) const WM_SEARCH_APPS: u32 = WM_APP + 0x2B;

/// Starts the background enumeration, once. Safe to call repeatedly.
pub(crate) fn start(receiver: HWND) {
    let receiver = receiver.0 as isize;
    STARTED.call_once(|| {
        super::history::start(receiver);
        let spawned = std::thread::Builder::new().name("search-apps".into()).spawn(move || watch_loop(receiver));
        if let Err(e) = spawned {
            tracing::warn!(error = ?e, "could not start the app list thread");
        }
    });
}

/// Apps matching `query`, best first. Empty until the first enumeration
/// finishes (a fraction of a second after startup).
pub(crate) fn app_hits(query: &Query, usage: &UsageHistory, now: u64) -> Vec<Hit> {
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
fn joined_match(name: &str, joined: &str, compact: &str) -> Option<MatchKind> {
    if joined.is_empty() || joined.len() > name.len() {
        return None;
    }
    if compact == joined {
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

/// Initials followed by a word prefix, e.g. "vs code" or "vscode".
/// Consume consecutive words only, so unrelated letters cannot match.
fn abbreviated(name: &str, joined: &str) -> bool {
    let mut rest = joined;
    for word in name.split(app_separator) {
        if rest.len() < joined.len() && !rest.is_empty() && word.starts_with(rest) {
            return true;
        }
        let Some(initial) = word.chars().next() else { continue };
        let Some(next) = rest.strip_prefix(initial) else { return false };
        rest = next;
    }
    false
}

/// One missing, extra, replaced or transposed character. Compare the
/// tails at the first mismatch instead of allocating an edit matrix.
fn one_typo(word: &str, typed: &str) -> bool {
    let mut a = word.chars();
    let mut b = typed.chars();
    loop {
        match (a.next(), b.next()) {
            (Some(x), Some(y)) if x == y => continue,
            (Some(x), Some(y)) => {
                let (left, right) = (a.as_str(), b.as_str());
                return left == right
                    || left.strip_prefix(y) == Some(right)
                    || right.strip_prefix(x) == Some(left)
                    || (a.next() == Some(y) && b.next() == Some(x) && a.as_str() == b.as_str());
            }
            (Some(_), None) => return a.as_str().is_empty(),
            (None, Some(_)) => return b.as_str().is_empty(),
            (None, None) => return false,
        }
    }
}

/// Allow one typo across the query. Short names, numbers and punctuation
/// are intentional too often to autocorrect (C++, .NET, version numbers).
fn typo_match(name: &str, query: &Query) -> bool {
    let mut corrected = false;
    for typed in &query.words {
        if name.split(app_separator).any(|word| word.starts_with(typed)) {
            continue;
        }
        if corrected || typed.chars().count() < 5 || !typed.chars().all(char::is_alphabetic) {
            return false;
        }
        if !name.split(app_separator).any(|word| {
            // Anchor the first character: "dmodel" must not bridge "3D Model".
            word.chars().next() == typed.chars().next()
                && word.chars().count() >= 5
                && word.chars().all(char::is_alphabetic)
                && one_typo(word, typed)
        }) {
            return false;
        }
        corrected = true;
    }
    corrected
}

/// A complete product word ("desktop" in "Docker Desktop") should beat
/// a same-named folder, while the exact app name still wins. Prefer the
/// most focused name among ties, leaving room for usage to change the order.
fn app_score(name: &str, query: &Query, quality: MatchKind, boost: f32) -> f32 {
    if matches!(quality, MatchKind::Prefix | MatchKind::WordStart) {
        if let [word] = query.words.as_slice() {
            if word.chars().count() >= 3 && name.split(app_separator).any(|part| part == word) {
                let extra = name.split(app_separator).filter(|s| !s.is_empty()).count().saturating_sub(2);
                // Kind offsets in search-core are +0.6 for apps, +0.2 for folders.
                return score(Kind::App, MatchKind::Whole, boost, 0.0) - 0.22 - 0.04 * extra.min(4) as f32;
            }
        }
    }
    score(Kind::App, quality, boost, 0.0)
}

/// Resolve duplicates once on the worker, keeping Start-menu shortcuts
/// (and their launch arguments) ahead of same-named shell registrations.
fn deduplicate(apps: &mut Vec<AppItem>) {
    apps.sort_by_key(|app| matches!(app.source, AppSource::AppsFolder(_)));
    let mut seen = HashSet::new();
    apps.retain(|app| seen.insert(app.folded.clone()));
}

fn alias_matches(alias: &str, name: &str) -> bool {
    match alias {
        "browser" => matches!(name, "google chrome" | "firefox" | "mozilla firefox" | "microsoft edge" | "brave" | "vivaldi" | "opera"),
        "terminal" => matches!(name, "command prompt" | "powershell" | "windows powershell"),
        "editor" => matches!(name, "notepad" | "notepad++" | "visual studio code" | "sublime text" | "zed"),
        "screenshots" | "screenshot" => matches!(name, "snipping tool" | "snip & sketch"),
        _ => false,
    }
}

#[test]
fn aliases_only_match_installed_products() {
    assert!(alias_matches("browser", "firefox"));
    assert!(!alias_matches("browser", "uninstall firefox"));
    assert!(alias_matches("screenshots", "snipping tool"));
}

pub(super) fn frequent(usage: &UsageHistory, now: u64) -> Vec<Hit> {
    let list = APPS.lock().ok().and_then(|g| g.clone()).unwrap_or_default();
    ranked(&list, &Query::parse(""), usage, now, true)
}

pub(crate) fn rank_apps(list: &[AppItem], query: &Query, usage: &UsageHistory, now: u64) -> Vec<Hit> {
    ranked(list, query, usage, now, false)
}

fn ranked(list: &[AppItem], query: &Query, usage: &UsageHistory, now: u64, suggestions: bool) -> Vec<Hit> {
    if (!suggestions && query.words.is_empty()) || !query.extensions.is_empty() || !query.path_words.is_empty() {
        return Vec::new();
    }
    let joined: String = query.words.iter().flat_map(|w| w.chars()).filter(|&c| !app_separator(c)).collect();
    let mut hits: Vec<Hit> = list
        .iter()
        .filter_map(|app| {
            let name = app.folded.as_str();
            let quality = if suggestions { None } else {
                match_folded_title(&app.name, name, query)
                .max(joined_match(name, &joined, &app.compact))
                .or_else(|| alias_matches(&joined, name).then_some(MatchKind::WordStart))
                .or_else(|| abbreviated(name, &joined).then_some(MatchKind::WordStart))
            };
            if !suggestions && quality.is_none() && !typo_match(name, query) {
                return None;
            }
            let (target, icon_key) = match &app.source {
                AppSource::Shortcut(p) => (Target::Launch(p.clone()), p.to_string_lossy().into_owned()),
                AppSource::AppsFolder(id) => (Target::AppsFolder(id.clone()), format!(r"shell:AppsFolder\{id}")),
            };
            let boost = usage_id(&target).map(|id| usage.boost(&id, now)).unwrap_or(0.0);
            if suggestions && boost <= 0.0 { return None; }
            let score = if suggestions { boost } else { match quality {
                Some(quality) => app_score(name, query, quality, boost),
                // Even a frequently used correction stays below literal matches.
                None => score(Kind::App, MatchKind::Substring, boost.min(0.25), 4.0),
            }};
            Some(Hit {
                kind: Kind::App,
                title: app.name.clone(),
                subtitle: "App".to_string(),
                score,
                target,
                icon_key: Some(icon_key),
            })
        })
        .collect();
    hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.title.cmp(&b.title)));
    if suggestions { hits.truncate(4); }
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
                out.push(AppItem::new(stem.to_string(), AppSource::Shortcut(path)));
            }
        }
    }
}

fn start_menu_dirs() -> Vec<PathBuf> {
    ["APPDATA", "ProgramData"]
        .iter()
        .filter_map(std::env::var_os)
        .map(|base| PathBuf::from(base).join(r"Microsoft\Windows\Start Menu\Programs"))
        .collect()
}

fn enumerate() -> Vec<AppItem> {
    let mut apps = Vec::new();
    for dir in start_menu_dirs() {
        collect_shortcuts(&dir, &mut apps);
    }
    apps.extend(registered_apps());
    deduplicate(&mut apps);
    apps
}

// AppsFolder also contains desktop apps with no Start-menu shortcut.
// Their IDs need not contain the package/application separator '!'.
fn registered_app(name: String, id: String) -> Option<AppItem> {
    if name.trim().is_empty() || id.trim().is_empty() {
        return None;
    }
    Some(AppItem::new(name, AppSource::AppsFolder(id)))
}

fn registered_apps() -> Vec<AppItem> {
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
            if let Some(app) = registered_app(name, id) {
                apps.push(app);
            }
        }
    }
    apps
}

fn watch_loop(receiver: isize) {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HANDLE, WAIT_TIMEOUT};
    use windows::Win32::Storage::FileSystem::{
        FindFirstChangeNotificationW, FindNextChangeNotification, FILE_NOTIFY_CHANGE_DIR_NAME,
        FILE_NOTIFY_CHANGE_FILE_NAME,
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
        // SAFETY: this is the UI thread's long-lived calendar window.
        // No pointer travels with the message. Read the latest list and
        // current query on receipt, even if several installs raced.
        unsafe {
            let _ = PostMessageW(HWND(receiver as *mut _), WM_SEARCH_APPS, WPARAM(0), LPARAM(0));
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
        AppItem::new(name.into(), AppSource::Shortcut(PathBuf::from(format!(r"C:\Start\{name}.lnk"))))
    }

    fn pkg(name: &str) -> AppItem {
        AppItem::new(name.into(), AppSource::AppsFolder(format!("{name}_x!App")))
    }

    fn best_with_folder(list: &[AppItem], text: &str) -> Hit {
        use crate::imp::search::{catalog, sections};
        let q = Query::parse(text);
        let usage = UsageHistory::default();
        let mut hits = rank_apps(list, &q, &usage, 0);
        hits.extend(catalog::setting_hits(&q, &usage, 0));
        let folder = Hit {
            kind: Kind::Folder,
            title: text.into(),
            subtitle: String::new(),
            target: Target::File(text.into()),
            score: score(Kind::Folder, MatchKind::Whole, 0.0, 0.0),
            icon_key: None,
        };
        sections::build_sections(hits, vec![folder], 1, sections::FilesState::Ready).best.unwrap()
    }

    #[test]
    fn product_initials_can_be_followed_by_a_word_prefix() {
        let list = [lnk("Visual Studio Code"), lnk("Visual Studio Community"), pkg("Visual Studio")];
        for text in ["vs code", "vscode", "vs cod"] {
            let hits = rank_apps(&list, &Query::parse(text), &UsageHistory::default(), 0);
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].title, "Visual Studio Code");
        }
    }

    #[test]
    fn a_single_typo_can_find_an_app_without_overriding_literal_matches() {
        let list = [lnk("Docker Desktop"), pkg("Ducker")];
        let search = |text| rank_apps(&list, &Query::parse(text), &UsageHistory::default(), 0);
        for text in ["dokcer", "doker", "dockker", "dockar", "docker desktpo", "doker desk"] {
            assert_eq!(search(text)[0].title, "Docker Desktop", "{text}");
        }
        assert_eq!(search("ducker")[0].title, "Ducker");
        for text in ["dokr", "doker desktpo", "docker missing", "dock3r", "dock+r"] {
            assert!(search(text).is_empty(), "{text}");
        }
        assert!(one_typo("éditeur", "édituer"));
    }

    #[test]
    fn complete_product_words_win_best_match_over_files_and_longer_titles() {
        let list =
            [lnk("DesktopTools"), lnk("Azure Virtual Desktop"), lnk("Docker Desktop"), pkg("Docker Toolbox Pro")];
        for text in ["docker", "desktop"] {
            assert_eq!(best_with_folder(&list, text).title, "Docker Desktop");
        }
        assert_eq!(best_with_folder(&[lnk("Docker Desktop"), pkg("Docker")], "docker").title, "Docker");
        for text in ["docker ext:txt", r"docker C:\work"] {
            assert!(rank_apps(&list, &Query::parse(text), &UsageHistory::default(), 0).is_empty());
        }
    }

    #[test]
    fn desktop_registration_without_a_shortcut_is_searchable_and_launchable() {
        let id = "Docker.DockerForWindows.Settings";
        let app = registered_app("Docker Desktop".into(), id.into()).unwrap();
        for text in ["docker", "desktop", "DockerDesktop", "desktop dock"] {
            let hits = rank_apps(std::slice::from_ref(&app), &Query::parse(text), &UsageHistory::default(), 0);
            assert_eq!(hits[0].target, Target::AppsFolder(id.into()));
            assert_eq!(hits[0].icon_key.as_deref(), Some(r"shell:AppsFolder\Docker.DockerForWindows.Settings"));
        }
        assert!(registered_app(" ".into(), id.into()).is_none());
        assert!(registered_app("Docker Desktop".into(), String::new()).is_none());
    }

    #[test]
    #[ignore = "requires Docker Desktop registered in the current Windows profile"]
    fn installed_docker_search() {
        use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
        use windows::Win32::UI::Shell::{IShellItem, SHCreateItemFromParsingName};
        let start = std::time::Instant::now();
        // SAFETY: this test thread balances COM initialization, and the
        // shell item is released before uninitializing. No app is launched.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
            let list = enumerate();
            eprintln!("{} entries in {:?}", list.len(), start.elapsed());
            for text in ["docker", "desktop"] {
                let hits = rank_apps(&list, &Query::parse(text), &UsageHistory::default(), 0);
                eprintln!("{text}: {:?}", hits.iter().take(5).map(|h| &h.title).collect::<Vec<_>>());
                let app = best_with_folder(&list, text);
                assert_eq!(app.title, "Docker Desktop");
                let path = windows::core::HSTRING::from(app.icon_key.as_ref().unwrap());
                let _: IShellItem = SHCreateItemFromParsingName(&path, None).unwrap();
            }
            let start = std::time::Instant::now();
            for _ in 0..10 {
                for text in ["d", "do", "doc", "dock", "docke", "docker", "desktop", "dokcer", "vs code", "zzz"] {
                    std::hint::black_box(rank_apps(&list, &Query::parse(text), &UsageHistory::default(), 0));
                }
            }
            eprintln!("Mean app query time: {:?}", start.elapsed() / 100);
            CoUninitialize();
        }
    }

    #[test]
    fn joined_app_names_match_as_whole_names_prefixes_and_later_words() {
        let list = [lnk("My 3D Model Viewer"), pkg("3D Model Viewer Pro"), lnk("3D Model Viewer")];
        for text in ["3DModelViewer", "3dmodel", "3DModel V", "3d-model_viewer"] {
            let hits = rank_apps(&list, &Query::parse(text), &UsageHistory::default(), 0);
            let titles: Vec<_> = hits.iter().map(|h| h.title.as_str()).collect();
            assert_eq!(titles, ["3D Model Viewer", "3D Model Viewer Pro", "My 3D Model Viewer"], "{text}");
            assert!(matches!(hits[0].target, Target::Launch(_)));
            assert!(matches!(hits[1].target, Target::AppsFolder(_)));
            assert!(hits[1].score > hits[2].score);
            if text == "3DModelViewer" {
                assert!(hits[0].score > hits[1].score);
            }
        }
    }

    #[test]
    fn joined_search_preserves_symbols_filters_and_existing_word_matching() {
        let list = [lnk("3D Model Viewer"), lnk("C++ Builder"), lnk("C Builder")];
        let search = |text| rank_apps(&list, &Query::parse(text), &UsageHistory::default(), 0);
        for text in ["", "ext:lnk", r"C:\Start", "3DModel missing", "dmodel", "_"] {
            assert!(search(text).is_empty(), "{text}");
        }
        assert_eq!(search("viewer 3d")[0].title, "3D Model Viewer");
        let hits = search("c++builder");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "C++ Builder");
    }

    #[test]
    fn shortcut_beats_duplicate_appsfolder_item() {
        let mut list = vec![pkg("Firefox"), lnk("FireFox")];
        deduplicate(&mut list);
        let hits = rank_apps(&list, &Query::parse("fire"), &UsageHistory::default(), 0);
        assert_eq!(hits.len(), 1);
        assert!(matches!(hits[0].target, Target::Launch(_)));
    }

    #[test]
    fn suggestions_require_actual_usage() {
        let list = [lnk("One"), lnk("Two")];
        let mut usage = UsageHistory::default();
        let hit = rank_apps(&list, &Query::parse("two"), &usage, 0).remove(0);
        usage.record(&usage_id(&hit.target).unwrap(), 1);
        let hits = ranked(&list, &Query::parse(""), &usage, 2, true);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Two");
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
        let hits =
            rank_apps(&[lnk("Visual Studio Code"), lnk("Notepad")], &Query::parse("vsc"), &UsageHistory::default(), 0);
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
