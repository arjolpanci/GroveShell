//! First placement only. A window that already belongs to a workspace
//! can move by user drag, but never follows the mouse on activation.
use super::{monitors::MonitorInfo, pending_launch, state::STATE};
use groveshell_window_model::WindowRecord;
use std::{
    cell::RefCell,
    collections::HashMap,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{HWND, RECT},
    UI::WindowsAndMessaging::*,
};

type Destination = (String, usize);
struct Arrival {
    pid: u32,
    target: Destination,
    at: Instant,
}
thread_local! {
    // SHOW, foreground activation and placement can arrive in any order.
    static OPENINGS: RefCell<HashMap<isize, (u32, Instant)>> = RefCell::new(HashMap::new());
    static ARRIVALS:RefCell<HashMap<isize,Arrival>>=RefCell::new(HashMap::new());
}

pub(super) fn shown(hwnd: HWND) -> bool {
    // SAFETY: query only. Ignore child controls and owned dialogs.
    let mut pid = 0;
    unsafe {
        if GetAncestor(hwnd, GA_ROOT) != hwnd
            || GetWindow(hwnd, GW_OWNER).is_ok()
            || GetWindowThreadProcessId(hwnd, Some(&mut pid)) == 0
        {
            return false;
        }
    }
    let Some(target) = pending_launch::cursor_target() else {
        return false;
    };
    ARRIVALS.with(|q| {
        let mut q = q.borrow_mut();
        q.retain(|_, a| a.at.elapsed() < Duration::from_secs(3));
        q.insert(
            hwnd.0 as isize,
            Arrival {
                pid,
                target,
                at: Instant::now(),
            },
        );
    });
    true
}

// Allow for an Activities close or an app that activates just after SHOW.
// A later Alt+Tab to a background window must not look like a new launch.
const OPEN_GRACE: Duration = Duration::from_millis(500);

pub(super) fn waiting_for_focus(hwnd: HWND) -> bool {
    OPENINGS.with(|q| q.borrow().get(&(hwnd.0 as isize)).is_some_and(|(_, at)| at.elapsed() < OPEN_GRACE))
}

fn take_opening(
    queued: &mut HashMap<isize, (u32, Instant)>,
    hwnd: isize,
    pid: u32,
    now: Instant,
) -> bool {
    queued.retain(|_, (_, at)| now.saturating_duration_since(*at) < OPEN_GRACE);
    queued.remove(&hwnd).is_some_and(|(owner, _)| owner == pid)
}

/// Called after placement, once workspace parking and any overlapping
/// Activities close have finished. Only the foreground app gets an effect.
pub(super) fn animate_foreground() {
    if OPENINGS.with(|q| q.borrow().is_empty()) {
        return;
    }
    // SAFETY: foreground and process queries only. A stale HWND fails closed.
    let mut pid = 0;
    let hwnd = unsafe {
        let hwnd = GetForegroundWindow();
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        hwnd
    };
    let raw = hwnd.0 as isize;
    let visible = STATE.with(|s| {
        let state = s.borrow();
        let st = state.as_ref()?;
        let monitor = st.workspaces.monitor_of_window(raw)?;
        let tracker = st.workspaces.get(&monitor)?;
        let in_overview = st.overviews.get(&monitor)
            .is_some_and(|ov| matches!(ov.mode, super::overview::OverviewMode::Live { .. }));
        Some(!in_overview && tracker.workspace_of(raw) == Some(tracker.current_id()))
    });
    if visible == Some(true) && OPENINGS.with(|q| take_opening(&mut q.borrow_mut(), raw, pid, Instant::now())) {
        super::genie::animate_open(hwnd);
    }
}

fn fit(r: RECT, from: RECT, to: RECT) -> RECT {
    fn axis(start: i32, end: i32, old: i32, old_end: i32, new: i32, new_end: i32) -> (i32, i32) {
        let size = (end - start).clamp(1, (new_end - new).max(1));
        let room = (new_end - new - size).max(0);
        let old_room = old_end - old - (end - start);
        let offset = if old_room <= 0 {
            room / 2
        } else {
            ((start - old).clamp(0, old_room) as i64 * room as i64 / old_room as i64) as i32
        };
        (new + offset, new + offset + size)
    }
    let (left, right) = axis(r.left, r.right, from.left, from.right, to.left, to.right);
    let (top, bottom) = axis(r.top, r.bottom, from.top, from.bottom, to.top, to.bottom);
    RECT {
        left,
        right,
        top,
        bottom,
    }
}

fn owns_display(window: RECT, monitors: &[MonitorInfo]) -> bool {
    monitors.iter().any(|m| super::fullscreen::fills(window, m.rect))
}

fn relocate(w: &mut WindowRecord, from: &MonitorInfo, to: &MonitorInfo) -> bool {
    let h = HWND(w.hwnd as _);
    // SAFETY: validate identity immediately before operating on the
    // external window. Never activate or change the stacking order.
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(h, Some(&mut pid));
        if pid != w.pid {
            return false;
        }
        let mut r = RECT::default();
        if GetWindowRect(h, &mut r).is_err() {
            return false;
        }
        // A game can switch modes after the workspace snapshot.
        if super::fullscreen::fills(r, from.rect) || super::fullscreen::fills(r, to.rect) {
            return false;
        }
        if IsIconic(h).as_bool() || IsZoomed(h).as_bool() {
            let mut wp = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            if GetWindowPlacement(h, &mut wp).is_err() {
                return false;
            }
            // Normal placement is in workspace coordinates, without the
            // reserved top/left AppBar margins.
            let work = |m: &MonitorInfo| RECT {
                left: m.rect.left,
                top: m.rect.top,
                right: m.rect.left + m.work.right - m.work.left,
                bottom: m.rect.top + m.work.bottom - m.work.top,
            };
            wp.rcNormalPosition = fit(wp.rcNormalPosition, work(from), work(to));
            wp.ptMaxPosition = windows::Win32::Foundation::POINT { x: -1, y: -1 };
            if SetWindowPlacement(h, &wp).is_err() {
                return false;
            }
            if IsIconic(h).as_bool() {
                w.rect = wp.rcNormalPosition.into();
                return true;
            }
        }
        let dest = if IsZoomed(h).as_bool() {
            to.work
        } else {
            fit(r, from.work, to.work)
        };
        if SetWindowPos(
            h,
            None,
            dest.left,
            dest.top,
            dest.right - dest.left,
            dest.bottom - dest.top,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        )
        .is_err()
        {
            return false;
        }
        if GetWindowRect(h, &mut r).is_err() {
            return false;
        }
        w.rect = r.into();
        super::monitors::monitor_key_of_window(h).as_deref() == Some(to.device_name.as_str())
    }
}

pub(super) fn place(w: &mut WindowRecord, monitors: &[MonitorInfo]) -> Option<Destination> {
    let arrival = ARRIVALS.with(|q| q.borrow_mut().remove(&w.hwnd))
        .filter(|a| a.pid == w.pid && a.at.elapsed() < Duration::from_secs(3));
    let launch = pending_launch::take_match(w.pid, w.exe_name.as_deref());
    // Consume the launch hint, but leave a fullscreen app on the display
    // and at the resolution it chose. The tracker assigns it there.
    let r = w.rect;
    if owns_display(RECT { left: r.left, top: r.top, right: r.right, bottom: r.bottom }, monitors) {
        return None;
    }
    // An initial scan of already-open windows has neither signal.
    let opened = arrival.as_ref().map(|a| a.at).or_else(|| launch.as_ref().map(|_| Instant::now()));
    let target = launch.or_else(|| arrival.map(|a| a.target)).or_else(pending_launch::cursor_target)?;
    let to = monitors.iter().find(|m| m.device_name == target.0)?;
    let source = super::monitors::monitor_index_for_center(
        monitors,
        (r.left + r.right) / 2,
        (r.top + r.bottom) / 2,
    );
    if source.is_none_or(|i| monitors[i].device_name != target.0) {
        let from = source.map(|i| &monitors[i]).unwrap_or(to);
        if !relocate(w, from, to) {
            return None;
        }
    }
    STATE.with(|s| {
        let st = s.borrow();
        let tracker = st.as_ref()?.workspaces.get(&target.0)?;
        let index = if target.1 < tracker.workspace_ids().len() {
            target.1
        } else {
            tracker.current_index()
        };
        if let Some(at) = opened.filter(|at| at.elapsed() < OPEN_GRACE && index == tracker.current_index()) {
            OPENINGS.with(|q| {
                let mut q = q.borrow_mut();
                q.retain(|_, (_, t)| t.elapsed() < OPEN_GRACE);
                q.insert(w.hwnd, (w.pid, at));
            });
        }
        Some((target.0, index))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_recent_first_show_for_the_same_process_can_animate_once() {
        let now = Instant::now();
        let mut queued = HashMap::from([(1, (10, now)), (2, (20, now)), (3, (30, now))]);
        assert!(!take_opening(&mut queued, 4, 10, now));
        assert!(take_opening(&mut queued, 1, 10, now));
        assert!(!take_opening(&mut queued, 1, 10, now));
        assert!(!take_opening(&mut queued, 2, 99, now));
        assert!(!take_opening(&mut queued, 3, 30, now + OPEN_GRACE));
        assert!(queued.is_empty());
    }

    #[test]
    fn fullscreen_launch_keeps_the_games_display_and_resolution() {
        let rect = RECT { left: -2560, top: -200, right: 0, bottom: 1240 };
        let work = RECT { top: -140, bottom: 1120, ..rect };
        let monitors = [MonitorInfo { rect, work, is_primary: false, dpi: 144, device_name: "left".into() }];
        assert!(owns_display(rect, &monitors));
        assert!(owns_display(RECT { right: 1920, ..rect }, &monitors));
        assert!(!owns_display(work, &monitors));
    }

    #[test]
    fn keeps_relative_position_and_respects_reserved_edges() {
        let a = RECT {
            left: 0,
            top: 32,
            right: 1600,
            bottom: 932,
        };
        let b = RECT {
            left: -1200,
            top: -200,
            right: 0,
            bottom: 500,
        };
        assert_eq!(
            fit(
                RECT {
                    left: 400,
                    top: 232,
                    right: 1200,
                    bottom: 732
                },
                a,
                b
            ),
            RECT {
                left: -1000,
                top: -100,
                right: -200,
                bottom: 400
            }
        );
        assert_eq!(fit(a, a, b), b);
    }
}
