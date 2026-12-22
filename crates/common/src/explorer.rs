#![cfg(windows)]

//! Restarting Explorer, for settings it only reads when it starts.
//!
//! Windows' three- and four-finger swipes are the case that needs it:
//! switching them off in the registry changes nothing until Explorer
//! restarts (see `touchpad_gestures::needs_explorer_restart`).
//!
//! The restart goes through the Restart Manager, as installers do:
//! Explorer is asked to shut down and is started again by Windows, and it
//! reopens the folder windows that were open. Only if that fails is it
//! stopped and started by hand. Either way this waits for the taskbar to
//! be back before returning, so a caller that goes on to take the taskbar
//! over finds it in place.

use std::time::{Duration, Instant};

use windows::core::{w, PWSTR};
use windows::Win32::Foundation::{CloseHandle, FILETIME};
use windows::Win32::System::RestartManager::{
    RmEndSession, RmForceShutdown, RmRegisterResources, RmRestart, RmShutdown, RmStartSession, CCH_RM_SESSION_KEY,
    RM_UNIQUE_PROCESS,
};
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, TerminateProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, GetWindowThreadProcessId};

/// How long to wait for the taskbar to come back.
const WAIT: Duration = Duration::from_secs(15);

/// The process running the taskbar, if any.
pub(crate) fn taskbar_pid() -> Option<u32> {
    // SAFETY: plain queries.
    unsafe {
        let tray = FindWindowW(w!("Shell_TrayWnd"), None).ok()?;
        let mut pid = 0u32;
        GetWindowThreadProcessId(tray, Some(&mut pid));
        (pid != 0).then_some(pid)
    }
}

/// The installer holds this only across an automatic stop/replace/start.
/// Still restore the registry on exit in case installation fails.
pub fn updating() -> bool {
    use windows::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};
    // SAFETY: query existence only. No mutex ownership or waiting.
    unsafe {
        let Ok(handle) = OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, w!("Local\\GroveShell-LiveUpdate")) else {
            return false;
        };
        let _ = CloseHandle(handle);
        true
    }
}

/// Restarts Explorer if touchpad swipes were switched back on since it
/// last started (see `touchpad_gestures::reload_pending`), so they work
/// again. Whether it restarted.
pub fn restart_if_touchpad_pending() -> bool {
    crate::touchpad_gestures::reload_pending() && !updating() && taskbar_pid().is_some() && restart()
}

/// Restarts Explorer and waits for its taskbar. Returns whether a new
/// taskbar came up.
pub fn restart() -> bool {
    let Some(old) = taskbar_pid() else {
        tracing::warn!("explorer: no taskbar to restart");
        return false;
    };
    let graceful = restart_with_restart_manager(old);
    if !graceful {
        tracing::warn!("explorer: Restart Manager failed; restarting it by hand");
        restart_by_hand(old);
    }
    let started = Instant::now();
    while started.elapsed() < WAIT {
        if taskbar_pid().is_some_and(|pid| pid != old) {
            tracing::info!(graceful, waited_ms = started.elapsed().as_millis() as u64, "explorer: restarted");
            // A fresh Explorer reads the touchpad settings as they are now.
            crate::touchpad_gestures::clear_reload_pending();
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    tracing::warn!("explorer: the taskbar did not come back in time");
    false
}

fn restart_with_restart_manager(pid: u32) -> bool {
    // SAFETY: the session is ended on every path; the process handle is
    // closed once its start time is read.
    unsafe {
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return false };
        let (mut created, mut exited, mut kernel, mut user) =
            (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        let timed = GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user).is_ok();
        let _ = CloseHandle(process);
        if !timed {
            return false;
        }
        let mut session = 0u32;
        let mut key = [0u16; CCH_RM_SESSION_KEY as usize + 1];
        if RmStartSession(&mut session, 0, PWSTR(key.as_mut_ptr())).is_err() {
            return false;
        }
        let target = [RM_UNIQUE_PROCESS { dwProcessId: pid, ProcessStartTime: created }];
        let ok = RmRegisterResources(session, None, Some(&target), None).is_ok()
            && RmShutdown(session, RmForceShutdown.0 as u32, None).is_ok()
            && RmRestart(session, 0, None).is_ok();
        let _ = RmEndSession(session);
        ok
    }
}

fn restart_by_hand(pid: u32) {
    // SAFETY: terminating the shell's own Explorer, which Windows (or the
    // start below) brings back.
    unsafe {
        if let Ok(process) = OpenProcess(PROCESS_TERMINATE, false, pid) {
            let _ = TerminateProcess(process, 1);
            let _ = CloseHandle(process);
        }
    }
    std::thread::sleep(Duration::from_secs(2));
    if taskbar_pid().is_none_or(|p| p == pid) {
        let _ = std::process::Command::new("explorer.exe").spawn();
    }
}
