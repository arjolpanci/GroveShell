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

// The real app may already be visible. Start slightly larger to cover
// it throughout the transition. Dissolve only once the content aligns.
fn frame_at(home: RECT, progress: f32) -> (RECT, u8) {
    let remaining = 1.0 - motion::ease_out_cubic(progress / 0.75);
    let margin = |span: i32| (span as f32 * 0.024 * remaining).round() as i32;
    let dx = margin(home.right - home.left);
    let dy = margin(home.bottom - home.top);
    let rect = RECT {
        left: home.left - dx,
        top: home.top - dy,
        right: home.right + dx,
        bottom: home.bottom + dy,
    };
    let opacity = 1.0 - super::smoothstep(0.75, 1.0, progress);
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
    fn opening_covers_the_app_until_the_frames_align() {
        let home = RECT {
            left: 23,
            top: 0,
            right: 1223,
            bottom: 800,
        };
        let mut previous = frame_at(home, 0.0).0;
        assert!(previous.left < home.left);
        for tick in 0..=100 {
            let (r, alpha) = frame_at(home, tick as f32 / 100.0);
            assert!(previous.left <= r.left && r.left <= home.left);
            assert!(previous.right >= r.right && r.right >= home.right);
            assert!(previous.top <= r.top && r.top <= home.top);
            assert!(previous.bottom >= r.bottom && r.bottom >= home.bottom);
            if alpha < 255 {
                assert_eq!(r, home);
            }
            previous = r;
        }
        assert_eq!(frame_at(home, 1.0), (home, 0));
    }
}
