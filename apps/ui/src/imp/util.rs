//! Small painting/animation helpers shared across bar, calendar, quick
//! settings, and overview rendering.

use windows::Win32::Graphics::Gdi::HFONT;
use windows::Win32::Foundation::{COLORREF, HWND};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::{keybd_event, KEYEVENTF_KEYUP, VK_MENU};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetLastActivePopup, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible, SetForegroundWindow, ShowWindow, SwitchToThisWindow, SW_RESTORE,
};

/// The UI font sized for the bar at `dpi` (caller owns the handle and
/// must `DeleteObject` it after deselecting).
///
/// Uses Windows 11's `Segoe UI Variable Text` at the WinUI body size,
/// falling back to `Segoe UI` on older releases — see
/// `design::typography`, which probes the installed face once.
pub(crate) fn bar_font(dpi: u32) -> HFONT {
    ui_font(super::design::typography::BODY_PX, dpi)
}

/// Both live in the UI kit now: `canvas::GdiCanvas` is there and needs
/// them, and `apps/settings` draws its own text through the same pair.
pub(crate) use groveshell_ui_kit::text::{draw_text_in, ui_font};

pub(crate) fn ease_out(t: f64) -> f64 {
    1.0 - (1.0 - t).powi(3)
}

pub(crate) fn progress_dur(started: std::time::Instant, duration: std::time::Duration) -> f64 {
    // Reads a same-thread `Cell` mirror, never `STATE` itself — this is
    // called from deep inside code that may already hold `STATE`'s
    // borrow (e.g. `overview::on_animation_tick`), and re-borrowing it
    // here would panic. See `state::ANIMATION_SCALE`'s doc comment.
    let (scale, reduced) = super::state::animation_config();
    if reduced {
        return 1.0; // instant: always report "animation complete"
    }
    let effective_duration = duration.mul_f32(scale.max(0.01));
    (started.elapsed().as_secs_f64() / effective_duration.as_secs_f64()).min(1.0)
}

/// `SetForegroundWindow`, but reliable even when called from a context
/// Windows doesn't consider a direct result of user input — notably
/// from `WM_TIMER` (an animation completing, e.g. a carousel slide
/// landing on the workspace a clicked window lives on). A plain
/// `SetForegroundWindow` there is silently denied by Windows' anti
/// focus-stealing lock (confirmed live: it returns `false` and nothing
/// happens), even though the whole chain started from a real click a
/// moment earlier — and confirmed live again that the textbook
/// `AttachThreadInput` workaround *alone* isn't always enough either.
/// What reliably works, verified live in this exact scenario, is a
/// synthetic Alt tap first: it resets Windows' internal "was there
/// recent input" heuristic that the lock is actually gated on, after
/// which a plain `SetForegroundWindow` succeeds on its own.
/// `AttachThreadInput` is kept as a second fallback in case some other
/// process's foreground lock is stricter still.
pub(crate) fn force_foreground(target: HWND) {
    // SAFETY: every call here is synchronous; the synthetic Alt tap is
    // a documented, harmless nudge (Windows Explorer and various
    // launchers use the same trick), and `target`'s validity is the
    // caller's documented precondition, same as a direct
    // `SetForegroundWindow` call.
    unsafe {
        if SetForegroundWindow(target).as_bool() {
            return;
        }

        keybd_event(VK_MENU.0 as u8, 0, Default::default(), 0);
        keybd_event(VK_MENU.0 as u8, 0, KEYEVENTF_KEYUP, 0);
        if SetForegroundWindow(target).as_bool() {
            return;
        }

        let current_fg = GetForegroundWindow();
        let mut current_pid = 0u32;
        let current_thread = GetWindowThreadProcessId(current_fg, Some(&mut current_pid));
        let this_thread = GetCurrentThreadId();
        if current_thread != 0 && current_thread != this_thread {
            let _ = AttachThreadInput(this_thread, current_thread, true);
            let _ = SetForegroundWindow(target);
            let _ = AttachThreadInput(this_thread, current_thread, false);
        }
    }
}

/// Brings `target` to the front for real: un-minimizes it if needed,
/// then activates it.
///
/// Used both when a close *starts* and when it completes, so the window
/// the overview is closing onto is already frontmost while the overview
/// fades off it rather than appearing once the animation ends.
///
/// Activation is not optional here, and that is worth recording. The
/// obvious gentler move — `SetWindowPos(HWND_TOP, SWP_NOACTIVATE)`, to
/// reorder without stealing focus — **does not work** across processes
/// on Windows 11: the call returns success and sets no error, and the
/// z-order simply does not change. Measured against two other processes'
/// windows, both while the target was below the foreground window and
/// while it was the lowest window on screen. So a window owned by
/// another process can only be brought to the front by activating it.
pub(crate) fn raise_and_activate(target: HWND) {
    use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
    // SAFETY: these are queries and activation requests on external HWNDs.
    // A window can disappear during the dock/overview animation.
    unsafe {
        if !IsWindow(target).as_bool() {
            return;
        }
        if IsIconic(target).as_bool() {
            let _ = ShowWindow(target, SW_RESTORE);
        }
        // The window model lists owners, but only the modal dialog can
        // accept input while its owner is disabled.
        let popup = GetLastActivePopup(target);
        let active = if !IsWindowEnabled(target).as_bool()
            && IsWindowVisible(popup).as_bool() && IsWindowEnabled(popup).as_bool()
        {
            popup
        } else {
            target
        };
        // A foreground HWND can still be minimized. In particular a
        // restore request to a higher-integrity app (Task Manager) can
        // fail independently of a successful foreground request.
        if !IsIconic(active).as_bool() && IsWindowVisible(active).as_bool() {
            force_foreground(active);
        }
        if needs_switch(GetForegroundWindow() == active, IsIconic(active).as_bool(), IsWindowVisible(active).as_bool())
            && IsWindow(active).as_bool()
        {
            tracing::debug!(?active, "requesting native window switch after incomplete activation");
            SwitchToThisWindow(active, true);
        }
    }
}

fn needs_switch(foreground: bool, minimized: bool, visible: bool) -> bool {
    !foreground || minimized || !visible
}

#[test]
fn activation_requires_a_visible_restored_foreground_window() {
    assert!(!needs_switch(true, false, true));
    assert!(needs_switch(true, true, true));
    assert!(needs_switch(true, false, false));
    assert!(needs_switch(false, false, true));
}

/// Simulates "50%-opacity white" over a *known, flat* background color
/// without real alpha blending — plain GDI has no per-pixel alpha, so
/// this just precomputes what that blend would look like and draws a
/// solid rect in that color instead. Only valid where the background
/// really is flat and known, which is true everywhere it's used here
/// (bar background, quick-settings card background).
pub(crate) fn blend_toward_white(bg: u32, amount: f64) -> COLORREF {
    let mix = |channel: u32| -> u32 {
        (channel as f64 + (255.0 - channel as f64) * amount).round() as u32
    };
    let r = mix(bg & 0xFF);
    let g = mix((bg >> 8) & 0xFF);
    let b = mix((bg >> 16) & 0xFF);
    COLORREF(r | (g << 8) | (b << 16))
}
