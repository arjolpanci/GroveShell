//! Animation frames paced by the display rather than by `SetTimer`.
//!
//! A 15ms timer fires on the system timer's ~15.6ms grid, out of step with
//! the display: some frames are drawn twice and others skipped, and on a
//! high-refresh screen the animation runs at a fraction of what it could.
//! Here a background thread waits for the compositor's own frame tick and
//! posts a message to each window that asked for frames, so every frame is
//! drawn once, just in time for the display to show it.
//!
//! Not every tick is used. On a fast display the shell would redraw far
//! more often than anyone can see, so the thread posts every `n`th tick,
//! with `n` chosen to land as near [`TARGET_FPS`] as a whole number of
//! ticks allows (see [`divisor`]). Skipping unevenly to hit 90 exactly
//! would judder; skipping evenly keeps every frame on screen equally long.
//!
//! The tick comes from `DCompositionWaitForCompositorClock` where Windows
//! has it (Windows 11), looked up at run time so the shell still starts on
//! Windows 10, and from `DwmFlush` otherwise.

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::core::{s, w};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

/// The frame rate aimed for: smooth to the eye, without redrawing at a
/// 240 or 500 Hz display's full rate.
const TARGET_FPS: f32 = 90.0;
/// Assumed until the ticks have been measured.
const DEFAULT_HZ: f32 = 60.0;
/// How long to wait for a tick before drawing anyway: the compositor may
/// be idle when an animation starts, and the first frame must not wait.
const TICK_TIMEOUT_MS: u32 = 20;
/// Gaps longer than this are an idle compositor, not the refresh period.
const MAX_PERIOD: Duration = Duration::from_millis(50);
/// A wait that returns sooner than this did not wait for a frame.
const MIN_PERIOD: Duration = Duration::from_micros(1500);

/// How many display ticks go by per animation frame at `hz`: the whole
/// number that brings the frame rate nearest [`TARGET_FPS`], never below
/// one. 60 and 120 Hz draw every tick, 144 every second (72 fps), 240
/// every third (80), 500 every sixth (83).
pub(crate) fn divisor(hz: f32) -> u32 {
    if !hz.is_finite() || hz <= 0.0 {
        return 1;
    }
    (hz / TARGET_FPS).round().max(1.0) as u32
}

/// The windows asking for frames: `(window, message)`, and whether each
/// has handled its last one. A frame is not posted again until the last
/// one was handled, so a busy UI thread is never handed a backlog.
struct Subscribers {
    list: Vec<(isize, u32, bool)>,
}

static SUBSCRIBERS: Mutex<Subscribers> = Mutex::new(Subscribers { list: Vec::new() });
static WAKE: Condvar = Condvar::new();
static STARTED: Mutex<bool> = Mutex::new(false);

/// Starts posting `msg` to `hwnd` once per animation frame. `false` when
/// the clock could not be started; the caller falls back to a timer.
pub(crate) fn subscribe(hwnd: HWND, msg: u32) -> bool {
    if !ensure_thread() {
        return false;
    }
    let key = hwnd.0 as isize;
    if let Ok(mut subs) = SUBSCRIBERS.lock() {
        match subs.list.iter_mut().find(|(h, _, _)| *h == key) {
            Some(entry) => *entry = (key, msg, true),
            None => subs.list.push((key, msg, true)),
        }
    }
    WAKE.notify_one();
    true
}

/// Stops posting frames to `hwnd`.
pub(crate) fn unsubscribe(hwnd: HWND) {
    let key = hwnd.0 as isize;
    if let Ok(mut subs) = SUBSCRIBERS.lock() {
        subs.list.retain(|(h, _, _)| *h != key);
    }
}

/// `hwnd` has taken its frame: it may be sent the next one. Call first
/// thing when handling the frame message.
pub(crate) fn ack(hwnd: HWND) {
    let key = hwnd.0 as isize;
    if let Ok(mut subs) = SUBSCRIBERS.lock() {
        if let Some(entry) = subs.list.iter_mut().find(|(h, _, _)| *h == key) {
            entry.2 = true;
        }
    }
}

fn ensure_thread() -> bool {
    let Ok(mut started) = STARTED.lock() else { return false };
    if *started {
        return true;
    }
    match std::thread::Builder::new().name("frame-clock".into()).spawn(run) {
        Ok(_) => {
            *started = true;
            true
        }
        Err(e) => {
            tracing::warn!(error = ?e, "could not start the frame clock; animations fall back to a timer");
            false
        }
    }
}

type WaitForCompositorClock = unsafe extern "system" fn(u32, *const HANDLE, u32) -> u32;

/// `DCompositionWaitForCompositorClock`, where this Windows has it.
fn compositor_clock() -> Option<WaitForCompositorClock> {
    // SAFETY: dcomp.dll is a system library already loaded by the shell;
    // the export, when present, has exactly this signature.
    unsafe {
        let module = LoadLibraryW(w!("dcomp.dll")).ok()?;
        let proc = GetProcAddress(module, s!("DCompositionWaitForCompositorClock"))?;
        Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, WaitForCompositorClock>(proc))
    }
}

/// Blocks until the display's next frame (or a short timeout).
fn wait_for_tick(clock: Option<WaitForCompositorClock>) {
    match clock {
        // SAFETY: no handles are passed; the call only blocks.
        Some(wait) => unsafe {
            wait(0, std::ptr::null(), TICK_TIMEOUT_MS);
        },
        // SAFETY: a plain blocking call.
        None => unsafe {
            let _ = windows::Win32::Graphics::Dwm::DwmFlush();
        },
    }
}

fn run() {
    let clock = compositor_clock();
    tracing::info!(compositor_clock = clock.is_some(), "frame clock started");
    let mut period = Duration::from_secs_f32(1.0 / DEFAULT_HZ);
    let mut ticks: u64 = 0;
    // The divisor last logged; 0 so the first one is.
    let mut pacing: u64 = 0;
    loop {
        // Asleep while nothing is animating.
        {
            let Ok(mut subs) = SUBSCRIBERS.lock() else { return };
            while subs.list.is_empty() {
                let Ok(woken) = WAKE.wait(subs) else { return };
                subs = woken;
            }
        }
        let before = Instant::now();
        wait_for_tick(clock);
        let took = before.elapsed();
        if took < MIN_PERIOD {
            // No frame to wait for (an idle compositor answering at once):
            // keep the measured pace rather than spin.
            std::thread::sleep(period.saturating_sub(took));
        } else if took < MAX_PERIOD {
            // Smoothed, so one late tick does not change the pacing.
            period = period.mul_f32(0.9) + took.mul_f32(0.1);
        }
        ticks = ticks.wrapping_add(1);
        let hz = 1.0 / period.as_secs_f32();
        let n = divisor(hz) as u64;
        if n != pacing {
            pacing = n;
            tracing::info!(display_hz = hz.round(), every_nth_tick = n, fps = (hz / n as f32).round(), "frame clock pacing");
        }
        if !ticks.is_multiple_of(n) {
            continue;
        }
        let Ok(mut subs) = SUBSCRIBERS.lock() else { return };
        for (hwnd, msg, ready) in subs.list.iter_mut() {
            if !*ready {
                continue;
            }
            // SAFETY: posting to a window owned by the UI thread; a
            // window that has gone just fails the post.
            if unsafe { PostMessageW(HWND(*hwnd as *mut _), *msg, WPARAM(0), LPARAM(0)) }.is_ok() {
                *ready = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_displays_draw_every_tick() {
        assert_eq!(divisor(60.0), 1);
        assert_eq!(divisor(75.0), 1);
        assert_eq!(divisor(90.0), 1);
        assert_eq!(divisor(120.0), 1, "120 is nearer 90 than 60 is");
    }

    #[test]
    fn fast_displays_skip_ticks_evenly_to_stay_near_ninety() {
        assert_eq!(divisor(144.0), 2);
        assert_eq!(divisor(165.0), 2);
        assert_eq!(divisor(240.0), 3);
        assert_eq!(divisor(360.0), 4);
        assert_eq!(divisor(500.0), 6);
        for hz in [144.0, 165.0, 240.0, 360.0, 500.0] {
            let fps = hz / divisor(hz) as f32;
            assert!((70.0..=95.0).contains(&fps), "{hz} Hz runs at {fps} fps");
        }
    }

    #[test]
    fn nonsense_rates_draw_every_tick() {
        assert_eq!(divisor(0.0), 1);
        assert_eq!(divisor(f32::NAN), 1);
        assert_eq!(divisor(30.0), 1);
    }
}
