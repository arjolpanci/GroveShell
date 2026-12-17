//! Taking the screen over from the real Windows taskbar while this shell
//! runs, and giving it back cleanly on exit.

use std::cell::RefCell;
use std::ffi::c_void;

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::UI::Shell::{
    SHAppBarMessage, ABM_GETSTATE, ABM_SETSTATE, ABS_AUTOHIDE, APPBARDATA,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetClassNameW, IsWindowVisible, ShowWindow, ShowWindowAsync, SW_HIDE, SW_SHOW, SPIF_SENDCHANGE, SPI_SETWORKAREA,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
};

use super::monitors::MonitorInfo;
use super::state::scaled;

thread_local! {
    /// Every monitor's work area exactly as it was before this shell
    /// hid the Windows taskbar and claimed the screen — restored at
    /// shutdown so Explorer's taskbar gets its reservation back.
    pub(crate) static ORIGINAL_WORK_AREAS: RefCell<Vec<RECT>> = const { RefCell::new(Vec::new()) };
}

thread_local! {
    /// The taskbar's AppBar state (`ABM_GETSTATE`) before this shell
    /// switched it to auto-hide — restored at clean shutdown.
    static PREVIOUS_TASKBAR_STATE: RefCell<Option<u32>> = const { RefCell::new(None) };
}

pub(crate) fn taskbar_appbar_state() -> u32 {
    let mut abd = APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        ..Default::default()
    };
    // SAFETY: plain query; `abd` outlives the call.
    (unsafe { SHAppBarMessage(ABM_GETSTATE, &mut abd) }) as u32
}

pub(crate) fn set_taskbar_appbar_state(state: u32) {
    let mut abd = APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        lParam: LPARAM(state as isize),
        ..Default::default()
    };
    // SAFETY: plain state set; `abd` outlives the call.
    unsafe {
        SHAppBarMessage(ABM_SETSTATE, &mut abd);
    }
}


use groveshell_common::taskbar_state;

/// Takes the screen over from the Windows taskbar, or gives it back.
///
/// Hiding the taskbar window alone isn't enough: its AppBar work-area
/// reservation stays registered, so the strip it occupied remains dead
/// space that maximized windows won't use, and Explorer re-asserts
/// that reservation on any AppBar recalculation (which is also how an
/// explicit `SPI_SETWORKAREA` kept getting reverted). Switching the
/// taskbar to *auto-hide* state first (`ABM_SETSTATE`) makes Explorer
/// itself release the reservation. Explorer can still reveal the hidden
/// window on edge hover, so we handle show events and keep a timer fallback.
pub(crate) fn set_windows_taskbar_visible(visible: bool) {
    let path = taskbar_state::path().ok();
    if visible {
        // Prefer the persisted value: it is the one that survives a
        // crash, and it is what a run that inherited someone else's
        // mess has to go back to.
        let previous = path
            .as_deref()
            .and_then(taskbar_state::read)
            .or_else(|| PREVIOUS_TASKBAR_STATE.with(|s| s.borrow_mut().take()));
        if let Some(previous) = previous {
            set_taskbar_appbar_state(previous);
        }
        PREVIOUS_TASKBAR_STATE.with(|s| *s.borrow_mut() = None);
        if let Some(path) = path.as_deref() {
            taskbar_state::clear(path);
        }
    } else {
        let saved = path.as_deref().and_then(taskbar_state::read);
        let remember = taskbar_state::state_to_remember(saved, taskbar_appbar_state());
        PREVIOUS_TASKBAR_STATE.with(|s| *s.borrow_mut() = Some(remember));
        if let Some(path) = path.as_deref() {
            taskbar_state::write(path, remember);
        }
        set_taskbar_appbar_state(ABS_AUTOHIDE);
    }
    set_taskbar_windows_visible(visible);
}

/// Explorer may reveal a taskbar while the pointer is over the dock.
/// The workspace hook skips our own process (including our tray host)
/// and is removed before the taskbar is restored. Never block a frame
/// waiting for Explorer to process the hide.
pub(crate) fn on_window_shown(hwnd: HWND) {
    let mut class = [0u16; 64];
    // SAFETY: the buffer lives through the query. A stale HWND fails harmlessly.
    unsafe {
        let len = GetClassNameW(hwnd, &mut class) as usize;
        let name = &class[..len];
        if (name == w!("Shell_TrayWnd").as_wide() || name == w!("Shell_SecondaryTrayWnd").as_wide())
            && IsWindowVisible(hwnd).as_bool()
        {
            let _ = ShowWindowAsync(hwnd, SW_HIDE);
        }
    }
}

/// Just the `ShowWindow` half of [`set_windows_taskbar_visible`] —
/// also used by the periodic re-hide watchdog.
pub(crate) fn set_taskbar_windows_visible(visible: bool) {
    let cmd = if visible { SW_SHOW } else { SW_HIDE };
    // SAFETY: plain window lookups/show-state changes on another
    // process's windows; all documented-fail harmlessly if Explorer
    // isn't running.
    unsafe {
        // Explorer's, not the notification-area host of the same class.
        if let Some(tray) = super::tray_icons::explorer_tray() {
            if visible || IsWindowVisible(tray).as_bool() {
                let _ = ShowWindow(tray, cmd);
            }
        }
        let mut previous = HWND(std::ptr::null_mut());
        while let Ok(next) =
            FindWindowExW(HWND(std::ptr::null_mut()), previous, w!("Shell_SecondaryTrayWnd"), None)
        {
            if next.0.is_null() {
                break;
            }
            if visible || IsWindowVisible(next).as_bool() {
                let _ = ShowWindow(next, cmd);
            }
            previous = next;
        }
    }
}

/// Sets one monitor's work area (the rect maximized windows fill).
/// `SPI_SETWORKAREA` applies to whichever monitor contains the rect.
/// `announce` broadcasts the change to every window, which takes the
/// better part of a second, so a batch announces only its last one.
fn set_work_area(rect: RECT, announce: bool) {
    let mut rect = rect;
    let flags = if announce { SPIF_SENDCHANGE } else { SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0) };
    // SAFETY: `rect` is a live local for the duration of the call.
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_SETWORKAREA,
            0,
            Some(&mut rect as *mut RECT as *mut c_void),
            flags,
        );
    }
}

/// Sets every rect in `areas`, announcing the change once at the end.
fn set_work_areas(areas: impl ExactSizeIterator<Item = RECT>) {
    let last = areas.len().saturating_sub(1);
    for (index, rect) in areas.enumerate() {
        set_work_area(rect, index == last);
    }
}

/// With the taskbar hidden, its work-area reservation lingers — give
/// every monitor's apps the full screen minus this shell's own bar.
pub(crate) fn claim_work_areas(monitors: &[MonitorInfo]) {
    // The bar's *configured* current height, not the `BAR_HEIGHT` tuned
    // default — see `state::bar_height_config`'s doc comment; using the
    // stale constant here reserved the wrong amount of space the moment
    // the user changed the Top Bar settings page's height slider.
    let bar_height = super::state::bar_height_config();
    set_work_areas(monitors.iter().map(|monitor| RECT {
        left: monitor.rect.left,
        top: monitor.rect.top + scaled(bar_height, monitor.dpi),
        right: monitor.rect.right,
        bottom: monitor.rect.bottom,
    }));
}

pub(crate) fn restore_work_areas() {
    let areas = ORIGINAL_WORK_AREAS.with(|w| w.borrow().clone());
    set_work_areas(areas.into_iter());
}
