//! The system tray icon and its right-click context menu.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};

use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::CreateSolidBrush;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NIN_BALLOONUSERCLICK, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow, DispatchMessageW,
    GetCursorPos, GetMessageW, LoadCursorW, LoadImageW, PostMessageW, PostQuitMessage,
    SetForegroundWindow, SetTimer, TrackPopupMenu, TranslateMessage, IDC_ARROW, IMAGE_ICON, LR_DEFAULTSIZE,
    MF_STRING, MSG, TPM_LEFTALIGN, TPM_RETURNCMD, TPM_TOPALIGN, WM_APP, WM_CLOSE, WM_DESTROY,
    WM_LBUTTONUP, WM_RBUTTONUP, WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
};

use super::process::ManagedProcesses;
use super::update;

pub(crate) const WM_TRAYICON: u32 = WM_APP + 1;
/// Posted (from `settings_pipe_listener`'s spawned thread, via
/// `PostMessageW` — never a direct Win32 call off the UI thread, same
/// rule `apps/ui`'s `config_reload_listener` follows) when another
/// process asks this already-running instance to show its settings
/// window, instead of spawning a second, redundant one.
const WM_SETTINGS_SHOW: u32 = WM_APP + 2;
/// File search was just installed: hand over to the installed copy.
const WM_SWITCH_TO_INSTALLED: u32 = WM_APP + 3;
/// The page `WM_SETTINGS_SHOW` should open at (a nav index), or
/// `usize::MAX` for whatever page was showing.
static PENDING_PAGE: AtomicUsize = AtomicUsize::new(usize::MAX);

/// Records the page named by `--page`/`SETTINGS_SHOW` for the next show.
fn request_page(page: Option<&str>) {
    let index = page.and_then(super::nav::nav_index_for).unwrap_or(usize::MAX);
    PENDING_PAGE.store(index, Ordering::SeqCst);
}

fn show_requested_page() {
    let page = PENDING_PAGE.swap(usize::MAX, Ordering::SeqCst);
    super::window::open_settings_window_at((page != usize::MAX).then_some(page));
}

/// Asks the tray thread to stop this copy of GroveShell and start the one
/// just installed in Program Files (which file search answers).
pub(crate) fn post_switch_to_installed() {
    let raw = TRAY_HWND.load(Ordering::Relaxed);
    if raw == 0 {
        return;
    }
    // SAFETY: a process-lifetime window; posting across threads is safe.
    unsafe {
        let _ = PostMessageW(HWND(raw as *mut std::ffi::c_void), WM_SWITCH_TO_INSTALLED, WPARAM(0), LPARAM(0));
    }
}

fn installed_settings_exe() -> Option<std::path::PathBuf> {
    let dir = std::env::var_os("ProgramFiles").map(|pf| std::path::PathBuf::from(pf).join("GroveShell"))?;
    Some(dir.join("groveshell-settings.exe"))
}

/// Stops the shell, starts the installed Settings (which starts the rest)
/// at the Search page, and quits this one. The startup entry follows.
fn switch_to_installed() {
    let Some(exe) = installed_settings_exe() else { return };
    if std::env::current_exe().is_ok_and(|own| own.eq(&exe)) {
        return; // already the installed copy
    }
    stop_in_background(AfterStop::SwitchToInstalled);
}

/// The second half of [`switch_to_installed`], once the shell is down.
fn start_installed(tray: HWND) {
    let Some(exe) = installed_settings_exe() else { return };
    if super::autostart::is_enabled() {
        super::autostart::set_path(&exe);
    }
    match std::process::Command::new(&exe).args(["--show", "--page", "search"]).spawn() {
        // SAFETY: our own tray window; its WM_DESTROY ends the loop.
        Ok(_) => unsafe {
            let _ = DestroyWindow(tray);
        },
        Err(e) => tracing::error!(error = ?e, "could not start the installed GroveShell"),
    }
}

/// What to do once a background stop has finished.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum AfterStop {
    /// Keep Settings open (Home's Quit button, the tray's Quit GroveShell).
    Stay = 0,
    /// Close Settings too.
    Exit = 1,
    SwitchToInstalled = 2,
}

impl AfterStop {
    fn from_wparam(value: usize) -> Self {
        match value {
            1 => Self::Exit,
            2 => Self::SwitchToInstalled,
            _ => Self::Stay,
        }
    }
}

/// Posted when a background stop is done. `lparam` is the
/// `Box<ManagedProcesses>` it ran on, handed back; `wparam` the
/// [`AfterStop`].
const WM_SHELL_STOPPED: u32 = WM_APP + 5;
/// Posted from a worker thread whose result a page shows: repaint.
const WM_REPAINT_SETTINGS: u32 = WM_APP + 6;

/// Asks the UI thread to repaint the settings window. Safe from any
/// thread: the window itself is only touched on the UI thread.
pub(crate) fn post_repaint() {
    let raw = TRAY_HWND.load(Ordering::Relaxed);
    if raw != 0 {
        // SAFETY: posting to the process-lifetime tray window.
        unsafe {
            let _ = PostMessageW(HWND(raw as *mut std::ffi::c_void), WM_REPAINT_SETTINGS, WPARAM(0), LPARAM(0));
        }
    }
}
/// A stop is running; starting or stopping again waits for it.
static STOPPING: AtomicBool = AtomicBool::new(false);
/// Exit was asked for while a stop that keeps Settings open was running.
static EXIT_AFTER_STOP: AtomicBool = AtomicBool::new(false);

/// Stops the shell on a worker thread, then does `after`.
///
/// Stopping waits on each process in turn, up to ten seconds for the UI
/// alone (it gives the taskbar back, then restores the touchpad
/// settings). Done on this thread, that wait froze the window long
/// enough for Windows to mark Settings "Not responding".
fn stop_in_background(after: AfterStop) {
    if after == AfterStop::Exit {
        super::window::hide();
    }
    if STOPPING.swap(true, Ordering::SeqCst) {
        if after == AfterStop::Exit {
            EXIT_AFTER_STOP.store(true, Ordering::SeqCst);
        }
        return;
    }
    let tray = TRAY_HWND.load(Ordering::Relaxed);
    let processes = PROCESSES.with(|p| p.borrow_mut().take()).unwrap_or_else(ManagedProcesses::new);
    std::thread::spawn(move || {
        let mut processes = processes;
        processes.stop_all();
        let handed_back = Box::into_raw(Box::new(processes));
        // SAFETY: posting to the process-lifetime tray window; the box is
        // reclaimed by the WM_SHELL_STOPPED handler.
        unsafe {
            if PostMessageW(HWND(tray as *mut _), WM_SHELL_STOPPED, WPARAM(after as usize), LPARAM(handed_back as isize))
                .is_err()
            {
                drop(Box::from_raw(handed_back));
            }
        }
    });
}

fn on_shell_stopped(tray: HWND, after: AfterStop, handed_back: *mut ManagedProcesses) {
    // SAFETY: the pointer `stop_in_background` boxed and posted.
    let processes = unsafe { Box::from_raw(handed_back) };
    PROCESSES.with(|p| *p.borrow_mut() = Some(*processes));
    STOPPING.store(false, Ordering::SeqCst);
    super::pages::home::invalidate_health();
    super::window::invalidate();
    let after = if EXIT_AFTER_STOP.swap(false, Ordering::SeqCst) { AfterStop::Exit } else { after };
    match after {
        AfterStop::Stay => {}
        // SAFETY: our own tray window; WM_DESTROY removes the icon and
        // ends the message loop.
        AfterStop::Exit => unsafe {
            let _ = DestroyWindow(tray);
        },
        AfterStop::SwitchToInstalled => start_installed(tray),
    }
}
/// Drives the background update check. The first tick comes a minute
/// after start, so a check never competes with starting the shell; after
/// that it ticks hourly and `update::check_if_due` decides.
const UPDATE_TIMER: usize = 1;
const UPDATE_FIRST_TICK_MS: u32 = 60 * 1000;
const UPDATE_TICK_MS: u32 = 60 * 60 * 1000;

const MENU_ID_OPEN: u32 = 1;
const MENU_ID_TOGGLE: u32 = 2;
const MENU_ID_EXIT: u32 = 3;

thread_local! {
    static PROCESSES: RefCell<Option<ManagedProcesses>> = const { RefCell::new(None) };
}

/// Mirrors the tray window's `HWND` outside any thread-local, so
/// `settings_pipe_listener`'s spawned thread can `PostMessageW` to it —
/// same pattern and same reasoning as `apps/ui/src/imp/state.rs`'s
/// `PRIMARY_BAR_HWND`.
static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);

/// Loads the icon this exe embedded as resource ID 1 (see `build.rs`) at
/// the small size appropriate for a tray icon / window class icon.
fn load_app_icon() -> windows::Win32::UI::WindowsAndMessaging::HICON {
    // SAFETY: `GetModuleHandleW(None)` returns this process's own module
    // handle; resource ID 1 was embedded by this exe's own `build.rs`.
    unsafe {
        let hinstance = GetModuleHandleW(None).expect("own module handle always resolves");
        let hinstance: windows::Win32::Foundation::HINSTANCE = hinstance.into();
        let handle = LoadImageW(
            hinstance,
            windows::core::PCWSTR(1 as *const u16),
            IMAGE_ICON,
            0,
            0,
            LR_DEFAULTSIZE,
        )
        .unwrap_or_default();
        windows::Win32::UI::WindowsAndMessaging::HICON(handle.0)
    }
}

/// Creates the tray icon and settings-window shell, then runs the message
/// loop for the process's lifetime — analogous to `apps/ui`'s own `main()`
/// message loop, but for this single hidden window plus the settings
/// window Task 8 creates alongside it.
pub fn run_message_loop(processes: ManagedProcesses) -> groveshell_common::Result<()> {
    PROCESSES.with(|p| *p.borrow_mut() = Some(processes));

    // SAFETY: every call below either has its own safety comment or is a
    // plain value/query with no aliasing or lifetime requirements.
    unsafe {
        let hinstance = GetModuleHandleW(None).map_err(groveshell_common::Error::Windows)?;
        let hinstance = windows::Win32::Foundation::HINSTANCE(hinstance.0);

        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance,
            lpszClassName: w!("GroveShellSettingsMain"),
            hCursor: LoadCursorW(None, IDC_ARROW).map_err(groveshell_common::Error::Windows)?,
            hbrBackground: CreateSolidBrush(COLORREF(0x00202020)),
            ..Default::default()
        };
        if windows::Win32::UI::WindowsAndMessaging::RegisterClassW(&class) == 0 {
            return Err(groveshell_common::Error::Windows(windows::core::Error::from_win32()));
        }

        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("GroveShellSettingsMain"),
            w!("GroveShell Settings"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            hinstance,
            None,
        )
        .map_err(groveshell_common::Error::Windows)?;

        add_tray_icon(hwnd);
        TRAY_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
        update::set_notify_window(hwnd);
        SetTimer(hwnd, UPDATE_TIMER, UPDATE_FIRST_TICK_MS, None);
        std::thread::spawn(settings_pipe_listener);

        // Started to show the window, not just to sit in the tray: the
        // bar's gear launches it this way when it was not running yet.
        if std::env::args().any(|arg| arg == "--show") {
            let args: Vec<String> = std::env::args().collect();
            let page = args.iter().position(|a| a == "--page").and_then(|i| args.get(i + 1));
            request_page(page.map(String::as_str));
            let _ = PostMessageW(hwnd, WM_SETTINGS_SHOW, WPARAM(0), LPARAM(0));
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    Ok(())
}

fn add_tray_icon(hwnd: HWND) {
    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAYICON,
        hIcon: load_app_icon(),
        ..Default::default()
    };
    let tip = "GroveShell\0".encode_utf16().collect::<Vec<_>>();
    data.szTip[..tip.len()].copy_from_slice(&tip);
    // SAFETY: `data` is a fully-initialized, valid `NOTIFYICONDATAW` for
    // the duration of this synchronous call.
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &data);
    }
}

/// Binds the `groveshell-settings` pipe and, on each `settings.show`
/// message, posts `WM_SETTINGS_SHOW` to the tray window so the actual
/// window-open call happens on the UI thread. Mirrors
/// `apps/ui/src/imp/mod.rs`'s `config_reload_listener` shape exactly.
fn settings_pipe_listener() {
    loop {
        let conn = match groveshell_ipc::pipe::bind_and_accept("groveshell-settings") {
            Ok(conn) => conn,
            Err(e) => {
                tracing::error!(error = ?e, "failed to bind groveshell-settings pipe; retrying");
                std::thread::sleep(std::time::Duration::from_secs(1));
                continue;
            }
        };
        std::thread::spawn(move || handle_settings_show_connection(conn));
    }
}

fn handle_settings_show_connection(mut conn: std::fs::File) {
    let Ok(request) = groveshell_ipc::framing::read_envelope(&mut conn) else { return };
    if request.message_type != groveshell_ipc::message_type::SETTINGS_SHOW {
        return;
    }
    request_page(request.payload.get("page").and_then(|p| p.as_str()));
    let raw = TRAY_HWND.load(Ordering::Relaxed);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut std::ffi::c_void);
    // SAFETY: `hwnd` is a valid, process-lifetime window (set once, right
    // after creation, before this thread is spawned); posting a message
    // across threads is the documented, safe way to hand work back to a
    // window's owning thread.
    unsafe {
        let _ = PostMessageW(hwnd, WM_SETTINGS_SHOW, WPARAM(0), LPARAM(0));
    }
}

/// Copies `text` into a fixed-size, nul-terminated UTF-16 field,
/// truncating if it does not fit.
fn fill(field: &mut [u16], text: &str) {
    let wide: Vec<u16> = text.encode_utf16().take(field.len() - 1).collect();
    field[..wide.len()].copy_from_slice(&wide);
    field[wide.len()] = 0;
}

/// Follows `update::status()` in the tray: the tooltip says when an
/// update is waiting, and a release found by the background check gets
/// one notification, which opens About when clicked.
fn on_update_changed(hwnd: HWND, newly_found: bool) {
    super::window::invalidate();
    let available = match update::status() {
        update::Status::Available(release) => Some(release.version.to_string()),
        _ => None,
    };
    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_TIP,
        ..Default::default()
    };
    fill(&mut data.szTip, if available.is_some() { "GroveShell - update available" } else { "GroveShell" });
    if let (true, Some(version)) = (newly_found, &available) {
        data.uFlags |= NIF_INFO;
        data.dwInfoFlags = NIIF_INFO;
        fill(&mut data.szInfoTitle, &format!("GroveShell {version} is available"));
        fill(&mut data.szInfo, "Click to see what's new and install it.");
    }
    // SAFETY: a fully initialized NOTIFYICONDATAW for our own icon.
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
    }
}

fn remove_tray_icon(hwnd: HWND) {
    let data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    };
    // SAFETY: same contract as `add_tray_icon`.
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &data);
    }
}

pub(crate) fn is_ui_running() -> bool {
    PROCESSES.with(|p| p.borrow_mut().as_mut().map(|proc| proc.is_ui_running()).unwrap_or(false))
}

pub(crate) fn pid_for(name: &str) -> Option<u32> {
    PROCESSES.with(|p| p.borrow_mut().as_mut().and_then(|proc| proc.pid_of(name)))
}

/// Restore-Explorer (if `ui` is running) or Start-GroveShell (if it isn't)
/// — shared by the tray menu's "Toggle" item and Task 9's Home-page
/// button, both of which call this same function rather than duplicating
/// the stop/start logic or reposting a synthetic menu command.
pub(crate) fn toggle_groveshell() {
    if STOPPING.load(Ordering::SeqCst) {
        return; // a stop is still running; it decides what comes next
    }
    if is_ui_running() {
        stop_in_background(AfterStop::Stay);
        return;
    }
    PROCESSES.with(|p| {
        if let Some(proc) = p.borrow_mut().as_mut() {
            proc.start_all();
        }
    });
}

/// Whether a stop is under way, for Home's status line.
pub(crate) fn is_stopping() -> bool {
    STOPPING.load(Ordering::SeqCst)
}

fn show_context_menu(hwnd: HWND) {
    // SAFETY: standard synchronous popup-menu sequence, same shape as
    // `apps/ui/src/imp/dock.rs`'s `show_context_menu`.
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, MENU_ID_OPEN as usize, w!("Open GroveShell Settings"));
        let toggle_label = if is_ui_running() { w!("Quit GroveShell") } else { w!("Start GroveShell") };
        let _ = AppendMenuW(menu, MF_STRING, MENU_ID_TOGGLE as usize, toggle_label);
        let _ = AppendMenuW(menu, MF_STRING, MENU_ID_EXIT as usize, w!("Quit GroveShell and close Settings"));

        let mut point = windows::Win32::Foundation::POINT::default();
        let _ = GetCursorPos(&mut point);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN,
            point.x,
            point.y,
            0,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);

        match cmd.0 as u32 {
            MENU_ID_OPEN => super::window::open_settings_window(),
            MENU_ID_TOGGLE => toggle_groveshell(),
            // Always stop, never start: `stop_all` is a safe no-op when
            // nothing is running (its callees early-return on a `None`
            // tracked child), unlike `toggle_groveshell`, which would
            // spawn fresh, now-unsupervised processes if GroveShell were
            // already stopped.
            MENU_ID_EXIT => stop_in_background(AfterStop::Exit),
            _ => {}
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_TRAYICON => {
            let event = lparam.0 as u32;
            if event == WM_LBUTTONUP {
                super::window::open_settings_window();
            } else if event == WM_RBUTTONUP {
                show_context_menu(hwnd);
            } else if event == NIN_BALLOONUSERCLICK {
                super::window::open_settings_window_at(super::nav::nav_index_for("about"));
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == UPDATE_TIMER => {
            // Re-armed at the hourly interval after the first tick.
            SetTimer(hwnd, UPDATE_TIMER, UPDATE_TICK_MS, None);
            update::check_if_due();
            LRESULT(0)
        }
        m if m == update::WM_UPDATE_CHANGED => {
            on_update_changed(hwnd, wparam.0 == 1);
            LRESULT(0)
        }
        WM_CLOSE => {
            // Asked to close from outside (the installer, before it
            // replaces the files): quit the way the tray menu's "Quit
            // GroveShell and close Settings" does. Closing without
            // stopping first would let the job object kill the shell,
            // which leaves the taskbar auto-hiding.
            stop_in_background(AfterStop::Exit);
            LRESULT(0)
        }
        WM_REPAINT_SETTINGS => {
            super::window::invalidate();
            LRESULT(0)
        }
        WM_SHELL_STOPPED => {
            on_shell_stopped(hwnd, AfterStop::from_wparam(wparam.0), lparam.0 as *mut ManagedProcesses);
            LRESULT(0)
        }
        WM_SETTINGS_SHOW => {
            show_requested_page();
            LRESULT(0)
        }
        WM_SWITCH_TO_INSTALLED => {
            switch_to_installed();
            LRESULT(0)
        }
        WM_DESTROY => {
            remove_tray_icon(hwnd);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
