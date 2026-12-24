//! Yield the bar and persistent dock together without changing reservations,
//! focus, or the application's window. See ADR 0014.
use super::{monitors::MonitorInfo, state::STATE};
use std::cell::RefCell;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::WindowsAndMessaging::*;

pub(super) const RECHECK: u32 = WM_APP + 0x2C;

pub(super) fn schedule() {
    if let Some(hwnd) = super::state::primary_bar_hwnd() {
        // SAFETY: queue a value-only message to the primary bar. The
        // periodic hot-corner check covers a lost post during hotplug.
        unsafe {
            let _ = PostMessageW(hwnd, RECHECK, WPARAM(0), LPARAM(0));
        }
    }
}

pub(super) fn point_covered(pt: POINT) -> bool {
    COVERED.with(|v| v.borrow().iter().any(|r| contains(*r, pt)))
}

thread_local! {
    static COVERED: RefCell<Vec<RECT>> = const { RefCell::new(Vec::new()) };
    static LAST_SCAN: RefCell<Option<(HWND, Instant)>> = const { RefCell::new(None) };
}

pub(super) fn covered(screen: RECT) -> bool {
    COVERED.with(|v| v.borrow().contains(&screen))
}

pub(super) fn contains(screen: RECT, pt: POINT) -> bool {
    pt.x >= screen.left && pt.x < screen.right && pt.y >= screen.top && pt.y < screen.bottom
}

// Some borderless games keep a one-pixel resize edge. Work-area-sized
// windows still leave at least the bar uncovered. All units are physical.
pub(super) fn fills(r: RECT, screen: RECT) -> bool {
    screen.right > screen.left
        && screen.bottom > screen.top
        && r.left <= screen.left + 1
        && r.top <= screen.top + 1
        && r.right >= screen.right - 1
        && r.bottom >= screen.bottom - 1
}

#[derive(Clone, Copy)]
struct App {
    frame: RECT,
    client: RECT,
}

impl App {
    fn on(self, screen: RECT) -> Option<bool> {
        if fills(self.client, screen) {
            return Some(true);
        }
        // A window straddling a seam should not uncover both displays.
        let center = POINT {
            x: self.frame.left + (self.frame.right - self.frame.left) / 2,
            y: self.frame.top + (self.frame.bottom - self.frame.top) / 2,
        };
        contains(screen, center).then_some(false)
    }
}

fn shell_class(name: &str) -> bool {
    desktop_class(name) || name.starts_with("GroveShell")
}

pub(super) fn desktop_class(name: &str) -> bool {
    matches!(
        name,
        "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "#32768"
    )
}

fn app(hwnd: HWND, scan: &Scan) -> Option<App> {
    // SAFETY: all window queries use local output buffers. A window can
    // vanish at any point, in which case we skip it.
    unsafe {
        if hwnd.0.is_null() || !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return None;
        }
        let mut pid = 0;
        if GetWindowThreadProcessId(hwnd, Some(&mut pid)) == 0 || pid == std::process::id() {
            return None;
        }
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if hwnd != scan.foreground && ex & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE).0 != 0 {
            return None;
        }
        let mut frame = RECT::default();
        GetWindowRect(hwnd, &mut frame).ok()?;
        if frame.right <= frame.left || frame.bottom <= frame.top {
            return None;
        }
        // A background pass may encounter dozens of windows on the
        // already decided display. Avoid DWM and class queries for them.
        if !scan.screens.iter().any(|(screen, decision)| {
            decision.is_none()
                && frame.left < screen.right
                && frame.right > screen.left
                && frame.top < screen.bottom
                && frame.bottom > screen.top
        }) {
            return None;
        }
        let mut class = [0u16; 96];
        let n = GetClassNameW(hwnd, &mut class) as usize;
        if n == 0 || shell_class(&String::from_utf16_lossy(&class[..n])) {
            return None;
        }
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        if cloaked != 0 {
            return None;
        }
        // GetWindowRect includes invisible resize borders. Use the actual
        // content for framed windows, including maximized browsers.
        let mut client = frame;
        if GetWindowLongW(hwnd, GWL_STYLE) as u32 & WS_CAPTION.0 != 0 {
            let mut origin = POINT::default();
            GetClientRect(hwnd, &mut client).ok()?;
            if !ClientToScreen(hwnd, &mut origin).as_bool() {
                return None;
            }
            client = RECT {
                left: origin.x,
                top: origin.y,
                right: origin.x + client.right,
                bottom: origin.y + client.bottom,
            };
        }
        Some(App { frame, client })
    }
}

struct Scan {
    screens: Vec<(RECT, Option<bool>)>,
    foreground: HWND,
}

impl Scan {
    fn observe(&mut self, app: App) {
        for (screen, decision) in &mut self.screens {
            if decision.is_none() {
                *decision = app.on(*screen);
            }
        }
    }
    fn pending(&self) -> bool {
        self.screens.iter().any(|(_, v)| v.is_none())
    }
}

unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> BOOL {
    // SAFETY: EnumWindows runs synchronously, with exclusive access to scan.
    let scan = unsafe { &mut *(data.0 as *mut Scan) };
    if hwnd != scan.foreground {
        if let Some(window) = app(hwnd, scan) {
            scan.observe(window);
        }
    }
    BOOL::from(scan.pending())
}

fn detect(monitors: &[MonitorInfo], force: bool) -> Vec<RECT> {
    // SAFETY: query only, validated by app().
    let foreground = unsafe { GetForegroundWindow() };
    let mut scan = Scan {
        screens: monitors.iter().map(|m| (m.rect, None)).collect(),
        foreground,
    };
    if let Some(window) = app(foreground, &scan) {
        scan.observe(window);
    }
    // Focus on a second monitor must not expose a bar over a movie or
    // game. Only look behind the foreground on changes and occasional
    // background checks, never on a dock animation frame.
    let now = Instant::now();
    let rescan = LAST_SCAN.with(|last| {
        let mut last = last.borrow_mut();
        if force
            || last.is_none_or(|(h, t)| {
                h != foreground || now.duration_since(t) >= Duration::from_millis(500)
            })
        {
            *last = Some((foreground, now));
            true
        } else {
            false
        }
    });
    if scan.pending() {
        if rescan {
            // SAFETY: scan lives through this synchronous enumeration.
            unsafe {
                let _ = EnumWindows(Some(visit), LPARAM((&mut scan as *mut Scan) as isize));
            }
        } else {
            for (screen, value) in &mut scan.screens {
                value.get_or_insert_with(|| covered(*screen));
            }
        }
    }
    scan.screens
        .into_iter()
        .filter_map(|(r, v)| (v == Some(true)).then_some(r))
        .collect()
}

fn set_yielded(hwnd: HWND, yield_now: bool) {
    // SAFETY: touch only our own live shell windows, outside STATE. Both
    // moves preserve focus, ownership, bounds and work-area registration.
    unsafe {
        let mut pid = 0;
        if GetWindowThreadProcessId(hwnd, Some(&mut pid)) == 0 || pid != std::process::id() {
            return;
        }
        let topmost = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0;
        let desired_topmost = !yield_now;
        if topmost == desired_topmost {
            return;
        }
        let z = if yield_now { HWND_BOTTOM } else { HWND_TOPMOST };
        let _ = SetWindowPos(
            hwnd,
            z,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        );
    }
}

pub(super) fn update(monitors: &[MonitorInfo], force: bool) {
    let next = detect(monitors, force);
    let Some(windows) = STATE.with(|s| {
        let state = s.try_borrow().ok()?;
        let st = state.as_ref()?;
        let mut windows = Vec::new();
        for m in monitors {
            let fullscreen = next.contains(&m.rect);
            let overview = st
                .overviews
                .get(&m.device_name)
                .is_some_and(|ov| matches!(ov.mode, super::overview::OverviewMode::Live { .. }));
            if let Some(bar) = st.bars.iter().find(|b| b.monitor == m.device_name) {
                windows.push((bar.hwnd, fullscreen && !overview));
            }
            if let Some(dock) = st.docks.iter().find(|d| d.bounds() == m.rect) {
                windows.push((dock.hwnd, fullscreen));
            }
        }
        Some(windows)
    }) else {
        return;
    };
    let previous = COVERED.with(|v| v.replace(next.clone()));
    for (hwnd, lower) in windows {
        set_yielded(hwnd, lower);
    }
    for screen in next {
        if !previous.contains(&screen) {
            super::dock_popover::dismiss_on(screen);
            super::dock_fan::dismiss_on(screen);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const LEFT: RECT = RECT {
        left: -1920,
        top: -120,
        right: 0,
        bottom: 960,
    };
    const RIGHT: RECT = RECT {
        left: 0,
        top: 0,
        right: 2560,
        bottom: 1440,
    };
    fn window(r: RECT) -> App {
        App {
            frame: r,
            client: r,
        }
    }
    #[test]
    fn pointer_guard_follows_the_covered_screen_and_clears_on_exit() {
        COVERED.with(|v| v.replace(vec![LEFT]));
        assert!(point_covered(POINT { x: -1, y: 0 }));
        assert!(!point_covered(POINT { x: 0, y: 0 }));
        COVERED.with(|v| v.borrow_mut().clear());
        assert!(!point_covered(POINT { x: -1, y: 0 }));
    }

    #[test]
    fn hidden_appbar_yields_and_recovers_without_moving_or_activating() {
        // SAFETY: this test owns a hidden, non-activating tool window. No
        // Explorer registration or other desktop window is modified.
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                windows::core::w!("STATIC"),
                windows::core::w!("Stacking fixture"),
                WS_POPUP,
                12,
                16,
                220,
                36,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let topmost = || GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0;
            let mut initial = RECT::default();
            GetWindowRect(hwnd, &mut initial).unwrap();
            let mut observed = Vec::new();
            for lower in [true, true, false, true, false, false] {
                set_yielded(hwnd, lower);
                let mut r = RECT::default();
                GetWindowRect(hwnd, &mut r).unwrap();
                observed.push((
                    topmost(),
                    r,
                    GetForegroundWindow() == hwnd,
                    IsWindowVisible(hwnd).as_bool(),
                ));
            }
            DestroyWindow(hwnd).unwrap();
            for (step, expected) in observed
                .into_iter()
                .zip([false, false, true, false, true, true])
            {
                assert_eq!(step, (expected, initial, false, false));
            }
        }
    }

    #[test]
    fn borderless_and_spanning_games_cover_only_their_displays() {
        assert_eq!(window(LEFT).on(LEFT), Some(true));
        assert_eq!(window(LEFT).on(RIGHT), None);
        assert!(fills(
            RECT {
                top: -119,
                bottom: 959,
                ..LEFT
            },
            LEFT
        ));
        let span = window(RECT {
            left: -1920,
            top: -120,
            ..RIGHT
        });
        assert_eq!(span.on(LEFT), Some(true));
        assert_eq!(span.on(RIGHT), Some(true));
    }
    #[test]
    fn a_maximized_frame_and_shell_windows_are_not_fullscreen() {
        let maximized = App {
            frame: RIGHT,
            client: RECT { top: 32, ..RIGHT },
        };
        assert_eq!(maximized.on(RIGHT), Some(false));
        assert!(!fills(
            RECT {
                bottom: 1390,
                ..RIGHT
            },
            RIGHT
        ));
        for name in ["Progman", "WorkerW", "GroveShellOverview", "Shell_TrayWnd"] {
            assert!(shell_class(name));
        }
    }
    #[test]
    fn alt_tab_overrides_a_game_only_on_the_same_screen() {
        let mut scan = Scan {
            foreground: HWND::default(),
            screens: vec![(LEFT, None), (RIGHT, None)],
        };
        scan.observe(window(RECT {
            left: 300,
            top: 250,
            right: 900,
            bottom: 700,
        }));
        scan.observe(window(RIGHT));
        scan.observe(window(LEFT));
        assert_eq!(scan.screens, [(LEFT, Some(true)), (RIGHT, Some(false))]);
        assert!(!scan.pending());
    }
}
