//! Position native Windows banners below the primary clock.
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::*};
use super::state::{scaled, STATE};

fn banner_origin(bar: RECT, width: i32, gap: i32) -> Option<(i32, i32)> {
    let span = bar.right - bar.left;
    (width > 0 && width <= span).then(|| (bar.left + (span - width) / 2, bar.bottom + gap))
}

/// Only move known shell toast hosts. Other CoreWindows include system
/// dialogs and the notification center itself. Leave unknown locales alone.
pub(super) fn position_banner(hwnd: HWND, retry: bool) {
    // SAFETY: queries on a foreign HWND may fail if the banner has expired.
    // The asynchronous move preserves focus, size and stacking order.
    unsafe {
        let mut buf = [0u16; 128];
        let n = GetClassNameW(hwnd, &mut buf) as usize;
        if !buf[..n]
            .iter()
            .copied()
            .eq("Windows.UI.Core.CoreWindow".encode_utf16())
        {
            return;
        }
        let n = GetWindowTextW(hwnd, &mut buf) as usize;
        let title = String::from_utf16_lossy(&buf[..n]).to_lowercase();
        if !matches!(
            title.as_str(),
            "new notification"
                | "neue benachrichtigung"
                | "nouvelle notification"
                | "nueva notificación"
                | "nuova notifica"
                | "新通知"
                | "新しい通知"
        ) {
            return;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let Some(path) = super::app_icons::process_path(pid) else {
            return;
        };
        if !matches!(
            path.rsplit('\\')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase()
                .as_str(),
            "shellexperiencehost.exe" | "shellhost.exe"
        ) {
            return;
        }
        let Some(bar) = STATE.with(|s| {
            let state = s.try_borrow().ok()?;
            let st = state.as_ref()?;
            (!st.calendar_open).then_some(st.primary_bar_hwnd)
        }) else {
            return;
        };
        // The shell can set its final bounds after EVENT_OBJECT_SHOW.
        // Recheck once after the entrance animation, never fight it in a loop.
        if !retry {
            BANNER.with(|b| b.set(hwnd));
            SetTimer(bar, BANNER_TIMER, 300, None);
        } else if !IsWindowVisible(hwnd).as_bool() {
            return;
        }
        let mut bounds = RECT::default();
        let mut toast = RECT::default();
        if GetWindowRect(bar, &mut bounds).is_err() || GetWindowRect(hwnd, &mut toast).is_err() {
            return;
        }
        let gap = scaled(6, GetDpiForWindow(bar).max(96));
        if let Some((x, y)) = banner_origin(bounds, toast.right - toast.left, gap) {
            if (toast.left, toast.top) == (x, y) {
                return;
            }
            let _ = SetWindowPos(
                hwnd,
                None,
                x,
                y,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOSIZE | SWP_ASYNCWINDOWPOS,
            );
        }
    }
}

pub(super) const BANNER_TIMER: usize = 0x4e53;
thread_local! {
    static BANNER: std::cell::Cell<HWND> = std::cell::Cell::new(HWND::default());
}

pub(super) fn retry_banner(bar: HWND) {
    // SAFETY: this is the bar that received the timer message.
    unsafe {
        let _ = KillTimer(bar, BANNER_TIMER);
    }
    let hwnd = BANNER.with(|b| b.take());
    if !hwnd.0.is_null() {
        position_banner(hwnd, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn banner_follows_bar_on_offset_monitor() {
        let bar = RECT {
            left: -1920,
            right: 0,
            top: 100,
            bottom: 160,
        };
        assert_eq!(banner_origin(bar, 400, 12), Some((-1160, 172)));
        assert_eq!(banner_origin(bar, 0, 12), None);
        assert_eq!(banner_origin(bar, 2000, 12), None);
    }
}
