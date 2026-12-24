//! Phase 2: global window move/resize and hot corners.
//!
//! GNOME binds these to the Super key, not Alt — Alt+drag is a
//! per-application convention (GIMP, some window managers) that varies,
//! while Super+drag is the actual GNOME/desktop-environment-wide
//! behavior this shell is modeled on. Getting the real Windows key to
//! do it means swallowing every `LWIN`/`RWIN` key event globally (a
//! low-level keyboard hook that returns non-zero) so Windows never sees
//! them and never pops the Start Menu — the same trick PowerToys-style
//! "remap this key" tools use. That leaves the key free to reassign: a
//! plain tap toggles the Activities overview (`Role`'s "Activities"
//! button, just from the keyboard), and holding it down while
//! left/right-dragging moves or resizes whatever window is under the
//! cursor, tracked through a second low-level hook on the mouse.
//!
//! Both hooks are `_LL` (low-level): they run synchronously, on this
//! thread, for *every* keyboard/mouse event system-wide, blocking
//! further system-wide input dispatch until they return. That rules out
//! calling `SetWindowPos` directly from the mouse hook's `WM_MOUSEMOVE`
//! handler — it sends `WM_WINDOWPOSCHANGING`/`WM_WINDOWPOSCHANGED`
//! *synchronously* to the target window's own thread, and blocking on a
//! foreign process's thread from inside a system-wide input hook is
//! exactly the kind of thing that causes the whole desktop's mouse input
//! to stutter and back up — which is what an earlier version of this
//! module did, and which showed up as the drag visibly lagging behind
//! the cursor and "catching up" in jumps. The hook itself only ever
//! flips a `Cell`; the actual `SetWindowPos` work happens on a plain
//! timer tick (`DRAG_TIMER_ID`) running on this thread's normal message
//! loop, decoupled from the input pipeline entirely.
//!
//! One more consequence of that: the mouse hook must *never* swallow
//! `WM_MOUSEMOVE`. Returning non-zero from a `WH_MOUSE_LL` callback
//! discards the raw input event before Windows updates the system
//! cursor position from it — not just before any window sees a message.
//! Swallowing every move while dragging (to stop the app under the
//! cursor from reacting to it) sounded harmless but actually froze the
//! on-screen cursor and `GetCursorPos` in place for as long as the drag
//! lasted, confirmed live via the timer's own logged ticks reporting the
//! exact same point for a full second of real mouse movement. Letting
//! `WM_MOUSEMOVE` fall through unconditionally costs nothing — nobody
//! but this module's own `DRAG_TIMER_ID` poll needs to react to it.

use std::cell::Cell;
use std::ffi::c_void;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetAncestor, GetCursorPos, GetWindowRect, IsZoomed, KillTimer, SetTimer,
    SetWindowPos, SetWindowsHookExW, ShowWindow, UnhookWindowsHookEx, GA_ROOT, HHOOK,
    KBDLLHOOKSTRUCT, MSLLHOOKSTRUCT, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SW_RESTORE,
    WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP,
    PostMessageW, WM_MOUSEHWHEEL, WM_MOUSEWHEEL,
    WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use super::state::{role_of, Role, STATE};

const VK_LWIN: u32 = 0x5B;
const VK_RWIN: u32 = 0x5C;

/// Polls the cursor for hot-corner dwell — see `check_hot_corners`. Its
/// own timer (rather than reusing the 1s clock timer) because a corner
/// trigger needs to feel instant, not laggy.
pub(crate) const HOTCORNER_TIMER_ID: usize = 4;
pub(crate) const HOTCORNER_INTERVAL_MS: u32 = 100;

/// Drives the in-progress move/resize's `SetWindowPos` calls — see the
/// module docs on why this can't happen directly in the mouse hook.
/// Only runs while a drag is active (started in `start_drag`, stopped
/// in `end_drag`); ~60fps, same cadence as the overview's own animation
/// timer.
pub(crate) const DRAG_TIMER_ID: usize = 5;
const DRAG_TIMER_INTERVAL_MS: u32 = 16;

/// Below this, a resize drag is refused rather than shrinking a window
/// into nothing — a 96-DPI value, scaled at the drag's own monitor DPI
/// same as everything else in this codebase.
const MIN_WINDOW_SIZE: i32 = 120;

#[derive(Clone, Copy)]
enum DragMode {
    Move,
    /// Which edges follow the cursor; the opposite edges stay put. Set
    /// once, from which quadrant of the window the drag started in.
    Resize { grow_right: bool, grow_bottom: bool },
}

#[derive(Clone, Copy)]
struct MoveSizeDrag {
    target: HWND,
    mode: DragMode,
    start_cursor: POINT,
    start_rect: RECT,
}

thread_local! {
    static KEYBOARD_HOOK: Cell<isize> = const { Cell::new(0) };
    static MOUSE_HOOK: Cell<isize> = const { Cell::new(0) };
    static SPACE_PRESS: Cell<KeyPress> = const { Cell::new(KeyPress::Up) };
    static S_PRESS: Cell<KeyPress> = const { Cell::new(KeyPress::Up) };
    static Q_PRESS: Cell<KeyPress> = const { Cell::new(KeyPress::Up) };
    static WIN_HELD: Cell<bool> = const { Cell::new(false) };
    /// Set when the held Win key is used for a shortcut or drag —
    /// suppresses the "just a tap" Activities toggle on key-up.
    static WIN_USED: Cell<bool> = const { Cell::new(false) };
    static DRAG: Cell<Option<MoveSizeDrag>> = const { Cell::new(None) };
}

/// Installs the two low-level hooks. Best-effort like the rest of this
/// module's global input hooks (`WinEventHook`, `RegisterHotKey`):
/// another process holding an incompatible hook chain is rare but not
/// fatal to the rest of the shell.
pub(crate) fn install_move_size_hooks() {
    // SAFETY: both callbacks are valid `HOOKPROC`s for the process
    // lifetime; `hmod: None` + `thread_id: 0` is the documented way to
    // hook system-wide from a GUI thread with a message loop, which
    // `main`'s `GetMessageW` loop provides.
    unsafe {
        let kb = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), None, 0);
        if let Ok(kb) = kb {
            KEYBOARD_HOOK.with(|h| h.set(kb.0 as isize));
        }
        let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), None, 0);
        if let Ok(mouse) = mouse {
            MOUSE_HOOK.with(|h| h.set(mouse.0 as isize));
        }
    }
}

pub(crate) fn uninstall_move_size_hooks() {
    // SAFETY: each handle came from `SetWindowsHookExW` above and is
    // unhooked at most once.
    unsafe {
        let kb = KEYBOARD_HOOK.with(|h| h.replace(0));
        if kb != 0 {
            let _ = UnhookWindowsHookEx(HHOOK(kb as *mut c_void));
        }
        let mouse = MOUSE_HOOK.with(|h| h.replace(0));
        if mouse != 0 {
            let _ = UnhookWindowsHookEx(HHOOK(mouse as *mut c_void));
        }
    }
}

/// Which raw vkcodes should be treated as "the overview/move-resize
/// modifier," per `config.toml`'s `input.overview_modifier`. `"Super"`
/// (the default) matches both Windows keys, matching this module's
/// original hardcoded behavior. `"Alt"` matches both Alt keys. `"CtrlAlt"`
/// is a preset requiring both Ctrl and Alt; this hook's single-key-family
/// state machine (`WIN_HELD`/`WIN_USED`) only tracks one key family being
/// pressed/released at a time, so as a scoped simplification "CtrlAlt"
/// arms on Alt alone here (Alt is already one of the two keys), same as
/// the "Alt" case — a true two-key chord would need a second held-state
/// cell and is left as a documented follow-up, not attempted in this pass.
fn vk_codes_for_modifier(modifier: &str) -> Vec<u32> {
    match modifier {
        "Alt" | "CtrlAlt" => vec![0xA4, 0xA5], // VK_LMENU, VK_RMENU
        _ => vec![VK_LWIN, VK_RWIN],           // "Super" and any unknown value
    }
}

// Decide ownership on first key-down. Suppress repeats and the matching
// key-up even when the user releases the Windows key first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyPress { Up, Typing, Shortcut }

impl KeyPress {
    fn transition(self, down: bool, shortcut: bool) -> (Self, bool) {
        if !down {
            return (Self::Up, self == Self::Shortcut);
        }
        let next = match self {
            Self::Up if shortcut => Self::Shortcut,
            Self::Up => Self::Typing,
            held => held,
        };
        (next, next == Self::Shortcut)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SystemShortcut { Snip, NextLayout, PreviousLayout }

fn system_shortcut(vk: u32, shift: bool, ctrl: bool, alt: bool) -> Option<SystemShortcut> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_S, VK_SPACE};
    if ctrl || alt { return None; }
    match vk as u16 {
        key if key == VK_S.0 && shift => Some(SystemShortcut::Snip),
        key if key == VK_SPACE.0 => Some(if shift { SystemShortcut::PreviousLayout } else { SystemShortcut::NextLayout }),
        _ => None,
    }
}

fn handle_system_key(key: &Cell<KeyPress>, vk: u32, down: bool, super_held: bool) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_MENU, VK_SHIFT};
    let previous = key.get();
    let mut claimed = false;
    if down && super_held {
        WIN_USED.with(|used| used.set(true));
        if previous == KeyPress::Up && !DRAG.with(|d| d.get().is_some()) {
            // SAFETY: query only the other modifiers during the hook.
            let held = |code: u16| unsafe { GetAsyncKeyState(code as i32) < 0 };
            if let (Some(action), Some(bar)) = (
                system_shortcut(vk, held(VK_SHIFT.0), held(VK_CONTROL.0), held(VK_MENU.0)),
                super::state::primary_bar_hwnd(),
            ) {
                // SAFETY: value-only message. Launching from the hook would block input.
                claimed = unsafe {
                    PostMessageW(bar, super::WM_APP_SYSTEM_SHORTCUT, WPARAM(action as usize), LPARAM(0))
                }.is_ok();
            }
        }
    }
    let (next, consume) = previous.transition(down, claimed);
    key.set(next);
    consume
}

pub(super) fn run_system_shortcut(action: usize) {
    if action == SystemShortcut::NextLayout as usize || action == SystemShortcut::PreviousLayout as usize {
        super::keyboard_layout::cycle(action == SystemShortcut::PreviousLayout as usize);
    } else if action == SystemShortcut::Snip as usize {
        // Use the system capture overlay. Windows owns selection, clipboard
        // and cancellation. GroveShell never receives the captured image.
        let _ = std::thread::Builder::new().name("screen-snip".into()).spawn(|| {
            use windows::core::w;
            use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
            use windows::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
            // SAFETY: fixed protocol and verb, no borrowed window or user input.
            unsafe {
                if CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() {
                    let result = ShellExecuteW(None, w!("open"), w!("ms-screenclip:"), None, None, SW_SHOWNORMAL);
                    if result.0 as isize <= 32 { tracing::warn!("Unable to open Windows screen snipping"); }
                    CoUninitialize();
                }
            }
        });
    }
}

fn handle_q(down: bool, super_held: bool, enabled: bool) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_MENU, VK_SHIFT};
    if down && super_held {
        WIN_USED.with(|used| used.set(true));
    }
    let previous = Q_PRESS.with(Cell::get);
    let shortcut = down && previous == KeyPress::Up && super_held && enabled
        && !DRAG.with(|d| d.get().is_some())
        // SAFETY: query only the other modifiers, never the key being delivered.
        && [VK_CONTROL, VK_MENU, VK_SHIFT].iter().all(|vk| unsafe { GetAsyncKeyState(vk.0 as i32) >= 0 });
    let (next, consume) = previous.transition(down, shortcut);
    Q_PRESS.with(|state| state.set(next));
    if previous == KeyPress::Up && next == KeyPress::Shortcut {
        request_close();
    }
    consume
}

fn request_close() {
    use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetForegroundWindow, GetShellWindow, GetWindowThreadProcessId,
        IsIconic, IsWindowVisible, SC_CLOSE, WM_SYSCOMMAND,
    };
    // SAFETY: local window queries and a nonblocking, value-only post.
    // Send to the focused dialog itself, never follow it to a disabled owner.
    unsafe {
        let target = GetForegroundWindow();
        let mut pid = 0;
        if target.is_invalid() || target == GetShellWindow()
            || GetWindowThreadProcessId(target, Some(&mut pid)) == 0 || pid == std::process::id()
            || !IsWindowVisible(target).as_bool() || !IsWindowEnabled(target).as_bool() || IsIconic(target).as_bool()
        {
            return;
        }
        let mut class = [0u16; 128];
        let len = GetClassNameW(target, &mut class) as usize;
        if len == 0 || super::fullscreen::desktop_class(&String::from_utf16_lossy(&class[..len])) {
            return;
        }
        let mut current_pid = 0;
        if GetForegroundWindow() == target && GetWindowThreadProcessId(target, Some(&mut current_pid)) != 0 && current_pid == pid {
            let _ = PostMessageW(target, WM_SYSCOMMAND, WPARAM(SC_CLOSE as usize), LPARAM(0));
        }
    }
}

unsafe extern "system" fn keyboard_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(None, code, wparam, lparam);
    }
    // SAFETY: a low-level keyboard hook's `lparam` always points to a
    // live `KBDLLHOOKSTRUCT` for the duration of this call.
    let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
    let (modifier, close_enabled) = STATE.with(|s| {
        let state = s.try_borrow().ok()?;
        let input = &state.as_ref()?.config.input;
        Some((input.overview_modifier.clone(), input.close_window_hotkey))
    }).unwrap_or_else(|| ("Super".to_string(), false));
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_S, VK_SPACE};
    let system_key = match info.vkCode as u16 {
        key if key == VK_S.0 => Some(&S_PRESS),
        key if key == VK_SPACE.0 => Some(&SPACE_PRESS),
        _ => None,
    };
    if let Some(press) = system_key {
        let down = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
        if press.with(|key| handle_system_key(key, info.vkCode, down, modifier == "Super" && WIN_HELD.with(Cell::get))) {
            return LRESULT(1);
        }
    }
    if info.vkCode == u32::from(windows::Win32::UI::Input::KeyboardAndMouse::VK_Q.0) {
        let down = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
        if handle_q(down, modifier == "Super" && WIN_HELD.with(Cell::get), close_enabled) {
            return LRESULT(1);
        }
    }
    let codes = vk_codes_for_modifier(&modifier);
    // Super plus a digit is the dock's: with Super as the overview key the
    // Win key never reaches Explorer, so the digit would otherwise land in
    // the focused app as a bare keystroke. The work is posted, not done
    // here, since this hook runs under a system timeout.
    if modifier == "Super" && WIN_HELD.with(|h| h.get()) && super::state::dock_features().number_hotkeys {
        if let Some(index) = super::dock::hotkey_index(info.vkCode) {
            let msg = wparam.0 as u32;
            if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
                WIN_USED.with(|u| u.set(true));
                if let Some(bar) = super::state::primary_bar_hwnd() {
                    // SAFETY: posting to a live window; a failed post only
                    // loses this keystroke.
                    unsafe {
                        let _ = PostMessageW(bar, super::WM_APP_DOCK_HOTKEY, WPARAM(index), LPARAM(0));
                    }
                }
            }
            return LRESULT(1);
        }
    }
    if codes.contains(&info.vkCode) {
        let msg = wparam.0 as u32;
        if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
            if !WIN_HELD.with(|h| h.get()) {
                WIN_HELD.with(|h| h.set(true));
                WIN_USED.with(|u| u.set(false));
            }
            return LRESULT(1);
        }
        if msg == WM_KEYUP || msg == WM_SYSKEYUP {
            WIN_HELD.with(|h| h.set(false));
            let used = WIN_USED.with(|u| u.get());
            if !used {
                toggle_overview();
            }
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

fn toggle_overview() {
    let mut pt = POINT::default();
    // SAFETY: plain query, no preconditions.
    if unsafe { GetCursorPos(&mut pt) }.is_err() {
        return;
    }
    let Some(monitor) = super::monitors::monitor_key_at_point(pt) else {
        return;
    };
    super::overview::toggle_overview_for(&monitor);
}

unsafe extern "system" fn mouse_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(None, code, wparam, lparam);
    }
    let msg = wparam.0 as u32;

    // Wheel events are handled before the modifier guard below: a
    // two-finger touchpad scroll is a gesture in its own right, with no
    // modifier held.
    if msg == WM_MOUSEWHEEL || msg == WM_MOUSEHWHEEL {
        // SAFETY: a low-level mouse hook's `lparam` always points to a
        // live `MSLLHOOKSTRUCT` for the duration of this call.
        let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        // This hook runs on the installing thread under a system-imposed
        // timeout: Windows silently unregisters a hook that takes too
        // long. So it does the one cheap thing it can — pack and post —
        // and leaves every decision, and all the physics, to the UI
        // thread.
        let wheel = ((info.mouseData >> 16) & 0xFFFF) as u16 as i16;
        let horizontal = msg == WM_MOUSEHWHEEL;
        if let Some(target) = super::gestures::gesture_target() {
            // SAFETY: `target` is a valid, process-lifetime window; a
            // failed post is harmless (the gesture simply does not start).
            unsafe {
                let _ = PostMessageW(
                    target,
                    super::WM_APP_GESTURE_SCROLL,
                    WPARAM(super::gestures::pack_scroll(wheel, horizontal)),
                    LPARAM(info.time as isize),
                );
            }
        }
        // Never swallowed: applications must keep scrolling normally.
        return CallNextHookEx(None, code, wparam, lparam);
    }

    if !WIN_HELD.with(|h| h.get()) {
        // A press that may be on a window's minimize button: the dock's
        // minimize effect wants a picture of the window before it goes.
        // Posted, not looked into here: this hook runs under a timeout.
        if msg == WM_LBUTTONDOWN {
            // SAFETY: as above.
            let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            if super::fullscreen::point_covered(info.pt) {
                return CallNextHookEx(None, code, wparam, lparam);
            }
            if let Some(bar) = super::state::primary_bar_hwnd() {
                let packed = ((info.pt.y as u16 as isize) << 16) | info.pt.x as u16 as isize;
                // SAFETY: posting to a live window; a lost post only means
                // an older picture.
                unsafe {
                    let _ = PostMessageW(bar, super::WM_APP_PRESS, WPARAM(0), LPARAM(packed));
                }
            }
        }
        return CallNextHookEx(None, code, wparam, lparam);
    }
    // SAFETY: as above.
    let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };

    match msg {
        WM_LBUTTONDOWN | WM_RBUTTONDOWN if start_drag(info.pt, msg == WM_RBUTTONDOWN) => {
            WIN_USED.with(|u| u.set(true));
            return LRESULT(1);
        }
        WM_LBUTTONUP | WM_RBUTTONUP if end_drag() => return LRESULT(1),
        _ => {}
    }
    // `WM_MOUSEMOVE` always falls through — see the module docs on why
    // swallowing it froze the cursor. `DRAG_TIMER_ID` reads the live
    // position itself instead of reacting to individual move events.
    CallNextHookEx(None, code, wparam, lparam)
}

/// Finds the top-level window under `pt` and starts a move or resize
/// drag on it, unless it's one of this shell's own windows or not an
/// "ordinary application window" by the same eligibility policy the
/// Activities overview itself uses. Returns whether a drag started (and
/// therefore whether the triggering button-down should be swallowed).
fn start_drag(pt: POINT, is_resize: bool) -> bool {
    if super::fullscreen::point_covered(pt) || DRAG.with(|d| d.get().is_some()) {
        return false;
    }
    // SAFETY: `pt` came from the mouse hook's own hook struct; a plain
    // point-to-window query has no further preconditions.
    let under_cursor = unsafe { windows::Win32::UI::WindowsAndMessaging::WindowFromPoint(pt) };
    if under_cursor.0.is_null() {
        return false;
    }
    // SAFETY: `under_cursor` was just returned live from `WindowFromPoint`.
    let target = unsafe { GetAncestor(under_cursor, GA_ROOT) };
    if target.0.is_null() || role_of(target) != Role::Other {
        return false;
    }
    if groveshell_window_model::describe(target.0 as isize).is_none() {
        return false;
    }
    let mut rect = RECT::default();
    // SAFETY: `target` is a live top-level window (just checked above).
    if unsafe { GetWindowRect(target, &mut rect) }.is_err() {
        return false;
    }

    // A maximized window keeps re-asserting its maximized bounds against
    // plain `SetWindowPos` calls (the same reason a real titlebar drag
    // restores it first) — left alone, the drag looks like it's fighting
    // the cursor or not moving at all. Restore it first, the same as a
    // native titlebar drag would, keeping the cursor over the same
    // relative point in the window so it doesn't jump.
    if unsafe { IsZoomed(target) }.as_bool() {
        let rel_x = (pt.x - rect.left) as f64 / (rect.right - rect.left).max(1) as f64;
        let rel_y = (pt.y - rect.top) as f64 / (rect.bottom - rect.top).max(1) as f64;
        // SAFETY: `target` is a live top-level window.
        unsafe {
            let _ = ShowWindow(target, SW_RESTORE);
        }
        let mut restored = RECT::default();
        // SAFETY: `target` is still the same live window just restored.
        if unsafe { GetWindowRect(target, &mut restored) }.is_err() {
            return false;
        }
        let w = restored.right - restored.left;
        let h = restored.bottom - restored.top;
        let new_left = pt.x - (rel_x * w as f64).round() as i32;
        let new_top = pt.y - (rel_y * h as f64).round() as i32;
        // SAFETY: `target` is still the same live window.
        unsafe {
            let _ = SetWindowPos(target, None, new_left, new_top, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
        rect = RECT { left: new_left, top: new_top, right: new_left + w, bottom: new_top + h };
    }

    let mode = if is_resize {
        let mid_x = (rect.left + rect.right) / 2;
        let mid_y = (rect.top + rect.bottom) / 2;
        DragMode::Resize {
            grow_right: pt.x >= mid_x,
            grow_bottom: pt.y >= mid_y,
        }
    } else {
        DragMode::Move
    };

    DRAG.with(|d| {
        d.set(Some(MoveSizeDrag {
            target,
            mode,
            start_cursor: pt,
            start_rect: rect,
        }))
    });
    let primary = STATE.with(|s| s.borrow().as_ref().map(|st| st.primary_bar_hwnd));
    if let Some(primary) = primary {
        // SAFETY: `primary` is a valid, process-lifetime window.
        unsafe {
            SetTimer(primary, DRAG_TIMER_ID, DRAG_TIMER_INTERVAL_MS, None);
        }
    }
    true
}

/// Ticks `DRAG_TIMER_ID`: applies the in-progress drag's effect for
/// wherever the cursor actually is right now. Polling `GetCursorPos`
/// here (rather than trusting the mouse hook's per-event `pt`) is
/// deliberate — see the module docs on why the hook itself does no
/// positioning work, only records that a drag is active.
pub(crate) fn on_drag_timer() {
    let Some(drag) = DRAG.with(|d| d.get()) else {
        return;
    };
    let mut pt = POINT::default();
    // SAFETY: plain query, no preconditions.
    if unsafe { GetCursorPos(&mut pt) }.is_err() {
        return;
    }
    let dx = pt.x - drag.start_cursor.x;
    let dy = pt.y - drag.start_cursor.y;

    let (x, y, w, h) = match drag.mode {
        DragMode::Move => (
            drag.start_rect.left + dx,
            drag.start_rect.top + dy,
            drag.start_rect.right - drag.start_rect.left,
            drag.start_rect.bottom - drag.start_rect.top,
        ),
        DragMode::Resize { grow_right, grow_bottom } => {
            let (left, right) = if grow_right {
                (drag.start_rect.left, (drag.start_rect.right + dx).max(drag.start_rect.left + MIN_WINDOW_SIZE))
            } else {
                ((drag.start_rect.left + dx).min(drag.start_rect.right - MIN_WINDOW_SIZE), drag.start_rect.right)
            };
            let (top, bottom) = if grow_bottom {
                (drag.start_rect.top, (drag.start_rect.bottom + dy).max(drag.start_rect.top + MIN_WINDOW_SIZE))
            } else {
                ((drag.start_rect.top + dy).min(drag.start_rect.bottom - MIN_WINDOW_SIZE), drag.start_rect.bottom)
            };
            (left, top, right - left, bottom - top)
        }
    };

    // SAFETY: `drag.target` was validated live when the drag started; if
    // it closed mid-drag this documented-fails harmlessly and the next
    // button-up just ends a drag with no further effect.
    unsafe {
        let _ = SetWindowPos(drag.target, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

/// A virtual desktop change invalidates both cursor and window origins.
/// Stop polling before the old primary (the timer owner) can disappear.
pub(crate) fn cancel_display_drag() {
    let Some(drag) = DRAG.with(Cell::get) else { return };
    end_drag();
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    let mut rect = RECT::default();
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: both out-parameters are local. A closed target fails the
    // queries and is left alone. Never resize or activate the application.
    unsafe {
        let monitor = MonitorFromWindow(drag.target, MONITOR_DEFAULTTONEAREST);
        if GetWindowRect(drag.target, &mut rect).is_err()
            || !GetMonitorInfoW(monitor, &mut info).as_bool()
        {
            return;
        }
        let (x, y) = clamp_origin(rect, info.rcWork);
        if (x, y) != (rect.left, rect.top) {
            let _ = SetWindowPos(drag.target, None, x, y, 0, 0,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSIZE);
        }
    }
}

fn clamp_origin(rect: RECT, work: RECT) -> (i32, i32) {
    // Oversized windows keep their title bar reachable.
    let max_x = work.right - (rect.right - rect.left);
    let max_y = work.bottom - (rect.bottom - rect.top);
    (rect.left.clamp(work.left, max_x.max(work.left)),
     rect.top.clamp(work.top, max_y.max(work.top)))
}

#[test]
fn disconnected_drag_clamps_to_negative_work_area_and_keeps_oversized_title_visible() {
    let work = RECT { left: -1920, top: -100, right: 0, bottom: 980 };
    let rect = RECT { left: 200, top: 900, right: 800, bottom: 1200 };
    assert_eq!(clamp_origin(rect, work), (-600, 680));
    let large = RECT { left: 100, top: 100, right: 2600, bottom: 1600 };
    assert_eq!(clamp_origin(large, work), (-1920, -100));
    let inside = RECT { left: -800, top: 0, right: -200, bottom: 300 };
    assert_eq!(clamp_origin(inside, work), (-800, 0));
}

/// Ends the in-progress drag, if any, and stops `DRAG_TIMER_ID`. Returns
/// whether one was active (and therefore whether this button-up event
/// should be swallowed).
fn end_drag() -> bool {
    let had = DRAG.with(|d| d.take()).is_some();
    if had {
        let primary = STATE.with(|s| s.borrow().as_ref().map(|st| st.primary_bar_hwnd));
        if let Some(primary) = primary {
            // SAFETY: `primary` is a valid, process-lifetime window.
            unsafe {
                let _ = KillTimer(primary, DRAG_TIMER_ID);
            }
        }
    }
    had
}

/// Hot corners (Phase 2): dwelling in one of a monitor's four corner
/// pixels triggers that corner's configured action (`config.hot_corners`,
/// keyed `"top_left"`/`"top_right"`/`"bottom_left"`/`"bottom_right"`) —
/// same trigger as GNOME's default corner, extended to all four and to
/// actually honor the configured action instead of always opening the
/// overview. Polled off the existing 1s clock timer would be too coarse
/// to feel responsive, so this runs on its own fast timer instead — see
/// `HOTCORNER_TIMER_ID` in `mod.rs`. Edge-triggered per corner (only
/// fires the instant the cursor arrives in a given corner, not on every
/// tick while it sits there), so leaving the mouse parked in a corner
/// doesn't reopen the overview right after closing it.
const HOTCORNER_ZONE: i32 = 3;

/// The four corner keys, in the same order `IN_CORNER`'s per-corner
/// dwell state is indexed by — matching `config.hot_corners`'s keys and
/// `apps/settings`'s `InputPage::CORNERS`.
const CORNER_KEYS: [&str; 4] = ["top_left", "top_right", "bottom_left", "bottom_right"];

thread_local! {
    /// Per-corner "was the cursor in this corner last tick" state,
    /// indexed the same way as `CORNER_KEYS`. Replaces the old single
    /// `IN_HOT_CORNER` bool now that all four corners are tracked
    /// independently.
    static IN_CORNER: [Cell<bool>; 4] = [
        Cell::new(false),
        Cell::new(false),
        Cell::new(false),
        Cell::new(false),
    ];
}

/// Which of a monitor's four `HOTCORNER_ZONE`-sized corner boxes (if
/// any) contains `pt`, paired with that corner's index into
/// `CORNER_KEYS`. Pure geometry, factored out so it can be unit tested
/// without a live cursor/monitor.
fn corner_hit(pt: POINT, m: &RECT) -> Option<usize> {
    let boxes = [
        RECT { left: m.left, top: m.top, right: m.left + HOTCORNER_ZONE, bottom: m.top + HOTCORNER_ZONE }, // top_left
        RECT { left: m.right - HOTCORNER_ZONE, top: m.top, right: m.right, bottom: m.top + HOTCORNER_ZONE }, // top_right
        RECT { left: m.left, top: m.bottom - HOTCORNER_ZONE, right: m.left + HOTCORNER_ZONE, bottom: m.bottom }, // bottom_left
        RECT { left: m.right - HOTCORNER_ZONE, top: m.bottom - HOTCORNER_ZONE, right: m.right, bottom: m.bottom }, // bottom_right
    ];
    boxes.iter().position(|b| pt.x >= b.left && pt.x < b.right && pt.y >= b.top && pt.y < b.bottom)
}

/// Whether corner `index`'s configured action should fire the overview.
/// A missing map entry (no `HotCornerConfig` for that corner) means
/// `"none"`, matching how `apps/settings`'s Input page defaults an
/// absent entry — the only other action this UI currently offers is
/// `"activities"`.
/// Whether corner `index` should open the overview. A corner with an
/// explicit `HotCornerConfig` entry always follows its configured
/// `action`. A corner with *no* entry — the default, empty-map state for
/// every fresh install and every pre-existing `config.toml` written
/// before hot corners became configurable — falls back to this feature's
/// original, unconfigurable behavior: only the top-left corner was ever
/// active. Defaulting every corner to inactive here would silently turn
/// hot corners off for everyone until they found the (currently
/// hard-to-reach) settings page and configured it by hand.
fn corner_action_is_activities(config: &groveshell_config::Config, index: usize) -> bool {
    match config.hot_corners.get(CORNER_KEYS[index]) {
        Some(c) => c.action == "activities",
        None => CORNER_KEYS[index] == "top_left",
    }
}

fn corner_allowed(config: &groveshell_config::Config, index: usize, fullscreen: bool) -> bool {
    corner_action_is_activities(config, index)
        && (!fullscreen || config.hot_corners.get(CORNER_KEYS[index]).is_some_and(|c| !c.disable_in_fullscreen))
}

pub(crate) fn check_hot_corners() {
    let monitors = super::monitors::monitors_sorted_by_x();
    super::fullscreen::update(&monitors, false);
    let mut pt = POINT::default();
    // SAFETY: plain query, no preconditions.
    if unsafe { GetCursorPos(&mut pt) }.is_err() {
        return;
    }
    let hit = monitors.iter().find_map(|m| corner_hit(pt, &m.rect).map(|i| (m, i)));

    for i in 0..CORNER_KEYS.len() {
        let in_this_corner = hit.map(|(_, hit_i)| hit_i == i).unwrap_or(false);
        let was_in_this_corner = IN_CORNER.with(|c| c[i].replace(in_this_corner));
        if in_this_corner && !was_in_this_corner {
            if let Some((m, _)) = hit {
                let should_open = STATE.with(|s| {
                    s.borrow()
                        .as_ref()
                        .map(|st| corner_allowed(&st.config, i, super::fullscreen::covered(m.rect)))
                        .unwrap_or(false)
                });
                if should_open {
                    super::overview::open_overview(&m.device_name);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn space_cycles_layouts_and_shift_reverses() {
        let space = u32::from(b' ');
        assert_eq!(system_shortcut(space, false, false, false), Some(SystemShortcut::NextLayout));
        assert_eq!(system_shortcut(space, true, false, false), Some(SystemShortcut::PreviousLayout));
        assert_eq!(system_shortcut(space, false, true, false), None);
    }

    #[test]
    fn only_shift_s_snips_and_held_s_never_retriggers() {
        let s = u32::from(b'S');
        assert_eq!(system_shortcut(s, true, false, false), Some(SystemShortcut::Snip));
        for (shift, ctrl, alt) in [(false,false,false),(true,true,false),(true,false,true)] {
            assert_eq!(system_shortcut(s, shift, ctrl, alt), None);
        }
        let (held, consumed) = KeyPress::Up.transition(true, true);
        assert!(consumed);
        assert_eq!(held.transition(true, false), (KeyPress::Shortcut, true));
        assert_eq!(held.transition(false, false), (KeyPress::Up, true));
        assert_eq!(KeyPress::Typing.transition(true, true), (KeyPress::Typing, false));
    }

    #[test]
    fn disabled_super_q_leaves_q_with_the_application() {
        assert!(!handle_q(true, true, false));
        assert!(!handle_q(false, false, false));
        assert!(WIN_USED.with(|used| used.replace(false)));
    }

    #[test]
    fn super_q_consumes_repeats_and_release_even_after_super_is_up() {
        let (pressed, consumed) = KeyPress::Up.transition(true, true);
        assert!(consumed);
        assert_eq!(pressed, KeyPress::Shortcut);
        assert_eq!(pressed.transition(true, true), (pressed, true));
        assert_eq!(pressed.transition(true, false), (pressed, true));
        assert_eq!(pressed.transition(false, false), (KeyPress::Up, true));
    }

    #[test]
    fn holding_plain_q_before_super_never_closes_a_window() {
        assert_eq!(KeyPress::Up.transition(true, false), (KeyPress::Typing, false));
        assert_eq!(KeyPress::Typing.transition(true, true), (KeyPress::Typing, false));
        assert_eq!(KeyPress::Typing.transition(false, true), (KeyPress::Up, false));
    }

    #[test]
    fn super_modifier_maps_to_both_win_keys() {
        assert_eq!(vk_codes_for_modifier("Super"), vec![VK_LWIN, VK_RWIN]);
    }

    #[test]
    fn alt_modifier_maps_to_the_alt_key() {
        assert_eq!(vk_codes_for_modifier("Alt"), vec![0xA4, 0xA5]); // VK_LMENU, VK_RMENU
    }

    #[test]
    fn unknown_modifier_falls_back_to_super() {
        assert_eq!(vk_codes_for_modifier("bogus"), vec![VK_LWIN, VK_RWIN]);
    }

    fn monitor_rect() -> RECT {
        RECT { left: 100, top: 100, right: 1000, bottom: 800 }
    }

    #[test]
    fn corner_hit_detects_top_left() {
        let m = monitor_rect();
        assert_eq!(corner_hit(POINT { x: 100, y: 100 }, &m), Some(0));
    }

    #[test]
    fn corner_hit_detects_top_right() {
        let m = monitor_rect();
        assert_eq!(corner_hit(POINT { x: 999, y: 100 }, &m), Some(1));
    }

    #[test]
    fn corner_hit_detects_bottom_left() {
        let m = monitor_rect();
        assert_eq!(corner_hit(POINT { x: 100, y: 799 }, &m), Some(2));
    }

    #[test]
    fn corner_hit_detects_bottom_right() {
        let m = monitor_rect();
        assert_eq!(corner_hit(POINT { x: 999, y: 799 }, &m), Some(3));
    }

    #[test]
    fn corner_hit_misses_center() {
        let m = monitor_rect();
        assert_eq!(corner_hit(POINT { x: 500, y: 400 }, &m), None);
    }

    #[test]
    fn corner_action_defaults_top_left_to_activities_when_entry_missing() {
        // Backward compat: top-left was always active before hot corners
        // became configurable, and the config map is empty by default.
        let config = groveshell_config::Config::default();
        assert!(corner_action_is_activities(&config, 0));
    }

    #[test]
    fn corner_action_defaults_other_corners_to_none_when_entry_missing() {
        let config = groveshell_config::Config::default();
        assert!(!corner_action_is_activities(&config, 1)); // top_right
        assert!(!corner_action_is_activities(&config, 2)); // bottom_left
        assert!(!corner_action_is_activities(&config, 3)); // bottom_right
    }

    #[test]
    fn corner_action_explicit_none_overrides_the_top_left_default() {
        let mut config = groveshell_config::Config::default();
        config.hot_corners.insert(
            "top_left".to_string(),
            groveshell_config::HotCornerConfig {
                action: "none".to_string(),
                delay_ms: 150,
                disable_in_fullscreen: true,
            },
        );
        assert!(!corner_action_is_activities(&config, 0));
    }

    #[test]
    fn fullscreen_suppresses_default_corners_and_respects_the_override() {
        let mut config = groveshell_config::Config::default();
        assert!(!corner_allowed(&config, 0, true));
        assert!(corner_allowed(&config, 0, false));
        for disable in [true, false] {
            config.hot_corners.insert("top_left".into(), groveshell_config::HotCornerConfig {
                action: "activities".into(), delay_ms: 0, disable_in_fullscreen: disable,
            });
            assert_eq!(corner_allowed(&config, 0, true), !disable);
        }
    }

    #[test]
    fn corner_action_reads_configured_entry() {
        let mut config = groveshell_config::Config::default();
        config.hot_corners.insert(
            "top_left".to_string(),
            groveshell_config::HotCornerConfig {
                action: "activities".to_string(),
                delay_ms: 150,
                disable_in_fullscreen: true,
            },
        );
        assert!(corner_action_is_activities(&config, 0));
        assert!(!corner_action_is_activities(&config, 1));
    }
}
