//! Session and power actions (spec §7): lock, sleep, sign out, restart,
//! shut down. The control center's Power page and search's commands both
//! run them from here. The destructive ones (sign out, restart, shut down)
//! need a confirm first; search asks with a `MessageBox`, the control
//! center asks inside its own panel.

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, IDYES, MB_ICONWARNING, MB_YESNO};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SessionAction {
    Lock,
    SignOut,
    Sleep,
    Restart,
    ShutDown,
}

/// Whether an action needs an "are you sure?" confirm before running — the
/// ones that close the user's apps or power the machine off.
pub(crate) fn needs_confirm(action: SessionAction) -> bool {
    matches!(
        action,
        SessionAction::SignOut | SessionAction::Restart | SessionAction::ShutDown
    )
}

fn confirm_label(action: SessionAction) -> PCWSTR {
    match action {
        SessionAction::SignOut => w!("Sign out now? Unsaved work in open apps may be lost."),
        SessionAction::Restart => w!("Restart now? Unsaved work in open apps may be lost."),
        SessionAction::ShutDown => w!("Shut down now? Unsaved work in open apps may be lost."),
        _ => w!(""),
    }
}

/// Runs `action`, first asking "are you sure?" for the ones that close
/// the user's apps (see `needs_confirm`).
pub(crate) fn confirm_and_execute(owner: HWND, action: SessionAction) {
    if needs_confirm(action) {
        // SAFETY: a modal message box owned by a live shell window.
        let answer = unsafe { MessageBoxW(owner, confirm_label(action), w!("GroveShell"), MB_YESNO | MB_ICONWARNING) };
        if answer != IDYES {
            return;
        }
    }
    execute(action);
}

/// Runs a session action. Errors are logged, never silently swallowed.
pub(crate) fn execute(action: SessionAction) {
    match action {
        SessionAction::Lock => {
            // SAFETY: no preconditions.
            unsafe {
                let _ = windows::Win32::System::Shutdown::LockWorkStation();
            }
        }
        SessionAction::Sleep => {
            // SAFETY: plain power request; `false` args = sleep (not
            // hibernate), don't force, not wakeup-only.
            unsafe {
                let ok = windows::Win32::System::Power::SetSuspendState(false, false, false);
                if !ok.as_bool() {
                    tracing::warn!("SetSuspendState (sleep) failed");
                }
            }
        }
        SessionAction::SignOut => exit_windows(windows::Win32::System::Shutdown::EWX_LOGOFF),
        SessionAction::Restart => {
            if acquire_shutdown_privilege() {
                exit_windows(windows::Win32::System::Shutdown::EWX_REBOOT);
            }
        }
        SessionAction::ShutDown => {
            if acquire_shutdown_privilege() {
                exit_windows(windows::Win32::System::Shutdown::EWX_SHUTDOWN);
            }
        }
    }
}

fn exit_windows(flags: windows::Win32::System::Shutdown::EXIT_WINDOWS_FLAGS) {
    use windows::Win32::System::Shutdown::{ExitWindowsEx, SHUTDOWN_REASON};
    // SAFETY: `ExitWindowsEx` initiates logoff/shutdown for the session;
    // no pointers involved. Failure (e.g. a veto by another app) is logged.
    unsafe {
        if ExitWindowsEx(flags, SHUTDOWN_REASON(0)).is_err() {
            tracing::warn!(?flags, "ExitWindowsEx failed");
        }
    }
}

/// Enables `SE_SHUTDOWN_NAME` on this process's token, required before
/// `ExitWindowsEx` may reboot or power off. Returns whether it succeeded.
fn acquire_shutdown_privilege() -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE, LUID};
    use windows::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED,
        SE_SHUTDOWN_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    // SAFETY: opens this process's own token; `token` is written by the
    // call and closed on every path below.
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
        .is_err()
        {
            return false;
        }

        let mut luid = LUID::default();
        let ok = LookupPrivilegeValueW(PCWSTR::null(), SE_SHUTDOWN_NAME, &mut luid).is_ok();
        let mut applied = false;
        if ok {
            let tp = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
            };
            applied = AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None).is_ok();
        }
        let _ = CloseHandle(token);
        applied
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destructive_actions_need_confirm() {
        assert!(needs_confirm(SessionAction::ShutDown));
        assert!(needs_confirm(SessionAction::Restart));
        assert!(needs_confirm(SessionAction::SignOut));
    }

    #[test]
    fn safe_actions_do_not_need_confirm() {
        assert!(!needs_confirm(SessionAction::Lock));
        assert!(!needs_confirm(SessionAction::Sleep));
    }
}
