//! Monitor enumeration: real bounds, work areas, and DPI, plus the
//! left-to-right ordering pinned monitor-workspaces are created in.

use windows::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, RECT, TRUE};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW, MonitorFromPoint,
    MonitorFromWindow, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

const MONITORINFOF_PRIMARY: u32 = 1;

#[derive(Clone)]
pub(crate) struct MonitorInfo {
    /// Full monitor bounds in virtual-screen coordinates (which can be
    /// negative — the primary monitor anchors the origin, so a monitor
    /// to its left or above it has negative coordinates).
    pub(crate) rect: RECT,
    /// The monitor's work area as of enumeration — captured before
    /// this shell registers its own AppBars or hides the Windows
    /// taskbar, so it's exactly what must be restored at shutdown.
    pub(crate) work: RECT,
    pub(crate) is_primary: bool,
    /// Effective DPI of this monitor (96 = 100% scaling), used to
    /// convert this module's 96-DPI layout constants to physical
    /// pixels via [`super::state::scaled`].
    pub(crate) dpi: u32,
    /// Stable identity for this monitor within the current session (e.g.
    /// `\\.\DISPLAY1`), from `MONITORINFOEXW::szDevice`. Used to key
    /// per-monitor workspace/overview state instead of `HMONITOR` (not
    /// guaranteed stable across hotplug) or screen position (changes
    /// when a monitor is added/removed to the left of another).
    pub(crate) device_name: String,
}

// Layout runs inside both mutable and shared AppState borrows. Keep the
// display snapshot separate so drawing and hit testing use the same metrics
// without enumerating displays or re-entering AppState on pointer movement.
thread_local! {
    static OVERVIEW_SCALE: std::cell::Cell<u16> = const { std::cell::Cell::new(100) };
    static LAYOUT_DISPLAYS: std::cell::RefCell<Vec<MonitorInfo>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub(super) fn set_overview_scale(appearance: &groveshell_config::AppearanceConfig) -> bool {
    let percent = appearance.overview_scale();
    OVERVIEW_SCALE.with(|scale| scale.replace(percent) != percent)
}

/// The adjustment is relative to each display. Keep the native DPI in
/// the snapshot for the top bar and for detecting Windows scale changes.
pub(super) fn overview_dpi(native: u32) -> u32 {
    OVERVIEW_SCALE.with(|scale| (native * u32::from(scale.get()) + 50) / 100)
}

pub(super) fn set_layout_displays(displays: &[MonitorInfo]) {
    LAYOUT_DISPLAYS.with(|cell| cell.replace(displays.to_vec()));
}

pub(super) fn layout_metrics(device: &str) -> Option<(RECT, u32)> {
    LAYOUT_DISPLAYS.with(|cell| {
        let displays = cell.borrow();
        monitor_by_device_name(&displays, device).map(|m| (m.rect, m.dpi))
    })
}

pub(super) fn monitor_dpi(device: &str) -> u32 {
    overview_dpi(layout_metrics(device).map_or(96, |(_, dpi)| dpi))
}

/// Enumerates real monitors via `EnumDisplayMonitors`, falling back to
/// a single synthetic monitor covering `GetSystemMetrics(SM_CXSCREEN
/// /SM_CYSCREEN)` if that call somehow returns nothing (shouldn't
/// happen on any real system, but every caller relies on this list
/// being non-empty).
pub(crate) fn enumerate_monitors() -> Vec<MonitorInfo> {
    let mut monitors = live_monitors().unwrap_or_default();
    if monitors.is_empty() {
        // SAFETY: no preconditions; a plain metrics query.
        let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        let rect = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };
        monitors.push(MonitorInfo {
            rect,
            work: rect,
            is_primary: true,
            dpi: 96,
            device_name: "\\\\.\\DISPLAY-FALLBACK".to_string(),
        });
    }
    monitors
}

/// Never use the startup fallback as evidence that real displays were removed.
pub(crate) fn live_monitors() -> Option<Vec<MonitorInfo>> {
    let mut monitors: Vec<MonitorInfo> = Vec::new();
    // SAFETY: `monitors` is a local `Vec` whose address is passed
    // through as `lparam` and only read back by `monitor_enum_proc`
    // during this synchronous call.
    unsafe {
        let complete = EnumDisplayMonitors(
            None,
            None,
            Some(monitor_enum_proc),
            LPARAM(&mut monitors as *mut Vec<MonitorInfo> as isize),
        );
        if !complete.as_bool() { return None; }
    }

    valid_topology(&monitors).then_some(monitors)
}

fn valid_topology(monitors: &[MonitorInfo]) -> bool {
    monitors.iter().filter(|m| m.is_primary).count() == 1
        && monitors.iter().enumerate().all(|(i, m)| {
            !m.device_name.is_empty()
                && m.rect.right > m.rect.left && m.rect.bottom > m.rect.top
                && !monitors[..i].iter().any(|other| other.device_name == m.device_name)
        })
}

/// Monitors ordered left-to-right by real screen position — the order
/// pinned monitor-workspaces are created in, so e.g. a laptop screen
/// physically to the left of an external monitor becomes workspace 0
/// with the external monitor as workspace 1, matching how the carousel
/// then peeks left/right from whichever is current.
pub(crate) fn monitors_sorted_by_x() -> Vec<MonitorInfo> {
    let mut monitors = enumerate_monitors();
    monitors.sort_by_key(|m| m.rect.left);
    monitors
}

/// Which of `monitors` contains the point `(center_x, center_y)`, if
/// any — used to seed/assign a window to the workspace matching the
/// real monitor it's actually on.
pub(crate) fn monitor_index_for_center(monitors: &[MonitorInfo], center_x: i32, center_y: i32) -> Option<usize> {
    monitors.iter().position(|m| {
        center_x >= m.rect.left && center_x < m.rect.right && center_y >= m.rect.top && center_y < m.rect.bottom
    })
}

fn device_name_of(hmonitor: HMONITOR) -> Option<String> {
    // SAFETY: `hmonitor` came from `MonitorFromWindow`/`MonitorFromPoint`,
    // which always return a valid handle (falling back to the nearest
    // real monitor per `MONITOR_DEFAULTTONEAREST`).
    unsafe {
        let mut info = MONITORINFOEXW {
            monitorInfo: windows::Win32::Graphics::Gdi::MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFOEXW>() as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        if !GetMonitorInfoW(hmonitor, &mut info as *mut _ as *mut _).as_bool() {
            return None;
        }
        let len = info.szDevice.iter().position(|&c| c == 0).unwrap_or(info.szDevice.len());
        Some(String::from_utf16_lossy(&info.szDevice[..len]))
    }
}

/// The device name of the monitor `hwnd` is currently on (nearest match
/// if it straddles more than one) — used to route a keyboard shortcut
/// triggered while that window is focused.
#[allow(dead_code)]
pub(crate) fn monitor_key_of_window(hwnd: HWND) -> Option<String> {
    // SAFETY: `hwnd` is a live window; a plain geometry query.
    let hmonitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    device_name_of(hmonitor)
}

/// The device name of the monitor the given screen point is on — used to
/// route a hot-corner trigger or Win-key tap to whichever monitor the
/// cursor is actually over.
#[allow(dead_code)]
pub(crate) fn monitor_key_at_point(pt: POINT) -> Option<String> {
    // SAFETY: plain geometry query, no preconditions.
    let hmonitor = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
    device_name_of(hmonitor)
}

/// The `MonitorInfo` matching `device_name`, if it's still connected.
#[allow(dead_code)]
pub(crate) fn monitor_by_device_name<'a>(
    monitors: &'a [MonitorInfo],
    device_name: &str,
) -> Option<&'a MonitorInfo> {
    monitors.iter().find(|m| m.device_name == device_name)
}

/// Which connected monitor contains `point`, by device name. Falls back
/// to the primary when the point is outside every monitor (it can be,
/// briefly, between a hotplug and the next enumeration).
pub(crate) fn monitor_containing(monitors: &[MonitorInfo], point: (i32, i32)) -> Option<String> {
    let (x, y) = point;
    monitors
        .iter()
        .find(|m| x >= m.rect.left && x < m.rect.right && y >= m.rect.top && y < m.rect.bottom)
        .or_else(|| monitors.iter().find(|m| m.is_primary))
        .or_else(|| monitors.first())
        .map(|m| m.device_name.clone())
}

/// The monitor the pointer is currently on.
pub(crate) fn monitor_under_cursor() -> Option<String> {
    let mut pt = windows::Win32::Foundation::POINT::default();
    // SAFETY: `GetCursorPos` writes a plain out-param.
    if unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt) }.is_err() {
        return None;
    }
    monitor_containing(&monitors_sorted_by_x(), (pt.x, pt.y))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor_at(left: i32, right: i32, primary: bool, name: &str) -> MonitorInfo {
        MonitorInfo {
            device_name: name.to_string(),
            rect: windows::Win32::Foundation::RECT { left, top: 0, right, bottom: 1080 },
            work: windows::Win32::Foundation::RECT { left, top: 0, right, bottom: 1080 },
            dpi: 96,
            is_primary: primary,
        }
    }

    #[test]
    fn a_point_resolves_to_the_monitor_containing_it() {
        let monitors = vec![monitor_at(0, 1920, true, "A"), monitor_at(1920, 3840, false, "B")];
        assert_eq!(monitor_containing(&monitors, (100, 100)).as_deref(), Some("A"));
        assert_eq!(monitor_containing(&monitors, (2000, 100)).as_deref(), Some("B"));
    }

    #[test]
    fn a_point_outside_every_monitor_falls_back_to_the_primary() {
        let monitors = vec![monitor_at(0, 1920, false, "A"), monitor_at(1920, 3840, true, "B")];
        assert_eq!(monitor_containing(&monitors, (-5000, 100)).as_deref(), Some("B"));
    }

    #[test]
    fn no_monitors_resolves_to_nothing() {
        assert_eq!(monitor_containing(&[], (0, 0)), None);
    }

    fn fake(device_name: &str, left: i32) -> MonitorInfo {
        MonitorInfo {
            rect: RECT { left, top: 0, right: left + 1920, bottom: 1080 },
            work: RECT { left, top: 0, right: left + 1920, bottom: 1080 },
            is_primary: left == 0,
            dpi: 96,
            device_name: device_name.to_string(),
        }
    }

    #[test]
    fn manual_scale_preserves_display_differences_and_the_native_bar() {
        use crate::imp::{dock, overview, search::panel, state};
        let primary = fake("external", 0);
        let mut laptop = fake("laptop", -1920);
        laptop.dpi = 192;
        set_layout_displays(&[primary, laptop]);
        let mut prefs = groveshell_config::AppearanceConfig::default();
        for (manual, expected) in [(Some(125), 240), (Some(80), 154), (None, 192)] {
            prefs.overview_scale_percent = manual;
            assert!(set_overview_scale(&prefs));
            assert!(!set_overview_scale(&prefs));
            assert_eq!(monitor_dpi("laptop"), expected);
            assert_eq!(monitor_dpi("external"), expected / 2);
            let input = overview::layout_input("laptop").unwrap();
            assert_eq!(input.dpi, expected);
            assert_eq!(input.work_area.top, state::scaled(state::bar_height_config(), 192) as f64);
            let (_, slots, _) = dock::dock_layout("laptop", 1, 1);
            assert_eq!(slots[0].right - slots[0].left, state::scaled(state::dock_config().0, expected));
            let search = panel::panel_layout("laptop", &Default::default());
            assert_eq!(search.query.bottom - search.query.top, state::scaled(44, expected));
            assert!(search.panel.top >= input.work_area.top as i32);
        }
        set_layout_displays(&[]);
    }

    #[test]
    fn activities_dock_and_search_follow_each_display_scale() {
        use crate::imp::{dock, overview, search::panel, state};

        let mut external = fake("external", 0);
        external.rect = RECT { left: 0, top: 0, right: 2560, bottom: 1440 };
        let mut laptop = fake("laptop", -2880);
        laptop.rect = RECT { left: -2880, top: -360, right: 0, bottom: 1440 };
        let (icon_size, _) = state::dock_config();
        for dpi in [192, 168, 144] {
            laptop.dpi = dpi;
            set_layout_displays(&[laptop.clone(), external.clone()]);
            for (device, scale, width) in [("external", 96, 2560), ("laptop", dpi, 2880)] {
                let input = overview::layout_input(device).unwrap();
                assert_eq!(input.dpi, scale);
                assert_eq!(input.monitor.width(), width as f64);
                let (bar, slots, _) = dock::dock_layout(device, 2, 2);
                assert_eq!(slots[0].right - slots[0].left, state::scaled(icon_size, scale));
                assert_eq!(bar.bottom - bar.top, input.dash_height as i32);
                let search = panel::panel_layout(device, &Default::default());
                assert_eq!(search.query.bottom - search.query.top, state::scaled(44, scale));
                assert_eq!(search.query.left + search.query.right, width);
                assert!(search.panel.bottom <= overview::card_layout(device).0.top);
            }
        }
        set_layout_displays(&[external]);
        assert!(overview::layout_input("laptop").is_none());
        set_layout_displays(&[]);
    }

    #[test]
    fn reject_incomplete_or_ambiguous_live_desktops() {
        let primary = fake("A", 0);
        let mut left = fake("B", -1920);
        assert!(valid_topology(&[left.clone(), primary.clone()]));
        assert!(!valid_topology(&[]));
        assert!(!valid_topology(&[left.clone()]));
        assert!(!valid_topology(&[primary.clone(), fake("B", 0)]));
        assert!(!valid_topology(&[primary.clone(), fake("A", 1920)]));
        left.rect.right = left.rect.left;
        assert!(!valid_topology(&[primary, left]));
    }

    #[test]
    fn finds_monitor_by_device_name_regardless_of_order() {
        let monitors = vec![fake("\\\\.\\DISPLAY2", 1920), fake("\\\\.\\DISPLAY1", 0)];
        let found = monitor_by_device_name(&monitors, "\\\\.\\DISPLAY1").unwrap();
        assert!(found.is_primary);
        assert_eq!(found.rect.left, 0);
    }

    #[test]
    fn missing_device_name_returns_none() {
        let monitors = vec![fake("\\\\.\\DISPLAY1", 0)];
        assert!(monitor_by_device_name(&monitors, "\\\\.\\DISPLAY9").is_none());
    }
}

unsafe extern "system" fn monitor_enum_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    // SAFETY: `lparam` was created from a live `&mut Vec<MonitorInfo>`
    // in `live_monitors`, and this callback runs synchronously
    // within that call's lifetime.
    let monitors = &mut *(lparam.0 as *mut Vec<MonitorInfo>);

    let mut info = MONITORINFOEXW {
        monitorInfo: windows::Win32::Graphics::Gdi::MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFOEXW>() as u32,
            ..Default::default()
        },
        ..Default::default()
    };
    if GetMonitorInfoW(hmonitor, &mut info as *mut _ as *mut _).as_bool() {
        let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
        let _ = GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
        let device_name = String::from_utf16_lossy(
            &info.szDevice[..info.szDevice.iter().position(|&c| c == 0).unwrap_or(info.szDevice.len())],
        );
        monitors.push(MonitorInfo {
            rect: info.monitorInfo.rcMonitor,
            work: info.monitorInfo.rcWork,
            is_primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
            dpi: dpi_x.max(96),
            device_name,
        });
    } else {
        // Abort the enumeration rather than returning a partial desktop.
        return BOOL(0);
    }
    TRUE
}
