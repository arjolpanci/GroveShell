//! The Downloads fan: the newest downloads rise out of the dock icon one
//! after another along a gentle curve, each a file icon with its name
//! beside it on a small plate, and fall back into the icon when
//! dismissed. There is no panel behind them, as on macOS.
//!
//! Each item is drawn once, into its own composition surface, and moved
//! by DirectComposition animations rather than repainted per frame. The
//! compositor plays them at the display's own refresh rate, so the fan
//! neither waits on the UI thread's 15ms timer nor shows a frame drawn
//! halfway through.
//!
//! It closes like the dock's other pop-ups: it takes the foreground when
//! it opens, so a click anywhere else, Esc, or another click on the
//! Downloads icon sends it back. Once the items have settled, the window
//! is cut down to their shapes, so a click on the see-through space
//! between them reaches the window underneath (and, by activating it,
//! closes the fan).

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::time::Instant;

use windows::core::{w, Interface, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::DirectComposition::{
    IDCompositionAnimation, IDCompositionDesktopDevice, IDCompositionRotateTransform, IDCompositionScaleTransform,
    IDCompositionTransform, IDCompositionTranslateTransform,
};
use windows::Win32::Graphics::Gdi::{
    CombineRgn, CreatePolygonRgn, CreateRectRgn, DeleteObject, ScreenToClient, SetWindowRgn, DRAW_TEXT_FORMAT,
    DT_END_ELLIPSIS, DT_RIGHT, HRGN, RGN_OR, WINDING,
};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetCursorPos, KillTimer, LoadCursorW, PostMessageW, RegisterClassW, SetCursor,
    SetTimer, SetWindowPos, ShowWindow, HTCLIENT, HWND_TOPMOST, IDC_ARROW, IDC_HAND, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNORMAL, WA_INACTIVE, WM_ACTIVATE, WM_APP, WM_ERASEBKGND, WM_KEYDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_SETCURSOR, WM_TIMER, WNDCLASSW, WS_EX_NOREDIRECTIONBITMAP,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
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
/// Fires once the items have all arrived.
const SETTLE_TIMER: usize = 1;
/// Fires once the items have all gone back into the icon.
const HIDE_TIMER: usize = 2;
/// Slack after the compositor's last frame before the window is touched.
const TIMER_SLACK_MS: u32 = 40;

/// 96-DPI metrics.
const ICON: i32 = 48;
/// Vertical distance between successive items, when there is room.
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
/// Clear pixels around an item's picture, so its edges stay smooth when
/// the compositor tilts it.
const BLEED: i32 = 2;
/// How much bigger than a plain item a hovered one is.
const HOVER_SCALE: f32 = 1.06;
/// How small an item is as it leaves the icon.
const START_SCALE: f32 = 0.35;

/// How long one item takes to travel, and the beat between items.
const OPEN_TRAVEL_MS: u32 = 200;
const OPEN_STAGGER_MS: u32 = 12;
const CLOSE_TRAVEL_MS: u32 = 150;
const CLOSE_STAGGER_MS: u32 = 8;
const HOVER_MS: u32 = 120;

/// One item's resting place, relative to the top-centre of the dock
/// icon: how far up its centre is, how far right, and its tilt.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Slot {
    pub(crate) rise: f32,
    pub(crate) dx: f32,
    pub(crate) angle: f32,
}

/// How many items fit between the icon and a centre `max_rise` above it,
/// with the items packed as tightly as they go (touching).
pub(crate) fn fitting(count: usize, dpi: u32, max_rise: f32) -> usize {
    let first = scaled(LIFT + ICON / 2, dpi) as f32;
    if max_rise < first {
        return count.min(1);
    }
    let fit = ((max_rise - first) / scaled(ICON, dpi) as f32).floor() as usize;
    count.min(fit.saturating_add(1))
}

/// Where `count` items rest, nearest the icon first: stacked straight
/// up, drifting right along a quadratic curve and tilting with it. The
/// stack closes up when the full spacing would carry its top item's
/// centre above `max_rise`.
pub(crate) fn fan_slots(count: usize, dpi: u32, max_rise: f32) -> Vec<Slot> {
    let first = scaled(LIFT + ICON / 2, dpi) as f32;
    let bend = scaled(BEND as i32, dpi) as f32;
    let gaps = count.saturating_sub(1);
    let mut step = scaled(STEP, dpi) as f32;
    if gaps > 0 {
        step = step.min((max_rise - first) / gaps as f32).max(scaled(ICON, dpi) as f32);
    }
    let last = gaps.max(1) as f32;
    (0..count)
        .map(|i| {
            let f = i as f32 / last;
            Slot { rise: first + i as f32 * step, dx: bend * f * f, angle: MAX_TILT_DEG * f * f }
        })
        .collect()
}

/// The travel time and the beat between items, in ms, either way.
fn timing(closing: bool) -> (f32, f32) {
    let (travel, stagger) = if closing { (CLOSE_TRAVEL_MS, CLOSE_STAGGER_MS) } else { (OPEN_TRAVEL_MS, OPEN_STAGGER_MS) };
    (motion::effective_ms(travel) as f32, motion::effective_ms(stagger) as f32)
}

/// When item `index` of `count` starts moving: out, the item nearest the
/// icon leads; back, the furthest goes first.
fn delay_ms(index: usize, count: usize, closing: bool) -> f32 {
    let order = if closing { count.saturating_sub(1 + index) } else { index };
    order as f32 * timing(closing).1
}

/// How long the whole fan takes to move, either way.
fn total_ms(count: usize, closing: bool) -> u32 {
    let (travel, stagger) = timing(closing);
    (travel + stagger * count.saturating_sub(1) as f32).ceil() as u32
}

/// How far (0..1) item `index` of `count` is along its way out (or, when
/// `closing`, back in), `elapsed_ms` after the fan started moving.
pub(crate) fn item_progress(elapsed_ms: f32, index: usize, count: usize, closing: bool) -> f32 {
    let travel = timing(closing).0;
    if travel == 0.0 {
        return 1.0;
    }
    ((elapsed_ms - delay_ms(index, count, closing)) / travel).clamp(0.0, 1.0)
}

/// How far out (0 in the icon, 1 at rest) an item is that started this
/// move at `from`, `s` (0..1) of the way through it: out, it eases to
/// rest; back, it slips away slowly at first and drops into the icon.
///
/// Both are cubics in `s`, which is what lets the compositor play them:
/// the coefficients, lowest power first, are [`ease_coefficients`].
pub(crate) fn ease(from: f32, s: f32, closing: bool) -> f32 {
    let [c0, c1, c2, c3] = ease_coefficients(from, closing);
    let s = s.clamp(0.0, 1.0);
    c0 + s * (c1 + s * (c2 + s * c3))
}

/// The cubic [`ease`] follows. Out: `from + (1 - from)(3s - 3s² + s³)`,
/// an ease-out cubic. Back: `from (1 - s³)`, an ease-in cubic.
fn ease_coefficients(from: f32, closing: bool) -> [f32; 4] {
    if closing {
        [from, 0.0, 0.0, -from]
    } else {
        let span = 1.0 - from;
        [from, 3.0 * span, -3.0 * span, span]
    }
}

/// An item's own layer, and the transforms that carry it: grown on hover,
/// grown out of the icon, tilted, and moved into place, in that order.
struct ItemVisual {
    surface: GpuSurface,
    hover: IDCompositionScaleTransform,
    scale: IDCompositionScaleTransform,
    rotate: IDCompositionRotateTransform,
    translate: IDCompositionTranslateTransform,
    /// The hover growth's last move: from, to, and when it started.
    hover_move: (f32, f32, Instant),
}

struct Fan {
    hwnd: HWND,
    items: Vec<StackItem>,
    visuals: Vec<ItemVisual>,
    slots: Vec<Slot>,
    dpi: u32,
    /// The window's rect on screen, and the dock icon's top-centre in the
    /// window's own coordinates.
    rect: RECT,
    origin: (f32, f32),
    /// When the current move began, which way, and how far out each item
    /// was when it did.
    started: Instant,
    closing: bool,
    from: Vec<f32>,
    /// Whether the items have arrived and take the pointer.
    settled: bool,
    hover: Option<usize>,
}

impl Fan {
    /// How far out each item is now, as the compositor is showing it.
    fn current(&self) -> Vec<f32> {
        let elapsed = self.started.elapsed().as_secs_f32() * 1000.0;
        let count = self.items.len();
        (0..count)
            .map(|i| ease(self.from[i], item_progress(elapsed, i, count, self.closing), self.closing))
            .collect()
    }
}

thread_local! {
    static FAN: RefCell<Option<Fan>> = const { RefCell::new(None) };
    static WINDOW: Cell<isize> = const { Cell::new(0) };
    /// The window's root layer, which the items hang from. Made once with
    /// the window: a window holds one composition target for its life.
    static ROOT: RefCell<Option<GpuSurface>> = const { RefCell::new(None) };
    /// When the fan was last sent back.
    static CLOSED_AT: Cell<Option<Instant>> = const { Cell::new(None) };
}

fn device() -> Option<IDCompositionDesktopDevice> {
    gpu::GPU.with(|g| g.borrow().as_ref().map(|ctx| ctx.dcomp_device.clone()))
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
    let hwnd = unsafe {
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
        CreateWindowExW(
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
        .ok()?
    };
    // The root's own content is a single clear pixel; the items are its
    // children.
    let root = gpu::create_surface(hwnd, 1, 1)?;
    gpu::redraw(&root, gpu::clear_transparent);
    ROOT.with(|r| *r.borrow_mut() = Some(root));
    WINDOW.with(|w| w.set(hwnd.0 as isize));
    Some(hwnd)
}

pub(crate) fn is_open() -> bool {
    FAN.with(|f| f.borrow().as_ref().is_some_and(|f| !f.closing))
}

/// Whether any of the fan is on screen, on its way back included.
pub(crate) fn is_showing() -> bool {
    FAN.with(|f| f.borrow().is_some())
}

/// How long after the fan was sent back a click on the Downloads icon
/// still counts as the click that sent it back.
const TOGGLE_GRACE_MS: u128 = 500;

/// Whether a click on the Downloads icon should put the fan away rather
/// than open it: it is open, or that very click already sent it back.
/// Pressing on the dock takes the foreground from the fan, which closes
/// it before the click itself arrives, so by then it no longer looks
/// open and the click opened it straight back up.
pub(crate) fn click_closes() -> bool {
    is_open() || CLOSED_AT.with(|c| c.get()).is_some_and(|at| at.elapsed().as_millis() < TOGGLE_GRACE_MS)
}

/// The size of an item's layer, and where its icon's centre sits in it.
fn item_layer(dpi: u32) -> ((i32, i32), (f32, f32)) {
    let (bleed, icon) = (scaled(BLEED, dpi), scaled(ICON, dpi));
    let w = scaled(LABEL_W + LABEL_GAP, dpi) + icon + 2 * bleed;
    let h = icon + 2 * bleed;
    ((w, h), ((w - bleed) as f32 - icon as f32 / 2.0, h as f32 / 2.0))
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

/// Draws `item` into its layer, its plate lit when hovered.
fn draw_item(surface: &GpuSurface, item: &StackItem, dpi: u32, lit: bool) {
    let (_, (cx, cy)) = item_layer(dpi);
    let (icon_rect, label_rect) = item_rects(dpi, cx, cy);
    gpu::redraw(surface, |ctx| {
        gpu::clear_transparent(ctx);
        let plate = if lit { super::design::color::accent() } else { super::design::color::surface_base() };
        gpu::fill_rounded_rect_alpha(ctx, label_rect, label_rect.bottom - label_rect.top, plate, 0.88);
        let mut c = D2DCanvas::new(ctx, dpi);
        c.set_font_size(super::design::typography::CAPTION_PX);
        c.set_text_color(COLORREF(if lit { super::design::color::accent_text() } else { super::design::color::text() }));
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
    });
}

/// Makes item `item`'s layer and the transforms that will carry it, all
/// at rest in the icon. Not attached to the window yet.
fn make_visual(device: &IDCompositionDesktopDevice, item: &StackItem, dpi: u32) -> Option<ItemVisual> {
    let ((w, h), (cx, cy)) = item_layer(dpi);
    let surface = gpu::create_child_surface(w, h)?;
    draw_item(&surface, item, dpi, false);
    // SAFETY: plain calls on the process-wide device and the objects it
    // makes; each is kept alive by the returned `ItemVisual`.
    unsafe {
        let hover = device.CreateScaleTransform().ok()?;
        let scale = device.CreateScaleTransform().ok()?;
        let rotate = device.CreateRotateTransform().ok()?;
        let translate = device.CreateTranslateTransform().ok()?;
        for s in [&hover, &scale] {
            let _ = s.SetCenterX2(cx);
            let _ = s.SetCenterY2(cy);
        }
        let _ = rotate.SetCenterX2(cx);
        let _ = rotate.SetCenterY2(cy);
        let group = device
            .CreateTransformGroup(&[
                Some(hover.cast::<IDCompositionTransform>().ok()?),
                Some(scale.cast::<IDCompositionTransform>().ok()?),
                Some(rotate.cast::<IDCompositionTransform>().ok()?),
                Some(translate.cast::<IDCompositionTransform>().ok()?),
            ])
            .ok()?;
        surface.visual().SetTransform(&group).ok()?;
        Some(ItemVisual { surface, hover, scale, rotate, translate, hover_move: (1.0, 1.0, Instant::now()) })
    }
}

/// A compositor curve for a value worth `v0 + span * e`, where `e`
/// follows the cubic `c` (in `s`, lowest power first) for `travel`
/// seconds after `delay`, holding its first value before and its last
/// after. `None` when there is nothing to play (reduced motion): the
/// caller sets the end value instead.
fn curve(device: &IDCompositionDesktopDevice, v0: f32, span: f32, delay: f64, travel: f64, c: [f32; 4]) -> Option<IDCompositionAnimation> {
    if travel <= 0.0 {
        return None;
    }
    let t = travel as f32;
    let start = v0 + span * c[0];
    let end = v0 + span * (c[0] + c[1] + c[2] + c[3]);
    // SAFETY: building a curve object on the process-wide device.
    unsafe {
        let a = device.CreateAnimation().ok()?;
        if delay > 0.0 {
            a.AddCubic(0.0, start, 0.0, 0.0, 0.0).ok()?;
        }
        a.AddCubic(delay, start, span * c[1] / t, span * c[2] / (t * t), span * c[3] / (t * t * t)).ok()?;
        a.End(delay + travel, end).ok()?;
        Some(a)
    }
}

/// The value `curve` ends on.
fn curve_end(v0: f32, span: f32, c: [f32; 4]) -> f32 {
    v0 + span * (c[0] + c[1] + c[2] + c[3])
}

/// Sets item `v`, resting at `slot`, moving from `from` (0 in the icon,
/// 1 at rest) out to rest or back into the icon, starting `delay_ms` from
/// the next commit. Does not commit.
#[allow(clippy::too_many_arguments)]
fn animate_item(
    device: &IDCompositionDesktopDevice,
    v: &ItemVisual,
    slot: Slot,
    origin: (f32, f32),
    dpi: u32,
    from: f32,
    delay_ms: f32,
    closing: bool,
) {
    let (_, (cx, cy)) = item_layer(dpi);
    let half = scaled(ICON / 2, dpi) as f32;
    let c = ease_coefficients(from, closing);
    let (delay, travel) = (delay_ms as f64 / 1000.0, timing(closing).0 as f64 / 1000.0);
    // In the icon, the item's centre sits half an icon below the window's
    // bottom edge, where nothing of it shows; at rest, on its slot.
    let x = (origin.0 - cx, slot.dx);
    let y = (origin.1 + half - cy, -(slot.rise + half));
    let scale = (START_SCALE, 1.0 - START_SCALE);
    let angle = (0.0, slot.angle);
    // SAFETY: setting properties on live transforms made by this module.
    unsafe {
        match curve(device, x.0, x.1, delay, travel, c) {
            Some(a) => v.translate.SetOffsetX(&a),
            None => v.translate.SetOffsetX2(curve_end(x.0, x.1, c)),
        }
        .ok();
        match curve(device, y.0, y.1, delay, travel, c) {
            Some(a) => v.translate.SetOffsetY(&a),
            None => v.translate.SetOffsetY2(curve_end(y.0, y.1, c)),
        }
        .ok();
        match curve(device, scale.0, scale.1, delay, travel, c) {
            Some(a) => {
                let _ = v.scale.SetScaleX(&a);
                v.scale.SetScaleY(&a)
            }
            None => {
                let _ = v.scale.SetScaleX2(curve_end(scale.0, scale.1, c));
                v.scale.SetScaleY2(curve_end(scale.0, scale.1, c))
            }
        }
        .ok();
        match curve(device, angle.0, angle.1, delay, travel, c) {
            Some(a) => v.rotate.SetAngle(&a),
            None => v.rotate.SetAngle2(curve_end(angle.0, angle.1, c)),
        }
        .ok();
    }
}

/// Eases item `v`'s hover growth from wherever it is now to `to`. Does
/// not commit.
fn animate_hover(device: &IDCompositionDesktopDevice, v: &mut ItemVisual, to: f32) {
    let (from, target, at) = v.hover_move;
    let travel = motion::effective_ms(HOVER_MS) as f32;
    let s = if travel == 0.0 { 1.0 } else { (at.elapsed().as_secs_f32() * 1000.0 / travel).min(1.0) };
    let now = from + (target - from) * motion::ease_out_cubic(s);
    v.hover_move = (now, to, Instant::now());
    let c = ease_coefficients(0.0, false);
    // SAFETY: setting properties on live transforms made by this module.
    unsafe {
        match curve(device, now, to - now, 0.0, travel as f64 / 1000.0, c) {
            Some(a) => {
                let _ = v.hover.SetScaleX(&a);
                let _ = v.hover.SetScaleY(&a);
            }
            None => {
                let _ = v.hover.SetScaleX2(to);
                let _ = v.hover.SetScaleY2(to);
            }
        }
    }
}

/// Fans `items` (nearest the icon first) out of the dock icon at `icon`
/// (screen coordinates), inside `work`. Opened again while it is still
/// going back with the same items, it turns round where it is.
pub(crate) fn open(icon: RECT, work: RECT, dpi: u32, mut items: Vec<StackItem>) {
    if items.is_empty() {
        return;
    }
    let Some(hwnd) = window() else { return };
    let Some(device) = device() else { return };
    // Never taller than the room above the icon: the stack closes up,
    // and past that the oldest downloads give way (the folder, last,
    // always stays). The top item's tilted plate must fit as well.
    let max_rise = (icon.top - work.top - scaled(PAD, dpi)) as f32 - top_overhang(dpi);
    let keep = fitting(items.len(), dpi, max_rise);
    if items.len() > keep {
        let folder = items.pop();
        items.truncate(keep.saturating_sub(1));
        items.extend(folder);
    }
    let slots = fan_slots(items.len(), dpi, max_rise);
    let pad = scaled(PAD, dpi);
    let cx = (icon.left + icon.right) / 2;
    // Sized to the items as tilted, not as laid out: the top plate's far
    // end climbs well above its icon and was cut off.
    let (left, top, right) = fan_bounds(&slots, dpi);
    let rect = RECT {
        left: (cx + left.floor() as i32 - pad).max(work.left),
        top: (icon.top + top.floor() as i32 - pad).max(work.top),
        right: (cx + right.ceil() as i32 + pad).min(work.right),
        bottom: icon.top,
    };
    let origin = ((cx - rect.left) as f32, (icon.top - rect.top) as f32);

    let old = FAN.with(|f| f.borrow_mut().take());
    let turning_round = old.as_ref().is_some_and(|o| {
        o.closing
            && o.rect == rect
            && o.dpi == dpi
            && o.items.len() == items.len()
            && o.items.iter().zip(&items).all(|(a, b)| a.path == b.path)
    });
    let (visuals, from) = match old {
        Some(o) if turning_round => {
            let from = o.current();
            (o.visuals, from)
        }
        old => {
            if old.is_some() {
                detach_all();
            }
            let visuals: Option<Vec<ItemVisual>> = items.iter().map(|item| make_visual(&device, item, dpi)).collect();
            let Some(visuals) = visuals else { return };
            let count = visuals.len();
            (visuals, vec![0.0; count])
        }
    };
    for (i, v) in visuals.iter().enumerate() {
        animate_item(&device, v, slots[i], origin, dpi, from[i], delay_ms(i, items.len(), false), false);
    }
    if !turning_round {
        ROOT.with(|r| {
            if let Some(root) = r.borrow().as_ref() {
                // Furthest first, so nearer items sit on top as they cross.
                for v in visuals.iter().rev() {
                    // SAFETY: attaching this module's own visuals, fresh
                    // and so not yet anyone's child.
                    unsafe {
                        let _ = root.visual().AddVisual(v.surface.visual(), false, None);
                    }
                }
            }
        });
    }
    let total = total_ms(items.len(), false);
    FAN.with(|f| {
        *f.borrow_mut() = Some(Fan {
            hwnd,
            items,
            visuals,
            slots,
            dpi,
            rect,
            origin,
            started: Instant::now(),
            closing: false,
            from,
            settled: false,
            hover: None,
        })
    });
    gpu::commit();
    // SAFETY: this module's own window.
    unsafe {
        let _ = SetWindowRgn(hwnd, HRGN::default(), false);
        let _ = KillTimer(hwnd, HIDE_TIMER);
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        SetTimer(hwnd, SETTLE_TIMER, total + TIMER_SLACK_MS, None);
    }
    super::util::force_foreground(hwnd);
    // Taking the foreground can reorder the topmost band; make sure the
    // fan is at its top, above the window that just lost the foreground
    // even if that one is always-on-top as well.
    // SAFETY: this module's own window.
    unsafe {
        let _ = SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE);
    }
}

/// Takes every item off the window's root layer.
fn detach_all() {
    ROOT.with(|r| {
        if let Some(root) = r.borrow().as_ref() {
            // SAFETY: the root visual is this module's own.
            unsafe {
                let _ = root.visual().RemoveAllVisuals();
            }
        }
    });
}

/// Sends the items back into the icon, from wherever they are.
pub(crate) fn close() {
    let Some(device) = device() else { return };
    let hwnd = FAN.with(|f| {
        let mut f = f.borrow_mut();
        let f = f.as_mut()?;
        if f.closing {
            return None;
        }
        let from = f.current();
        let lit = f.hover.take();
        f.from = from;
        f.closing = true;
        f.settled = false;
        f.started = Instant::now();
        let count = f.items.len();
        for (i, v) in f.visuals.iter_mut().enumerate() {
            animate_item(&device, v, f.slots[i], f.origin, f.dpi, f.from[i], delay_ms(i, count, true), true);
            if lit == Some(i) {
                draw_item(&v.surface, &f.items[i], f.dpi, false);
                animate_hover(&device, v, 1.0);
            }
        }
        Some((f.hwnd, total_ms(count, true)))
    });
    let Some((hwnd, total)) = hwnd else { return };
    CLOSED_AT.with(|c| c.set(Some(Instant::now())));
    gpu::commit();
    super::tooltips::update(hwnd, "");
    // SAFETY: this module's own window.
    unsafe {
        // The items leave the shapes they rested in on the way back.
        let _ = SetWindowRgn(hwnd, HRGN::default(), true);
        let _ = KillTimer(hwnd, SETTLE_TIMER);
        SetTimer(hwnd, HIDE_TIMER, total + TIMER_SLACK_MS, None);
    }
}

pub(super) fn dismiss_on(screen: RECT) {
    let local = FAN.with(|slot| slot.borrow().as_ref().is_some_and(|fan| {
        super::fullscreen::contains(screen, windows::Win32::Foundation::POINT {
            x: (fan.rect.left + fan.rect.right) / 2, y: (fan.rect.top + fan.rect.bottom) / 2,
        })
    }));
    if local { close(); }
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

/// The corners of an item's icon and plate with its icon centred on
/// `(rx, ry)`, tilted by `angle` about that centre as the compositor
/// tilts it, grown by `grow` all round.
fn outline(dpi: u32, (rx, ry): (f32, f32), angle: f32, grow: f32) -> [(f32, f32); 4] {
    let (icon, label) = item_rects(dpi, rx, ry);
    let (l, t, r, b) = (label.left - grow, icon.top - grow, icon.right + grow, icon.bottom + grow);
    let (sin, cos) = angle.to_radians().sin_cos();
    [(l, t), (r, t), (r, b), (l, b)].map(|(x, y)| {
        let (dx, dy) = (x - rx, y - ry);
        (rx + dx * cos - dy * sin, ry + dx * sin + dy * cos)
    })
}

/// The corners of item `i`'s icon and plate at rest, tilted as it rests,
/// grown by `grow` all round.
fn resting_outline(f: &Fan, i: usize, grow: f32) -> [(f32, f32); 4] {
    let slot = f.slots[i];
    outline(f.dpi, (f.origin.0 + slot.dx, f.origin.1 - slot.rise), slot.angle, grow)
}

/// How far a hovered item reaches past its resting outline, which is
/// furthest at the plate's far end.
fn hover_grow(dpi: u32) -> f32 {
    scaled(LABEL_W + LABEL_GAP + ICON, dpi) as f32 * (HOVER_SCALE - 1.0) + scaled(4, dpi) as f32
}

/// How far above its icon's centre the most tilted item reaches. The
/// plate swings up as the item tilts, its far end well above the icon.
fn top_overhang(dpi: u32) -> f32 {
    outline(dpi, (0.0, 0.0), MAX_TILT_DEG, hover_grow(dpi)).iter().fold(0.0, |m, p| m.max(-p.1))
}

/// The box every item at `slots` covers at rest, hovered or not, as
/// `(left, top, right)` relative to the top-centre of the dock icon.
fn fan_bounds(slots: &[Slot], dpi: u32) -> (f32, f32, f32) {
    let grow = hover_grow(dpi);
    let mut b = (0.0f32, 0.0f32, 0.0f32);
    for slot in slots {
        for (x, y) in outline(dpi, (slot.dx, -slot.rise), slot.angle, grow) {
            b = (b.0.min(x), b.1.min(y), b.2.max(x));
        }
    }
    b
}

/// The items have arrived: they take the pointer, and the window shrinks
/// to their shapes so the space between them is click-through.
fn on_settled(hwnd: HWND) {
    let region = FAN.with(|f| {
        let mut f = f.borrow_mut();
        let f = f.as_mut()?;
        if f.closing {
            return None;
        }
        f.settled = true;
        let grow = hover_grow(f.dpi);
        // SAFETY: GDI regions made and combined here; `all` goes to the
        // window, which owns it from then on, and the rest are deleted.
        unsafe {
            let all = CreateRectRgn(0, 0, 0, 0);
            for i in 0..f.items.len() {
                let points = resting_outline(f, i, grow).map(|(x, y)| POINT { x: x.round() as i32, y: y.round() as i32 });
                let one = CreatePolygonRgn(&points, WINDING);
                let _ = CombineRgn(all, all, one, RGN_OR);
                let _ = DeleteObject(one);
            }
            Some(all)
        }
    });
    let Some(region) = region else { return };
    // SAFETY: this module's own window; the region passes to it.
    unsafe {
        let _ = SetWindowRgn(hwnd, region, true);
    }
    // The pointer may already be resting on an item.
    let mut pt = POINT::default();
    // SAFETY: plain queries into a live local.
    unsafe {
        let _ = GetCursorPos(&mut pt);
        let _ = ScreenToClient(hwnd, &mut pt);
    }
    set_hover(hwnd, pt.x, pt.y);
}

/// The items are back in the icon: the window goes away.
fn on_gone(hwnd: HWND) {
    let gone = FAN.with(|f| {
        let mut f = f.borrow_mut();
        if f.as_ref().is_some_and(|f| f.closing) {
            *f = None;
            true
        } else {
            false
        }
    });
    if !gone {
        return;
    }
    detach_all();
    gpu::commit();
    // SAFETY: this module's own window.
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

/// The item under window-local `(x, y)`, once the fan has settled.
fn hit(f: &Fan, x: i32, y: i32) -> Option<usize> {
    if !f.settled {
        return None;
    }
    let (x, y) = (x as f32, y as f32);
    (0..f.items.len()).find(|&i| {
        // Into the item's own, untilted frame.
        let slot = f.slots[i];
        let (rx, ry) = (f.origin.0 + slot.dx, f.origin.1 - slot.rise);
        let (sin, cos) = slot.angle.to_radians().sin_cos();
        let (dx, dy) = (x - rx, y - ry);
        let (ux, uy) = (rx + dx * cos + dy * sin, ry - dx * sin + dy * cos);
        let (icon, label) = item_rects(f.dpi, rx, ry);
        let inside = |r: D2D_RECT_F| ux >= r.left && ux < r.right && uy >= r.top && uy < r.bottom;
        inside(icon) || inside(label)
    })
}

/// Lights the item under window-local `(x, y)`, if that changed.
fn set_hover(hwnd: HWND, x: i32, y: i32) {
    let Some(device) = device() else { return };
    let tip = FAN.with(|f| {
        let mut f = f.borrow_mut();
        let f = f.as_mut()?;
        let over = hit(f, x, y);
        let before = std::mem::replace(&mut f.hover, over);
        if before == over {
            return None;
        }
        for (i, lit) in [(before, false), (over, true)].into_iter().filter_map(|(i, lit)| Some((i?, lit))) {
            let Some(v) = f.visuals.get_mut(i) else { continue };
            draw_item(&v.surface, &f.items[i], f.dpi, lit);
            animate_hover(&device, v, if lit { HOVER_SCALE } else { 1.0 });
        }
        Some(over.and_then(|i| f.items.get(i)).map(|item| item.label.clone()).unwrap_or_default())
    });
    if let Some(tip) = tip {
        gpu::commit();
        super::tooltips::update(hwnd, &tip);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let point = || ((lparam.0 & 0xFFFF) as i16 as i32, ((lparam.0 >> 16) & 0xFFFF) as i16 as i32);
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            // Everything shown is composition content; there is nothing
            // to paint, only the update region to validate.
            let mut ps = windows::Win32::Graphics::Gdi::PAINTSTRUCT::default();
            let _ = windows::Win32::Graphics::Gdi::BeginPaint(hwnd, &mut ps);
            let _ = windows::Win32::Graphics::Gdi::EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_SETCURSOR if (lparam.0 & 0xFFFF) as u32 == HTCLIENT => {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = ScreenToClient(hwnd, &mut pt);
            let over = FAN.with(|f| f.borrow().as_ref().and_then(|f| hit(f, pt.x, pt.y))).is_some();
            if let Ok(cursor) = LoadCursorW(None, if over { IDC_HAND } else { IDC_ARROW }) {
                SetCursor(cursor);
            }
            LRESULT(1)
        }
        WM_MOUSEMOVE => {
            let (x, y) = point();
            set_hover(hwnd, x, y);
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
            set_hover(hwnd, i32::MIN / 2, i32::MIN / 2);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = point();
            let path = FAN.with(|f| {
                let f = f.borrow();
                let f = f.as_ref()?;
                Some(f.items.get(hit(f, x, y)?)?.path.clone())
            });
            // A click on an item opens it; a click anywhere else on the
            // fan (only possible before it settles) just sends it back.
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
        WM_TIMER if wparam.0 == SETTLE_TIMER => {
            let _ = KillTimer(hwnd, SETTLE_TIMER);
            on_settled(hwnd);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == HIDE_TIMER => {
            let _ = KillTimer(hwnd, HIDE_TIMER);
            on_gone(hwnd);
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
        let slots = fan_slots(6, 96, f32::MAX);
        assert_eq!(slots.len(), 6);
        assert_eq!(slots[0].dx, 0.0, "the first item rises straight above the icon");
        for pair in slots.windows(2) {
            assert!(pair[1].rise > pair[0].rise, "each item sits above the last");
            assert!(pair[1].dx >= pair[0].dx, "and further right: the fan bends");
            assert!(pair[1].angle >= pair[0].angle, "and tilts a little more");
        }
        assert!(slots[5].angle <= MAX_TILT_DEG);
        assert_eq!(slots[1].rise - slots[0].rise, STEP as f32, "with room, the full spacing");
    }

    #[test]
    fn a_short_screen_closes_the_stack_up_instead_of_cutting_it_off() {
        let room = 400.0;
        let slots = fan_slots(fitting(11, 96, room), 96, room);
        let top = slots.last().unwrap().rise;
        assert!(top <= room, "the top item's centre ({top}) stays inside the room ({room})");
        assert!(slots[1].rise - slots[0].rise >= ICON as f32, "items never overlap");
    }

    #[test]
    fn the_top_items_tilted_plate_is_inside_the_window() {
        for dpi in [96, 144, 192] {
            let slots = fan_slots(6, dpi, f32::MAX);
            let (left, top, right) = fan_bounds(&slots, dpi);
            let last = *slots.last().unwrap();
            let plate_tip = outline(dpi, (last.dx, -last.rise), last.angle, 0.0)[0];
            assert!(plate_tip.1 >= top && plate_tip.0 >= left, "the plate's far end ({plate_tip:?}) is inside");
            assert!(
                -plate_tip.1 > last.rise + scaled(ICON / 2, dpi) as f32 + scaled(PAD, dpi) as f32,
                "and it does climb past the icon's top and the padding, which is what was cut off"
            );
            assert!(right >= last.dx + scaled(ICON / 2, dpi) as f32);
        }
    }

    #[test]
    fn a_tilted_top_item_still_fits_on_a_short_screen() {
        let dpi = 96;
        let room = 400.0;
        let max_rise = room - scaled(PAD, dpi) as f32 - top_overhang(dpi);
        let slots = fan_slots(fitting(11, dpi, max_rise), dpi, max_rise);
        let (_, top, _) = fan_bounds(&slots, dpi);
        assert!(-top + scaled(PAD, dpi) as f32 <= room + 0.5, "the fan ({}) fits the room ({room})", -top);
    }

    #[test]
    fn only_what_fits_is_shown() {
        assert_eq!(fitting(11, 96, f32::MAX), 11);
        assert!(fitting(11, 96, 300.0) < 11);
        assert_eq!(fitting(11, 96, 0.0), 1, "the folder at least");
    }

    #[test]
    fn items_come_out_one_after_another_and_go_back_top_first() {
        // Opening, the nearest item leads; closing, the furthest goes first.
        assert!(item_progress(10.0, 0, 6, false) > item_progress(10.0, 3, 6, false));
        assert!(item_progress(10.0, 5, 6, true) > item_progress(10.0, 0, 6, true));
        assert_eq!(item_progress(10_000.0, 5, 6, false), 1.0);
    }

    #[test]
    fn the_whole_fan_is_quick() {
        assert!(total_ms(11, false) <= 340, "out in {}ms", total_ms(11, false));
        assert!(total_ms(11, true) <= 250, "back in {}ms", total_ms(11, true));
    }

    #[test]
    fn the_eases_start_where_the_item_is_and_end_where_it_goes() {
        for from in [0.0, 0.3, 1.0] {
            assert!((ease(from, 0.0, false) - from).abs() < 1e-6);
            assert!((ease(from, 1.0, false) - 1.0).abs() < 1e-6, "out ends at rest");
            assert!((ease(from, 0.0, true) - from).abs() < 1e-6);
            assert!(ease(from, 1.0, true).abs() < 1e-6, "back ends in the icon");
        }
        // Out matches the shell's ease-out cubic exactly.
        assert!((ease(0.0, 0.4, false) - motion::ease_out_cubic(0.4)).abs() < 1e-6);
    }
}
