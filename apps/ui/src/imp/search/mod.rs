//! The overview's search: everything Start used to find, in one place.
//!
//! Apps, settings, open windows and session commands are found here, in
//! the UI process, synchronously on every keystroke: the lists are small
//! and must never wait on anything. Files come from `groveshell-search`
//! asynchronously (see `files`). Matching and ranking rules are shared
//! with that process through `groveshell_search_core`.

pub(crate) mod apps;
mod answers;
pub(crate) mod catalog;
pub(crate) mod commands;
pub(crate) mod editor;
pub(crate) mod files;
pub(crate) mod panel;
pub(crate) mod sections;

use std::ffi::c_void;
use std::path::PathBuf;

use groveshell_search_core::query::{fold, match_word_bounded, MatchKind, Query};
use groveshell_search_core::rank::{score, Kind, UsageHistory};
use windows::Win32::Foundation::HWND;

use super::session_menu::SessionAction;

/// What activating a result does.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Target {
    /// A shortcut or program, opened with the shell.
    Launch(PathBuf),
    /// A registered desktop or packaged app, by shell parsing name.
    AppsFolder(String),
    /// A Settings page or Control Panel item (`ms-settings:…`, `x.cpl`).
    Uri(String),
    Window(isize),
    Command(SessionAction),
    File(PathBuf),
    Copy(String),
}

/// One result row.
#[derive(Clone, Debug)]
pub(crate) struct Hit {
    pub(crate) kind: Kind,
    pub(crate) title: String,
    pub(crate) subtitle: String,
    pub(crate) target: Target,
    pub(crate) score: f32,
    /// What to ask `app_icons` for when the row is drawn: a path or a
    /// `shell:AppsFolder\…` name. Resolved at paint time, not here, so a
    /// keystroke never waits on the shell for icons of rows that are
    /// never shown.
    pub(crate) icon_key: Option<String>,
}

/// How well a display name (an app, a setting, a window title) matches.
///
/// Every query word must match a word of the name, with camel case
/// counting as a word start. Failing that, the query as one word may
/// match the name's initials ("vsc" → Visual Studio Code), which counts
/// as a weak match. Path words and `ext:` don't apply to these names, so
/// a query made only of those matches nothing here.
pub(crate) fn match_title(title: &str, query: &Query) -> Option<MatchKind> {
    match_folded_title(title, &fold(title), query)
}

fn match_folded_title(title: &str, folded: &str, query: &Query) -> Option<MatchKind> {
    if query.words.is_empty() {
        return None;
    }
    let direct = query
        .words
        .iter()
        .map(|w| match_word_bounded(title, folded, w))
        .try_fold(MatchKind::Whole, |acc, m| m.map(|m| acc.min(m)));
    if direct.is_some() {
        return direct;
    }
    let initials: String = folded
        .split(|c: char| !c.is_alphanumeric())
        .filter_map(|w| w.chars().next())
        .collect();
    let joined: String = query.words.concat();
    (joined.chars().count() >= 2 && initials.starts_with(&joined)).then_some(MatchKind::Substring)
}

/// Seconds since the Unix epoch, for usage history.
pub(crate) fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The id usage history keeps for a target, if it keeps one here. Files
/// are remembered by `groveshell-search`, which ranks them.
pub(crate) fn usage_id(target: &Target) -> Option<String> {
    match target {
        Target::Launch(p) => Some(format!("app:{}", fold(&p.to_string_lossy()))),
        Target::AppsFolder(id) => Some(format!("app:{}", fold(id))),
        Target::Uri(u) => Some(format!("setting:{}", fold(u))),
        Target::Window(hwnd) => {
            groveshell_window_model::describe(*hwnd).and_then(|r| r.exe_name).map(|e| format!("window:{}", fold(&e)))
        }
        Target::Command(a) => Some(format!("command:{a:?}")),
        Target::File(_) | Target::Copy(_) => None,
    }
}

thread_local! {
    /// What has been opened from search (apps, settings, windows,
    /// commands), loaded on first use. Files are remembered by
    /// `groveshell-search` instead.
    static USAGE: std::cell::RefCell<Option<UsageHistory>> = const { std::cell::RefCell::new(None) };
}

thread_local! {
    // Don't persist a second copy of the file service's private history.
    static RECENT: std::cell::RefCell<Vec<Hit>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn remember_document(hit: &Hit) {
    if hit.kind == Kind::File {
        RECENT.with(|r| {
            let mut docs = r.borrow_mut();
            docs.retain(|d| d.target != hit.target);
            docs.insert(0, hit.clone());
            docs.truncate(5);
        });
    }
}

fn usage_path() -> Option<PathBuf> {
    groveshell_common::paths::data_dir().ok().map(|d| d.join("search-usage.json"))
}

/// Runs `f` with the usage history, loading it on first use.
pub(crate) fn with_usage<R>(f: impl FnOnce(&UsageHistory) -> R) -> R {
    USAGE.with(|u| {
        let mut u = u.borrow_mut();
        let history = u.get_or_insert_with(|| usage_path().map(|p| UsageHistory::load(&p)).unwrap_or_default());
        f(history)
    })
}

/// Remembers that `target` was opened, and saves.
fn record_use(target: &Target) {
    let Some(id) = usage_id(target) else { return };
    USAGE.with(|u| {
        let mut u = u.borrow_mut();
        let history = u.get_or_insert_with(|| usage_path().map(|p| UsageHistory::load(&p)).unwrap_or_default());
        history.record(&id, now_secs());
        if let Some(path) = usage_path() {
            if let Err(e) = history.save(&path) {
                tracing::warn!(error = ?e, "could not save search usage");
            }
        }
    });
}

/// Forgets everything opened from search (the files side is cleared by
/// `groveshell-search`).
pub(crate) fn clear_usage() {
    files::clear_history();
    RECENT.with(|r| r.borrow_mut().clear());
    USAGE.with(|u| *u.borrow_mut() = Some(UsageHistory::default()));
    if let Some(path) = usage_path() {
        let _ = std::fs::remove_file(path);
    }
}

/// Open windows on `monitor` whose title or executable matches.
pub(crate) fn window_hits(monitor: &str, query: &Query, usage: &UsageHistory, now: u64) -> Vec<Hit> {
    let tracked = tracked_windows(monitor);
    let mut hits: Vec<Hit> = tracked
        .into_iter()
        .filter_map(|hwnd| {
            let record = groveshell_window_model::describe(hwnd)?;
            let exe = record.exe_name.clone().unwrap_or_default();
            let quality = match_title(&record.title, query)
                .or_else(|| match_title(exe.trim_end_matches(".exe"), query))?;
            let target = Target::Window(hwnd);
            let boost = (!exe.is_empty()).then(|| usage.boost(&format!("window:{}", fold(&exe)), now)).unwrap_or(0.0);
            Some(Hit {
                kind: Kind::Window,
                title: record.title,
                subtitle: exe,
                score: score(Kind::Window, quality, boost, 0.0),
                target,
                icon_key: None,
            })
        })
        .collect();
    hits.sort_by(|a, b| b.score.total_cmp(&a.score));
    hits
}

/// Every window the workspaces on `monitor` track. Reads `STATE`, so it
/// must not be called while `STATE` is borrowed.
fn tracked_windows(monitor: &str) -> Vec<isize> {
    super::state::STATE.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|st| st.workspaces.get(monitor))
            .map(|t| t.workspace_ids().to_vec().into_iter().flat_map(|id| t.windows_on(id)).collect())
            .unwrap_or_default()
    })
}

/// Opens a result. `open_folder` opens the folder holding a file or
/// program (selecting it) instead of the thing itself. The caller has
/// already cleared the query; this closes the overview where that makes
/// sense (everything but a session command, which ends the session or
/// locks it anyway).
pub(crate) fn activate(monitor: &str, overview_hwnd: HWND, target: &Target, open_folder: bool, as_admin: bool) {
    record_use(target);
    if let Target::File(path) = target {
        files::opened(path);
    }
    match target {
        Target::Window(hwnd) => {
            super::overview::focus_window_from_search(monitor, HWND(*hwnd as *mut c_void));
            return;
        }
        Target::Copy(value) => {
            if !copy_text(overview_hwnd, value) { return; }
        }
        Target::Command(action) => {
            super::overview::close_overview(monitor, None);
            super::session_menu::confirm_and_execute(overview_hwnd, *action);
            return;
        }
        Target::Launch(path) | Target::File(path) if open_folder => {
            let args = format!("/select,\"{}\"", path.display());
            shell_open("explorer.exe", Some(&args), false);
        }
        Target::Launch(path) | Target::File(path) => shell_open(&path.to_string_lossy(), None, as_admin),
        Target::AppsFolder(id) => shell_open(&format!(r"shell:AppsFolder\{id}"), None, as_admin),
        Target::Uri(uri) => shell_open(uri, None, false),
    }
    super::overview::close_overview_for_launch(monitor);
}

fn shell_open(file: &str, args: Option<&str>, as_admin: bool) {
    super::pending_launch::open(std::path::Path::new(file), args, as_admin, super::pending_launch::cursor_target());
}

/// Everything but files, for `query`. Must run outside any `STATE`
/// borrow: window results read `STATE`.
fn compute(monitor: &str, query: &str) -> Vec<Hit> {
    let q = Query::parse(query);
    let now = now_secs();
    let mut hits = with_usage(|u| {
        let mut hits = apps::app_hits(&q, u, now);
        hits.extend(catalog::setting_hits(&q, u, now));
        hits.extend(commands::command_hits(&q, u, now));
        hits
    });
    let windows = with_usage(|u| window_hits(monitor, &q, u, now));
    hits.extend(windows);
    hits.extend(answers::answer(query));
    hits
}

/// A background enumeration completed. Update only the app provider,
/// leaving pending file requests and the user's current query intact.
pub(crate) fn apps_changed() {
    let active = super::state::STATE.with(|s| {
        let state = s.borrow();
        let Some(st) = state.as_ref() else { return Vec::new() };
        st.overviews.iter()
            .filter(|(_, ov)| ov.search.is_active())
            .map(|(monitor, ov)| (monitor.clone(), ov.search.query.clone()))
            .collect::<Vec<_>>()
    });
    for (monitor, query) in active {
        if query.is_empty() { refresh(&monitor); continue; }
        let q = Query::parse(&query);
        let hits = with_usage(|u| apps::app_hits(&q, u, now_secs()));
        let changed = super::state::STATE.with(|s| {
            let mut state = s.borrow_mut();
            let ov = state.as_mut()?.overviews.get_mut(&monitor)?;
            (ov.search.query == query).then(|| ov.search.replace_apps(hits))
        });
        if changed.is_some() {
            keep_selection_visible(&monitor);
            super::overview::repaint_chrome(&monitor);
        }
    }
}

/// Rebuilds the panel for the overview's current query and repaints.
/// Called after every edit to the query.
pub(crate) fn refresh(monitor: &str) {
    let Some(query) = super::state::STATE.with(|s| {
        s.borrow().as_ref().and_then(|st| st.overviews.get(monitor)).map(|ov| ov.search.query.clone())
    }) else {
        return;
    };
    let others = if query.is_empty() { with_usage(|u| apps::frequent(u, now_secs())) } else { compute(monitor, &query) };
    let files_state = match files::last_status() {
        Some(s) if s.has_status_row() => s,
        _ => sections::FilesState::Pending,
    };
    let ask = super::state::STATE.with(|s| {
        let mut state = s.borrow_mut();
        let ov = state.as_mut()?.overviews.get_mut(monitor)?;
        if ov.search.query != query {
            return None;
        }
        let search = &mut ov.search;
        search.begin_query(others, files_state);
        if query.is_empty() {
            search.suggest(RECENT.with(|r| r.borrow().clone()));
        }
        (!query.is_empty()).then_some((ov.hwnd, search.file_query_id))
    });
    if let Some((hwnd, id)) = ask {
        files::request(hwnd, monitor, id, query, files::GROUPED_LIMIT);
    }
    super::overview::repaint_chrome(monitor);
}

/// In the full file list, asks for the next page once the selection gets
/// near the end of what is loaded.
fn load_more_if_needed(monitor: &str) {
    let ask = super::state::STATE.with(|s| {
        let mut state = s.borrow_mut();
        let ov = state.as_mut()?.overviews.get_mut(monitor)?;
        let search = &mut ov.search;
        let loaded = search.all_files.len();
        let near_end = search.selected + 20 >= loaded;
        if !search.show_all || !near_end {
            return None;
        }
        let limit = files::next_page_limit(loaded, search.sections.files_total)?;
        search.file_query_id = files::next_query_id();
        Some((ov.hwnd, search.file_query_id, search.query.clone(), limit))
    });
    if let Some((hwnd, id, query, limit)) = ask {
        files::request(hwnd, monitor, id, query, limit);
    }
}

/// Consume the wheel over search, including sub-row touchpad movement.
pub(crate) fn on_wheel(monitor: &str, delta: i32) -> bool {
    let changed = super::state::STATE.with(|s| {
        let mut state = s.borrow_mut();
        let search = &mut state.as_mut()?.overviews.get_mut(monitor)?.search;
        search.is_active().then(|| search.wheel(delta))
    });
    if changed == Some(true) {
        keep_selection_visible(monitor);
        load_more_if_needed(monitor);
        super::overview::repaint_chrome(monitor);
    }
    changed.is_some()
}

/// A key the search panel handles while a query is typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Key {
    Up,
    Down,
    PageUp,
    PageDown,
    /// Enter; with Ctrl, open the containing folder instead.
    Enter { open_folder: bool },
    Escape,
}

/// Handles `key` for the overview on `monitor`. Returns `false` when
/// search has nothing to do with it (no query typed), so the caller can
/// treat it as an ordinary overview key: Escape then closes the overview.
pub(crate) fn on_key(monitor: &str, key: Key) -> bool {
    enum Then {
        Repaint,
        Refresh,
        Activate(sections::RowRef, bool),
    }
    let then = super::state::STATE.with(|s| {
        let mut state = s.borrow_mut();
        let ov = state.as_mut()?.overviews.get_mut(monitor)?;
        let search = &mut ov.search;
        if !search.is_active() {
            return None;
        }
        let page = 10;
        Some(match key {
            Key::Up => {
                search.move_selection(-1);
                Then::Repaint
            }
            Key::Down => {
                search.move_selection(1);
                Then::Repaint
            }
            Key::PageUp => {
                search.move_selection(-page);
                Then::Repaint
            }
            Key::PageDown => {
                search.move_selection(page);
                Then::Repaint
            }
            Key::Enter { open_folder } => match search.selected_row() {
                Some(row) => Then::Activate(row, open_folder),
                None => Then::Repaint,
            },
            Key::Escape if search.show_all => {
                search.show_all = false;
                search.selected = 0;
                search.scroll = 0;
                Then::Repaint
            }
            Key::Escape => {
                *search = sections::SearchState { file_query_id: search.file_query_id, ..Default::default() };
                Then::Refresh
            }
        })
    });
    match then {
        None => false,
        Some(Then::Repaint) => {
            keep_selection_visible(monitor);
            load_more_if_needed(monitor);
            super::overview::repaint_chrome(monitor);
            true
        }
        Some(Then::Refresh) => {
            refresh(monitor);
            true
        }
        Some(Then::Activate(row, open_folder)) => {
            activate_row(monitor, row, open_folder, false);
            true
        }
    }
}

/// Group headings and the best match have different heights. Recheck
/// how many rows fit after each shift of the first visible row.
fn keep_selection_visible(monitor: &str) {
    let dpi = super::state::reference_dpi();
    super::state::STATE.with(|s| {
        let mut state = s.borrow_mut();
        let Some(ov) = state.as_mut().and_then(|st| st.overviews.get_mut(monitor)) else { return };
        let search = &mut ov.search;
        search.move_selection(0); // Clamp after asynchronous file results shrink.
        search.scroll = search.scroll.min(search.selected);
        while search.scroll < search.selected {
            let visible = panel::panel_layout(monitor, dpi, search).rows.len().max(1);
            if search.selected < search.scroll + visible {
                break;
            }
            search.scroll = search.selected + 1 - visible;
        }
    });
}

pub(crate) fn shortcut_action(monitor: &str, index: usize) {
    if index != 1 {
        activate_row(monitor, sections::RowRef::Best, index == 2, false);
        return;
    }
    let target = super::state::STATE.with(|s| {
        Some(s.borrow().as_ref()?.overviews.get(monitor)?.search.sections.best.as_ref()?.target.clone())
    });
    if let Some(Target::Launch(path)) = target {
        if super::dock::pinned_paths().contains(&path) {
            super::dock::unpin_app(&path);
        } else {
            super::dock::pin_app(path);
        }
        super::overview::rebuild_open_overview_pages(monitor);
    }
}

/// Acts on a row: opens a result, expands "Show all", or opens Settings
/// for the file-search status row.
pub(crate) fn activate_row(monitor: &str, row: sections::RowRef, open_folder: bool, as_admin: bool) {
    use sections::RowRef;
    match row {
        RowRef::ShowAll => {
            let ask = super::state::STATE.with(|s| {
                let mut state = s.borrow_mut();
                let ov = state.as_mut()?.overviews.get_mut(monitor)?;
                let search = &mut ov.search;
                search.show_all = true;
                search.selected = 0;
                search.scroll = 0;
                search.all_files = search.files.clone();
                search.file_query_id = files::next_query_id();
                Some((ov.hwnd, search.file_query_id, search.query.clone()))
            });
            if let Some((hwnd, id, query)) = ask {
                files::request(hwnd, monitor, id, query, files::PAGE);
            }
            super::overview::repaint_chrome(monitor);
        }
        RowRef::FilesStatus => {
            super::overview::close_overview(monitor, None);
            super::bar::open_settings_page(Some("search"));
        }
        RowRef::Best | RowRef::Group(..) | RowRef::AllFile(_) => {
            let picked = super::state::STATE.with(|s| {
                let mut state = s.borrow_mut();
                let ov = state.as_mut()?.overviews.get_mut(monitor)?;
                let hit = ov.search.hit(row)?;
                if !open_folder { remember_document(hit); }
                let target = hit.target.clone();
                ov.search = sections::SearchState::default();
                Some((target, ov.hwnd))
            });
            if let Some((target, overview_hwnd)) = picked {
                activate(monitor, overview_hwnd, &target, open_folder, as_admin);
            }
        }
    }
}

/// The search panel's right-click menu for `row`.
pub(crate) fn show_row_menu(monitor: &str, overview_hwnd: HWND, row: sections::RowRef) {
    use windows::core::w;
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, SetForegroundWindow, TrackPopupMenu, MF_STRING,
        TPM_LEFTALIGN, TPM_RETURNCMD, TPM_TOPALIGN,
    };
    const OPEN: usize = 1;
    const OPEN_FOLDER: usize = 2;
    const COPY_PATH: usize = 3;
    const RUN_AS_ADMIN: usize = 4;

    let Some(target) = super::state::STATE.with(|s| {
        s.borrow().as_ref()?.overviews.get(monitor)?.search.hit(row).map(|h| h.target.clone())
    }) else {
        return;
    };
    let path = match &target {
        Target::Launch(p) | Target::File(p) => Some(p.clone()),
        _ => None,
    };
    let runnable = match &target {
        Target::Launch(_) | Target::AppsFolder(_) => true,
        Target::File(p) => p.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe")),
        _ => false,
    };
    // SAFETY: a standard synchronous popup-menu sequence; `menu` is
    // destroyed on every path.
    let chosen = unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, OPEN, w!("Open"));
        if path.is_some() {
            let _ = AppendMenuW(menu, MF_STRING, OPEN_FOLDER, w!("Open file location"));
            let _ = AppendMenuW(menu, MF_STRING, COPY_PATH, w!("Copy path"));
        }
        if runnable {
            let _ = AppendMenuW(menu, MF_STRING, RUN_AS_ADMIN, w!("Run as administrator"));
        }
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(overview_hwnd);
        let chosen = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN, pt.x, pt.y, 0, overview_hwnd, None);
        let _ = DestroyMenu(menu);
        chosen.0 as usize
    };
    // The popup pumps messages, including provider results that can reorder rows.
    let unchanged = super::state::STATE.with(|s| {
        let state = s.borrow();
        let ov = state.as_ref()?.overviews.get(monitor)?;
        Some(ov.hwnd == overview_hwnd && ov.search.hit(row)?.target == target)
    });
    if unchanged != Some(true) { return; }
    match chosen {
        OPEN => activate_row(monitor, row, false, false),
        OPEN_FOLDER => activate_row(monitor, row, true, false),
        RUN_AS_ADMIN => activate_row(monitor, row, false, true),
        COPY_PATH => {
            if let Some(p) = path {
                copy_text(overview_hwnd, &p.to_string_lossy());
            }
        }
        _ => {}
    }
}

/// Puts `text` on the clipboard.
fn copy_text(owner: HWND, text: &str) -> bool {
    use windows::Win32::Foundation::{GlobalFree, HANDLE};
    use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    const CF_UNICODETEXT: u32 = 13;
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: fill the allocated block while locked. Ownership passes to
    // Windows only on successful publication, otherwise we free it here.
    unsafe {
        let Ok(block) = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2) else { return false };
        let dst = GlobalLock(block) as *mut u16;
        let mut copied = false;
        if !dst.is_null() {
            std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
            let _ = GlobalUnlock(block);
            if OpenClipboard(owner).is_ok() {
                copied = EmptyClipboard().is_ok() && SetClipboardData(CF_UNICODETEXT, HANDLE(block.0)).is_ok();
                let _ = CloseClipboard();
            }
        }
        if !copied {
            let _ = GlobalFree(block);
        }
        copied
    }
}
