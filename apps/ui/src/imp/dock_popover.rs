//! The panel that opens above a dock icon: the previews of an app's
//! windows, or a stack of folders and files.
//!
//! One window serves both docks. The Activities dash and the desktop dock
//! each hand it an icon rect in screen coordinates and what to show; it
//! sizes itself, sits centred above the icon, clamped inside the work
//! area, and rises into place.
//!
//! It closes the way the other flyouts do. Opened by a click, it takes
//! the foreground, so a click anywhere else deactivates it and that
//! closes it; Esc closes it too. Opened by resting the pointer on an
//! icon, it must not steal focus from the window being worked in, so it
//! shows without activating and closes shortly after the pointer has
//! left both the icon and the panel.
//!
//! Like `tray_overflow`, it keeps its own window class and state rather
//! than going through the shell's shared window procedure and `STATE`:
//! nothing here needs them, and staying out keeps the popover clear of
//! that borrow.

use std::cell::RefCell;
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::{DT_CENTER, DRAW_TEXT_FORMAT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetCursorPos, GetForegroundWindow, IsIconic, IsWindow, KillTimer, LoadCursorW,
    PostMessageW, RegisterClassW, SetForegroundWindow, SetTimer, SetWindowPos, ShowWindow, HWND_TOPMOST, IDC_ARROW,
    SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, SW_RESTORE, SW_SHOWNORMAL, WA_INACTIVE, WM_ACTIVATE, WM_CLOSE,
    WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_TIMER, WNDCLASSW, WS_EX_NOREDIRECTIONBITMAP,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use super::app_icons::AppIcon;
use super::canvas::{Canvas, D2DCanvas};
use super::design::motion::{self, FAST_MS};
use super::gpu::{self, GpuSurface};
use super::state::scaled;

/// Not in the `windows` crate's `WindowsAndMessaging` module.
const WM_MOUSELEAVE: u32 = 0x02A3;
/// Posted to the panel to close it from code that may be holding the
/// shell's `STATE` borrow: hiding an active window activates another,
/// whose window procedure borrows `STATE` again.
const WM_POPOVER_CLOSE: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 1;

/// Frames of the opening rise, and of the hover glows.
const ANIM_TIMER: usize = 1;
/// Checks whether the pointer has left a hover-opened panel.
const HOVER_TIMER: usize = 2;
const HOVER_POLL_MS: u32 = 100;
/// How long the pointer may be away from icon and panel before a
/// hover-opened panel closes.
const HOVER_GRACE: Duration = Duration::from_millis(300);

/// 96-DPI metrics.
const PAD: i32 = 10;
const GAP: i32 = 8;
/// Gap between the icon's top and the panel's bottom.
const ANCHOR_GAP: i32 = 12;
/// Closest the panel comes to the work area's edges.
const EDGE_MARGIN: i32 = 8;
const RADIUS: i32 = 12;
const PREVIEW_W: i32 = 200;
const PREVIEW_H: i32 = 124;
const CARD_INSET: i32 = 6;
/// Title line plus the workspace line under the preview.
const CARD_TEXT_H: i32 = 38;
const CLOSE_SIZE: i32 = 22;
const LIST_W: i32 = 260;
const ROW_H: i32 = 40;
const ROW_ICON: i32 = 28;
const TILE: i32 = 96;
const TILE_ICON: i32 = 48;
const GRID_COLUMNS: usize = 4;
/// A stack longer than this is shown as a grid rather than a list.
const LIST_MAX: usize = 8;
/// How far the panel and stack items rise as they appear.
const RISE: i32 = 12;
/// Delay between successive stack items starting to rise.
const STAGGER_MS: u32 = 25;

/// Panel fill over the Acrylic backdrop, and without one.
const FILL_ALPHA_BACKDROP: f32 = 0.55;
const FILL_ALPHA_PLAIN: f32 = 0.94;

/// One window in the picker.
#[derive(Clone)]
pub(crate) struct PickerItem {
    pub(crate) hwnd: isize,
    pub(crate) title: String,
    /// Which workspace it is on, for windows not on the current one.
    pub(crate) workspace_label: Option<String>,
    pub(crate) icon: Option<Rc<AppIcon>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum StackKind {
    Explorer,
    Downloads,
}

/// One folder or file in a stack.
#[derive(Clone)]
pub(crate) struct StackItem {
    pub(crate) label: String,
    pub(crate) path: PathBuf,
    pub(crate) icon: Option<Rc<AppIcon>>,
}

#[derive(Clone)]
pub(crate) enum PopoverContent {
    Windows(Vec<PickerItem>),
    Stack { kind: StackKind, items: Vec<StackItem> },
}

/// Which dock the panel hangs from, so that dock going away closes it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum PopoverAnchor {
    DesktopDock,
    Dash { monitor: String },
}

/// Where the panel goes: centred above `icon`, `gap` clear of it, kept
/// `margin` inside `work`. A panel taller than the room above the icon
/// is pushed down to stay on screen rather than cut off.
pub(crate) fn popover_rect(icon: RECT, size: (i32, i32), work: RECT, gap: i32, margin: i32) -> RECT {
    let (w, h) = size;
    let centre = (icon.left + icon.right) / 2;
    let left = (centre - w / 2).clamp(work.left + margin, (work.right - margin - w).max(work.left + margin));
    let top = (icon.top - gap - h).max(work.top + margin);
    RECT { left, top, right: left + w, bottom: top + h }
}

/// Clears `current` if it is `gone`; whether it was.
pub(crate) fn anchor_gone(current: &mut Option<PopoverAnchor>, gone: &PopoverAnchor) -> bool {
    if current.as_ref() == Some(gone) {
        *current = None;
        true
    } else {
        false
    }
}

/// The picker's size and each card's rect, wrapping to more rows when
/// the cards would not fit in `max_width`.
pub(crate) fn picker_layout(count: usize, dpi: u32, max_width: i32) -> ((i32, i32), Vec<RECT>) {
    let (pad, gap) = (scaled(PAD, dpi), scaled(GAP, dpi));
    let card_w = scaled(PREVIEW_W + 2 * CARD_INSET, dpi);
    let card_h = scaled(CARD_INSET + PREVIEW_H + CARD_TEXT_H, dpi);
    let fit = ((max_width - 2 * pad + gap) / (card_w + gap)).max(1) as usize;
    let columns = count.clamp(1, fit);
    let rows = count.div_ceil(columns).max(1);
    let rects = (0..count)
        .map(|i| {
            let (c, r) = ((i % columns) as i32, (i / columns) as i32);
            let left = pad + c * (card_w + gap);
            let top = pad + r * (card_h + gap);
            RECT { left, top, right: left + card_w, bottom: top + card_h }
        })
        .collect();
    let size = (
        2 * pad + columns as i32 * card_w + (columns as i32 - 1) * gap,
        2 * pad + rows as i32 * card_h + (rows as i32 - 1) * gap,
    );
    (size, rects)
}

/// Where a picker card shows its window.
pub(crate) fn preview_rect(card: RECT, dpi: u32) -> RECT {
    let inset = scaled(CARD_INSET, dpi);
    RECT {
        left: card.left + inset,
        top: card.top + inset,
        right: card.right - inset,
        bottom: card.top + inset + scaled(PREVIEW_H, dpi),
    }
}

/// A picker card's close button, in its top-right corner.
fn close_rect(card: RECT, dpi: u32) -> RECT {
    let size = scaled(CLOSE_SIZE, dpi);
    let inset = scaled(CARD_INSET + 4, dpi);
    RECT { left: card.right - inset - size, top: card.top + inset, right: card.right - inset, bottom: card.top + inset + size }
}

/// The stack's size and each item's rect: a list for a few items, a
/// grid of tiles for more.
pub(crate) fn stack_layout(count: usize, dpi: u32) -> ((i32, i32), Vec<RECT>) {
    let pad = scaled(PAD, dpi);
    if count <= LIST_MAX {
        let (w, h) = (scaled(LIST_W, dpi), scaled(ROW_H, dpi));
        let rects = (0..count)
            .map(|i| RECT { left: pad, top: pad + i as i32 * h, right: pad + w, bottom: pad + (i as i32 + 1) * h })
            .collect();
        return ((w + 2 * pad, count.max(1) as i32 * h + 2 * pad), rects);
    }
    let tile = scaled(TILE, dpi);
    let rows = count.div_ceil(GRID_COLUMNS) as i32;
    let rects = (0..count)
        .map(|i| {
            let (c, r) = ((i % GRID_COLUMNS) as i32, (i / GRID_COLUMNS) as i32);
            RECT { left: pad + c * tile, top: pad + r * tile, right: pad + (c + 1) * tile, bottom: pad + (r + 1) * tile }
        })
        .collect();
    ((GRID_COLUMNS as i32 * tile + 2 * pad, rows * tile + 2 * pad), rects)
}

/// What the pointer is over.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hit {
    Item(usize),
    Close(usize),
}

struct Popover {
    hwnd: HWND,
    gpu: Option<GpuSurface>,
    /// Whether DWM accepted the Acrylic backdrop, which decides how
    /// opaque the panel's own fill is.
    backdrop: bool,
    anchor: Option<PopoverAnchor>,
    icon: RECT,
    content: PopoverContent,
    dpi: u32,
    size: (i32, i32),
    rects: Vec<RECT>,
    /// Final top-left on screen.
    pos: (i32, i32),
    opened_at: Instant,
    by_hover: bool,
    /// When the pointer was last over the icon or the panel.
    last_inside: Instant,
    hover: Option<Hit>,
    glows: Vec<(Hit, f32)>,
    /// The window that had the foreground before a click-opened panel
    /// took it: given back when the panel is dismissed with Esc.
    return_focus: Option<isize>,
    /// Set while the panel itself is handing focus to a picked window,
    /// so the deactivation that follows does not try to restore focus.
    shown: bool,
}

thread_local! {
    static POPOVER: RefCell<Option<Popover>> = const { RefCell::new(None) };
}

fn window() -> Option<(HWND, bool)> {
    let existing = POPOVER.with(|p| p.borrow().as_ref().map(|p| (p.hwnd, p.backdrop)));
    if existing.is_some() {
        return existing;
    }
    // SAFETY: registers a class and creates a hidden pop-up owned by this
    // thread; every pointer passed is a static or a live local.
    unsafe {
        let module = GetModuleHandleW(None).ok()?;
        let hinstance = windows::Win32::Foundation::HINSTANCE(module.0);
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance,
            lpszClassName: w!("GroveShellDockPopover"),
            hCursor: LoadCursorW(None, IDC_ARROW).ok()?,
            ..Default::default()
        };
        RegisterClassW(&class);
        // No redirection bitmap, so what the panel leaves clear shows
        // the Acrylic backdrop rather than an opaque GDI surface. Only on
        // the composition path; without it the panel would be invisible.
        let ex = if gpu::is_enabled() {
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOREDIRECTIONBITMAP
        } else {
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST
        };
        let hwnd = CreateWindowExW(
            ex,
            w!("GroveShellDockPopover"),
            w!("Dock"),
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
        let backdrop = super::design::material::apply(hwnd, super::design::material::Surface::Flyout);
        Some((hwnd, backdrop))
    }
}

/// Opens the panel above `icon` (screen coordinates) on the monitor whose
/// work area is `work`, replacing whatever it showed before.
pub(crate) fn open(anchor: PopoverAnchor, icon: RECT, work: RECT, dpi: u32, content: PopoverContent, by_hover: bool) {
    let Some((hwnd, backdrop)) = window() else { return };
    let (size, rects) = match &content {
        PopoverContent::Windows(items) => {
            picker_layout(items.len(), dpi, work.right - work.left - 2 * scaled(EDGE_MARGIN, dpi))
        }
        PopoverContent::Stack { items, .. } => stack_layout(items.len(), dpi),
    };
    let rect = popover_rect(icon, size, work, scaled(ANCHOR_GAP, dpi), scaled(EDGE_MARGIN, dpi));
    // SAFETY: a plain query.
    let foreground = unsafe { GetForegroundWindow() };

    let old_gpu = POPOVER.with(|p| p.borrow_mut().take()).and_then(|old| {
        if old.size == size {
            old.gpu
        } else {
            None
        }
    });
    let now = Instant::now();
    // The surface goes before a new one is made: a window holds one
    // composition target at a time.
    let gpu = old_gpu.or_else(|| gpu::create_surface(hwnd, size.0, size.1));
    POPOVER.with(|p| {
        *p.borrow_mut() = Some(Popover {
            hwnd,
            gpu,
            backdrop,
            anchor: Some(anchor),
            icon,
            content,
            dpi,
            size,
            rects,
            pos: (rect.left, rect.top),
            opened_at: now,
            by_hover,
            last_inside: now,
            hover: None,
            glows: Vec::new(),
            return_focus: (foreground != hwnd && !foreground.is_invalid()).then_some(foreground.0 as isize),
            shown: true,
        })
    });

    let rise = if motion::effective_ms(FAST_MS) == 0 { 0 } else { scaled(RISE, dpi) };
    // SAFETY: `hwnd` is this module's own window.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            rect.left,
            rect.top + rise,
            size.0,
            size.1,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        SetTimer(hwnd, ANIM_TIMER, motion::FRAME_INTERVAL_MS, None);
        if by_hover {
            SetTimer(hwnd, HOVER_TIMER, HOVER_POLL_MS, None);
        }
    }
    paint();
    if !by_hover {
        super::util::force_foreground(hwnd);
    }
}

/// Closes the panel if it is open.
pub(crate) fn close() {
    let hwnd = POPOVER.with(|p| {
        let mut p = p.borrow_mut();
        let p = p.as_mut()?;
        if !p.shown {
            return None;
        }
        p.shown = false;
        p.anchor = None;
        p.glows.clear();
        p.hover = None;
        Some(p.hwnd)
    });
    if let Some(hwnd) = hwnd {
        // SAFETY: this module's own window; killing a timer that is not
        // set is a documented no-op.
        unsafe {
            let _ = KillTimer(hwnd, ANIM_TIMER);
            let _ = KillTimer(hwnd, HOVER_TIMER);
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

pub(crate) fn is_open() -> bool {
    POPOVER.with(|p| p.borrow().as_ref().is_some_and(|p| p.shown))
}

pub(crate) fn is_open_for(anchor: &PopoverAnchor) -> bool {
    POPOVER.with(|p| p.borrow().as_ref().is_some_and(|p| p.shown && p.anchor.as_ref() == Some(anchor)))
}

/// The dock `anchor` names has gone (destroyed, or the overview closed):
/// a panel hanging from it closes. Safe to call while holding `STATE`.
pub(crate) fn on_anchor_gone(anchor: &PopoverAnchor) {
    let hwnd = POPOVER.with(|p| {
        let mut p = p.borrow_mut();
        let p = p.as_mut()?;
        anchor_gone(&mut p.anchor, anchor).then_some(p.hwnd)
    });
    if let Some(hwnd) = hwnd {
        // SAFETY: posting to this module's own window.
        unsafe {
            let _ = PostMessageW(hwnd, WM_POPOVER_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

fn contains(r: RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn hit(p: &Popover, x: i32, y: i32) -> Option<Hit> {
    let index = p.rects.iter().position(|r| contains(*r, x, y))?;
    if matches!(p.content, PopoverContent::Windows(_)) && contains(close_rect(p.rects[index], p.dpi), x, y) {
        return Some(Hit::Close(index));
    }
    Some(Hit::Item(index))
}

/// How far along the opening rise is, 0..1, `delay` after opening.
fn rise_progress(opened_at: Instant, delay: u32) -> f32 {
    let duration = motion::effective_ms(FAST_MS);
    if duration == 0 {
        return 1.0;
    }
    let elapsed = opened_at.elapsed().as_millis() as f32 - motion::effective_ms(delay) as f32;
    (elapsed / duration as f32).clamp(0.0, 1.0)
}

fn d2d(r: RECT) -> D2D_RECT_F {
    D2D_RECT_F { left: r.left as f32, top: r.top as f32, right: r.right as f32, bottom: r.bottom as f32 }
}

fn offset(r: RECT, dy: i32) -> RECT {
    RECT { top: r.top + dy, bottom: r.bottom + dy, ..r }
}

fn paint() {
    POPOVER.with(|p| {
        let p = p.borrow();
        let Some(p) = p.as_ref() else { return };
        let Some(surface) = p.gpu.as_ref() else { return };
        let dpi = p.dpi;
        gpu::redraw(surface, |ctx| {
            gpu::clear_transparent(ctx);
            let full = RECT { left: 0, top: 0, right: p.size.0, bottom: p.size.1 };
            let alpha = if p.backdrop { FILL_ALPHA_BACKDROP } else { FILL_ALPHA_PLAIN };
            gpu::fill_rounded_rect_alpha(
                ctx,
                d2d(full),
                scaled(RADIUS, dpi) as f32,
                super::design::color::surface_raised(),
                alpha,
            );
            let mut c = D2DCanvas::new(ctx, dpi);
            let radius = scaled(super::design::metrics::RADIUS_CHIP, dpi);
            match &p.content {
                PopoverContent::Windows(items) => {
                    for (i, (item, card)) in items.iter().zip(&p.rects).enumerate() {
                        let glow = groveshell_ui_kit::hover::ease(&p.glows, Hit::Item(i)).max(groveshell_ui_kit::hover::ease(&p.glows, Hit::Close(i)));
                        groveshell_ui_kit::hover::wash(&mut c, *card, radius, super::design::color::surface_raised(), glow);
                        let preview = preview_rect(*card, dpi);
                        c.fill_round_rect(preview, radius, COLORREF(super::design::color::surface_overlay()));
                        // The app's icon stands in under the live preview,
                        // and is all there is for a window DWM cannot show.
                        if let Some(icon) = &item.icon {
                            let size = scaled(48, dpi);
                            let cx = (preview.left + preview.right) / 2;
                            let cy = (preview.top + preview.bottom) / 2;
                            icon.draw(
                                ctx,
                                d2d(RECT { left: cx - size / 2, top: cy - size / 2, right: cx + size / 2, bottom: cy + size / 2 }),
                            );
                        }
                        let inset = scaled(CARD_INSET, dpi);
                        let line = scaled(CARD_TEXT_H / 2, dpi);
                        let title = RECT { left: card.left + inset, top: preview.bottom + scaled(2, dpi), right: card.right - inset, bottom: preview.bottom + scaled(2, dpi) + line };
                        c.set_font_size(super::design::typography::BODY_PX);
                        c.set_text_color(COLORREF(super::design::color::text()));
                        c.text(title, &item.title, DRAW_TEXT_FORMAT(0));
                        if let Some(label) = &item.workspace_label {
                            c.set_font_size(super::design::typography::CAPTION_PX);
                            c.set_text_color(COLORREF(super::design::color::text_muted()));
                            c.text(offset(title, line), label, DRAW_TEXT_FORMAT(0));
                        }
                        if glow > 0.0 {
                            let close = close_rect(*card, dpi);
                            let lit = groveshell_ui_kit::hover::ease(&p.glows, Hit::Close(i));
                            c.fill_ellipse(close, COLORREF(if lit > 0.5 { 0x002B_11C4 } else { super::design::color::surface_base() }));
                            c.set_font_size(super::design::typography::CAPTION_PX);
                            c.set_text_color(COLORREF(super::design::color::text()));
                            c.glyph(close, "\u{E711}");
                        }
                    }
                }
                PopoverContent::Stack { items, .. } => {
                    let grid = items.len() > LIST_MAX;
                    for (i, (item, cell)) in items.iter().zip(&p.rects).enumerate() {
                        // The fan: each item rises a beat after the one
                        // below it, starting from the icon end.
                        let order = (items.len() - 1 - i) as u32;
                        let t = motion::ease_out_cubic(rise_progress(p.opened_at, order * STAGGER_MS));
                        let cell = offset(*cell, ((1.0 - t) * scaled(RISE, dpi) as f32).round() as i32);
                        groveshell_ui_kit::hover::wash(&mut c, cell, radius, super::design::color::surface_raised(), groveshell_ui_kit::hover::ease(&p.glows, Hit::Item(i)));
                        c.set_text_color(COLORREF(super::design::color::text()));
                        if grid {
                            let size = scaled(TILE_ICON, dpi);
                            let cx = (cell.left + cell.right) / 2;
                            let top = cell.top + scaled(10, dpi);
                            if let Some(icon) = &item.icon {
                                icon.draw(ctx, d2d(RECT { left: cx - size / 2, top, right: cx + size / 2, bottom: top + size }));
                            }
                            c.set_font_size(super::design::typography::CAPTION_PX);
                            let label = RECT { left: cell.left + scaled(4, dpi), top: top + size + scaled(4, dpi), right: cell.right - scaled(4, dpi), bottom: cell.bottom - scaled(4, dpi) };
                            c.text(label, &item.label, DT_CENTER);
                        } else {
                            let size = scaled(ROW_ICON, dpi);
                            let left = cell.left + scaled(8, dpi);
                            let top = (cell.top + cell.bottom - size) / 2;
                            if let Some(icon) = &item.icon {
                                icon.draw(ctx, d2d(RECT { left, top, right: left + size, bottom: top + size }));
                            }
                            c.set_font_size(super::design::typography::BODY_PX);
                            let label = RECT { left: left + size + scaled(10, dpi), right: cell.right - scaled(8, dpi), ..cell };
                            c.text(label, &item.label, DRAW_TEXT_FORMAT(0));
                        }
                    }
                }
            }
        });
    });
}

/// One frame: the window's rise and the hover glows. Stops the timer
/// once nothing is moving.
fn on_frame(hwnd: HWND) {
    let step = POPOVER.with(|p| {
        let mut p = p.borrow_mut();
        let p = p.as_mut()?;
        let t = motion::ease_out_cubic(rise_progress(p.opened_at, 0));
        let dy = ((1.0 - t) * scaled(RISE, p.dpi) as f32).round() as i32;
        let glows_moved = groveshell_ui_kit::hover::step_glows(&mut p.glows, p.hover, groveshell_ui_kit::hover::frame_step());
        let stack_len = match &p.content {
            PopoverContent::Stack { items, .. } => items.len() as u32,
            PopoverContent::Windows(_) => 0,
        };
        let rising = rise_progress(p.opened_at, stack_len.saturating_sub(1) * STAGGER_MS) < 1.0;
        Some((p.pos, dy, rising || glows_moved))
    });
    let Some(((x, y), dy, busy)) = step else { return };
    // SAFETY: this module's own window.
    unsafe {
        let _ = SetWindowPos(hwnd, HWND_TOPMOST, x, y + dy, 0, 0, SWP_NOACTIVATE | windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE);
    }
    paint();
    if !busy && dy == 0 {
        // SAFETY: this module's own window.
        unsafe {
            let _ = KillTimer(hwnd, ANIM_TIMER);
        }
    }
}

fn ensure_frames(hwnd: HWND) {
    // SAFETY: this module's own window; re-arming a set timer just resets it.
    unsafe {
        SetTimer(hwnd, ANIM_TIMER, motion::FRAME_INTERVAL_MS, None);
    }
}

/// A hover-opened panel closes once the pointer has been away from both
/// the icon and the panel for a moment.
fn on_hover_poll() {
    let mut pt = POINT::default();
    // SAFETY: a plain query into a live local.
    let _ = unsafe { GetCursorPos(&mut pt) };
    let expired = POPOVER.with(|p| {
        let mut p = p.borrow_mut();
        let Some(p) = p.as_mut() else { return false };
        if !p.by_hover || !p.shown {
            return false;
        }
        let panel = RECT { left: p.pos.0, top: p.pos.1, right: p.pos.0 + p.size.0, bottom: p.pos.1 + p.size.1 };
        // The strip between icon and panel counts as inside, so moving
        // from one to the other never closes it.
        let bridge = RECT { left: p.icon.left.min(panel.left), top: panel.bottom, right: p.icon.right.max(panel.right), bottom: p.icon.top };
        if contains(panel, pt.x, pt.y) || contains(p.icon, pt.x, pt.y) || contains(bridge, pt.x, pt.y) {
            p.last_inside = Instant::now();
            false
        } else {
            p.last_inside.elapsed() >= HOVER_GRACE
        }
    });
    if expired {
        close();
    }
}

/// What a click on the panel asks for, worked out under the borrow and
/// carried out after it, since every one of these re-enters window
/// procedures.
enum Action {
    Pick(isize),
    CloseWindow(isize),
    Open(PathBuf),
}

fn on_click(x: i32, y: i32) {
    let action = POPOVER.with(|p| {
        let p = p.borrow();
        let p = p.as_ref()?;
        match (hit(p, x, y)?, &p.content) {
            (Hit::Item(i), PopoverContent::Windows(items)) => Some(Action::Pick(items.get(i)?.hwnd)),
            (Hit::Close(i), PopoverContent::Windows(items)) => Some(Action::CloseWindow(items.get(i)?.hwnd)),
            (Hit::Item(i), PopoverContent::Stack { items, .. }) => Some(Action::Open(items.get(i)?.path.clone())),
            (Hit::Close(_), PopoverContent::Stack { .. }) => None,
        }
    });
    match action {
        Some(Action::Pick(hwnd)) => {
            close();
            pick_window(hwnd);
        }
        Some(Action::CloseWindow(hwnd)) => {
            // SAFETY: asking a window to close is what its own close
            // button does; it may decline (an unsaved document).
            unsafe {
                let _ = PostMessageW(HWND(hwnd as *mut c_void), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        Some(Action::Open(path)) => {
            close();
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
            // SAFETY: `wide` is nul-terminated and outlives the call.
            unsafe {
                let _ = ShellExecuteW(None, w!("open"), PCWSTR(wide.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
            }
        }
        None => {}
    }
}

/// Brings a picked window forward.
fn pick_window(hwnd: isize) {
    let h = HWND(hwnd as *mut c_void);
    // SAFETY: plain calls on a window handle that may have closed, which
    // they tolerate.
    unsafe {
        if !IsWindow(h).as_bool() {
            return;
        }
        if IsIconic(h).as_bool() {
            let _ = ShowWindow(h, SW_RESTORE);
        }
        let _ = SetForegroundWindow(h);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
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
            let (x, y) = ((lparam.0 & 0xFFFF) as i16 as i32, ((lparam.0 >> 16) & 0xFFFF) as i16 as i32);
            let changed = POPOVER.with(|p| {
                let mut p = p.borrow_mut();
                let p = p.as_mut()?;
                let over = hit(p, x, y);
                Some(std::mem::replace(&mut p.hover, over) != over)
            });
            if changed == Some(true) {
                ensure_frames(hwnd);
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
            POPOVER.with(|p| {
                if let Some(p) = p.borrow_mut().as_mut() {
                    p.hover = None;
                }
            });
            ensure_frames(hwnd);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = ((lparam.0 & 0xFFFF) as i16 as i32, ((lparam.0 >> 16) & 0xFFFF) as i16 as i32);
            on_click(x, y);
            LRESULT(0)
        }
        WM_KEYDOWN if wparam.0 as u16 == VK_ESCAPE.0 => {
            let back = POPOVER.with(|p| p.borrow().as_ref().and_then(|p| p.return_focus));
            close();
            if let Some(back) = back {
                super::util::force_foreground(HWND(back as *mut c_void));
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE {
                close();
            } else {
                // Clicked into: from now on it closes like a clicked-open
                // panel, not when the pointer wanders off.
                POPOVER.with(|p| {
                    if let Some(p) = p.borrow_mut().as_mut() {
                        p.by_hover = false;
                    }
                });
                let _ = KillTimer(hwnd, HOVER_TIMER);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_TIMER if wparam.0 == ANIM_TIMER => {
            on_frame(hwnd);
            LRESULT(0)
        }
        WM_POPOVER_CLOSE => {
            close();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == HOVER_TIMER => {
            on_hover_poll();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORK: RECT = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };

    #[test]
    fn popover_sits_centered_above_icon() {
        let icon = RECT { left: 100, top: 900, right: 148, bottom: 948 };
        let r = popover_rect(icon, (200, 120), WORK, 12, 8);
        assert_eq!((r.left, r.top, r.right, r.bottom), (24, 768, 224, 888));
    }

    #[test]
    fn popover_clamps_to_work_area() {
        let left = popover_rect(RECT { left: 0, top: 900, right: 48, bottom: 948 }, (200, 120), WORK, 12, 8);
        assert_eq!((left.left, left.right), (8, 208));
        let right = popover_rect(RECT { left: 1872, top: 900, right: 1920, bottom: 948 }, (200, 120), WORK, 12, 8);
        assert_eq!((right.left, right.right), (1712, 1912));
    }

    #[test]
    fn popover_taller_than_the_room_above_stays_on_screen() {
        let r = popover_rect(RECT { left: 900, top: 100, right: 948, bottom: 148 }, (200, 300), WORK, 12, 8);
        assert_eq!(r.top, 8);
        assert_eq!(r.bottom - r.top, 300);
    }

    #[test]
    fn popover_closes_when_anchor_goes_away() {
        let mut anchor = Some(PopoverAnchor::Dash { monitor: "A".into() });
        assert!(!anchor_gone(&mut anchor, &PopoverAnchor::DesktopDock));
        assert!(!anchor_gone(&mut anchor, &PopoverAnchor::Dash { monitor: "B".into() }));
        assert!(anchor.is_some());
        assert!(anchor_gone(&mut anchor, &PopoverAnchor::Dash { monitor: "A".into() }));
        assert!(anchor.is_none());
    }

    #[test]
    fn picker_wraps_cards_that_do_not_fit() {
        let ((w1, h1), one_row) = picker_layout(3, 96, 2000);
        assert_eq!(one_row.len(), 3);
        assert!(one_row.iter().all(|r| r.top == one_row[0].top));
        let ((w2, h2), wrapped) = picker_layout(3, 96, 500);
        assert!(w2 < w1 && h2 > h1);
        assert!(wrapped[2].top > wrapped[0].top);
        assert!(wrapped.iter().all(|r| r.right <= w2));
    }

    #[test]
    fn short_stacks_are_lists_and_long_ones_grids() {
        let (_, list) = stack_layout(LIST_MAX, 96);
        assert!(list.iter().all(|r| r.left == list[0].left));
        let (_, grid) = stack_layout(LIST_MAX + 1, 96);
        assert_eq!(grid[1].top, grid[0].top);
        assert!(grid[GRID_COLUMNS].top > grid[0].top);
    }
}
