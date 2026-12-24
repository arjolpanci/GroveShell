#![cfg(windows)]

//! Everything GroveShell changes on the desktop while it runs, looked at
//! from outside: whether each change is still in place with no shell left
//! to undo it, and putting it back.
//!
//! The shell undoes all of this itself when it quits. This is for when it
//! did not get to: a crash, a kill, a power cut, or a Windows quirk such
//! as touchpad swipes that only come back after Explorer restarts. Both
//! `groveshell-cli doctor` and Settings' Recovery page are built on it.
//!
//! Each [`Finding`] says how sure it is. `Changed` is something GroveShell
//! recorded changing and never put back, or that only GroveShell does;
//! restoring it is always safe, and "restore all" does exactly those.
//! `Possibly` looks like GroveShell's doing but could be the user's own
//! choice (auto-hide on with no record of GroveShell setting it), so it
//! is only restored when asked for by name.
//!
//! Starting GroveShell again re-applies whatever it needs, so restoring
//! never gets in its way.

use std::time::{Duration, Instant};

use windows::core::w;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT, TRUE};
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO};
use windows::Win32::UI::Shell::{SHAppBarMessage, ABM_GETSTATE, ABM_SETSTATE, ABS_AUTOHIDE, APPBARDATA};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, FindWindowW, GetWindowRect, GetWindowTextW, IsWindowVisible, SetWindowPos,
    ShowWindow, SystemParametersInfoW, SPIF_SENDCHANGE, SPI_SETWORKAREA, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
    SW_SHOW, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
};

use crate::{explorer, min_animate, processes, taskbar_state, touchpad_gestures};

/// How far the shell moves a window down to park it on another
/// workspace. A window this far below the screen is one it parked.
pub const WINDOW_PARK_DY: i32 = 20000;

/// One thing GroveShell changes, in the order restoring goes through
/// them: Explorer first (everything else needs its taskbar), touchpad
/// last (fixing it restarts Explorer, which re-reads the rest).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Item {
    Explorer,
    TaskbarVisible,
    TaskbarAutoHide,
    WorkAreas,
    OffscreenWindows,
    MinimizeAnimation,
    Banners,
    Touchpad,
}

pub const ITEMS: [Item; 8] = [
    Item::Explorer,
    Item::TaskbarVisible,
    Item::TaskbarAutoHide,
    Item::WorkAreas,
    Item::OffscreenWindows,
    Item::MinimizeAnimation,
    Item::Banners,
    Item::Touchpad,
];

impl Item {
    pub fn title(self) -> &'static str {
        match self {
            Item::Explorer => "Explorer",
            Item::TaskbarVisible => "Taskbar",
            Item::TaskbarAutoHide => "Taskbar auto-hide",
            Item::WorkAreas => "Screen space for windows",
            Item::OffscreenWindows => "Windows on other workspaces",
            Item::MinimizeAnimation => "Minimize animation",
            Item::Banners => "Notification banners",
            Item::Touchpad => "Touchpad swipes",
        }
    }

    /// What restoring this item does, in a few words.
    pub fn fix(self) -> &'static str {
        match self {
            Item::Explorer => "Start Explorer",
            Item::TaskbarVisible => "Show the taskbar",
            Item::TaskbarAutoHide => "Put auto-hide back as it was",
            Item::WorkAreas => "Give maximized windows the whole screen again",
            Item::OffscreenWindows => "Bring the windows back on screen",
            Item::MinimizeAnimation => "Turn Windows' minimize animation back on",
            Item::Banners => "Restore Windows banners for apps handled by GroveShell",
            Item::Touchpad => "Turn Windows' swipes back on and restart Explorer",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Fine,
    /// Left behind by GroveShell; restoring is safe.
    Changed,
    /// Looks like GroveShell's doing, but could be the user's choice.
    Possibly,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub item: Item,
    pub verdict: Verdict,
    /// What was found, in a sentence.
    pub detail: String,
}

/// Whether the shell is running, in which case every change is in effect
/// on purpose and nothing should be restored.
pub fn shell_running() -> bool {
    processes::find("groveshell-ui.exe").is_some()
}

fn taskbar() -> Option<HWND> {
    // SAFETY: a plain lookup.
    unsafe { FindWindowW(w!("Shell_TrayWnd"), None).ok().filter(|h| !h.0.is_null()) }
}

fn taskbars() -> Vec<HWND> {
    let mut all: Vec<HWND> = taskbar().into_iter().collect();
    let mut previous = HWND(std::ptr::null_mut());
    // SAFETY: plain lookups.
    unsafe {
        while let Ok(next) = FindWindowExW(HWND(std::ptr::null_mut()), previous, w!("Shell_SecondaryTrayWnd"), None) {
            if next.0.is_null() {
                break;
            }
            all.push(next);
            previous = next;
        }
    }
    all
}

fn appbar_state() -> u32 {
    let mut abd = APPBARDATA { cbSize: std::mem::size_of::<APPBARDATA>() as u32, ..Default::default() };
    // SAFETY: plain query.
    (unsafe { SHAppBarMessage(ABM_GETSTATE, &mut abd) }) as u32
}

fn set_appbar_state(state: u32) {
    let mut abd = APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        lParam: LPARAM(state as isize),
        ..Default::default()
    };
    // SAFETY: plain state set.
    unsafe {
        SHAppBarMessage(ABM_SETSTATE, &mut abd);
    }
}

/// Every monitor's `(bounds, work area)`.
fn monitors() -> Vec<(RECT, RECT)> {
    unsafe extern "system" fn each(monitor: HMONITOR, _: HDC, _: *mut RECT, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` is the Vec below, alive for the call.
        let out = &mut *(lparam.0 as *mut Vec<(RECT, RECT)>);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            out.push((info.rcMonitor, info.rcWork));
        }
        TRUE
    }
    let mut out = Vec::new();
    // SAFETY: the callback only runs within this call.
    unsafe {
        let _ = EnumDisplayMonitors(HDC::default(), None, Some(each), LPARAM(&mut out as *mut _ as isize));
    }
    out
}

/// Visible top-level windows the shell parked below the screen, with
/// their titles.
fn parked_windows() -> Vec<(HWND, String)> {
    unsafe extern "system" fn each(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` is the Vec below, alive for the call.
        let out = &mut *(lparam.0 as *mut Vec<(HWND, String)>);
        let mut rect = RECT::default();
        if IsWindowVisible(hwnd).as_bool() && GetWindowRect(hwnd, &mut rect).is_ok() && is_parked(rect) {
            let mut title = [0u16; 256];
            let n = GetWindowTextW(hwnd, &mut title);
            out.push((hwnd, String::from_utf16_lossy(&title[..n.max(0) as usize])));
        }
        TRUE
    }
    let mut out = Vec::new();
    // SAFETY: the callback only runs within this call.
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut out as *mut _ as isize));
    }
    out
}

/// The shell's own test for a parked window (`DY / 2` below the top).
pub fn is_parked(rect: RECT) -> bool {
    rect.top >= WINDOW_PARK_DY / 2
}

/// Whether a work area still has the shell's bar strip reserved at the
/// top. Windows 11's taskbar only sits at the bottom, so a top inset is
/// not Windows'.
pub fn top_reserved(monitor: RECT, work: RECT) -> bool {
    work.top > monitor.top
}

/// The verdict on the taskbar's auto-hide, from what GroveShell recorded
/// before it changed it (if anything) and what it is now.
pub fn auto_hide_verdict(recorded: Option<u32>, now: u32) -> (Verdict, String) {
    let on = |state: u32| state & ABS_AUTOHIDE != 0;
    let word = |state: u32| if on(state) { "on" } else { "off" };
    match recorded {
        Some(before) if on(before) != on(now) => (
            Verdict::Changed,
            format!("Auto-hide is {}; you had it {} before GroveShell changed it", word(now), word(before)),
        ),
        Some(_) => (Verdict::Fine, format!("Auto-hide is {}, as you had it", word(now))),
        None if on(now) => (
            Verdict::Possibly,
            "Auto-hide is on. GroveShell turns it on while it runs; turn it off unless you chose it".to_string(),
        ),
        None => (Verdict::Fine, "Auto-hide is off".to_string()),
    }
}

/// The verdict on Windows' minimize animation: changed only when
/// GroveShell's record says it was on and it is off now.
pub fn minimize_animation_verdict(recorded: Option<bool>, current: Option<bool>) -> (Verdict, String) {
    match (recorded, current) {
        (Some(true), Some(false)) => {
            (Verdict::Changed, "Turned off by GroveShell for the dock's genie; you had it on".to_string())
        }
        (_, Some(false)) => (Verdict::Fine, "Off, as you had it".to_string()),
        _ => (Verdict::Fine, "On".to_string()),
    }
}

/// The verdict on Windows' touchpad swipes.
pub fn touchpad_verdict(
    recorded: Option<&[touchpad_gestures::Setting]>,
    current: Option<&[touchpad_gestures::Setting]>,
    reload_pending: bool,
) -> (Verdict, String) {
    if let Some(before) = recorded {
        if touchpad_gestures::needs_explorer_restart(before) {
            return (Verdict::Changed, "Set to Nothing by GroveShell; you had them on".to_string());
        }
    }
    if reload_pending {
        return (
            Verdict::Changed,
            "Back on in Settings, but Windows ignores them until Explorer restarts".to_string(),
        );
    }
    let all_off = current.is_some_and(|c| !c.is_empty() && c.iter().all(|(_, v)| *v == Some(0)));
    if all_off && recorded.is_none() {
        return (
            Verdict::Possibly,
            "Three- and four-finger swipes are set to Nothing. GroveShell does this while it runs; turn them back on unless you chose it".to_string(),
        );
    }
    (Verdict::Fine, if all_off { "Off, as you had them".to_string() } else { "On".to_string() })
}

/// Looks at everything GroveShell changes.
pub fn inspect() -> Vec<Finding> {
    ITEMS.iter().map(|&item| inspect_one(item)).collect()
}

fn inspect_one(item: Item) -> Finding {
    let (verdict, detail) = match item {
        Item::Explorer => match taskbar() {
            Some(_) => (Verdict::Fine, "Running".to_string()),
            None => (Verdict::Changed, "Not running: no taskbar or Start menu".to_string()),
        },
        Item::TaskbarVisible => match taskbar() {
            // SAFETY: a plain query.
            Some(tray) if unsafe { !IsWindowVisible(tray).as_bool() } => {
                (Verdict::Changed, "Hidden, as GroveShell keeps it while it runs".to_string())
            }
            Some(_) => (Verdict::Fine, "Showing".to_string()),
            None => (Verdict::Fine, "Comes back with Explorer".to_string()),
        },
        Item::TaskbarAutoHide => {
            let recorded = taskbar_state::path().ok().as_deref().and_then(taskbar_state::read);
            auto_hide_verdict(recorded, appbar_state())
        }
        Item::WorkAreas => {
            let reserved = monitors().iter().filter(|(m, w)| top_reserved(*m, *w)).count();
            match reserved {
                0 => (Verdict::Fine, "Maximized windows fill the screen".to_string()),
                n => (
                    Verdict::Changed,
                    format!(
                        "The top of {n} screen{} is still kept free for GroveShell's bar",
                        if n == 1 { "" } else { "s" }
                    ),
                ),
            }
        }
        Item::OffscreenWindows => {
            let parked = parked_windows();
            match parked.len() {
                0 => (Verdict::Fine, "None left off screen".to_string()),
                n => {
                    let names: Vec<&str> =
                        parked.iter().map(|(_, t)| t.as_str()).filter(|t| !t.is_empty()).take(3).collect();
                    let list = if names.is_empty() { String::new() } else { format!(": {}", names.join(", ")) };
                    (
                        Verdict::Changed,
                        format!("{n} window{} still parked off screen{list}", if n == 1 { " is" } else { "s are" }),
                    )
                }
            }
        }
        Item::Banners => if crate::notification_banners::is_recorded() {
            (Verdict::Changed, "Windows banner preferences saved by GroveShell".into())
        } else {
            (Verdict::Fine, "Windows controls notification banners".into())
        },
        Item::MinimizeAnimation => {
            let recorded = min_animate::path().ok().as_deref().and_then(min_animate::read);
            minimize_animation_verdict(recorded, min_animate::current())
        }
        Item::Touchpad => {
            let recorded = touchpad_gestures::path().ok().as_deref().and_then(touchpad_gestures::read);
            let current = touchpad_gestures::current();
            touchpad_verdict(recorded.as_deref(), current.as_deref(), touchpad_gestures::reload_pending())
        }
    };
    Finding { item, verdict, detail }
}

/// Puts one item back. Refuses while the shell runs: its changes are in
/// effect on purpose then, and it would only redo them.
pub fn restore(item: Item) -> Result<String, String> {
    if shell_running() {
        return Err("GroveShell is running; quit it first".to_string());
    }
    match item {
        Item::Explorer => {
            if taskbar().is_some() {
                return Ok("Explorer is already running".to_string());
            }
            std::process::Command::new("explorer.exe").spawn().map_err(|e| format!("could not start Explorer: {e}"))?;
            let started = Instant::now();
            while started.elapsed() < Duration::from_secs(15) {
                if taskbar().is_some() {
                    return Ok("Explorer started".to_string());
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Err("Explorer was started but its taskbar has not appeared yet".to_string())
        }
        Item::TaskbarVisible => {
            for tray in taskbars() {
                // SAFETY: showing Explorer's own window.
                unsafe {
                    let _ = ShowWindow(tray, SW_SHOW);
                }
            }
            Ok("Taskbar shown".to_string())
        }
        Item::TaskbarAutoHide => match taskbar_state::restore() {
            Some(state) => Ok(format!(
                "Auto-hide put back {}",
                if state & ABS_AUTOHIDE != 0 { "on" } else { "off" }
            )),
            None => {
                set_appbar_state(appbar_state() & !ABS_AUTOHIDE);
                Ok("Auto-hide turned off".to_string())
            }
        },
        Item::WorkAreas => {
            let all = monitors();
            for (index, (monitor, _)) in all.iter().enumerate() {
                let mut rect = *monitor;
                let flags = if index + 1 == all.len() { SPIF_SENDCHANGE } else { SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0) };
                // SAFETY: `rect` is a live local.
                unsafe {
                    let _ = SystemParametersInfoW(SPI_SETWORKAREA, 0, Some(&mut rect as *mut RECT as *mut _), flags);
                }
            }
            // Setting the taskbar's state, even to what it already is,
            // makes Explorer take its own strip at the bottom back.
            set_appbar_state(appbar_state());
            Ok("Screen space given back".to_string())
        }
        Item::OffscreenWindows => {
            let parked = parked_windows();
            for (hwnd, _) in &parked {
                let mut rect = RECT::default();
                // SAFETY: moving a window up by exactly what parking moved
                // it down; a window gone since fails harmlessly.
                unsafe {
                    if GetWindowRect(*hwnd, &mut rect).is_ok() && is_parked(rect) {
                        let _ = SetWindowPos(
                            *hwnd,
                            HWND(std::ptr::null_mut()),
                            rect.left,
                            rect.top - WINDOW_PARK_DY,
                            0,
                            0,
                            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                }
            }
            Ok(format!("{} window{} brought back", parked.len(), if parked.len() == 1 { "" } else { "s" }))
        }
        Item::Banners => if crate::notification_banners::restore() {
            Ok("Windows notification banners restored".into())
        } else {
            Err("Could not restore all Windows banners. The recovery record was kept.".into())
        },
        Item::MinimizeAnimation => Ok(match min_animate::restore() {
            Some(true) => "Minimize animation turned back on".to_string(),
            Some(false) => "Minimize animation left off, as you had it".to_string(),
            None => "Minimize animation was already as you had it".to_string(),
        }),
        Item::Touchpad => {
            if touchpad_gestures::restore().is_none() && !touchpad_gestures::reload_pending() {
                touchpad_gestures::set_windows_default();
            }
            if !touchpad_gestures::reload_pending() {
                return Ok("Swipes were already working".to_string());
            }
            if explorer::restart() {
                Ok("Swipes turned back on; Explorer restarted to apply them".to_string())
            } else {
                Err("Swipes are on in Settings, but Explorer did not restart; sign out and in to apply them".to_string())
            }
        }
    }
}

/// Restarts Explorer on request: the catch-all for settings Windows
/// only reads when Explorer starts (touchpad swipes switched back on
/// before GroveShell kept track of that, for one).
pub fn restart_explorer() -> Result<String, String> {
    if shell_running() {
        return Err("GroveShell is running; quit it first".to_string());
    }
    if taskbar().is_none() {
        return restore(Item::Explorer);
    }
    if explorer::restart() {
        Ok("Explorer restarted".to_string())
    } else {
        Err("Explorer did not come back in time; start it from Task Manager (File > Run new task > explorer)".to_string())
    }
}

/// Restores everything `Changed` in `findings`, in [`ITEMS`] order, and
/// leaves `Possibly` alone. One result per item restored.
pub fn restore_all(findings: &[Finding]) -> Vec<(Item, Result<String, String>)> {
    ITEMS
        .iter()
        .filter(|item| findings.iter().any(|f| f.item == **item && f.verdict == Verdict::Changed))
        .map(|&item| (item, restore(item)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT { left, top, right, bottom }
    }

    #[test]
    fn restoring_starts_with_explorer_and_ends_with_the_touchpad() {
        assert_eq!(ITEMS.first(), Some(&Item::Explorer));
        assert_eq!(ITEMS.last(), Some(&Item::Touchpad), "fixing it restarts Explorer, which re-reads the rest");
    }

    #[test]
    fn a_window_far_below_the_screen_is_parked() {
        assert!(is_parked(rect(100, 100 + WINDOW_PARK_DY, 900, 700 + WINDOW_PARK_DY)));
        assert!(!is_parked(rect(100, 100, 900, 700)));
        assert!(!is_parked(rect(100, 2200, 900, 2800)), "a window on a tall second monitor is not parked");
    }

    #[test]
    fn only_a_top_inset_counts_as_the_bars_strip() {
        let monitor = rect(0, 0, 1920, 1080);
        assert!(top_reserved(monitor, rect(0, 32, 1920, 1080)));
        assert!(!top_reserved(monitor, rect(0, 0, 1920, 1032)), "the taskbar's own strip at the bottom");
    }

    #[test]
    fn auto_hide_left_on_against_the_record_is_a_change() {
        assert_eq!(auto_hide_verdict(Some(0), 1).0, Verdict::Changed);
        assert_eq!(auto_hide_verdict(Some(1), 1).0, Verdict::Fine, "someone who uses auto-hide keeps it");
        assert_eq!(auto_hide_verdict(None, 1).0, Verdict::Possibly, "no record: could be their choice");
        assert_eq!(auto_hide_verdict(None, 0).0, Verdict::Fine);
    }

    fn swipes(three: Option<u32>, four: Option<u32>) -> Vec<touchpad_gestures::Setting> {
        vec![("ThreeFingerSlideEnabled".into(), three), ("FourFingerSlideEnabled".into(), four)]
    }

    #[test]
    fn touchpad_verdicts() {
        let on = swipes(None, None);
        let off = swipes(Some(0), Some(0));
        // GroveShell switched on swipes off and never gave them back.
        assert_eq!(touchpad_verdict(Some(&on), Some(&off), false).0, Verdict::Changed);
        // Given back in the registry, but Explorer has not reloaded them.
        assert_eq!(touchpad_verdict(None, Some(&on), true).0, Verdict::Changed);
        // Off with no record: maybe the user's own setting.
        assert_eq!(touchpad_verdict(None, Some(&off), false).0, Verdict::Possibly);
        // Off, and the record says they were off before too.
        assert_eq!(touchpad_verdict(Some(&off), Some(&off), false).0, Verdict::Fine);
        assert_eq!(touchpad_verdict(None, Some(&on), false).0, Verdict::Fine);
    }

    #[test]
    fn only_recorded_change_is_changed() {
        assert_eq!(minimize_animation_verdict(Some(true), Some(false)).0, Verdict::Changed);
        assert_eq!(minimize_animation_verdict(None, Some(false)).0, Verdict::Fine, "off with no record is the user's choice");
        assert_eq!(minimize_animation_verdict(Some(false), Some(false)).0, Verdict::Fine, "it was off before, too");
        assert_eq!(minimize_animation_verdict(Some(true), Some(true)).0, Verdict::Fine);
    }

    #[test]
    fn the_minimize_animation_comes_back_before_the_touchpad() {
        let at = |item| ITEMS.iter().position(|i| *i == item).unwrap();
        assert!(at(Item::MinimizeAnimation) < at(Item::Touchpad));
    }
}
