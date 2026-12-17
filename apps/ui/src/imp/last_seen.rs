//! A recent picture of the window being worked in, for when it is
//! minimized.
//!
//! A minimized window renders nothing: neither DWM's live thumbnail nor
//! `PrintWindow` gets any pixels from it, and Windows announces the
//! minimize too late to capture it first (measured: at
//! `EVENT_SYSTEM_MINIMIZESTART` the window is already iconic and a capture
//! is 97% blank). The overview would otherwise show only its title.
//!
//! So the window in front is captured while it is still on screen: once
//! focus has settled on it, then again every few seconds while it keeps
//! focus. The work runs on a background thread (a capture costs tens of
//! milliseconds), and the pictures are shrunk before being kept. Full-
//! screen windows are skipped, so a game or video is never made to render
//! extra frames.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetMonitorInfoW, MonitorFromWindow,
    ReleaseDC, SelectObject, SetStretchBltMode, StretchBlt, HALFTONE, HBITMAP, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    SRCCOPY,
};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::UI::WindowsAndMessaging::{
    CopyImage, GetAncestor, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible, PostMessageW, GA_ROOT, IMAGE_BITMAP, IMAGE_FLAGS, WM_APP,
};

/// Posted to the primary bar with a boxed [`Captured`] in `lparam`.
pub(crate) const WM_LAST_SEEN: u32 = WM_APP + 6;
/// How long focus must rest on a window before it is captured: Alt+Tab
/// passes through windows on the way to the one wanted.
const SETTLE: Duration = Duration::from_millis(700);
/// How often a window that keeps focus is captured again.
const REFRESH: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(250);
/// The longest side a kept picture may have; a preview slot is smaller.
const MAX_SIDE: i32 = 960;
/// The longest side of a picture taken as a window minimizes: the dock's
/// effect plays it at the window's own size, where a 960px picture of a
/// large window looked soft.
const MINIMIZE_MAX_SIDE: i32 = 2048;
/// `PW_RENDERFULLCONTENT`: captures DirectX/DComp-drawn windows too.
const PW_RENDERFULLCONTENT: u32 = 2;

pub(crate) struct Captured {
    pid: u32,
    started: Instant,
    hwnd: isize,
    width: i32,
    height: i32,
    bitmap: isize,
    insets: RECT,
}

impl Drop for Captured {
    fn drop(&mut self) {
        // SAFETY: this capture owns its bitmap. Consumers get a copy.
        unsafe {
            let _ = DeleteObject(HBITMAP(self.bitmap as *mut _));
        }
    }
}

fn owner(hwnd: isize) -> u32 {
    let mut pid = 0;
    // SAFETY: plain query. A closed window leaves pid zero.
    unsafe { GetWindowThreadProcessId(HWND(hwnd as *mut _), Some(&mut pid)) };
    pid
}

thread_local! {
    /// window -> its latest picture. UI thread only.
    static STORE: RefCell<HashMap<isize, Captured>> = RefCell::new(HashMap::new());
}

/// Whether the window in front should be captured now, `since_focus`
/// after it took focus and `since_capture` after its last capture (if any).
pub(crate) fn capture_due(since_focus: Duration, since_capture: Option<Duration>) -> bool {
    since_focus >= SETTLE && since_capture.is_none_or(|d| d >= REFRESH)
}

/// Whether `window` covers its whole `monitor` (a game, a full-screen video).
pub(crate) fn is_fullscreen(window: RECT, monitor: RECT) -> bool {
    window.left <= monitor.left && window.top <= monitor.top && window.right >= monitor.right && window.bottom >= monitor.bottom
}

/// The size a `width` x `height` capture is kept at: shrunk to fit
/// `max_side`, never enlarged.
pub(crate) fn fit_within(width: i32, height: i32, max_side: i32) -> (i32, i32) {
    if width <= 0 || height <= 0 {
        return (0, 0);
    }
    let longest = width.max(height);
    if longest <= max_side {
        return (width, height);
    }
    let scale = max_side as f64 / longest as f64;
    (((width as f64) * scale).round() as i32, ((height as f64) * scale).round() as i32)
}

/// Starts the capture thread. Call once, after the primary bar exists.
pub(crate) fn start() {
    let spawned = std::thread::Builder::new().name("last-seen".into()).spawn(worker);
    if let Err(e) = spawned {
        tracing::warn!(error = ?e, "could not start the last-seen capture thread");
    }
}

fn worker() {
    let own_pid = std::process::id();
    let mut current: isize = 0;
    let mut focused_at = Instant::now();
    let mut captured_at: Option<Instant> = None;
    loop {
        std::thread::sleep(POLL);
        // SAFETY: plain query.
        let foreground = unsafe { GetForegroundWindow() };
        let key = foreground.0 as isize;
        if key != current {
            current = key;
            focused_at = Instant::now();
            captured_at = None;
        }
        if key == 0 || !capture_due(focused_at.elapsed(), captured_at.map(|t| t.elapsed())) {
            continue;
        }
        captured_at = Some(Instant::now());
        if !eligible(foreground, own_pid) {
            continue;
        }
        if let Some(captured) = capture(foreground, MAX_SIDE) {
            post(captured);
        }
    }
}

/// An ordinary on-screen top-level window of another process, not in
/// full screen.
fn eligible(hwnd: HWND, own_pid: u32) -> bool {
    // SAFETY: plain queries on a window handle; a stale one fails them.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() || GetAncestor(hwnd, GA_ROOT) != hwnd {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == own_pid || pid == 0 {
            return false;
        }
        let mut window = RECT::default();
        if GetWindowRect(hwnd, &mut window).is_err() {
            return false;
        }
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info).as_bool()
            && is_fullscreen(window, info.rcMonitor)
        {
            return false;
        }
        true
    }
}

/// The part of a window's rect (`window`, on screen) its visible frame
/// (`frame`, on screen) covers, in the window's own coordinates.
///
/// Since Windows 10 most windows' rects reach a few pixels past what is
/// drawn, on the left, right and bottom: invisible borders to grab when
/// resizing. A capture of the whole rect has those strips filled with
/// whatever the capture left there, black or worse, and the dock's
/// effect showed them as dark bars down its sides and a dark fringe
/// around a window coming back. Without a sensible frame, the whole rect.
pub(crate) fn visible_part(window: RECT, frame: RECT) -> RECT {
    let (w, h) = (window.right - window.left, window.bottom - window.top);
    let part = RECT {
        left: (frame.left - window.left).clamp(0, w),
        top: (frame.top - window.top).clamp(0, h),
        right: (frame.right - window.left).clamp(0, w),
        bottom: (frame.bottom - window.top).clamp(0, h),
    };
    if part.right - part.left <= 0 || part.bottom - part.top <= 0 {
        RECT { left: 0, top: 0, right: w, bottom: h }
    } else {
        part
    }
}

/// `hwnd`'s visible frame, shrunk to fit `max_side`.
fn capture(hwnd: HWND, max_side: i32) -> Option<Captured> {
    let started = Instant::now();
    let pid = owner(hwnd.0 as isize);
    if pid == 0 {
        return None;
    }
    // SAFETY: create-select-draw-restore on locally created GDI objects;
    // the full-size bitmap is freed here, the shrunk one is returned.
    unsafe {
        let mut rect = RECT::default();
        GetWindowRect(hwnd, &mut rect).ok()?;
        let mut frame = RECT::default();
        let framed = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut frame as *mut RECT as *mut std::ffi::c_void,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok();
        let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
        let part = visible_part(rect, if framed { frame } else { rect });
        let (pw, ph) = (part.right - part.left, part.bottom - part.top);
        let (sw, sh) = fit_within(pw, ph, max_side);
        if sw == 0 || sh == 0 || w <= 0 || h <= 0 {
            return None;
        }
        let screen = GetDC(None);
        let full_dc = CreateCompatibleDC(screen);
        let full = CreateCompatibleBitmap(screen, w, h);
        let old_full = SelectObject(full_dc, full);
        let printed = PrintWindow(hwnd, full_dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool();
        let small_dc = CreateCompatibleDC(screen);
        let small = CreateCompatibleBitmap(screen, sw, sh);
        let old_small = SelectObject(small_dc, small);
        let copied = if printed && !small.is_invalid() && !full.is_invalid() {
            SetStretchBltMode(small_dc, HALFTONE);
            StretchBlt(small_dc, 0, 0, sw, sh, full_dc, part.left, part.top, pw, ph, SRCCOPY).as_bool()
        } else {
            false
        };
        SelectObject(small_dc, old_small);
        SelectObject(full_dc, old_full);
        let _ = DeleteDC(small_dc);
        let _ = DeleteDC(full_dc);
        let _ = DeleteObject(full);
        ReleaseDC(None, screen);
        // The window may have been minimized while it was being captured,
        // which leaves a blank picture: better none than a blank one.
        if !copied || IsIconic(hwnd).as_bool() {
            let _ = DeleteObject(small);
            return None;
        }
        let insets = RECT { left: part.left, top: part.top, right: w - part.right, bottom: h - part.bottom };
        Some(Captured { pid, started, hwnd: hwnd.0 as isize, width: sw, height: sh, bitmap: small.0 as isize, insets })
    }
}

fn post(captured: Captured) {
    let Some(bar) = super::state::primary_bar_hwnd() else {
        return;
    };
    let boxed = Box::into_raw(Box::new(captured));
    // SAFETY: the window frees the box in `on_message`; reclaimed here if
    // posting fails.
    unsafe {
        if PostMessageW(bar, WM_LAST_SEEN, WPARAM(0), LPARAM(boxed as isize)).is_err() {
            drop(Box::from_raw(boxed));
        }
    }
}

/// Handles `WM_LAST_SEEN` on the UI thread: keeps the new picture.
pub(crate) fn on_message(lparam: LPARAM) {
    // SAFETY: `lparam` carries a `Box<Captured>` from `post`, received once.
    let captured = unsafe { Box::from_raw(lparam.0 as *mut Captured) };
    keep(*captured);
}

fn keep(captured: Captured) {
    if owner(captured.hwnd) != captured.pid {
        return;
    }
    STORE.with(|s| {
        let mut store = s.borrow_mut();
        // A queued preview can arrive after a newer minimize capture.
        if store.get(&captured.hwnd).is_some_and(|old| {
            old.pid == captured.pid && old.started >= captured.started
        }) {
            return;
        }
        store.insert(captured.hwnd, captured);
    });
}

/// A copy of `hwnd`'s kept picture, owned by the caller.
pub(crate) fn copy_of(hwnd: isize) -> Option<(i32, i32, isize)> {
    let pid = owner(hwnd);
    let (w, h, bitmap) = STORE.with(|s| {
        s.borrow().get(&hwnd).filter(|c| c.pid == pid).map(|c| (c.width, c.height, c.bitmap))
    })?;
    // SAFETY: `bitmap` is a live bitmap owned by the store; the copy is new.
    let copy = unsafe {
        CopyImage(windows::Win32::Foundation::HANDLE(bitmap as *mut _), IMAGE_BITMAP, 0, 0, IMAGE_FLAGS(0)).ok()?
    };
    Some((w, h, copy.0 as isize))
}

/// Takes a picture of `hwnd` now, on this thread, replacing the kept
/// one: for the moment just before a window minimizes, so the dock's
/// effect shows it as it was then rather than seconds earlier. Costs
/// tens of milliseconds, so only for that moment.
pub(crate) fn capture_now(hwnd: isize) {
    let Some(captured) = capture(HWND(hwnd as *mut _), MINIMIZE_MAX_SIDE) else { return };
    keep(captured);
}

/// Insets from the same window that supplied the snapshot.
pub(crate) fn frame_insets(hwnd: isize) -> Option<RECT> {
    let pid = owner(hwnd);
    STORE.with(|s| s.borrow().get(&hwnd).filter(|c| c.pid == pid).map(|c| c.insets))
}

/// Keep minimized and hidden windows regardless of how long they sit idle.
pub(crate) fn drop_closed() {
    STORE.with(|s| s.borrow_mut().retain(|&hwnd, c| owner(hwnd) == c.pid));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn delayed_preview_cannot_replace_a_newer_snapshot() {
        use windows::Win32::UI::WindowsAndMessaging::GetDesktopWindow;
        // SAFETY: query only. Null bitmap placeholders own no GDI resources.
        let hwnd = unsafe { GetDesktopWindow() }.0 as isize;
        let pid = owner(hwnd);
        assert_ne!(pid, 0);
        let now = Instant::now();
        let snapshot = |started, pid, left| Captured {
            hwnd, pid, started, width: 1, height: 1, bitmap: 0,
            insets: RECT { left, ..Default::default() },
        };
        keep(snapshot(now, pid, 7));
        keep(snapshot(now - Duration::from_secs(1), pid, 2));
        keep(snapshot(now + Duration::from_secs(1), pid.wrapping_add(1), 3));
        drop_closed();
        assert_eq!(frame_insets(hwnd).unwrap().left, 7);
        STORE.with(|s| s.borrow_mut().clear());
    }

    #[test]
    fn a_window_is_captured_once_focus_settles_then_refreshed() {
        assert!(!capture_due(Duration::from_millis(200), None), "focus still settling (Alt+Tab passes through windows)");
        assert!(capture_due(Duration::from_millis(800), None));
        assert!(!capture_due(Duration::from_secs(3), Some(Duration::from_secs(2))));
        assert!(capture_due(Duration::from_secs(9), Some(Duration::from_secs(6))));
    }

    #[test]
    fn full_screen_windows_are_left_alone() {
        // A game or video in full screen: forcing it to render a capture
        // every few seconds could make it stutter.
        let monitor = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        assert!(is_fullscreen(monitor, monitor));
        assert!(is_fullscreen(RECT { left: -8, top: -8, right: 1928, bottom: 1088 }, monitor));
        assert!(!is_fullscreen(RECT { left: 0, top: 0, right: 1920, bottom: 1040 }, monitor));
        assert!(!is_fullscreen(RECT { left: 100, top: 100, right: 900, bottom: 700 }, monitor));
    }

    #[test]
    fn pictures_are_kept_small() {
        assert_eq!(fit_within(3840, 2160, MAX_SIDE), (960, 540));
        assert_eq!(fit_within(1000, 2000, MAX_SIDE), (480, 960));
        assert_eq!(fit_within(800, 600, MAX_SIDE), (800, 600), "never enlarged");
        assert_eq!(fit_within(0, 10, MAX_SIDE), (0, 0));
        assert_eq!(fit_within(3840, 2160, MINIMIZE_MAX_SIDE), (2048, 1152), "sharper as it minimizes");
    }

    #[test]
    fn only_the_visible_frame_is_captured() {
        // A Windows 11 window at 100%: 7px invisible borders left, right
        // and bottom, none on top.
        let window = RECT { left: 93, top: 100, right: 907, bottom: 707 };
        let frame = RECT { left: 100, top: 100, right: 900, bottom: 700 };
        assert_eq!(visible_part(window, frame), RECT { left: 7, top: 0, right: 807, bottom: 600 });
        // No frame to go by: the whole rect.
        assert_eq!(visible_part(window, RECT::default()), RECT { left: 0, top: 0, right: 814, bottom: 607 });
    }
}
