//! The Downloads fan: the newest downloads rise out of the dock icon one
//! after another along a gentle curve, each a file icon with its name
//! beside it on a small plate, and fall back into the icon when
//! dismissed. There is no panel behind them, as on macOS.
//!
//! It closes like the dock's other pop-ups: it takes the foreground when
//! it opens, so a click anywhere else, Esc, or another click on the
//! Downloads icon sends it back.

use std::cell::RefCell;
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::time::Instant;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::{DRAW_TEXT_FORMAT, DT_END_ELLIPSIS, DT_RIGHT};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, KillTimer, LoadCursorW, PostMessageW, RegisterClassW, SetTimer, SetWindowPos,
    ShowWindow, HWND_TOPMOST, IDC_ARROW, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNORMAL, WA_INACTIVE,
    WM_ACTIVATE, WM_APP, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_TIMER, WNDCLASSW,
    WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use super::canvas::{Canvas, D2DCanvas};
use super::design::motion;
use super::dock_popover::StackItem;
use super::gpu::{self, GpuSurface};
use super::state::scaled;

/// Not in the `windows` crate's `WindowsAndMessaging` module.
const WM_MOUSELEAVE: u32 = 0x02A3;
/// Posted to close the fan from code that may hold the shell's `STATE`.
const WM_FAN_CLOSE: u32 = WM_APP + 1;
const FRAME_TIMER: usize = 1;

/// 96-DPI metrics.
const ICON: i32 = 48;
/// Vertical distance between successive items.
const STEP: i32 = 58;
/// How far right the topmost item has drifted.
const BEND: f32 = 54.0;
/// The topmost item's tilt.
const MAX_TILT_DEG: f32 = 9.0;
const LABEL_W: i32 = 230;
const LABEL_H: i32 = 26;
const LABEL_GAP: i32 = 10;
const PAD: i32 = 16;
/// Gap between the dock icon's top and the first item's bottom.
const LIFT: i32 = 8;

/// How long one item takes to travel, and the beat between items.
const TRAVEL_MS: f32 = 260.0;
const STAGGER_MS: f32 = 28.0;

/// One item's resting place, relative to the top-centre of the dock
/// icon: how far up its centre is, how far right, and its tilt.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Slot {
    pub(crate) rise: f32,
    pub(crate) dx: f32,
    pub(crate) angle: f32,
}

/// Where `count` items rest, nearest the icon first: stacked straight
/// up, drifting right along a quadratic curve and tilting with it.
pub(crate) fn fan_slots(count: usize, dpi: u32) -> Vec<Slot> {
    let step = scaled(STEP, dpi) as f32;
    let first = scaled(LIFT + ICON / 2, dpi) as f32;
    let bend = scaled(BEND as i32, dpi) as f32;
    let last = count.saturating_sub(1).max(1) as f32;
    (0..count)
        .map(|i| {
            let f = i as f32 / last;
            Slot { rise: first + i as f32 * step, dx: bend * f * f, angle: MAX_TILT_DEG * f * f }
        })
        .collect()
}

/// How far (0..1) item `index` of `count` is along its way out (or, when
/// `closing`, back in), `elapsed_ms` after the fan started moving. Out,
/// the item nearest the icon leads; back, the furthest goes first.
pub(crate) fn item_progress(elapsed_ms: f32, index: usize, count: usize, closing: bool) -> f32 {
    let order = if closing { count.saturating_sub(1 + index) } else { index };
    let delay = order as f32 * motion::effective_ms(STAGGER_MS as u32) as f32;
    let travel = motion::effective_ms(TRAVEL_MS as u32) as f32;
    if travel == 0.0 {
        return 1.0;
    }
    ((elapsed_ms - delay) / travel).clamp(0.0, 1.0)
}

struct Fan {
    hwnd: HWND,
    gpu: Option<GpuSurface>,
    items: Vec<StackItem>,
    slots: Vec<Slot>,
    dpi: u32,
    /// The window's rect on screen, and the dock icon's top-centre in the
    /// window's own coordinates.
    rect: RECT,
    origin: (f32, f32),
    started: Instant,
    closing: bool,
    hover: Option<usize>,
}

thread_local! {
    static FAN: RefCell<Option<Fan>> = const { RefCell::new(None) };
    static WINDOW: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
}

fn window() -> Option<HWND> {
    let existing = WINDOW.with(|w| w.get());
    if existing != 0 {
        return Some(HWND(existing as *mut c_void));
    }
    if !gpu::is_enabled() {
        return None;
    }
    // SAFETY: registers a class and creates a hidden pop-up on this
    // thread; every pointer passed is a static or a live local.
    unsafe {
        let module = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).ok()?;
        let hinstance = windows::Win32::Foundation::HINSTANCE(module.0);
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance,
            lpszClassName: w!("GroveShellDockFan"),
            hCursor: LoadCursorW(None, IDC_ARROW).ok()?,
            ..Default::default()
        };
        RegisterClassW(&class);
        // No backdrop and no redirection bitmap: everything the fan does
        // not draw is see-through.
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOREDIRECTIONBITMAP,
            w!("GroveShellDockFan"),
            w!("Downloads"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            hinstance,
            None,
        )
        .ok()?;
        WINDOW.with(|w| w.set(hwnd.0 as isize));
        Some(hwnd)
    }
}

pub(crate) fn is_open() -> bool {
    FAN.with(|f| f.borrow().as_ref().is_some_and(|f| !f.closing))
}

/// Fans `items` (nearest the icon first) out of the dock icon at `icon`
/// (screen coordinates), inside `work`.
pub(crate) fn open(icon: RECT, work: RECT, dpi: u32, items: Vec<StackItem>) {
    if items.is_empty() {
        return;
    }
    let Some(hwnd) = window() else { return };
    let slots = fan_slots(items.len(), dpi);
    let (pad, label_room) = (scaled(PAD, dpi), scaled(LABEL_W + LABEL_GAP + ICON / 2, dpi));
    let cx = (icon.left + icon.right) / 2;
    let top_rise = slots.last().map_or(0.0, |s| s.rise) as i32 + scaled(ICON / 2, dpi);
    let right_room = scaled(ICON / 2, dpi) + slots.last().map_or(0.0, |s| s.dx) as i32;
    let rect = RECT {
        left: (cx - label_room - pad).max(work.left),
        top: (icon.top - top_rise - pad).max(work.top),
        right: (cx + right_room + pad).min(work.right),
        bottom: icon.top,
    };
    let origin = ((cx - rect.left) as f32, (icon.top - rect.top) as f32);
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    let old = FAN.with(|f| f.borrow_mut().take());
    let same_size = old.as_ref().is_some_and(|o| (o.rect.right - o.rect.left, o.rect.bottom - o.rect.top) == (w, h));
    let gpu = if same_size { old.and_then(|o| o.gpu) } else {
        drop(old);
        gpu::create_surface(hwnd, w, h)
    };
    FAN.with(|f| {
        *f.borrow_mut() =
            Some(Fan { hwnd, gpu, items, slots, dpi, rect, origin, started: Instant::now(), closing: false, hover: None })
    });
    paint();
    // SAFETY: this module's own window.
    unsafe {
        let _ = SetWindowPos(hwnd, HWND_TOPMOST, rect.left, rect.top, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        SetTimer(hwnd, FRAME_TIMER, motion::FRAME_INTERVAL_MS, None);
    }
    super::util::force_foreground(hwnd);
}

/// Sends the items back into the icon.
pub(crate) fn close() {
    let hwnd = FAN.with(|f| {
        let mut f = f.borrow_mut();
        let f = f.as_mut()?;
        if f.closing {
            return None;
        }
        // Start the way back from wherever the items are now, so a fan
        // closed mid-flight does not jump.
        let elapsed = f.started.elapsed().as_millis() as f32;
        let total = TRAVEL_MS + STAGGER_MS * f.items.len() as f32;
        let back = (total - elapsed).max(0.0);
        f.started = Instant::now() - std::time::Duration::from_millis(back as u64);
        f.closing = true;
        f.hover = None;
        Some(f.hwnd)
    });
    if let Some(hwnd) = hwnd {
        super::tooltips::update(hwnd, "");
        // SAFETY: this module's own window.
        unsafe {
            SetTimer(hwnd, FRAME_TIMER, motion::FRAME_INTERVAL_MS, None);
        }
    }
}

/// The dock it belongs to has gone. Safe to call while holding `STATE`.
pub(crate) fn on_anchor_gone() {
    let hwnd = WINDOW.with(|w| w.get());
    if hwnd != 0 && is_open() {
        // SAFETY: posting to this module's own window.
        unsafe {
            let _ = PostMessageW(HWND(hwnd as *mut c_void), WM_FAN_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

/// Item `i`'s centre (window coordinates), scale and tilt `t` of the way
/// out of the icon.
fn placed(f: &Fan, i: usize, t: f32) -> (f32, f32, f32, f32) {
    let slot = f.slots[i];
    let e = motion::ease_out_cubic(t);
    let x = f.origin.0 + slot.dx * e;
    let y = f.origin.1 + scaled(ICON / 2, f.dpi) as f32 - (slot.rise + scaled(ICON / 2, f.dpi) as f32) * e;
    (x, y, 0.35 + 0.65 * e, slot.angle * e)
}

/// How far out each item is now.
fn progresses(f: &Fan) -> Vec<f32> {
    let elapsed = f.started.elapsed().as_millis() as f32;
    (0..f.items.len())
        .map(|i| {
            let p = item_progress(elapsed, i, f.items.len(), f.closing);
            if f.closing {
                1.0 - p
            } else {
                p
            }
        })
        .collect()
}

/// Item `i`'s icon and name plate at rest, centred on `(x, y)`.
fn item_rects(dpi: u32, x: f32, y: f32) -> (D2D_RECT_F, D2D_RECT_F) {
    let half = scaled(ICON, dpi) as f32 / 2.0;
    let icon = D2D_RECT_F { left: x - half, top: y - half, right: x + half, bottom: y + half };
    let (lw, lh) = (scaled(LABEL_W, dpi) as f32, scaled(LABEL_H, dpi) as f32);
    let right = icon.left - scaled(LABEL_GAP, dpi) as f32;
    let label = D2D_RECT_F { left: right - lw, top: y - lh / 2.0, right, bottom: y + lh / 2.0 };
    (icon, label)
}

fn paint() {
    FAN.with(|f| {
        let f = f.borrow();
        let Some(f) = f.as_ref() else { return };
        let Some(surface) = f.gpu.as_ref() else { return };
        let dpi = f.dpi;
        let progress = progresses(f);
        gpu::redraw(surface, |ctx| {
            gpu::clear_transparent(ctx);
            let mut c = D2DCanvas::new(ctx, dpi);
            // Furthest first, so nearer items sit on top as they cross.
            for i in (0..f.items.len()).rev() {
                let t = progress[i];
                if t <= 0.0 {
                    continue;
                }
                let slot = f.slots[i];
                let (rx, ry) = (f.origin.0 + slot.dx, f.origin.1 - slot.rise);
                let (x, y, scale, angle) = placed(f, i, t);
                let (sin, cos) = angle.to_radians().sin_cos();
                let (m11, m12, m21, m22) = (scale * cos, scale * sin, -scale * sin, scale * cos);
                // Drawn at its resting place, carried to where it is now.
                // SAFETY: setting the transform between BeginDraw/EndDraw.
                unsafe {
                    ctx.SetTransform(&windows::Foundation::Numerics::Matrix3x2 {
                        M11: m11,
                        M12: m12,
                        M21: m21,
                        M22: m22,
                        M31: x - (rx * m11 + ry * m21),
                        M32: y - (rx * m12 + ry * m22),
                    });
                }
                let (icon_rect, label_rect) = item_rects(dpi, rx, ry);
                let item = &f.items[i];
                let lit = f.hover == Some(i);
                let plate = if lit { super::design::color::accent() } else { super::design::color::surface_base() };
                gpu::fill_rounded_rect_alpha(ctx, label_rect, label_rect.bottom - label_rect.top, plate, 0.88);
                c.set_font_size(super::design::typography::CAPTION_PX);
                c.set_text_color(COLORREF(if lit {
                    super::design::color::accent_text()
                } else {
                    super::design::color::text()
                }));
                let inset = scaled(10, dpi);
                let text = RECT {
                    left: label_rect.left as i32 + inset,
                    top: label_rect.top as i32,
                    right: label_rect.right as i32 - inset,
                    bottom: label_rect.bottom as i32,
                };
                c.text(text, &item.label, DRAW_TEXT_FORMAT(DT_RIGHT.0 | DT_END_ELLIPSIS.0));
                if let Some(icon) = &item.icon {
                    icon.draw(ctx, icon_rect);
                }
            }
            // SAFETY: as above.
            unsafe {
                ctx.SetTransform(&windows::Foundation::Numerics::Matrix3x2::identity());
            }
        });
    });
}

/// One frame. Stops when the items have settled, and hides the window
/// once they are all back in the icon.
fn on_frame(hwnd: HWND) {
    let state = FAN.with(|f| {
        let f = f.borrow();
        let f = f.as_ref()?;
        let progress = progresses(f);
        let settled = if f.closing { progress.iter().all(|&p| p <= 0.0) } else { progress.iter().all(|&p| p >= 1.0) };
        Some((f.closing, settled))
    });
    let Some((closing, settled)) = state else { return };
    paint();
    if settled {
        // SAFETY: this module's own window.
        unsafe {
            let _ = KillTimer(hwnd, FRAME_TIMER);
        }
        if closing {
            FAN.with(|f| {
                if let Some(f) = f.borrow().as_ref() {
                    if let Some(surface) = f.gpu.as_ref() {
                        gpu::redraw(surface, gpu::clear_transparent);
                    }
                }
            });
            // SAFETY: this module's own window.
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        }
    }
}

/// The item under window-local `(x, y)`, once the fan is out.
fn hit(f: &Fan, x: i32, y: i32) -> Option<usize> {
    if f.closing {
        return None;
    }
    let (x, y) = (x as f32, y as f32);
    (0..f.items.len()).find(|&i| {
        let slot = f.slots[i];
        let (icon, label) = item_rects(f.dpi, f.origin.0 + slot.dx, f.origin.1 - slot.rise);
        let inside = |r: D2D_RECT_F| x >= r.left && x < r.right && y >= r.top && y < r.bottom;
        inside(icon) || inside(label)
    })
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let point = || ((lparam.0 & 0xFFFF) as i16 as i32, ((lparam.0 >> 16) & 0xFFFF) as i16 as i32);
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = windows::Win32::Graphics::Gdi::PAINTSTRUCT::default();
            let _ = windows::Win32::Graphics::Gdi::BeginPaint(hwnd, &mut ps);
            let _ = windows::Win32::Graphics::Gdi::EndPaint(hwnd, &ps);
            paint();
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = point();
            let changed = FAN.with(|f| {
                let mut f = f.borrow_mut();
                let f = f.as_mut()?;
                let over = hit(f, x, y);
                if std::mem::replace(&mut f.hover, over) == over {
                    return None;
                }
                Some(over.and_then(|i| f.items.get(i)).map(|item| item.label.clone()).unwrap_or_default())
            });
            if let Some(tip) = changed {
                super::tooltips::update(hwnd, &tip);
                paint();
            }
            let mut track = windows::Win32::UI::Input::KeyboardAndMouse::TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<windows::Win32::UI::Input::KeyboardAndMouse::TRACKMOUSEEVENT>() as u32,
                dwFlags: windows::Win32::UI::Input::KeyboardAndMouse::TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            let _ = windows::Win32::UI::Input::KeyboardAndMouse::TrackMouseEvent(&mut track);
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            FAN.with(|f| {
                if let Some(f) = f.borrow_mut().as_mut() {
                    f.hover = None;
                }
            });
            super::tooltips::update(hwnd, "");
            paint();
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = point();
            let path = FAN.with(|f| {
                let f = f.borrow();
                let f = f.as_ref()?;
                Some(f.items.get(hit(f, x, y)?)?.path.clone())
            });
            // A click on an item opens it; a click beside the items, on
            // the fan's see-through space, just sends the fan back.
            close();
            if let Some(path) = path {
                let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
                let _ = ShellExecuteW(None, w!("open"), PCWSTR(wide.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
            }
            LRESULT(0)
        }
        WM_KEYDOWN if wparam.0 as u16 == VK_ESCAPE.0 => {
            close();
            LRESULT(0)
        }
        WM_ACTIVATE => {
            if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE {
                close();
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_FAN_CLOSE => {
            close();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == FRAME_TIMER => {
            on_frame(hwnd);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fan_climbs_and_bends_right() {
        let slots = fan_slots(6, 96);
        assert_eq!(slots.len(), 6);
        assert_eq!(slots[0].dx, 0.0, "the first item rises straight above the icon");
        for pair in slots.windows(2) {
            assert!(pair[1].rise > pair[0].rise, "each item sits above the last");
            assert!(pair[1].dx >= pair[0].dx, "and further right: the fan bends");
            assert!(pair[1].angle >= pair[0].angle, "and tilts a little more");
        }
        assert!(slots[5].angle <= MAX_TILT_DEG);
    }

    #[test]
    fn items_come_out_one_after_another_and_go_back_top_first() {
        // Opening, the nearest item leads; closing, the furthest goes first.
        assert!(item_progress(100.0, 0, 6, false) > item_progress(100.0, 3, 6, false));
        assert!(item_progress(100.0, 5, 6, true) > item_progress(100.0, 0, 6, true));
        assert_eq!(item_progress(10_000.0, 5, 6, false), 1.0);
    }
}
