//! Live monitor hotplug: reconciles `AppState`'s per-monitor bars,
//! workspace trackers, and overview windows against the real, current
//! monitor topology after a display change or resume from sleep.

use windows::core::w;
use windows::Win32::Foundation::{HINSTANCE, HWND};
use windows::Win32::Graphics::Gdi::{
    CombineRgn, CreateRectRgn, CreateRoundRectRgn, DeleteObject, InvalidateRect, SetWindowRgn, RGN_OR,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, MoveWindow, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP,
};

use groveshell_common::{Error, Result};
use groveshell_window_model::workspace::WorkspaceTracker;

use super::bar::{register_appbar, unregister_appbar};
use super::monitors::MonitorInfo;
use super::overview::OverviewInstance;
use super::state::{scaled, BarWindow, BAR_CORNER_RADIUS, STATE};
use super::workspaces::unpark_window;

use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    KillTimer, SetTimer, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMECRITICAL, PBT_APMRESUMESUSPEND,
};

pub(super) const REFRESH_TIMER: usize = 0x4753;
const DELAYS_MS: [u32; 5] = [250, 500, 1000, 2000, 4000];

thread_local! {
    static ATTEMPT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn is_resume(event: usize) -> bool {
    matches!(event as u32, PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMECRITICAL | PBT_APMRESUMESUSPEND)
}

/// Broadcasts arrive at every top-level window. Use just the calendar as
/// a stable timer owner and restart the delay while the desktop settles.
pub(super) fn schedule(hwnd: HWND) {
    arm(hwnd, 0);
}

fn arm(hwnd: HWND, attempt: usize) {
    let Some(&delay) = DELAYS_MS.get(attempt) else {
        tracing::warn!("display refresh retries exhausted");
        return;
    };
    ATTEMPT.with(|n| n.set(attempt));
    // SAFETY: hwnd is the live calendar on the UI thread.
    if unsafe { SetTimer(hwnd, REFRESH_TIMER, delay, None) } == 0 {
        tracing::warn!("could not schedule display refresh");
    }
}

pub(super) fn refresh(hwnd: HWND) {
    // SAFETY: disarm this window's repeating timer before any window changes.
    let _ = unsafe { KillTimer(hwnd, REFRESH_TIMER) };
    let attempt = ATTEMPT.with(std::cell::Cell::get);
    // SAFETY: plain query for the current executable's module.
    let module = unsafe { GetModuleHandleW(None) };
    if let (Ok(module), Some(mut monitors)) = (module, super::monitors::live_monitors()) {
        monitors.sort_by_key(|m| m.rect.left);
        match reconcile_monitors(HINSTANCE(module.0), &monitors) {
            Ok(()) => {
                let rescaled: Vec<_> = monitors.iter().filter(|m| {
                    super::monitors::layout_metrics(&m.device_name).is_some_and(|(_, dpi)| dpi != m.dpi)
                }).collect();
                super::monitors::set_layout_displays(&monitors);
                super::refresh_desktop_docks(&monitors);
                super::overview::invalidate_cached_overview_paints();
                for display in rescaled {
                    super::overview::rebuild_open_overview_pages(&display.device_name);
                }
                super::invalidate_all_shell_windows();
                super::desktop_capture::refresh(hwnd, super::WM_APP_DESKTOP_CAPTURED);
                return;
            }
            Err(error) => tracing::warn!(?error, "could not rebuild display windows"),
        }
    }
    arm(hwnd, attempt + 1);
}

#[test]
fn refresh_on_wake_but_never_suspend_or_battery_changes() {
    use windows::Win32::UI::WindowsAndMessaging::{PBT_APMSUSPEND, PBT_APMPOWERSTATUSCHANGE};
    assert!(is_resume(PBT_APMRESUMEAUTOMATIC as usize));
    assert!(is_resume(PBT_APMRESUMESUSPEND as usize));
    assert!(!is_resume(PBT_APMSUSPEND as usize));
    assert!(!is_resume(PBT_APMPOWERSTATUSCHANGE as usize));
}

/// Diffs the validated monitor snapshot against `AppState.bars` by
/// device name: any newly-connected monitor gets a bar, a workspace
/// tracker, and an overview window; any monitor that's now missing has
/// its windows reassigned to the primary monitor's current workspace
/// and its bar/tracker/overview torn down.
pub(crate) fn reconcile_monitors(hinstance: HINSTANCE, monitors: &[MonitorInfo]) -> Result<()> {
    let Some(primary) = monitors.iter().find(|m| m.is_primary) else { return Ok(()) };
    let existing: Vec<String> = STATE.with(|s| {
        s.borrow().as_ref().map(|st| st.bars.iter().map(|b| b.monitor.clone()).collect()).unwrap_or_default()
    });

    // A dock swap can replace every device in one event. Create the destination
    // tracker before removing any source, and keep the old primary on failure.
    if !existing.contains(&primary.device_name) {
        add_monitor(hinstance, primary)?;
    }
    for monitor in monitors.iter().filter(|m| existing.contains(&m.device_name)) {
        reposition_windows(monitor)?;
    }
    let transfer = STATE.with(|s| {
        let mut state = s.borrow_mut();
        let st = state.as_mut()?;
        let old = st.primary_bar_hwnd;
        for bar in &mut st.bars {
            bar.is_primary = bar.monitor == primary.device_name;
        }
        let bar = st.bars.iter().find(|b| b.is_primary)?;
        st.primary_monitor = primary.device_name.clone();
        st.primary_bar_hwnd = bar.hwnd;
        st.primary_bar_rect = bar.rect;
        super::state::set_primary_bar_hwnd(bar.hwnd);
        Some((old, bar.hwnd, bar.rect, st.config.input.touchpad_gestures))
    });
    if let Some((old, new, rect, touchpad)) = transfer {
        if old != new {
            // The former primary may still be connected and own the hotkeys.
            super::release_primary_bar_extras(old);
            super::install_primary_bar_extras(new);
            super::gestures::set_gesture_target(new);
            if touchpad {
                super::apply_touchpad_gestures(new, true);
            }
        }
        super::tray_icons::attach_bar(new, rect);
    }

    for removed in existing.iter().filter(|n| !monitors.iter().any(|m| m.device_name == **n)) {
        remove_monitor(removed, &primary.device_name);
    }
    for monitor in monitors.iter().filter(|m| !m.is_primary && !existing.contains(&m.device_name)) {
        add_monitor(hinstance, monitor)?;
    }
    Ok(())
}

/// Changing the primary display shifts the virtual origin even when all
/// device names stay the same. Re-anchor before publishing primary_bar_rect.
fn reposition_windows(monitor: &MonitorInfo) -> Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
    };
    let handles = STATE.with(|s| {
        let state = s.borrow();
        let st = state.as_ref()?;
        let bar = st.bars.iter().find(|b| b.monitor == monitor.device_name)?;
        Some((bar.hwnd, st.overviews.get(&monitor.device_name)?.hwnd))
    });
    let Some((bar, overview)) = handles else { return Ok(()) };
    let bounds = monitor.rect;
    let height = scaled(super::state::bar_height_config(), monitor.dpi);
    // SAFETY: both windows are owned by this UI thread. Window positioning
    // can dispatch messages, so no AppState borrow spans these calls.
    let rect = unsafe {
        let rect = super::bar::position_appbar(
            bar, bounds.left, bounds.top, bounds.right - bounds.left, height,
        );
        let flags = SWP_NOACTIVATE | SWP_NOZORDER;
        SetWindowPos(bar, None, rect.left, rect.top, rect.right - rect.left,
            rect.bottom - rect.top, flags).map_err(Error::Windows)?;
        SetWindowPos(overview, None, bounds.left, bounds.top, 0, 0,
            flags | SWP_NOSIZE).map_err(Error::Windows)?;
        rect
    };
    STATE.with(|s| {
        if let Some(st) = s.borrow_mut().as_mut() {
            if let Some(window) = st.bars.iter_mut().find(|b| b.hwnd == bar) {
                window.rect = rect;
            }
        }
    });
    Ok(())
}

fn add_monitor(hinstance: HINSTANCE, monitor: &super::monitors::MonitorInfo) -> Result<()> {
    // SAFETY: mirrors the startup bar-creation loop in `mod.rs::main`
    // exactly (same window class, same AppBar registration, same
    // rounded-corner region), just for one monitor after the fact.
    unsafe {
        let width = monitor.rect.right - monitor.rect.left;
        // The bar's *configured* current height, matching `mod.rs::main`'s
        // creation-time math (`scaled(config.appearance.top_bar_height, dpi)`)
        // — using the stale `BAR_HEIGHT` constant here made a hotplugged
        // monitor's bar the wrong height whenever the user had changed the
        // Top Bar settings page's height slider from its default.
        let bar_height = scaled(super::state::bar_height_config(), monitor.dpi);
        // Same creation path as startup, so a hotplugged monitor's bar
        // gets the composition surface and backdrop too rather than
        // silently falling back to the opaque GDI painter.
        let (bar_hwnd, bar_gpu) = super::bar_gpu::create_bar_window(
            hinstance,
            monitor.rect.left,
            monitor.rect.top,
            width,
            bar_height,
        )
        .map_err(Error::Windows)?;

        let bar_rect = register_appbar(bar_hwnd, monitor.rect.left, monitor.rect.top, width, bar_height);
        let _ = MoveWindow(bar_hwnd, bar_rect.left, bar_rect.top, bar_rect.right - bar_rect.left, bar_rect.bottom - bar_rect.top, true);

        let radius = scaled(BAR_CORNER_RADIUS, monitor.dpi);
        let region_w = bar_rect.right - bar_rect.left;
        let region_h = bar_rect.bottom - bar_rect.top;
        let region = CreateRoundRectRgn(0, 0, region_w + 1, region_h + 1, radius * 2, radius * 2);
        let top_square = CreateRectRgn(0, 0, region_w + 1, (region_h - radius).max(0));
        CombineRgn(region, region, top_square, RGN_OR);
        let _ = DeleteObject(top_square);
        SetWindowRgn(bar_hwnd, region, true);

        let overview_width = monitor.rect.right - monitor.rect.left;
        let overview_height = monitor.rect.bottom - monitor.rect.top;
        // See the matching comment at the startup creation site in mod.rs:
        // DirectComposition refuses to target a window that has
        // `WS_EX_LAYERED` set, so this style is omitted whenever the GPU
        // path is available (it fades via compositor opacity instead).
        // See the matching comment at the startup creation site in
        // mod.rs: DirectComposition refuses a window that has
        // `WS_EX_LAYERED` set, so this style is omitted whenever the GPU
        // path is available, and the redirection bitmap is kept so the
        // GDI painter still works.
        let overview_ex_style = if super::gpu::is_enabled() {
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW
        } else {
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED
        };
        let overview_hwnd = match CreateWindowExW(
            overview_ex_style,
            w!("GroveShellOverview"),
            w!("GroveShell Activities"),
            WS_POPUP,
            monitor.rect.left,
            monitor.rect.top,
            overview_width,
            overview_height,
            None,
            None,
            hinstance,
            None,
        ) {
            Ok(hwnd) => hwnd,
            Err(err) => {
                // The bar window was already created and registered as
                // an AppBar above; without this cleanup it would leak
                // (never pushed into `state.bars`, so never torn down)
                // and the next `WM_DISPLAYCHANGE` would try to add this
                // same monitor again, stacking duplicate bars.
                unregister_appbar(bar_hwnd);
                let _ = DestroyWindow(bar_hwnd);
                return Err(Error::Windows(err));
            }
        };

        STATE.with(|s| {
            if let Some(state) = s.borrow_mut().as_mut() {
                state.bars.push(BarWindow {
                    hwnd: bar_hwnd,
                    gpu: bar_gpu,
                    rect: bar_rect,
                    is_primary: monitor.is_primary,
                    monitor: monitor.device_name.clone(),
                });
                state.workspaces.insert_monitor(monitor.device_name.clone(), WorkspaceTracker::with_monitor_workspaces(1, 0));
                state.overviews.insert(
                    monitor.device_name.clone(),
                    OverviewInstance::new(overview_hwnd, overview_width, overview_height),
                );
            }
        });
        use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_SHOWNA};
        let _ = ShowWindow(bar_hwnd, SW_SHOWNA);
        let _ = InvalidateRect(bar_hwnd, None, true);
    }
    Ok(())
}

fn remove_monitor(device_name: &str, next_primary: &str) {
    let (bar_hwnd, overview_hwnd, orphaned_windows) = STATE.with(|s| {
        let mut state_ref = s.borrow_mut();
        let Some(state) = state_ref.as_mut() else {
            return (None, None, Vec::new());
        };
        let bar_hwnd = state.bars.iter().position(|b| b.monitor == device_name).map(|i| state.bars.remove(i).hwnd);
        let overview_hwnd = state.overviews.remove(device_name).map(|ov| ov.hwnd);
        let orphaned = state.workspaces.remove_monitor(device_name)
            .map(|t| t.workspace_ids().to_vec().into_iter().flat_map(|id| t.windows_on(id)).collect())
            .unwrap_or_default();
        (bar_hwnd, overview_hwnd, orphaned)
    });

    // Reassign every orphaned window onto the next primary monitor's
    // current workspace — `next_primary` is supplied by the caller from
    // the live monitor enumeration, not read from `state.primary_monitor`
    // here, since if `device_name` itself was the primary, that field
    // still names the now-gone monitor at this point. Also un-park any
    // that were parked on a background workspace of the removed monitor
    // (they must become visible now — there's no monitor left to hide
    // them off of).
    STATE.with(|s| {
        if let Some(state) = s.borrow_mut().as_mut() {
            if let Some(tracker) = state.workspaces.get_mut(next_primary) {
                let target = tracker.current_index();
                for hwnd in &orphaned_windows {
                    tracker.assign_to_index(*hwnd, target);
                }
            }
        }
    });
    for hwnd in orphaned_windows {
        unpark_window(HWND(hwnd as *mut std::ffi::c_void));
    }

    // SAFETY: both handles, if present, were valid windows created by
    // this process; destroying an already-torn-down window would be a
    // caller bug, not the case here since each is removed from
    // `AppState` exactly once, right before this call.
    unsafe {
        if let Some(hwnd) = overview_hwnd {
            let _ = DestroyWindow(hwnd);
        }
        if let Some(hwnd) = bar_hwnd {
            super::tooltips::destroy(hwnd);
            unregister_appbar(hwnd);
            let _ = DestroyWindow(hwnd);
        }
    }
}
