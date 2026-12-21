//! Windows input to gesture progress: the bridge between wheel and
//! precision-touchpad scroll events and `groveshell_motion`'s
//! `SwipeTracker`.
//!
//! Two-finger touchpad scroll arrives as `WM_MOUSEWHEEL` with
//! *fractional* notch deltas, which is exactly the continuous signal a
//! swipe tracker wants — so the same code path serves a real touchpad
//! gesture and a mouse wheel, with the physics smoothing the wheel's
//! coarse notches.
//!
//! Three- and four-finger swipes come in separately, from `touchpad`,
//! as real finger travel with a real lift. They drive the same tracker
//! and the same adjustments, with two differences that follow from
//! having a finger to watch: nothing times out while the fingers rest,
//! and the gesture is not gated on what is under the pointer, because a
//! three-finger swipe is never meant for the application.

use std::cell::RefCell;
use std::time::Instant;

use groveshell_motion::{swipe::SCROLL_MULTIPLIER, InputKind, SwipeTracker};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{KillTimer, SetTimer};

use super::state::{ANIM_TIMER_ID, ANIM_TIMER_INTERVAL_MS, STATE};
use super::touchpad::{Axis, SwipeEvent};

/// Timer that ends a gesture when scroll events stop arriving. A wheel
/// has no finger-lift, so idleness is the only available release signal;
/// GNOME's own scroll path does the same.
pub(crate) const GESTURE_IDLE_TIMER_ID: usize = 7;
pub(crate) const GESTURE_END_IDLE_MS: u32 = 50;

/// `WHEEL_DELTA`: one notch of a traditional wheel.
const WHEEL_DELTA: f64 = 120.0;

/// Which surface the live gesture is driving.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Overview,
    Carousel,
}

thread_local! {
    /// The live gesture. One at a time: a second axis arriving mid-swipe
    /// is folded into the one already running rather than starting a
    /// rival that would fight it for the same adjustment.
    static GESTURE: RefCell<Option<(String, Target, SwipeTracker)>> = const { RefCell::new(None) };

    /// The live finger swipe, if there is one. While it is `Tracked`,
    /// `GESTURE` holds its tracker and belongs to it: scroll events are
    /// ignored and the idle timer does not end it.
    static TOUCH: RefCell<Option<Touch>> = const { RefCell::new(None) };
}

/// Finger travel for a full overview transition, and for one workspace
/// page. GNOME's ratio (`TOUCHPAD_BASE_HEIGHT` 300 to
/// `TOUCHPAD_BASE_WIDTH` 400), at a length that is a comfortable stroke
/// on a laptop pad rather than its whole height.
const SWIPE_MM_PER_STATE: f64 = 25.0;
const SWIPE_MM_PER_PAGE: f64 = 33.0;

enum Touch {
    /// Driving the overview or the carousel through `GESTURE`'s tracker.
    /// `px_per_mm` turns finger travel into tracker pixels, sign
    /// included.
    Tracked { monitor: String, px_per_mm: f64 },
    /// A swipe with nothing to do, such as down on the desktop.
    Ignored,
}

thread_local! {
    /// When the fingers last did anything, for [`on_foreground`].
    static LAST_SWIPE: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
    /// Whether Windows' own switcher came up under the swipe in
    /// progress and is still to be sent away when the fingers lift.
    static SWITCHER_PENDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// How long after the fingers last moved a Windows switcher appearing
/// is still put down to them.
const SWIPE_BLAME_MS: u128 = 1500;

/// Whether `class` is the window Windows shows for Task View. Alt+Tab
/// and the snap picker share it, which is why [`on_foreground`] also
/// wants a swipe to blame.
pub(crate) fn is_windows_switcher(class: &str) -> bool {
    matches!(class, "XamlExplorerHostIslandWindow" | "MultitaskingViewFrame")
}

pub(crate) fn swipe_is_to_blame(since_last_swipe_ms: Option<u128>) -> bool {
    since_last_swipe_ms.is_some_and(|ms| ms <= SWIPE_BLAME_MS)
}

/// A window from another process took the foreground. Returns whether
/// it was Windows' own Task View answering a swipe that was meant for
/// the shell, in which case it has been dealt with.
///
/// The swipes are switched off in Windows while the shell runs
/// (`touchpad_gestures`), and that mostly holds. It has been seen not
/// to: Task View still opens now and then, on top of Activities. Why is
/// not known, and nothing documents when Explorer rereads the setting.
/// So this is the net under it. The setting is written again, in case
/// Explorer had lost it, and Task View is closed with the key that
/// closes it.
pub(crate) fn on_foreground(hwnd: HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::GetClassNameW;
    let since = LAST_SWIPE.with(|l| l.get()).map(|at| at.elapsed().as_millis());
    if !swipe_is_to_blame(since) {
        return false;
    }
    let mut buf = [0u16; 128];
    // SAFETY: a plain query into a live local buffer.
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    let class = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
    if !is_windows_switcher(&class) {
        return false;
    }
    tracing::warn!(
        class,
        since_swipe_ms = since.unwrap_or(0) as u64,
        settings = ?groveshell_common::touchpad_gestures::current(),
        "touchpad: Windows answered a swipe that was switched off; closing its switcher"
    );
    let _ = groveshell_common::touchpad_gestures::suppress();
    if TOUCH.with(|t| t.borrow().is_some()) {
        // Still following the fingers; Escape now would be ignored or
        // undone by the next movement.
        SWITCHER_PENDING.with(|p| p.set(true));
    } else {
        dismiss_switcher();
    }
    true
}

fn dismiss_switcher() {
    use windows::Win32::UI::Input::KeyboardAndMouse::{keybd_event, KEYEVENTF_KEYUP, VK_ESCAPE};
    SWITCHER_PENDING.with(|p| p.set(false));
    // SAFETY: synthesises one key press; no pointers involved.
    unsafe {
        keybd_event(VK_ESCAPE.0 as u8, 0, Default::default(), 0);
        keybd_event(VK_ESCAPE.0 as u8, 0, KEYEVENTF_KEYUP, 0);
    }
}

fn touch_is_tracking() -> bool {
    TOUCH.with(|t| matches!(t.borrow().as_ref(), Some(Touch::Tracked { .. })))
}

/// A monitor's size in 96-DPI units. The tracker's velocity thresholds
/// are GNOME's, which are in logical pixels of travel across the
/// screen; feeding physical pixels would make a 200% display twice as
/// eager to fling.
fn monitor_size_dp(monitor: &str) -> Option<(f64, f64)> {
    let info = super::monitors::enumerate_monitors().into_iter().find(|m| m.device_name == monitor)?;
    let scale = 96.0 / info.dpi.max(1) as f64;
    Some((
        (info.rect.right - info.rect.left) as f64 * scale,
        (info.rect.bottom - info.rect.top) as f64 * scale,
    ))
}

/// Handles one event from the touchpad recognizer.
pub(crate) fn on_swipe(event: SwipeEvent) {
    LAST_SWIPE.with(|l| l.set(Some(Instant::now())));
    match event {
        SwipeEvent::Begin { axis, delta_mm } => {
            begin_swipe(axis, delta_mm);
            // The travel that revealed the direction is part of the
            // gesture, not a dead zone before it.
            update_swipe(delta_mm);
        }
        SwipeEvent::Update { delta_mm } => update_swipe(delta_mm),
        SwipeEvent::End => end_swipe(),
    }
}

fn begin_swipe(axis: Axis, delta_mm: f64) {
    let Some(monitor) = super::monitors::monitor_under_cursor() else { return };
    let Some((open, progress, transition_target)) = STATE.with(|s| {
        let state = s.borrow();
        let ov = state.as_ref()?.overviews.get(&monitor)?;
        Some((
            !matches!(ov.mode, super::overview::OverviewMode::Closed),
            ov.adjustment.value(),
            ov.adjustment.transition_target(),
        ))
    }) else {
        return;
    };
    let Some((width_dp, height_dp)) = monitor_size_dp(&monitor) else { return };

    // Fingers outrank a scroll still coasting to its idle timeout. It is
    // ended, never just replaced: see `on_scroll` for what a stranded
    // `gesture_in_progress` does.
    let scrolling = GESTURE.with(|g| g.borrow().as_ref().map(|(m, _, _)| m.clone()));
    if let Some(scroll_monitor) = scrolling {
        release_gesture(&scroll_monitor);
    }

    let touch = match axis {
        // Down on the desktop has nowhere to go. Building the overview
        // only to close it again would flash a full-screen window.
        Axis::Vertical if !open && delta_mm > 0.0 => Touch::Ignored,
        Axis::Vertical => {
            if !open {
                super::overview::open_overview_at(&monitor, 0.0);
            }
            // Up out of a sideways swipe that is still landing: the
            // fingers want the overview now, not the desktop.
            super::overview::set_close_on_carousel_land(&monitor, false);
            let mut tracker = SwipeTracker::new(InputKind::Touchpad);
            let cancel = transition_target.unwrap_or_else(|| progress.round());
            tracker.confirm_swipe(height_dp, vec![0.0, 1.0], progress, cancel);
            GESTURE.with(|g| *g.borrow_mut() = Some((monitor.clone(), Target::Overview, tracker)));
            // Up opens: pad y grows downward, progress grows upward.
            Touch::Tracked { monitor, px_per_mm: -height_dp / SWIPE_MM_PER_STATE }
        }
        Axis::Horizontal => {
            if !open {
                // On the desktop the overview is built at rest, where it
                // is a picture of the desktop with every workspace a
                // full screen apart, and only the carousel moves: the
                // workspaces slide with the fingers, and the overview
                // goes again once the slide lands.
                super::overview::open_overview_at(&monitor, 0.0);
                super::overview::set_close_on_carousel_land(&monitor, true);
            }
            let Some(carousel) = STATE.with(|s| {
                s.borrow().as_ref().and_then(|st| st.overviews.get(&monitor)).map(|ov| ov.carousel.value())
            }) else {
                return;
            };
            let (pages, _) = super::overview::strip_pages(&monitor);
            let mut tracker = SwipeTracker::new(InputKind::Touchpad);
            tracker.confirm_swipe(
                width_dp,
                super::overview::carousel_snap_points(pages),
                carousel,
                carousel.round(),
            );
            GESTURE.with(|g| *g.borrow_mut() = Some((monitor.clone(), Target::Carousel, tracker)));
            // Left brings the next page in, as dragging the cards would.
            Touch::Tracked { monitor, px_per_mm: -width_dp / SWIPE_MM_PER_PAGE }
        }
    };
    TOUCH.with(|t| *t.borrow_mut() = Some(touch));
}

fn update_swipe(delta_mm: f64) {
    // Read under the borrow, act after it: tracking reaches into `STATE`.
    let step = TOUCH.with(|t| match t.borrow().as_ref() {
        Some(Touch::Tracked { monitor, px_per_mm }) => Some((monitor.clone(), delta_mm * *px_per_mm)),
        _ => None,
    });

    match step {
        Some((monitor, delta_px)) => {
            let moved = GESTURE.with(|g| {
                let mut slot = g.borrow_mut();
                let (m, target, tracker) = slot.as_mut()?;
                (*m == monitor).then(|| (*target, tracker.append_event(tick_ms(), delta_px)))
            });
            let Some((target, value)) = moved else { return };
            let overview_hwnd = STATE.with(|s| {
                let mut state_ref = s.borrow_mut();
                let ov = state_ref.as_mut()?.overviews.get_mut(&monitor)?;
                drive(ov, target, value);
                Some((ov.hwnd, !std::mem::replace(&mut ov.anim_armed, true)))
            });
            if let Some((overview_hwnd, true)) = overview_hwnd {
                // No idle timer: the fingers lifting ends this, however
                // long they rest first.
                // SAFETY: a valid, process-lifetime window.
                unsafe {
                    SetTimer(overview_hwnd, ANIM_TIMER_ID, ANIM_TIMER_INTERVAL_MS, None);
                }
            }
        }
        None => {}
    }
}

/// Moves `target` to where the gesture has it. The frame timer keeps
/// running for as long as the gesture flag is set.
fn drive(ov: &mut super::overview::OverviewInstance, target: Target, value: f64) {
    match target {
        Target::Overview => {
            ov.adjustment.set_gesture_in_progress(true);
            ov.adjustment.set_value(value);
        }
        Target::Carousel => {
            ov.carousel.set_gesture_in_progress(true);
            ov.carousel.set_value(value);
        }
    }
}

fn end_swipe() {
    let touch = TOUCH.with(|t| t.borrow_mut().take());
    if SWITCHER_PENDING.with(|p| p.get()) {
        dismiss_switcher();
    }
    if let Some(Touch::Tracked { monitor, .. }) = touch {
        finish_gesture(&monitor);
    }
}

/// Gesture pixels for one `WM_MOUSEWHEEL` delta. Deliberately *not*
/// rounded to whole notches: a precision touchpad reports fractions, and
/// rounding them away is what turns a smooth two-finger drag into a
/// staircase.
pub(crate) fn scroll_delta_px(wheel_delta: i16) -> f64 {
    wheel_delta as f64 / WHEEL_DELTA * SCROLL_MULTIPLIER
}

/// How many wheel notches of travel make one full state change, and one
/// full workspace page.
///
/// GNOME uses the screen height as its swipe distance
/// (`overviewControls.js:758`), but that is a *touchpad swipe* measured
/// in touchpad pixels — GNOME deliberately does not drive the overview
/// from scroll at all (`overview.js:231` passes `allowScroll: false`).
/// Our gesture is scroll-driven, so its distance has to be in scroll
/// units or it is unreachable: at ten pixels per notch, a screen-height
/// distance would need ~186 notches to open the overview once.
const NOTCHES_PER_STATE: f64 = 6.0;
const NOTCHES_PER_PAGE: f64 = 4.0;

/// Gesture distance for a full `0 -> 1` overview transition, in the same
/// pixel units [`scroll_delta_px`] produces.
pub(crate) fn gesture_distance() -> f64 {
    NOTCHES_PER_STATE * SCROLL_MULTIPLIER
}

/// Gesture distance for one workspace page.
pub(crate) fn carousel_distance() -> f64 {
    NOTCHES_PER_PAGE * SCROLL_MULTIPLIER
}

/// Packs a wheel delta and its axis into one `WPARAM`-sized word.
///
/// The delta goes in as *unsigned* 16 bits. Sign-extending it instead
/// would let a negative scroll set the axis bit, so scrolling up would
/// read back as a horizontal gesture and switch workspace.
pub(crate) fn pack_scroll(wheel_delta: i16, horizontal: bool) -> usize {
    (wheel_delta as u16 as usize) | ((horizontal as usize) << 16)
}

pub(crate) fn unpack_scroll(packed: usize) -> (i16, bool) {
    ((packed & 0xFFFF) as u16 as i16, (packed >> 16) & 1 == 1)
}

/// Whether a scroll event should be allowed to start or continue a
/// shell gesture, given whether this monitor's overview is already up
/// and the root window class **under the pointer**.
///
/// The low-level hook sees **every** wheel event in the system, so
/// without this gate scrolling a web page pulls Activities open and
/// steals focus, and a horizontal scroll through a wide spreadsheet
/// switches workspace with nothing on screen to explain it.
///
/// Keyed on the pointer rather than on focus, deliberately. "Scrolling
/// on the desktop" means the pointer is over the desktop, whatever holds
/// focus — and scrolling over an application is exactly the case where
/// the scroll belongs to that application. A focus-keyed gate read the
/// same situation backwards often enough to make the gesture unreachable
/// in ordinary use, because the desktop rarely holds focus.
///
/// Once the overview is live it owns the screen and takes the scroll
/// regardless, which is what lets a scroll reverse an open.
pub(crate) fn gesture_allowed(overview_live: bool, pointer_class: &str) -> bool {
    if overview_live {
        return true;
    }
    matches!(
        pointer_class,
        // The desktop: `Progman` normally, `WorkerW` when a wallpaper
        // host has been slid underneath it.
        "Progman" | "WorkerW"
        // The shell's own surfaces that stand in for the desktop. Named
        // one by one: a `GroveShell` prefix also matched the Settings
        // window, so scrolling a settings page pulled Activities open,
        // and the flyouts that scroll their own lists.
        | "GroveShellBar" | "GroveShellDock" | "GroveShellOverview" | "GroveShellCloseButton"
    )
}

/// The class of the **root** window under the pointer, for
/// [`gesture_allowed`].
///
/// `GA_ROOT` matters: the desktop's icon list is a `SysListView32`
/// inside a `SHELLDLL_DefView` inside `Progman`, and hit-testing returns
/// the deepest child. Without walking to the root, a pointer over the
/// desktop reads as a list view and the gesture is refused.
fn pointer_class() -> String {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetClassNameW, GetCursorPos, WindowFromPoint, GA_ROOT,
    };
    // SAFETY: plain queries; an empty name is returned rather than
    // misbehaving if the pointer is over nothing.
    unsafe {
        let mut pt = windows::Win32::Foundation::POINT::default();
        if GetCursorPos(&mut pt).is_err() {
            return String::new();
        }
        let hwnd = WindowFromPoint(pt);
        if hwnd.0.is_null() {
            return String::new();
        }
        let root = GetAncestor(hwnd, GA_ROOT);
        let target = if root.0.is_null() { hwnd } else { root };
        let mut buf = [0u16; 256];
        let n = GetClassNameW(target, &mut buf);
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }
}

/// Handles one scroll event on the UI thread.
///
/// Everything here — deciding the target, arming the tracker, driving
/// the adjustment — runs here rather than in the hook, which must do
/// nothing but enqueue (see `movesize::mouse_hook_proc`).
pub(crate) fn on_scroll(wheel_delta: i16, horizontal: bool, time_ms: u64, monitor: &str) {
    let delta = scroll_delta_px(wheel_delta);
    if delta == 0.0 {
        return;
    }
    // The fingers have the gesture; a stray wheel event must not start
    // a second tracker under them.
    if TOUCH.with(|t| t.borrow().is_some()) {
        return;
    }

    // Read what we need and drop the borrow before touching Win32.
    let Some((overview_hwnd, open, progress, carousel, transition_target)) = STATE.with(|s| {
        let state = s.borrow();
        let ov = state.as_ref()?.overviews.get(monitor)?;
        // Search handles its own wheel messages. The global hook sees
        // those too, but must leave the underlying workspaces alone.
        if ov.search.is_active() {
            return None;
        }
        let open = !matches!(ov.mode, super::overview::OverviewMode::Closed);
        Some((
            ov.hwnd,
            open,
            ov.adjustment.value(),
            ov.carousel.value(),
            ov.adjustment.transition_target(),
        ))
    }) else {
        return;
    };

    // C1/C3: the hook sees every wheel event in the system. Nothing may
    // start from a scroll aimed at an ordinary application.
    if !gesture_allowed(open, &pointer_class()) {
        return;
    }

    let (pages, _current) = super::overview::strip_pages(monitor);
    // Vertical drives the overview transition, horizontal the carousel —
    // one axis each, both ways.
    //
    // The plan routed vertical-while-open to the carousel, following
    // GNOME, where scrolling over the overview switches workspace. But
    // GNOME's overview gesture is a three-finger swipe that reverses on
    // itself, and scroll is merely a second, separate input there
    // (`overview.js:231` passes `allowScroll: false` to the overview's
    // own tracker). Here scroll *is* the gesture, so routing it away the
    // moment the overview settles would mean a user could scroll down to
    // open and then have no way to scroll back out — the one thing this
    // whole port exists to make possible. Workspace switching keeps the
    // horizontal axis, which precision touchpads produce natively, plus
    // the strip and Ctrl+Alt+Arrows.
    let target = if horizontal { Target::Carousel } else { Target::Overview };

    // Scrolling down pulls the overview open; the wheel's sign is the
    // opposite of the gesture's, same as GNOME's `_getGestureDirFactor`.
    let signed = -delta;

    // Build the overview *before* the tracker runs: `open_overview_at`
    // parks the adjustment at its starting value, which would otherwise
    // wipe the first event's progress and make the gesture feel like it
    // swallowed a frame.
    if !open && target == Target::Overview {
        super::overview::open_overview_at(monitor, 0.0);
    }

    // A live gesture on a different monitor or axis is *ended*, never
    // silently replaced: abandoning it strands `gesture_in_progress` on
    // the overview's adjustment, and nothing else ever clears it — the
    // overview can then neither open nor close, and sits as a
    // full-screen topmost window swallowing every click.
    let stale = GESTURE.with(|g| {
        let slot = g.borrow();
        match slot.as_ref() {
            Some((m, t, tracker)) if m != monitor || *t != target || !tracker.is_scrolling() => {
                Some(m.clone())
            }
            _ => None,
        }
    });
    if let Some(stale_monitor) = stale {
        release_gesture(&stale_monitor);
    }

    let arm = GESTURE.with(|g| {
        let mut slot = g.borrow_mut();
        let fresh = match slot.as_ref() {
            Some((m, t, tracker)) => m != monitor || *t != target || !tracker.is_scrolling(),
            None => true,
        };
        if fresh {
            // `Touch` rather than `Touchpad`: its lower velocity threshold
            // (0.3 vs 0.6 px/ms) suits scroll units, where a brisk flick
            // is a few notches rather than a continuous glide.
            let mut tracker = SwipeTracker::new(InputKind::Touch);
            match target {
                Target::Overview => {
                    // A gesture interrupting a running transition cancels
                    // to that transition's target, not to the live value
                    // — otherwise letting go without moving snaps
                    // backwards.
                    let cancel = transition_target.unwrap_or_else(|| progress.round());
                    tracker.confirm_swipe(gesture_distance(), vec![0.0, 1.0], progress, cancel);
                }
                Target::Carousel => {
                    tracker.confirm_swipe(
                        carousel_distance(),
                        super::overview::carousel_snap_points(pages),
                        carousel,
                        carousel.round(),
                    );
                }
            }
            *slot = Some((monitor.to_string(), target, tracker));
        }

        let Some((_, _, tracker)) = slot.as_mut() else { return false };
        let value = tracker.append_event(time_ms, signed);

        STATE.with(|s| {
            let mut state_ref = s.borrow_mut();
            let ov = state_ref.as_mut()?.overviews.get_mut(monitor)?;
            drive(ov, target, value);
            Some(!std::mem::replace(&mut ov.anim_armed, true))
        })
        .unwrap_or(false)
    });

    // SAFETY: `overview_hwnd` is a valid, process-lifetime window.
    unsafe {
        if arm {
            SetTimer(overview_hwnd, ANIM_TIMER_ID, ANIM_TIMER_INTERVAL_MS, None);
        }
        // This one is meant to restart: it fires once the scrolling stops.
        SetTimer(overview_hwnd, GESTURE_IDLE_TIMER_ID, GESTURE_END_IDLE_MS, None);
    }
}

/// Drops any gesture state for `monitor` without committing it: clears
/// the adjustment's gesture flag and kills the idle timer.
///
/// Every exit path goes through here. `gesture_in_progress` left set is
/// not a cosmetic leak — `on_animation_tick` gates its completion check
/// on it, so the overview can never finish opening or closing.
fn release_gesture(monitor: &str) {
    GESTURE.with(|g| {
        let mut slot = g.borrow_mut();
        if slot.as_ref().is_some_and(|(m, _, _)| m == monitor) {
            *slot = None;
        }
    });
    // A finger swipe on this monitor has just lost its tracker. The
    // fingers may still be down; what they do next is ignored until
    // they lift.
    TOUCH.with(|t| {
        let mut touch = t.borrow_mut();
        if matches!(touch.as_ref(), Some(Touch::Tracked { monitor: m, .. }) if m == monitor) {
            *touch = Some(Touch::Ignored);
        }
    });
    let hwnd = STATE.with(|s| {
        let mut state_ref = s.borrow_mut();
        let state = state_ref.as_mut()?;
        let ov = state.overviews.get_mut(monitor)?;
        ov.adjustment.set_gesture_in_progress(false);
        ov.carousel.set_gesture_in_progress(false);
        Some(ov.hwnd)
    });
    if let Some(hwnd) = hwnd {
        // SAFETY: a valid, process-lifetime window; killing a timer that
        // is not set is a documented no-op.
        unsafe {
            let _ = KillTimer(hwnd, GESTURE_IDLE_TIMER_ID);
        }
    }
}

/// Cancels any live gesture on `monitor` — the overview being torn down
/// under it, or the monitor going away mid-swipe.
pub(crate) fn interrupt(monitor: &str) {
    release_gesture(monitor);
}

/// No scroll event for `GESTURE_END_IDLE_MS`: the gesture is over.
/// Releases it at the velocity its recent history implies, which is what
/// turns a flick into a fling.
pub(crate) fn on_idle_timeout(monitor: &str) {
    // A timer left over from a scroll must not end a finger swipe that
    // has since taken the tracker: resting fingers are not a release.
    if touch_is_tracking() {
        let hwnd = STATE.with(|s| {
            s.borrow().as_ref().and_then(|st| st.overviews.get(monitor)).map(|ov| ov.hwnd)
        });
        if let Some(hwnd) = hwnd {
            // SAFETY: a valid, process-lifetime window.
            unsafe {
                let _ = KillTimer(hwnd, GESTURE_IDLE_TIMER_ID);
            }
        }
        return;
    }
    finish_gesture(monitor);
}

/// Releases the gesture on `monitor` at the velocity its recent history
/// implies and eases to where that lands. Shared by the scroll path's
/// idle timeout and a finger swipe's lift.
fn finish_gesture(monitor: &str) {
    let now_ms = Instant::now();
    let _ = now_ms;

    let finished = GESTURE.with(|g| {
        let mut slot = g.borrow_mut();
        let (m, target, tracker) = slot.as_mut()?;
        if m != monitor {
            // The timer belongs to a monitor the gesture has since left.
            // Falling through without killing it leaves a 20 Hz timer
            // running on that overview window for the life of the
            // process.
            return None;
        }
        let target = *target;
        // The same clock the hook stamped events with.
        let end = tracker.end_from_history(tick_ms());
        *slot = None;
        Some((target, end))
    });

    let Some((target, end)) = finished else {
        // No gesture of ours to finish: make sure the timer that woke us
        // does not fire again.
        let hwnd = STATE.with(|s| {
            s.borrow().as_ref().and_then(|st| st.overviews.get(monitor)).map(|ov| ov.hwnd)
        });
        if let Some(hwnd) = hwnd {
            // SAFETY: as above.
            unsafe {
                let _ = KillTimer(hwnd, GESTURE_IDLE_TIMER_ID);
            }
        }
        return;
    };

    let overview_hwnd = STATE.with(|s| {
        let mut state_ref = s.borrow_mut();
        let state = state_ref.as_mut()?;
        let ov = state.overviews.get_mut(monitor)?;
        let now = Instant::now();
        match target {
            Target::Overview => {
                ov.adjustment.set_gesture_in_progress(false);
                ov.adjustment
                    .ease_to_at(end.end_progress, end.duration_ms, end.easing, now);
                if end.end_progress <= f64::EPSILON {
                    ov.close_after = None;
                }
            }
            Target::Carousel => {
                ov.carousel.set_gesture_in_progress(false);
                ov.carousel
                    .ease_to_at(end.end_progress, end.duration_ms, end.easing, now);
                ov.carousel_close_after = None;
            }
        }
        Some(ov.hwnd)
    });

    if let Some(overview_hwnd) = overview_hwnd {
        // SAFETY: a valid, process-lifetime window.
        unsafe {
            let _ = KillTimer(overview_hwnd, GESTURE_IDLE_TIMER_ID);
            SetTimer(overview_hwnd, ANIM_TIMER_ID, ANIM_TIMER_INTERVAL_MS, None);
        }
    }

    // A carousel fling that lands on a different page has to commit the
    // workspace switch, same as a released pointer drag does.
    if target == Target::Carousel {
        let page = end.end_progress.round().max(0.0) as usize;
        super::overview::snap_carousel_over(monitor, page, None, end.duration_ms);
    }
}

/// Milliseconds on the same clock `MSLLHOOKSTRUCT::time` uses, so
/// gesture velocities are computed from one consistent timebase.
fn tick_ms() -> u64 {
    // SAFETY: no preconditions; returns a tick count.
    unsafe { windows::Win32::System::SystemInformation::GetTickCount64() }
}

thread_local! {
    /// The window scroll events are posted to, set when the hooks are
    /// installed. A thread-local is the right channel: a low-level mouse
    /// hook's callback runs on the thread that installed it.
    static GESTURE_TARGET: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn set_gesture_target(hwnd: HWND) {
    GESTURE_TARGET.with(|t| t.set(hwnd.0 as isize));
}

pub(crate) fn gesture_target() -> Option<HWND> {
    GESTURE_TARGET.with(|t| {
        let h = t.get();
        (h != 0).then_some(HWND(h as *mut std::ffi::c_void))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scroll_with_the_pointer_over_an_application_never_starts_a_gesture() {
        // The hook sees every wheel event in the system. Without a gate,
        // scrolling a web page opens Activities and steals focus.
        assert!(!gesture_allowed(false, "Chrome_WidgetWin_1"));
        assert!(!gesture_allowed(false, "CabinetWClass"));
        assert!(!gesture_allowed(false, "XLMAIN"));
    }

    #[test]
    fn task_view_is_recognised_and_ordinary_windows_are_not() {
        assert!(is_windows_switcher("XamlExplorerHostIslandWindow"));
        assert!(is_windows_switcher("MultitaskingViewFrame"));
        assert!(!is_windows_switcher("Chrome_WidgetWin_1"));
        assert!(!is_windows_switcher(""));
    }

    #[test]
    fn a_switcher_is_only_blamed_on_a_swipe_that_just_happened() {
        assert!(swipe_is_to_blame(Some(0)));
        assert!(swipe_is_to_blame(Some(1500)));
        assert!(!swipe_is_to_blame(Some(1501)), "that long after, it was Alt+Tab");
        assert!(!swipe_is_to_blame(None), "no swipe at all this session");
    }

    #[test]
    fn a_scroll_over_the_desktop_starts_a_gesture() {
        assert!(gesture_allowed(false, "Progman"));
        assert!(gesture_allowed(false, "WorkerW"));
    }

    #[test]
    fn a_scroll_starts_a_gesture_over_our_own_surfaces() {
        assert!(gesture_allowed(false, "GroveShellBar"));
        assert!(gesture_allowed(false, "GroveShellOverview"));
        assert!(gesture_allowed(false, "GroveShellDock"));
    }

    #[test]
    fn a_scroll_over_settings_or_a_flyout_belongs_to_that_window() {
        // Settings is an ordinary application window; the control center,
        // calendar and tray overflow scroll their own contents.
        for class in ["GroveShellSettingsWindow", "GroveShellQuickSettings", "GroveShellCalendar", "GroveShellTrayOverflow"] {
            assert!(!gesture_allowed(false, class), "{class} started a gesture");
        }
    }

    #[test]
    fn an_open_overview_accepts_a_scroll_wherever_the_pointer_is() {
        // Once it is up it owns the screen, so what is under the pointer
        // is irrelevant — and this is what lets a scroll reverse an open.
        assert!(gesture_allowed(true, "Chrome_WidgetWin_1"));
        assert!(gesture_allowed(true, ""));
    }

    #[test]
    fn a_full_notch_becomes_one_scroll_unit_of_pixels() {
        assert!((scroll_delta_px(120) - SCROLL_MULTIPLIER).abs() < 1e-9);
        assert!((scroll_delta_px(-120) + SCROLL_MULTIPLIER).abs() < 1e-9);
    }

    #[test]
    fn a_precision_touchpad_sub_notch_delta_is_proportional() {
        // Precision touchpads report fractions of a notch; that is the
        // continuous signal the tracker needs, so it must not be rounded
        // up to a whole notch.
        let quarter = scroll_delta_px(30);
        assert!((quarter - SCROLL_MULTIPLIER / 4.0).abs() < 1e-9);
        assert!(quarter > 0.0);
    }

    #[test]
    fn a_zero_delta_is_no_movement() {
        assert_eq!(scroll_delta_px(0), 0.0);
    }

    /// The real-units version: plain notches, no scaling fudge. An
    /// earlier draft of this test multiplied the delta by ten to make it
    /// pass, which hid that a wheel could not move the gesture at all.
    #[test]
    fn a_handful_of_real_notches_opens_the_overview() {
        let mut t = SwipeTracker::new(InputKind::Touch);
        t.confirm_swipe(gesture_distance(), vec![0.0, 1.0], 0.0, 0.0);
        for i in 0..6 {
            t.append_event(1000 + i * 20, scroll_delta_px(120));
        }
        assert!((t.progress() - 1.0).abs() < 1e-9, "six notches is a full open");
    }

    #[test]
    fn two_notches_alone_do_not_open_it() {
        let mut t = SwipeTracker::new(InputKind::Touch);
        t.confirm_swipe(gesture_distance(), vec![0.0, 1.0], 0.0, 0.0);
        for i in 0..2 {
            t.append_event(1000 + i * 200, scroll_delta_px(120));
        }
        // Slow and short: snaps back rather than committing.
        assert_eq!(t.end_from_history(1400).end_progress, 0.0);
    }

    #[test]
    fn a_brisk_flick_of_a_few_notches_commits_the_open() {
        let mut t = SwipeTracker::new(InputKind::Touch);
        t.confirm_swipe(gesture_distance(), vec![0.0, 1.0], 0.0, 0.0);
        for i in 0..3 {
            t.append_event(1000 + i * 15, scroll_delta_px(120));
        }
        assert_eq!(t.end_from_history(1030).end_progress, 1.0, "momentum finishes it");
    }

    #[test]
    fn the_gesture_distances_are_whole_numbers_of_notches() {
        assert_eq!(gesture_distance(), NOTCHES_PER_STATE * SCROLL_MULTIPLIER);
        assert_eq!(carousel_distance(), NOTCHES_PER_PAGE * SCROLL_MULTIPLIER);
        assert!(gesture_distance() > 0.0 && carousel_distance() > 0.0);
    }

    #[test]
    fn the_wheel_message_packing_round_trips_both_fields() {
        for (delta, horizontal) in [(120i16, false), (-120, false), (30, true), (-7, true)] {
            let packed = pack_scroll(delta, horizontal);
            assert_eq!(unpack_scroll(packed), (delta, horizontal));
        }
    }

    #[test]
    fn a_negative_delta_does_not_leak_into_the_axis_bit() {
        // Sign-extending the delta into the packed word would make
        // scrolling up read back as a horizontal gesture.
        let (delta, horizontal) = unpack_scroll(pack_scroll(-120, false));
        assert_eq!(delta, -120);
        assert!(!horizontal, "a negative vertical scroll must stay vertical");
    }
}
