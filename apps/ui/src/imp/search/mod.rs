//! The overview's search: everything Start used to find, in one place.
//!
//! Apps, settings, open windows and session commands are found here, in
//! the UI process, synchronously on every keystroke: the lists are small
//! and must never wait on anything. Files come from `groveshell-search`
//! asynchronously (see `files`). Matching and ranking rules are shared
//! with that process through `groveshell_search_core`.

pub(crate) mod apps;
pub(crate) mod catalog;
pub(crate) mod commands;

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
    /// A packaged app, by AppUserModelID.
    AppsFolder(String),
    /// A Settings page or Control Panel item (`ms-settings:…`, `x.cpl`).
    Uri(String),
    Window(isize),
    Command(SessionAction),
    File(PathBuf),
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
    if query.words.is_empty() {
        return None;
    }
    let folded = fold(title);
    let direct = query
        .words
        .iter()
        .map(|w| match_word_bounded(title, &folded, w))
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
        Target::File(_) => None,
    }
}

thread_local! {
    /// What has been opened from search (apps, settings, windows,
    /// commands), loaded on first use. Files are remembered by
    /// `groveshell-search` instead.
    static USAGE: std::cell::RefCell<Option<UsageHistory>> = const { std::cell::RefCell::new(None) };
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
    match target {
        Target::Window(hwnd) => {
            super::overview::focus_window_from_search(monitor, HWND(*hwnd as *mut c_void));
            return;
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
    super::overview::close_overview(monitor, None);
}

fn shell_open(file: &str, args: Option<&str>, as_admin: bool) {
    use windows::core::{w, PCWSTR};
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let file_w = wide(file);
    let args_w = args.map(wide);
    // SAFETY: every string is nul-terminated and outlives the call;
    // ShellExecuteW is fire-and-forget here.
    let result = unsafe {
        ShellExecuteW(
            HWND(std::ptr::null_mut()),
            if as_admin { w!("runas") } else { w!("open") },
            PCWSTR(file_w.as_ptr()),
            args_w.as_ref().map_or(PCWSTR::null(), |a| PCWSTR(a.as_ptr())),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecute reports success as a value above 32.
    if result.0 as isize <= 32 {
        tracing::warn!(code = result.0 as isize, "search could not open its result");
    }
}
