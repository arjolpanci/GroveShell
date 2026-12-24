//! The close button on the overview's hovered window preview.
//!
//! A red disc with a white cross on a soft shadow, at the preview's
//! top-right corner, shown for the preview under the pointer (as in
//! GNOME). Clicking it asks the window to close.
//!
//! It is a small window of its own, owned by the overview, not something
//! the overview paints: DWM draws live previews above everything a window
//! draws itself, so a button painted by the overview would vanish under
//! the very preview it belongs to. It is a layered window whose picture is
//! computed here pixel by pixel; its transparent pixels let clicks
//! through, so only the disc is clickable.

use std::cell::RefCell;

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject, AC_SRC_ALPHA,
    AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, IsWindow, IsWindowVisible, KillTimer, LoadCursorW, PostMessageW,
    RegisterClassW, SetCursor, SetTimer, SetWindowPos, ShowWindow, UpdateLayeredWindow, HWND_TOPMOST, IDC_HAND,
    MA_NOACTIVATE, SWP_NOACTIVATE, SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA, WM_CLOSE, WM_LBUTTONUP,
    WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_SETCURSOR, WM_TIMER, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use super::state::scaled;

/// Not exported by the `windows` crate (it lives in the mouse-tracking
/// header), so defined here as `mod.rs` does.
const WM_MOUSELEAVE: u32 = 0x02A3;

/// Disc diameter, and the margin around it the shadow spreads into (96 DPI).
const DISC: i32 = 26;
const SHADOW_MARGIN: i32 = 7;
/// How far the shadow sits below the disc, and how far it fades out.
const SHADOW_DROP: f32 = 2.0;
const SHADOW_BLUR: f32 = 5.0;
const SHADOW_ALPHA: f32 = 0.45;
/// Half the cross's arm span, as a fraction of the disc radius, and its
/// stroke width (96 DPI).
const CROSS_REACH: f32 = 0.42;
const CROSS_WIDTH: f32 = 2.2;
/// How far inside the preview's corner the disc's centre sits (96 DPI).
const CORNER_INSET: i32 = 6;
const RED: (f32, f32, f32) = (212.0, 36.0, 44.0);
const RED_HOVER: (f32, f32, f32) = (236.0, 28.0, 36.0);
/// Supersampling per axis, for smooth edges.
const SAMPLES: i32 = 4;
/// If the window is still there this long after being asked to close, it
/// is asking something ("save changes?"): the overview steps aside.
const STILL_OPEN_MS: u32 = 700;
const TIMER_STILL_OPEN: usize = 1;

/// The button's square image side, in pixels.
pub(crate) fn image_size(dpi: u32) -> i32 {
    scaled(DISC + 2 * SHADOW_MARGIN, dpi)
}

/// Top-left of the button's window for a preview at `preview` (screen
/// coordinates): the disc's centre just inside the preview's top-right
/// corner.
pub(crate) fn position(preview: RECT, dpi: u32) -> (i32, i32) {
    let half = image_size(dpi) / 2;
    let inset = scaled(CORNER_INSET, dpi);
    (preview.right - inset - half, preview.top + inset - half)
}

fn distance_to_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let (dx, dy) = (bx - ax, by - ay);
    let t = (((px - ax) * dx + (py - ay) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
    let (cx, cy) = (ax + t * dx, ay + t * dy);
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}

/// The button's picture: top-down, premultiplied BGRA, `image_size`
/// pixels square.
pub(crate) fn render(dpi: u32, hover: bool) -> Vec<u8> {
    let size = image_size(dpi);
    let k = dpi as f32 / 96.0;
    let centre = size as f32 / 2.0;
    let radius = DISC as f32 * k / 2.0;
    let (drop, blur) = (SHADOW_DROP * k, SHADOW_BLUR * k);
    let reach = radius * CROSS_REACH;
    let half_width = CROSS_WIDTH * k / 2.0;
    let (red, green, blue) = if hover { RED_HOVER } else { RED };
    let mut out = vec![0u8; (size * size * 4) as usize];

    for y in 0..size {
        for x in 0..size {
            // Coverage of the disc and of the cross, averaged over subpixels.
            let (mut disc, mut cross) = (0.0f32, 0.0f32);
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let px = x as f32 + (sx as f32 + 0.5) / SAMPLES as f32;
                    let py = y as f32 + (sy as f32 + 0.5) / SAMPLES as f32;
                    let d = ((px - centre).powi(2) + (py - centre).powi(2)).sqrt();
                    if d <= radius {
                        disc += 1.0;
                        let a = distance_to_segment(px, py, centre - reach, centre - reach, centre + reach, centre + reach);
                        let b = distance_to_segment(px, py, centre - reach, centre + reach, centre + reach, centre - reach);
                        if a.min(b) <= half_width {
                            cross += 1.0;
                        }
                    }
                }
            }
            let n = (SAMPLES * SAMPLES) as f32;
            let (disc, cross) = (disc / n, cross / n);

            // The shadow: a disc dropped a little, fading out past its edge.
            let ds = ((x as f32 + 0.5 - centre).powi(2) + (y as f32 + 0.5 - centre - drop).powi(2)).sqrt();
            let shadow = SHADOW_ALPHA * (1.0 - ((ds - radius) / blur).clamp(0.0, 1.0));

            // Shadow, then the disc over it, then the cross over the disc;
            // premultiplied throughout.
            let mut a = shadow;
            let (mut r, mut g, mut b) = (0.0f32, 0.0f32, 0.0f32);
            let over = |c: (f32, f32, f32), alpha: f32, r: &mut f32, g: &mut f32, b: &mut f32, a: &mut f32| {
                *r = c.0 / 255.0 * alpha + *r * (1.0 - alpha);
                *g = c.1 / 255.0 * alpha + *g * (1.0 - alpha);
                *b = c.2 / 255.0 * alpha + *b * (1.0 - alpha);
                *a = alpha + *a * (1.0 - alpha);
            };
            over((red, green, blue), disc, &mut r, &mut g, &mut b, &mut a);
            over((255.0, 255.0, 255.0), cross, &mut r, &mut g, &mut b, &mut a);

            let i = ((y * size + x) * 4) as usize;
            out[i] = (b * 255.0).round() as u8;
            out[i + 1] = (g * 255.0).round() as u8;
            out[i + 2] = (r * 255.0).round() as u8;
            out[i + 3] = (a * 255.0).round() as u8;
        }
    }
    out
}

struct Button {
    hwnd: HWND,
    /// The window the button would close, and its overview's monitor.
    target: isize,
    monitor: String,
    hover: bool,
    dpi: u32,
}

thread_local! {
    static BUTTON: RefCell<Option<Button>> = const { RefCell::new(None) };
}

/// Shows the button for `target`'s preview at `preview` (screen
/// coordinates), on the overview window `owner`.
pub(crate) fn show(owner: HWND, monitor: &str, target: HWND, preview: RECT) {
    let dpi = super::monitors::monitor_dpi(monitor);
    let hwnd = BUTTON.with(|b| b.borrow().as_ref().map(|b| b.hwnd)).or_else(|| create(owner, dpi));
    let Some(hwnd) = hwnd else { return };
    let changed_target = BUTTON.with(|b| {
        let mut b = b.borrow_mut();
        let changed = b.as_ref().is_none_or(|b| b.target != target.0 as isize || b.dpi != dpi);
        *b = Some(Button { hwnd, target: target.0 as isize, monitor: monitor.to_string(), hover: false, dpi });
        changed
    });
    let (x, y) = position(preview, dpi);
    // SAFETY: our own popup window.
    unsafe {
        let _ = SetWindowPos(hwnd, HWND_TOPMOST, x, y, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE);
    }
    if changed_target {
        draw(hwnd, dpi, false);
    }
    // SAFETY: as above.
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }
}

/// Hides the button (pointer left the preview, overview closing, a drag).
pub(crate) fn hide() {
    let hwnd = BUTTON.with(|b| b.borrow().as_ref().map(|b| b.hwnd));
    if let Some(hwnd) = hwnd {
        // SAFETY: our own popup window.
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

fn create(owner: HWND, dpi: u32) -> Option<HWND> {
    // SAFETY: registering a class twice fails harmlessly; the window is
    // owned by the overview, so it stays above it and goes with it.
    unsafe {
        let instance = GetModuleHandleW(None).ok()?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: w!("GroveShellCloseButton"),
            hCursor: LoadCursorW(None, IDC_HAND).unwrap_or_default(),
            ..Default::default()
        };
        let _ = RegisterClassW(&class);
        let size = image_size(dpi);
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("GroveShellCloseButton"),
            w!(""),
            WS_POPUP,
            0,
            0,
            size,
            size,
            owner,
            None,
            instance,
            None,
        )
        .ok()
    }
}

/// Puts the rendered picture on the layered window.
fn draw(hwnd: HWND, dpi: u32, hover: bool) {
    let size = image_size(dpi);
    let pixels = render(dpi, hover);
    // SAFETY: a DIB section of exactly `pixels`' size, filled, handed to
    // UpdateLayeredWindow, then freed with its DC.
    unsafe {
        let screen = GetDC(None);
        let dc = CreateCompatibleDC(screen);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size,
                biHeight: -size,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        if let Ok(bitmap) = CreateDIBSection(screen, &info, DIB_RGB_COLORS, &mut bits, None, 0) {
            if !bits.is_null() {
                std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u8, pixels.len());
                let old = SelectObject(dc, bitmap);
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                let origin = POINT::default();
                let extent = SIZE { cx: size, cy: size };
                let _ = UpdateLayeredWindow(hwnd, screen, None, Some(&extent), dc, Some(&origin), None, Some(&blend), ULW_ALPHA);
                SelectObject(dc, old);
            }
            let _ = DeleteObject(bitmap);
        }
        let _ = DeleteDC(dc);
        ReleaseDC(None, screen);
    }
}

/// Asks the target window to close. If it is still open a moment later,
/// it is asking something, so the overview closes onto it.
fn close_target(hwnd: HWND) {
    let Some(target) = BUTTON.with(|b| b.borrow().as_ref().map(|b| b.target)) else { return };
    hide();
    // SAFETY: posting WM_CLOSE to a window is what its own close box does;
    // the timer belongs to our window.
    unsafe {
        let _ = PostMessageW(HWND(target as *mut _), WM_CLOSE, WPARAM(0), LPARAM(0));
        SetTimer(hwnd, TIMER_STILL_OPEN, STILL_OPEN_MS, None);
    }
}

fn still_open_check(hwnd: HWND) {
    // SAFETY: our own timer.
    unsafe {
        let _ = KillTimer(hwnd, TIMER_STILL_OPEN);
    }
    let Some((target, monitor)) = BUTTON.with(|b| b.borrow().as_ref().map(|b| (b.target, b.monitor.clone()))) else {
        return;
    };
    let target = HWND(target as *mut _);
    // SAFETY: plain queries; a closed window fails IsWindow.
    let open = unsafe { IsWindow(target).as_bool() && IsWindowVisible(target).as_bool() };
    if open {
        super::overview::close_overview(&monitor, Some(target));
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_SETCURSOR => {
            if let Ok(cursor) = LoadCursorW(None, IDC_HAND) {
                SetCursor(cursor);
            }
            LRESULT(1)
        }
        WM_MOUSEMOVE => {
            let newly = BUTTON.with(|b| {
                let mut b = b.borrow_mut();
                let b = b.as_mut()?;
                let newly = !b.hover;
                b.hover = true;
                Some((newly, b.dpi))
            });
            if let Some((true, dpi)) = newly {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut track);
                draw(hwnd, dpi, true);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let dpi = BUTTON.with(|b| {
                let mut b = b.borrow_mut();
                let b = b.as_mut()?;
                b.hover = false;
                Some(b.dpi)
            });
            if let Some(dpi) = dpi {
                draw(hwnd, dpi, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            close_target(hwnd);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_STILL_OPEN => {
            still_open_check(hwnd);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(img: &[u8], size: i32, x: i32, y: i32) -> [u8; 4] {
        let i = ((y * size + x) * 4) as usize;
        [img[i], img[i + 1], img[i + 2], img[i + 3]]
    }

    #[test]
    fn the_button_is_a_red_disc_with_a_white_cross_on_a_soft_shadow() {
        let size = image_size(96);
        let img = render(96, false);
        assert_eq!(img.len(), (size * size * 4) as usize);
        let c = size / 2;
        // Centre: on the cross, white and opaque.
        let [b, g, r, a] = pixel(&img, size, c, c);
        assert_eq!(a, 255);
        assert!(r > 230 && g > 230 && b > 230, "centre {r},{g},{b}");
        // Off the cross but inside the disc: red.
        let [b, g, r, a] = pixel(&img, size, c, c - scaled(9, 96));
        assert_eq!(a, 255);
        assert!(r > 180 && g < 80 && b < 80, "disc {r},{g},{b}");
        // Just outside the disc, below it: shadow, translucent dark.
        let [_, _, _, a] = pixel(&img, size, c, c + scaled(DISC, 96) / 2 + scaled(2, 96));
        assert!(a > 0 && a < 160, "shadow alpha {a}");
        // The corner: nothing.
        assert_eq!(pixel(&img, size, 0, 0)[3], 0);
    }

    #[test]
    fn colours_are_premultiplied() {
        let img = render(96, true);
        assert!(img.chunks_exact(4).all(|p| p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]));
    }

    #[test]
    fn hovering_brightens_the_disc() {
        let size = image_size(96);
        let c = size / 2;
        let off = c - scaled(9, 96);
        assert!(pixel(&render(96, true), size, c, off)[2] >= pixel(&render(96, false), size, c, off)[2]);
    }

    #[test]
    fn the_button_scales_with_dpi() {
        assert_eq!(image_size(192), image_size(96) * 2);
    }

    #[test]
    fn it_sits_on_the_preview_corner() {
        let preview = RECT { left: 100, top: 200, right: 500, bottom: 450 };
        let (x, y) = position(preview, 96);
        let size = image_size(96);
        let (cx, cy) = (x + size / 2, y + size / 2);
        assert!(cx > preview.right - scaled(DISC, 96) && cx <= preview.right, "centred just inside the right edge");
        assert!(cy >= preview.top && cy < preview.top + scaled(DISC, 96), "and just inside the top edge");
    }
}
