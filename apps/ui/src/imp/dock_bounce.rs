//! Desktop dock icons that bounce: while their app is starting, and when
//! one of its windows asks for attention.
//!
//! A launch lifts once, then makes smaller hops while waiting up to ten
//! seconds at most. An attention request bounces three times and then
//! leaves a glow behind the icon until the window is brought forward.
//! Bounces are keyed by the dock entry's identity (see
//! [`super::dock::bounce_key`]), so Super+N and the shell hook can start
//! them without holding the dock.

use std::cell::RefCell;
use std::time::{Duration, Instant};

/// One hop, up and back down.
const PERIOD_MS: f32 = 600.0;
/// Longest a launch bounces before giving up on a window.
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(10);
/// Hops an attention request makes before resting.
const ATTENTION_HOPS: f32 = 3.0;

/// How high an icon is `elapsed_ms` into its bouncing, for a hop of
/// `height`: up and down once per period, landing on the dock between
/// hops.
pub(crate) fn bounce_offset(elapsed_ms: f32, height: f32) -> f32 {
    let t = (elapsed_ms % PERIOD_MS) / PERIOD_MS;
    height * (std::f32::consts::PI * t).sin().max(0.0)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Launch,
    Attention,
}

struct Entry {
    key: String,
    started: Instant,
    kind: Kind,
    ready: Option<Instant>,
}

const FIRST_HOP_MS: f32 = 360.0;
const LAND_MS: f32 = 160.0;

impl Entry {
    fn launch_offset(&self, now: Instant) -> f32 {
        let ms = now.duration_since(self.started).as_secs_f32() * 1000.0;
        // A fast open still gets one complete gesture. The squared sine
        // has zero velocity at both ends, including the change of height.
        if ms < FIRST_HOP_MS {
            return (std::f32::consts::PI * ms / FIRST_HOP_MS).sin().powi(2);
        }
        let waiting = ms - FIRST_HOP_MS;
        let hop = bounce_offset(waiting, 1.0).powi(2);
        let fade = self.ready.map_or(1.0, |at| {
            let t = (now.duration_since(at).as_secs_f32() * 1000.0 / LAND_MS).min(1.0);
            1.0 - t * t * (3.0 - 2.0 * t)
        });
        0.45 * hop * fade
    }

    fn launch_active(&self, now: Instant) -> bool {
        let age = now.duration_since(self.started);
        age < LAUNCH_TIMEOUT && self.ready.is_none_or(|at| {
            age.as_secs_f32() * 1000.0 < FIRST_HOP_MS
                || now.duration_since(at).as_secs_f32() * 1000.0 < LAND_MS
        })
    }
}

/// The icons bouncing now.
pub(crate) struct Bounces {
    entries: Vec<Entry>,
    /// Reduced motion: nothing moves, though an attention glow still shows.
    reduced: bool,
}

impl Bounces {
    pub(crate) fn new(reduced: bool) -> Self {
        Self { entries: Vec::new(), reduced }
    }

    fn start(&mut self, key: String, now: Instant, kind: Kind) {
        self.entries.retain(|e| !(e.key == key && e.kind == kind));
        self.entries.push(Entry { key, started: now, kind, ready: None });
    }

    pub(crate) fn start_launch(&mut self, key: String, now: Instant) {
        self.start(key, now, Kind::Launch);
    }

    pub(crate) fn start_attention(&mut self, key: String, now: Instant) {
        self.start(key, now, Kind::Attention);
    }

    /// Repeated dock ticks must not restart the landing.
    pub(crate) fn stop_launch(&mut self, key: &str, now: Instant) {
        if let Some(e) = self.entries.iter_mut().find(|e| e.kind == Kind::Launch && e.key == key) {
            e.ready.get_or_insert(now);
        }
    }

    /// The window asking for attention has been brought forward.
    pub(crate) fn stop_attention(&mut self, key: &str) {
        self.entries.retain(|e| !(e.key == key && e.kind == Kind::Attention));
    }

    /// Keeps attention requests only for apps `keep` accepts: one whose
    /// windows have all closed has nothing left to bring forward.
    pub(crate) fn retain_attention(&mut self, keep: impl Fn(&str) -> bool) {
        self.entries.retain(|e| e.kind != Kind::Attention || keep(&e.key));
    }

    /// Drops launches that never got a window.
    pub(crate) fn prune(&mut self, now: Instant) {
        self.entries
            .retain(|e| e.kind != Kind::Launch || e.launch_active(now));
    }

    fn moving(&self, e: &Entry, now: Instant) -> bool {
        let elapsed = now.duration_since(e.started);
        !self.reduced
            && match e.kind {
                Kind::Launch => e.launch_active(now),
                Kind::Attention => elapsed.as_secs_f32() * 1000.0 < ATTENTION_HOPS * PERIOD_MS,
            }
    }

    /// How high `key`'s icon is, as a share of a full hop (0..1).
    pub(crate) fn offset(&self, key: &str, now: Instant) -> f32 {
        self.entries
            .iter()
            .filter(|e| e.key == key && self.moving(e, now))
            .map(|e| match e.kind {
                Kind::Launch => e.launch_offset(now),
                Kind::Attention => bounce_offset(now.duration_since(e.started).as_secs_f32() * 1000.0, 1.0),
            })
            .fold(0.0, f32::max)
    }

    /// Whether any icon is in the air, which is whether the dock needs
    /// another frame.
    pub(crate) fn any_active(&self, now: Instant) -> bool {
        self.entries.iter().any(|e| self.moving(e, now))
    }

    /// Whether `key`'s icon has an attention request waiting.
    pub(crate) fn glowing(&self, key: &str) -> bool {
        self.entries.iter().any(|e| e.key == key && e.kind == Kind::Attention)
    }

    /// How many icons have an attention request waiting.
    pub(crate) fn glow_count(&self) -> usize {
        self.entries.iter().filter(|e| e.kind == Kind::Attention).count()
    }
}

/// What a shell hook notification means for the dock.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ShellEvent {
    /// A window flashed to ask for attention.
    Flash,
    /// A window came to the front.
    Activated,
    Other,
}

/// Reads a shell hook code (`HSHELL_*`, in the hook message's `wparam`).
pub(crate) fn shell_event(code: usize) -> ShellEvent {
    const HSHELL_WINDOWACTIVATED: usize = 4;
    const HSHELL_RUDEAPPACTIVATED: usize = 0x8004;
    const HSHELL_FLASH: usize = 0x8006;
    match code {
        HSHELL_FLASH => ShellEvent::Flash,
        HSHELL_WINDOWACTIVATED | HSHELL_RUDEAPPACTIVATED => ShellEvent::Activated,
        _ => ShellEvent::Other,
    }
}

thread_local! {
    static BOUNCES: RefCell<Bounces> = RefCell::new(Bounces::new(false));
}

fn with<R>(f: impl FnOnce(&mut Bounces) -> R) -> R {
    let reduced = super::state::animation_config().1;
    BOUNCES.with(|b| {
        let mut b = b.borrow_mut();
        b.reduced = reduced;
        f(&mut b)
    })
}

/// Starts `key`'s launch bounce, if launch bounces are switched on.
pub(crate) fn start_launch(key: String) {
    if super::state::dock_features().launch_bounce {
        with(|b| b.start_launch(key, Instant::now()));
    }
}

pub(crate) fn stop_launch(key: &str) {
    with(|b| b.stop_launch(key, Instant::now()));
}

pub(crate) fn offset(key: &str) -> f32 {
    with(|b| {
        let now = Instant::now();
        b.prune(now);
        b.offset(key, now)
    })
}

pub(crate) fn any_active() -> bool {
    with(|b| b.any_active(Instant::now()))
}

/// Forgets attention requests of apps that are not in `alive`.
pub(crate) fn retain_attention(alive: &[String]) {
    with(|b| b.retain_attention(|key| alive.iter().any(|k| k == key)));
}

pub(crate) fn glowing(key: &str) -> bool {
    with(|b| b.glowing(key))
}

pub(crate) fn glow_count() -> usize {
    with(|b| b.glow_count())
}

/// The dock entry `hwnd` belongs to, as its bounce key.
fn key_of_window(hwnd: isize) -> Option<String> {
    let live = super::state::filter_ignored(groveshell_window_model::snapshot());
    super::dock::build_dock_apps(&live)
        .iter()
        .find(|app| app.windows.contains(&hwnd))
        .map(super::dock::bounce_key)
}

thread_local! {
    /// The registered `SHELLHOOK` message.
    static SHELL_HOOK_MSG: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Starts listening for windows that flash for attention, on a hidden
/// window of this module's own: the shell tells every window registered
/// with `RegisterShellHookWindow`, and a window here is not torn down
/// when monitors come and go the way the bars are.
pub(crate) fn install_shell_hook() {
    use windows::core::w;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, RegisterClassW, RegisterShellHookWindow, RegisterWindowMessageW, WNDCLASSW,
        WS_EX_TOOLWINDOW, WS_POPUP,
    };
    // SAFETY: registers a class and creates a never-shown pop-up on this
    // thread; every pointer passed is a static or a live local.
    unsafe {
        let Ok(module) = GetModuleHandleW(None) else { return };
        let hinstance = windows::Win32::Foundation::HINSTANCE(module.0);
        let class = WNDCLASSW {
            lpfnWndProc: Some(shell_hook_proc),
            hInstance: hinstance,
            lpszClassName: w!("GroveShellDockAttention"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("GroveShellDockAttention"),
            w!(""),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            hinstance,
            None,
        ) else {
            return;
        };
        SHELL_HOOK_MSG.with(|m| m.set(RegisterWindowMessageW(w!("SHELLHOOK"))));
        let _ = RegisterShellHookWindow(hwnd);
    }
}

unsafe extern "system" fn shell_hook_proc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    let hook = SHELL_HOOK_MSG.with(|m| m.get());
    if hook != 0 && msg == hook {
        on_shell_event(shell_event(wparam.0), lparam.0);
        return windows::Win32::Foundation::LRESULT(0);
    }
    // SAFETY: default handling for everything else.
    unsafe { windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn on_shell_event(event: ShellEvent, hwnd: isize) {
    let desktop_dock = matches!(super::state::dock_mode().as_str(), "always" | "autohide");
    match event {
        ShellEvent::Flash if desktop_dock && super::state::dock_features().attention_bounce => {
            if let Some(key) = key_of_window(hwnd) {
                with(|b| b.start_attention(key, Instant::now()));
            }
        }
        // Only worth looking the window up while something is glowing.
        ShellEvent::Activated if glow_count() > 0 => {
            if let Some(key) = key_of_window(hwnd) {
                with(|b| b.stop_attention(&key));
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(t: Instant, ms: u64) -> Instant {
        t + Duration::from_millis(ms)
    }

    #[test]
    fn bounce_starts_and_lands_on_the_dock() {
        assert!(bounce_offset(0.0, 10.0).abs() < 1e-4);
        assert!((bounce_offset(300.0, 10.0) - 10.0).abs() < 1e-4);
        assert!(bounce_offset(600.0, 10.0).abs() < 1e-4);
        assert!(bounce_offset(150.0, 10.0) > 0.0);
    }

    #[test]
    fn launch_bounce_expires_after_ten_seconds() {
        let t = Instant::now();
        let mut b = Bounces::new(false);
        b.start_launch("a".into(), t);
        assert!(b.any_active(at(t, 9_000)));
        assert!(b.offset("a", at(t, 9_300)) > 0.0);
        b.prune(at(t, 10_001));
        assert!(!b.any_active(at(t, 10_001)));
        assert_eq!(b.offset("a", at(t, 10_300)), 0.0);
    }

    #[test]
    fn attention_bounces_three_times_then_rests() {
        let t = Instant::now();
        let mut b = Bounces::new(false);
        b.start_attention("a".into(), t);
        assert!(b.offset("a", at(t, 1_500)) > 0.0);
        assert!(b.any_active(at(t, 1_700)));
        assert_eq!(b.offset("a", at(t, 2_100)), 0.0);
        assert!(!b.any_active(at(t, 2_100)));
        assert!(b.glowing("a"), "the glow stays until the window is seen");
    }

    #[test]
    fn reduced_motion_offset_is_zero() {
        let t = Instant::now();
        let mut b = Bounces::new(true);
        b.start_launch("a".into(), t);
        assert_eq!(b.offset("a", at(t, 300)), 0.0);
        assert!(!b.any_active(at(t, 300)));
    }

    #[test]
    fn stopping_a_launch_leaves_attention_alone() {
        let t = Instant::now();
        let mut b = Bounces::new(false);
        b.start_launch("a".into(), t);
        b.start_attention("b".into(), t);
        b.stop_launch("a", t);
        assert!(b.offset("a", at(t, 180)) > 0.99);
        assert_eq!(b.offset("a", at(t, 400)), 0.0);
        assert!(b.offset("b", at(t, 300)) > 0.0);
    }

    #[test]
    fn slow_launch_lands_without_snapping_or_restarting() {
        let t = Instant::now();
        let mut b = Bounces::new(false);
        b.start_launch("a".into(), t);
        let peak = b.offset("a", at(t, 660));
        assert!(peak > 0.4 && peak < 0.5);
        b.stop_launch("a", at(t, 660));
        assert_eq!(b.offset("a", at(t, 660)), peak);
        b.stop_launch("a", at(t, 740));
        assert!(b.offset("a", at(t, 740)) < peak);
        assert!(!b.any_active(at(t, 830)));
    }

    #[test]
    fn attention_stops_when_window_activated() {
        let t = Instant::now();
        let mut b = Bounces::new(false);
        b.start_attention("a".into(), t);
        assert_eq!(b.glow_count(), 1);
        b.stop_attention("a");
        assert!(!b.glowing("a"));
        assert_eq!(b.glow_count(), 0);
    }

    #[test]
    fn shell_codes_are_read_without_the_high_bit_confusion() {
        assert_eq!(shell_event(0x8006), ShellEvent::Flash);
        assert_eq!(shell_event(4), ShellEvent::Activated);
        assert_eq!(shell_event(0x8004), ShellEvent::Activated);
        assert_eq!(shell_event(1), ShellEvent::Other);
    }

    #[test]
    fn attention_goes_when_its_app_has_no_windows_left() {
        let t = Instant::now();
        let mut b = Bounces::new(false);
        b.start_attention("a".into(), t);
        b.start_attention("b".into(), t);
        b.start_launch("c".into(), t);
        b.retain_attention(|key| key == "b");
        assert!(!b.glowing("a"));
        assert!(b.glowing("b"));
        assert!(b.offset("c", t + Duration::from_millis(300)) > 0.0, "launches are left alone");
    }
}
