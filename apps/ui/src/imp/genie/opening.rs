//! A newly shown app has no cached picture or reliable dock origin.
//! Animate a live DWM copy over its final bounds. The app keeps its
//! placement, focus and styles even if the compositor or shell exits.

use super::{monitor_of, motion, overlay_for, present, OVERLAYS};
use crate::imp::{overview, thumbnails};
use std::time::Instant;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{
    DwmRegisterThumbnail, DwmUnregisterThumbnail, DwmUpdateThumbnailProperties,
};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowRect};

pub(super) struct Opening {
    target: HWND,
    thumbnail: isize,
    bounds: RECT,
    home: RECT,
    crop: RECT,
    start: Instant,
    duration_ms: u32,
}

impl Drop for Opening {
    fn drop(&mut self) {
        // SAFETY: this object exclusively owns a successful registration.
        unsafe {
            let _ = DwmUnregisterThumbnail(self.thumbnail);
        }
    }
}

// The app is already visible. Bring the copy in at exactly the live
// bounds, settle a small expansion, then dissolve at those same bounds.
// Starting with an oversized opaque copy made late SHOW events flash.
fn frame_at(home: RECT, progress: f32) -> (RECT, u8) {
    let expand = super::smoothstep(0.12, 0.36, progress);
    let settle = 1.0 - super::smoothstep(0.36, 0.78, progress);
    let margin = |span: i32| ((span as f32 * 0.008).min(12.0) * expand * settle).round() as i32;
    let dx = margin(home.right - home.left);
    let dy = margin(home.bottom - home.top);
    let rect = RECT {
        left: home.left - dx,
        top: home.top - dy,
        right: home.right + dx,
        bottom: home.bottom + dy,
    };
    let opacity = super::smoothstep(0.0, 0.12, progress) * (1.0 - super::smoothstep(0.78, 1.0, progress));
    (rect, (opacity * 255.0).round() as u8)
}

fn foreground_bounds(target: HWND) -> Option<RECT> {
    let mut bounds = RECT::default();
    // SAFETY: queries only. A stale HWND fails the foreground or bounds check.
    unsafe {
        if GetForegroundWindow() != target || !thumbnails::can_preview(target) {
            return None;
        }
        GetWindowRect(target, &mut bounds).ok()?;
    }
    Some(bounds)
}

impl Opening {
    pub(super) fn draw(&self, now: Instant) -> bool {
        let p = now.saturating_duration_since(self.start).as_secs_f32() * 1000.0
            / self.duration_ms as f32;
        // Never paint a stale rectangle over a drag, resize or another app.
        if p >= 1.0 || foreground_bounds(self.target) != Some(self.bounds) {
            return false;
        }
        let (dest, opacity) = frame_at(self.home, p);
        let mut props = thumbnails::thumbnail_props(dest, Some(self.crop));
        props.opacity = opacity;
        // SAFETY: the registration is live until this Opening drops.
        unsafe { DwmUpdateThumbnailProperties(self.thumbnail, &props).is_ok() }
    }
}

pub(in crate::imp) fn animate_open(target: HWND) {
    let duration_ms = motion::effective_ms(motion::FAST_MS);
    if duration_ms == 0 {
        return;
    }
    let Some(bounds) = foreground_bounds(target) else {
        return;
    };
    let monitor = monitor_of(bounds);
    if super::super::fullscreen::fills(bounds, monitor) { return; }
    let Some((home, crop)) = overview::window_home_rect(target, monitor) else {
        return;
    };
    if home.right - home.left < 120 || home.bottom - home.top < 80 {
        return;
    }
    let Some(hwnd) = overlay_for(monitor) else {
        return;
    };
    let ready = OVERLAYS.with(|o| {
        let mut overlays = o.borrow_mut();
        let overlay = overlays.iter_mut().find(|ov| ov.hwnd == hwnd)?;
        // An interrupted minimize must not keep pulling this window away.
        overlay
            .runs
            .retain(|r| r.owner != target.0 as isize || r.reverse);
        if overlay.runs.iter().any(|r| r.owner == target.0 as isize)
            || overlay.opening.as_ref().is_some_and(|a| a.target == target)
        {
            return None;
        }
        // SAFETY: both HWNDs are top-level windows. Opening owns the registration.
        let thumbnail = unsafe { DwmRegisterThumbnail(hwnd, target) }.ok()?;
        overlay.opening = Some(Opening {
            target,
            thumbnail,
            bounds,
            home,
            crop,
            start: Instant::now(),
            duration_ms,
        });
        Some(())
    });
    if ready.is_some() {
        present(hwnd, monitor);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn opening_starts_and_ends_aligned_with_the_live_app() {
        let home = RECT {
            left: 23,
            top: 0,
            right: 1223,
            bottom: 800,
        };
        assert_eq!(frame_at(home, 0.0), (home, 0));
        assert!(frame_at(home, 0.36).0.left < home.left);
        let mut previous = home;
        for tick in 0..=100 {
            let (r, alpha) = frame_at(home, tick as f32 / 100.0);
            assert!(r.left <= home.left && r.right >= home.right);
            assert!(r.top <= home.top && r.bottom >= home.bottom);
            assert!((r.left - previous.left).abs() <= 1);
            assert!((r.top - previous.top).abs() <= 1);
            if alpha < 255 {
                assert_eq!(r, home);
            }
            previous = r;
        }
        assert_eq!(frame_at(home, 1.0), (home, 0));
    }
}
