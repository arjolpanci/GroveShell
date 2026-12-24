//! Shared right-click menu for desktop and Activities. Shell objects stay
//! on one COM worker. The UI receives only labels and returns an index.
#[path = "jump_list/windows.rs"]
mod shell;
use super::{dock, dock_drop, overview};
use std::{
    cell::RefCell,
    path::PathBuf,
    sync::mpsc::{self, Receiver, Sender},
    time::{Duration, Instant},
};
use windows::core::HSTRING;
use windows::Win32::{
    Foundation::{HWND, LPARAM, POINT, WPARAM},
    System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED},
    UI::WindowsAndMessaging::*,
};

pub(super) const TIMER: usize = 0x4a4c;
const PIN: usize = 1;
const NEW: usize = 2;
const CLOSE: usize = 3;
const FIRST: usize = 10;

#[derive(Clone, Copy)]
struct Window {
    raw: isize,
    pid: u32,
}
impl Window {
    fn hwnd(self) -> HWND {
        HWND(self.raw as _)
    }
    fn capture(raw: isize) -> Option<Self> {
        let mut pid = 0;
        // SAFETY: local output storage, invalid handles return zero.
        unsafe {
            GetWindowThreadProcessId(HWND(raw as _), Some(&mut pid));
        }
        (pid != 0).then_some(Self { raw, pid })
    }
    fn live(self) -> bool {
        Self::capture(self.raw).is_some_and(|w| w.pid == self.pid)
    }
}

pub(super) struct App {
    pin: Option<PathBuf>,
    windows: Vec<Window>,
}
impl App {
    pub fn from_dock(app: &dock::DockApp) -> Self {
        Self {
            pin: app.launch_path.clone(),
            windows: app
                .windows
                .iter()
                .copied()
                .filter_map(Window::capture)
                .collect(),
        }
    }
}

#[derive(Default)]
struct Options {
    labels: Vec<(String, String)>,
    launch: Option<PathBuf>,
    choose: Option<Sender<usize>>,
}

fn load(pin: Option<PathBuf>, win: Option<Window>, tx: Sender<Options>) {
    let win = win.filter(|w| w.live());
    let id = shell::identity(pin.as_deref(), win);
    let packaged = dock_drop::packaged_id(id.clone());
    let launch = pin.or_else(|| {
        let w = win.filter(|w| w.live() && packaged.is_none())?;
        let path = dock_drop::exe_path_of(w.raw)?;
        let name = path.file_name()?.to_str()?;
        (![
            "ApplicationFrameHost.exe",
            "RuntimeBroker.exe",
            "dllhost.exe",
            "rundll32.exe",
        ]
        .iter()
        .any(|n| name.eq_ignore_ascii_case(n)))
        .then_some(path)
    });
    let target = dock_drop::DropTarget::App {
        launch: launch.clone(),
        aumid: packaged,
    };
    let entries = id.as_deref().map(shell::read).unwrap_or_default();
    let (choose, choice) = mpsc::channel();
    let labels = entries
        .iter()
        .map(|e| (e.group.clone(), e.title.clone()))
        .collect();
    if tx
        .send(Options {
            launch,
            labels,
            choose: Some(choose),
        })
        .is_err()
        || entries.is_empty()
    {
        return;
    }
    // Cancellation, menu dismissal and owner destruction all disconnect.
    if let Ok(index) = choice.recv() {
        if let Some(entry) = entries.get(index) {
            entry.invoke(&target);
        }
    }
}

struct Pending {
    owner: HWND,
    foreground: HWND,
    point: POINT,
    monitor: Option<String>,
    app: App,
    start: Instant,
    rx: Receiver<Options>,
}
thread_local! {
    static MENU: std::cell::Cell<Option<HWND>> = const { std::cell::Cell::new(None) };
    static PENDING:RefCell<Option<Pending>>=const{RefCell::new(None)};
}

pub(super) fn active(hwnd: HWND) -> bool {
    MENU.with(|m| m.get() == Some(hwnd))
        || PENDING.with(|p| p.borrow().as_ref().is_some_and(|r| r.owner == hwnd))
}

pub(super) fn cancel(hwnd: HWND) {
    let owner = PENDING.with(|p| p.borrow().as_ref().map(|r| r.owner));
    if owner == Some(hwnd) {
        PENDING.with(|p| p.take());
        // SAFETY: only disarm our own lookup timer.
        unsafe {
            let _ = KillTimer(hwnd, TIMER);
        }
    }
}

pub(super) fn request(owner: HWND, monitor: Option<String>, app: App) {
    if let Some(old) = PENDING.with(|p| p.borrow().as_ref().map(|r| r.owner)) {
        cancel(old);
    }
    if let Some(name) = monitor.as_ref() {
        super::dock_popover::cancel_hover(&super::dock_popover::PopoverAnchor::Dash {
            monitor: name.clone(),
        });
    }
    super::dock_popover::close();
    if monitor.is_none() {
        super::tooltips::update(owner, "");
    }
    let mut point = POINT::default();
    // SAFETY: snapshot focus before doing any asynchronous work.
    let foreground = unsafe {
        if GetCursorPos(&mut point).is_err() {
            return;
        }
        GetForegroundWindow()
    };
    let (tx, rx) = mpsc::channel();
    let pin = app.pin.clone();
    let win = app.windows.first().copied();
    let _ = std::thread::Builder::new()
        .name("dock-jump-list".into())
        .spawn(move || {
            // SAFETY: worker owns the apartment and releases all shell objects
            // inside load before balancing initialization.
            if unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok() {
                load(pin, win, tx);
                unsafe { CoUninitialize() };
            }
        });
    let pending = Pending {
        owner,
        monitor,
        app,
        point,
        foreground,
        rx,
        start: Instant::now(),
    };
    // SAFETY: this timer is stopped before entering a modal menu loop.
    if unsafe { SetTimer(owner, TIMER, 16, None) } == 0 {
        show(pending, Options::default());
    } else {
        PENDING.with(|p| p.replace(Some(pending)));
    }
}

pub(super) fn tick(hwnd: HWND) {
    let ready = PENDING.with(|p| {
        let p = p.borrow();
        let r = p.as_ref().filter(|r| r.owner == hwnd)?;
        match r.rx.try_recv() {
            Ok(options) => Some(options),
            Err(mpsc::TryRecvError::Empty) if r.start.elapsed() < Duration::from_millis(450) => {
                None
            }
            Err(_) => Some(Options::default()),
        }
    });
    if let Some(options) = ready {
        // SAFETY: release timer and pending borrow before TrackPopupMenu.
        unsafe {
            let _ = KillTimer(hwnd, TIMER);
        }
        if let Some(r) = PENDING.with(|p| p.take()) {
            show(r, options);
        }
    }
}

fn caption(text: &str) -> String {
    let clean = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut s: String = clean.chars().take(72).collect();
    if s.len() < clean.len() {
        s.push('…');
    }
    s.replace('&', "&&")
}

fn populate(
    menu: HMENU,
    labels: &[(String, String)],
    launchable: bool,
    pinned: bool,
    windows: usize,
) {
    // SAFETY: the caller owns this menu, and AppendMenuW copies its labels.
    unsafe {
        let add = |id: usize, label: &str| {
            let flags = if id == 0 {
                MF_STRING | MF_GRAYED
            } else {
                MF_STRING
            };
            let _ = AppendMenuW(menu, flags, id, &HSTRING::from(caption(label)));
        };
        let separator = || {
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        };
        let mut last = None;
        for (i, (group, title)) in labels.iter().enumerate() {
            if last != Some(group) {
                if last.is_some() {
                    separator();
                }
                add(0, group);
                last = Some(group);
            }
            add(FIRST + i, title);
        }
        if last.is_some() && (launchable || windows > 0) {
            separator();
        }
        if launchable {
            if !labels.iter().any(|(group, t)| {
                group == "Tasks" && {
                    matches!(
                        t.to_ascii_lowercase().as_str(),
                        "new window" | "open new window"
                    )
                }
            }) {
                add(NEW, "Open new window");
            }
            add(
                PIN,
                if pinned {
                    "Unpin from dock"
                } else {
                    "Pin to dock"
                },
            );
        }
        if windows > 0 {
            add(
                CLOSE,
                if windows == 1 {
                    "Close window"
                } else {
                    "Close all windows"
                },
            );
        }
    }
}

fn show(r: Pending, options: Options) {
    let path = r.app.pin.or(options.launch);
    let pinned = path
        .as_ref()
        .is_some_and(|p| dock::pinned_paths().contains(p));
    let live: Vec<_> = r.app.windows.into_iter().filter(|w| w.live()).collect();
    if live.is_empty() && path.is_none() && options.labels.is_empty() {
        return;
    }
    // SAFETY: menu strings are copied by Windows. No app state borrow
    // crosses SetForegroundWindow or the reentrant TrackPopupMenu.
    let command = unsafe {
        let mut pt = POINT::default();
        if !IsWindowVisible(r.owner).as_bool()
            || GetForegroundWindow() != r.foreground
            || GetCursorPos(&mut pt).is_err()
            || pt.x.abs_diff(r.point.x) > 24
            || pt.y.abs_diff(r.point.y) > 24
        {
            return;
        }
        let Ok(menu) = CreatePopupMenu() else { return };
        populate(menu, &options.labels, path.is_some(), pinned, live.len());
        MENU.with(|m| m.set(Some(r.owner)));
        let _ = SetForegroundWindow(r.owner);
        let id = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN,
            r.point.x,
            r.point.y,
            0,
            r.owner,
            None,
        );
        MENU.with(|m| m.set(None));
        let _ = DestroyMenu(menu);
        id.0 as usize
    };
    match command {
        PIN => {
            if let Some(path) = path {
                if pinned {
                    dock::unpin_app(&path);
                } else {
                    dock::pin_app(path);
                }
                if let Some(m) = r.monitor {
                    overview::rebuild_open_overview_pages(&m);
                } else {
                    super::with_dock_detached(r.owner, |d| d.pins_changed());
                }
            }
        }
        CLOSE => {
            for win in live {
                if win.live() {
                    // SAFETY: send a normal close request, allowing save prompts.
                    unsafe {
                        let _ = PostMessageW(win.hwnd(), WM_CLOSE, WPARAM(0), LPARAM(0));
                    }
                }
            }
        }
        NEW => {
            if let Some(path) = path {
                dock::launch_new_instance(&path);
                if let Some(m) = r.monitor {
                    overview::close_overview_for_launch(&m);
                }
            }
        }
        id if (FIRST..FIRST + options.labels.len()).contains(&id) => {
            if let Some(m) = r.monitor {
                overview::close_overview_for_launch(&m);
            }
            if let Some(tx) = options.choose {
                let _ = tx.send(id - FIRST);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_menu_keeps_command_ids_and_falls_back_without_a_list() {
        let ids = |labels: &[(&str, &str)], launchable, windows| {
            let labels = labels
                .iter()
                .map(|(g, t)| (g.to_string(), t.to_string()))
                .collect::<Vec<_>>();
            // SAFETY: create and inspect a private menu without displaying it.
            unsafe {
                let menu = CreatePopupMenu().unwrap();
                populate(menu, &labels, launchable, true, windows);
                let ids = (0..GetMenuItemCount(menu))
                    .map(|i| GetMenuItemID(menu, i) as usize)
                    .filter(|&id| id != 0 && id != u32::MAX as usize)
                    .collect::<Vec<_>>();
                DestroyMenu(menu).unwrap();
                ids
            }
        };
        assert_eq!(ids(&[], true, 0), [NEW, PIN]);
        assert_eq!(ids(&[], false, 2), [CLOSE]);
        assert_eq!(
            ids(
                &[
                    ("Tasks", "New window"),
                    ("Tasks", "New private window"),
                    ("Recent", "Report")
                ],
                true,
                1
            ),
            [FIRST, FIRST + 1, FIRST + 2, PIN, CLOSE]
        );
        assert_eq!(
            ids(&[("Recent", "New window")], true, 1),
            [FIRST, NEW, PIN, CLOSE]
        );
    }

    #[test]
    fn native_labels_cannot_add_accelerators_or_shortcut_columns() {
        assert_eq!(caption("Work & Home\tfile\nname"), "Work && Home file name");
        assert_eq!(caption(&"火".repeat(90)).chars().count(), 73);
    }

    #[test]
    #[ignore = "read-only Windows Jump List integration, reports counts only"]
    fn installed_lists() {
        // SAFETY: dedicated test apartment. No task is invoked.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
        }
        let mut total = 0;
        for id in [
            "Microsoft.Windows.Explorer",
            "Chrome",
            "MSEdge",
            "Microsoft.VisualStudioCode",
        ] {
            let start = Instant::now();
            let entries = shell::read(id);
            let elapsed = start.elapsed();
            let verbs = entries
                .iter()
                .filter(|e| e.group == "Tasks" && e.has_task_verb())
                .count();
            let tasks = entries.iter().filter(|e| e.group == "Tasks").count();
            eprintln!(
                "{id}: {} entries, {tasks} tasks, {verbs} native commands, {elapsed:?}",
                entries.len()
            );
            total += verbs;
        }
        let exe = PathBuf::from(std::env::var_os("WINDIR").unwrap()).join("explorer.exe");
        let resolved = shell::identity(Some(&exe), None);
        eprintln!("explorer.exe resolved: {}", resolved.is_some());
        if let Some(programs) = std::env::var_os("PROGRAMDATA") {
            let dir = PathBuf::from(programs).join(r"Microsoft\Windows\Start Menu\Programs");
            for (file, id) in [
                ("Google Chrome.lnk", "Chrome"),
                ("Microsoft Edge.lnk", "MSEdge"),
            ] {
                let link = dir.join(file);
                if link.is_file() {
                    let actual = shell::identity(Some(&link), None);
                    eprintln!("{id} shortcut matches: {}", actual.as_deref() == Some(id));
                }
            }
        }
        unsafe { CoUninitialize() };
        assert!(total > 0);
    }
}
