//! Stopping a running GroveShell from outside it: what the installer does
//! before it replaces the files, and before it uninstalls them.
//!
//! The order matters. Settings supervises everything else, so it is asked
//! first and stops the rest the way its own Quit does. A shell started
//! without Settings (the dev script) is stopped piece by piece: the
//! watchdog before anything it would restart, then the UI by closing its
//! bar, which is what makes it give the taskbar back. Whatever is still
//! running after that is killed, and the taskbar and touchpad records the
//! UI keeps are replayed, so a kill never leaves the taskbar auto-hiding.

use std::time::{Duration, Instant};

use groveshell_ipc::{framing, message_type, pipe, Envelope};
use windows::Win32::Foundation::{CloseHandle, BOOL, HWND, LPARAM, TRUE, WPARAM};
use windows::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetClassNameW, PostMessageW, WM_CLOSE};

/// Settings stops the UI (up to 10 seconds) and then the host, watchdog
/// and search (a few seconds each); this covers all of it.
const SETTINGS_EXIT: Duration = Duration::from_secs(25);
/// The UI gives the desktop back first and then restores the touchpad
/// settings, which has taken over two seconds by itself.
const UI_EXIT: Duration = Duration::from_secs(10);
const OTHER_EXIT: Duration = Duration::from_secs(3);

/// Every GroveShell process a quit has to end, last-resort kill order.
const PROCESSES: [&str; 5] = [
    "groveshell-settings.exe",
    "groveshell-watchdog.exe",
    "groveshell-host.exe",
    "groveshell-ui.exe",
    "groveshell-search.exe",
];

/// Top-level windows of class `class`.
fn windows_of_class(class: &str) -> Vec<HWND> {
    struct Search<'a> {
        class: &'a str,
        found: Vec<HWND>,
    }
    unsafe extern "system" fn each(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` is the `Search` below, alive for the call.
        let search = &mut *(lparam.0 as *mut Search);
        let mut buffer = [0u16; 128];
        let len = GetClassNameW(hwnd, &mut buffer);
        if String::from_utf16_lossy(&buffer[..len as usize]) == search.class {
            search.found.push(hwnd);
        }
        TRUE
    }
    let mut search = Search { class, found: Vec::new() };
    // SAFETY: the callback only runs within this call.
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut search as *mut Search as isize));
    }
    search.found
}

fn close_windows_of_class(class: &str) -> bool {
    let windows = windows_of_class(class);
    for hwnd in &windows {
        // SAFETY: a plain post; a window that has gone since is harmless.
        unsafe {
            let _ = PostMessageW(*hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
    !windows.is_empty()
}

fn running(exe: &str) -> bool {
    groveshell_common::processes::find(exe).is_some()
}

/// Waits up to `limit` for `exe` to exit; whether it did.
fn wait_gone(exe: &str, limit: Duration) -> bool {
    let started = Instant::now();
    while running(exe) {
        if started.elapsed() >= limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    true
}

/// Asks a process to stop over its pipe; a missing pipe means it isn't
/// running, which is the end state wanted anyway.
fn ask_over_pipe(pipe_name: &str, message: &str) {
    if let Ok(mut conn) = pipe::connect(pipe_name) {
        let _ = framing::write_envelope(&mut conn, &Envelope::new("groveshell-cli", message, serde_json::json!({})));
        let _ = framing::read_envelope(&mut conn);
    }
}

fn kill(exe: &str) {
    while let Some(pid) = groveshell_common::processes::find(exe) {
        // SAFETY: the handle is closed straight after use.
        unsafe {
            match OpenProcess(PROCESS_TERMINATE, false, pid) {
                Ok(process) => {
                    let _ = TerminateProcess(process, 1);
                    let _ = CloseHandle(process);
                }
                Err(_) => return,
            }
        }
        if !wait_gone(exe, OTHER_EXIT) {
            return;
        }
        tracing::warn!(exe, "quit: killed");
    }
}

/// Stops every GroveShell process, gracefully where it can.
pub fn quit() {
    if close_windows_of_class("GroveShellSettingsMain") && !wait_gone("groveshell-settings.exe", SETTINGS_EXIT) {
        tracing::warn!("quit: Settings did not exit in time");
    }

    ask_over_pipe("groveshell-watchdog", message_type::WATCHDOG_SHUTDOWN);
    if close_windows_of_class("GroveShellBar") && !wait_gone("groveshell-ui.exe", UI_EXIT) {
        tracing::warn!("quit: the UI did not exit in time");
    }
    ask_over_pipe("groveshell-host", message_type::SHUTDOWN);
    ask_over_pipe("groveshell-search", message_type::SEARCH_SHUTDOWN);
    for exe in PROCESSES {
        wait_gone(exe, OTHER_EXIT);
    }

    let ui_was_killed = running("groveshell-ui.exe");
    for exe in PROCESSES {
        kill(exe);
    }
    // No-ops when the UI exited cleanly: it clears both records itself.
    if let Some(state) = groveshell_common::taskbar_state::restore() {
        tracing::warn!(state, ui_was_killed, "quit: taskbar restored from its record");
    }
    if let Some(on) = groveshell_common::min_animate::restore() {
        tracing::warn!(on, "quit: minimize animation restored from its record");
    }
    groveshell_common::notification_banners::restore();
    if let Some(settings) = groveshell_common::touchpad_gestures::restore() {
        tracing::warn!(?settings, "quit: touchpad gestures restored from their record");
    }
    // The UI asks for this itself on a clean exit; after a kill, or if
    // that request never ran, it happens here.
    groveshell_common::explorer::restart_if_touchpad_pending();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_is_stopped_before_what_it_supervises() {
        assert_eq!(PROCESSES[0], "groveshell-settings.exe", "a live Settings would restart the others");
        assert!(PROCESSES.iter().position(|p| *p == "groveshell-watchdog.exe") < PROCESSES.iter().position(|p| *p == "groveshell-ui.exe"));
    }

    #[test]
    fn no_shell_window_class_matches_a_made_up_one() {
        assert!(windows_of_class("GroveShellNoSuchClass-test").is_empty());
    }
}
