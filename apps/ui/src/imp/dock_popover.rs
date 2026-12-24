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

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR};
use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::{ID2D1Bitmap, ID2D1DeviceContext};
use windows::Win32::Graphics::Gdi::{InvalidateRect, DRAW_TEXT_FORMAT, DT_CENTER, DT_END_ELLIPSIS, HDC};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos, GetForegroundWindow, IsWindow, KillTimer, LoadCursorW,
    PostMessageW, RegisterClassW, SetTimer, SetWindowPos, ShowWindow, HWND_TOPMOST, IDC_ARROW,
    SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNORMAL, WA_INACTIVE, WM_ACTIVATE, WM_CLOSE,
    WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_TIMER, WNDCLASSW, WS_EX_NOREDIRECTIONBITMAP,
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
/// While the picker is open, drops windows that have closed.
const REFRESH_TIMER: usize = 3;
const REFRESH_MS: u32 = 400;
/// Runs a hover's pending open once the pointer has rested on the icon.
const INTENT_TIMER: usize = 4;
/// Runs work put off with [`run_after`].
const DEFER_TIMER: usize = 5;
/// How long the pointer rests on an icon before its picker opens.
pub(crate) const HOVER_OPEN_MS: u32 = 450;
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
const PAGER_HEIGHT: i32 = 36;
const LIST_W: i32 = 260;
const ROW_H: i32 = 40;
const ROW_ICON: i32 = 28;
const TILE: i32 = 96;
const TILE_ICON: i32 = 48;
const GRID_COLUMNS: usize = 4;
/// A stack longer than this is shown as a grid rather than a list.
const LIST_MAX: usize = 8;
/// How far stack items rise as they fan out.
const RISE: i32 = 12;
/// The smallest share of its full size the panel grows from and shrinks
/// back to.
const MIN_SCALE: f32 = 0.12;
/// Delay between successive stack items starting to rise.
const STAGGER_MS: u32 = 25;

/// Panel fill over the Acrylic backdrop, and without one.
const FILL_ALPHA_BACKDROP: f32 = 0.55;
const FILL_ALPHA_PLAIN: f32 = 0.94;

/// One window in the picker.
#[derive(Clone)]
pub(crate) struct PickerItem {
    pub(crate) minimized: bool,
    pub(crate) hwnd: isize,
    pub(crate) title: String,
    /// Which workspace it is on, for windows not on the current one.
    pub(crate) workspace_label: Option<String>,
    pub(crate) icon: Option<Rc<AppIcon>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum StackKind {
    Explorer,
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

/// The panel's rect `t` (0..1) of the way out of its icon: at 0 a copy
/// of `full` scaled by `k`, centred on the icon and resting on `full`'s
/// bottom edge just above it (kept inside `full`); at 1, `full`. The
/// shape never changes, so the contents scale evenly.
pub(crate) fn grow_rect(icon: RECT, full: RECT, k: f32, t: f32) -> RECT {
    let (fw, fh) = ((full.right - full.left) as f32, (full.bottom - full.top) as f32);
    let (sw, sh) = (fw * k, fh * k);
    let cx = ((icon.left + icon.right) as f32 / 2.0).clamp(full.left as f32 + sw / 2.0, full.right as f32 - sw / 2.0);
    let start = (cx - sw / 2.0, full.bottom as f32 - sh, cx + sw / 2.0, full.bottom as f32);
    let lerp = |a: f32, b: i32| (a + (b as f32 - a) * t).round() as i32;
    RECT { left: lerp(start.0, full.left), top: lerp(start.1, full.top), right: lerp(start.2, full.right), bottom: lerp(start.3, full.bottom) }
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
/// they reach the edge. Reserve the footer only when paging is needed.
pub(crate) fn picker_layout(count: usize, dpi: u32, max_width: i32, max_height: i32) -> ((i32, i32), Vec<RECT>) {
    let (pad, gap) = (scaled(PAD, dpi), scaled(GAP, dpi));
    let card_w = scaled(PREVIEW_W + 2 * CARD_INSET, dpi);
    let card_h = scaled(CARD_INSET + PREVIEW_H + CARD_TEXT_H, dpi);
    let fit = ((max_width - 2 * pad + gap) / (card_w + gap)).max(1) as usize;
    let columns = count.clamp(1, fit);
    let height = |rows: usize| 2 * pad + rows as i32 * (card_h + gap) - gap;
    let needed = count.div_ceil(columns).max(1);
    // Use a fixed capacity so closing one window never makes the
    // remaining cards taller than the existing composition surface.
    let footer = scaled(PAGER_HEIGHT, dpi);
    let capacity = ((max_height - footer - 2 * pad + gap) / (card_h + gap)).max(1) as usize;
    let rows = needed.min(capacity);
    let footer = if needed > rows { footer } else { 0 };
    let rects = (0..count.min(rows * columns))
        .map(|i| {
            let (c, r) = ((i % columns) as i32, (i / columns) as i32);
            let left = pad + c * (card_w + gap);
            let top = pad + r * (card_h + gap);
            RECT { left, top, right: left + card_w, bottom: top + card_h }
        })
        .collect();
    let size = (
        2 * pad + columns as i32 * card_w + (columns as i32 - 1) * gap,
        height(rows) + footer,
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

/// The largest rect of a `width` × `height` source's shape that fits in
/// `frame`, centred. A source with no size fills the frame.
pub(crate) fn fit_rect(width: i32, height: i32, frame: RECT) -> RECT {
    let (fw, fh) = (frame.right - frame.left, frame.bottom - frame.top);
    if width <= 0 || height <= 0 || fw <= 0 || fh <= 0 {
        return frame;
    }
    let scale = (fw as f32 / width as f32).min(fh as f32 / height as f32);
    let (w, h) = ((width as f32 * scale).round() as i32, (height as f32 * scale).round() as i32);
    let left = frame.left + (fw - w) / 2;
    let top = frame.top + (fh - h) / 2;
    RECT { left, top, right: left + w, bottom: top + h }
}

/// A picker card's close button, at the right end of its title line.
/// Not over the preview: DWM draws live previews above everything the
/// panel paints, so a button there would be hidden.
fn close_rect(card: RECT, dpi: u32) -> RECT {
    let size = scaled(CLOSE_SIZE, dpi);
    let inset = scaled(CARD_INSET, dpi);
    let top = card.top + inset + scaled(PREVIEW_H, dpi) + scaled(4, dpi);
    RECT { left: card.right - inset - size, top, right: card.right - inset, bottom: top + size }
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
    Page(i32),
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
    work: RECT,
    rects: Vec<RECT>,
    page: usize,
    wheel_remainder: i32,
    /// Final top-left on screen.
    pos: (i32, i32),
    opened_at: Instant,
    by_hover: bool,
    /// When the pointer was last over the icon or the panel.
    last_inside: Instant,
    keyboard: Option<usize>,
    hover: Option<Hit>,
    pressed: Option<Hit>,
    glows: Vec<(Hit, f32)>,
    /// The window that had the foreground before a click-opened panel
    /// took it: given back when the panel is dismissed with Esc.
    return_focus: Option<isize>,
    /// Whether the panel is open: taking clicks, and not yet dismissed.
    shown: bool,
    /// When the panel began shrinking back into its icon, once dismissed.
    closing_at: Option<Instant>,
    /// Whether the live previews are registered: only once the panel has
    /// grown to full size, since DWM cannot scale them with it.
    previews_synced: bool,
    /// For each picker card whose window DWM cannot show live (minimized,
    /// or parked on another workspace), the last picture taken of it:
    /// width, height and a GDI bitmap this panel owns.
    stills: Vec<Option<(i32, i32, isize)>>,
    /// The stills as Direct2D bitmaps, by GDI bitmap, made on first paint.
    /// Converting a window-sized picture on every frame of the grow and
    /// of every hover glow was most of each frame's time.
    still_bitmaps: RefCell<HashMap<isize, ID2D1Bitmap>>,
}

impl Popover {
    fn pages(&self) -> usize {
        match &self.content {
            PopoverContent::Windows(items) => items.len().div_ceil(self.rects.len().max(1)).max(1),
            PopoverContent::Stack { .. } => 1,
        }
    }

    fn first_item(&self) -> usize {
        self.page * self.rects.len()
    }

    fn page_button(&self, direction: i32) -> Option<RECT> {
        if self.pages() == 1 || (direction < 0 && self.page == 0) || (direction > 0 && self.page + 1 == self.pages()) {
            return None;
        }
        let pad = scaled(PAD, self.dpi);
        let width = scaled(80, self.dpi);
        let left = if direction < 0 { pad } else { self.size.0 - pad - width };
        let bottom = self.size.1 - pad;
        Some(RECT { left, right: left + width, top: bottom - scaled(PAGER_HEIGHT, self.dpi), bottom })
    }

    fn navigate(&mut self, key: usize) -> bool {
        let PopoverContent::Windows(items) = &self.content else { return false };
        if items.is_empty() || self.rects.is_empty() { return false; }
        let last = items.len() - 1;
        let old = self.keyboard.or(match self.hover {
            Some(Hit::Item(i) | Hit::Close(i)) => Some(i),
            _ => None,
        });
        let index = match key {
            36 => 0,
            35 => last,
            37 | 38 => old.map_or(self.first_item(), |i| i.saturating_sub(1)),
            _ => old.map_or(self.first_item(), |i| i + 1),
        }.min(last);
        let page = index / self.rects.len();
        let changed = self.turn_page(page as i32 - self.page as i32);
        self.keyboard = Some(index);
        self.hover = None;
        self.pressed = None;
        changed
    }

    fn turn_page(&mut self, delta: i32) -> bool {
        let page = self.page.saturating_add_signed(delta as isize).min(self.pages() - 1);
        if page == self.page {
            return false;
        }
        self.page = page;
        self.keyboard = None;
        self.pressed = None;
        self.hover = None;
        self.glows.clear();
        true
    }
}

/// Whether two pickers show the same windows, in the same order.
fn same_windows(a: &PopoverContent, b: &PopoverContent) -> bool {
    match (a, b) {
        (PopoverContent::Windows(a), PopoverContent::Windows(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.hwnd == b.hwnd)
        }
        _ => false,
    }
}

/// A dock icon the pointer is resting on: which dock, which icon.
type HoverKey = (PopoverAnchor, usize);
/// A hover's pending open: which icon, and what opens it.
type HoverIntent = (HoverKey, Box<dyn FnOnce()>);

thread_local! {
    static POPOVER: RefCell<Option<Popover>> = const { RefCell::new(None) };
    /// The open waiting for the pointer to rest, and what runs it.
    static INTENT: RefCell<Option<HoverIntent>> = RefCell::new(None);
    /// The icon the last hover-run open was for, so resting on it again
    /// while its panel is up does not open it a second time.
    static HOVER_OPENED: RefCell<Option<HoverKey>> = const { RefCell::new(None) };
    /// Work put off with [`run_after`].
    static DEFERRED: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
}

/// Runs `run` after `delay` on the UI thread, replacing anything already
/// waiting: how a dock click waits out the double-click time.
pub(crate) fn run_after(delay: Duration, run: Box<dyn FnOnce()>) {
    DEFERRED.with(|d| *d.borrow_mut() = Some(run));
    if let Some(hwnd) = timer_window() {
        // SAFETY: this module's own window.
        unsafe {
            SetTimer(hwnd, DEFER_TIMER, delay.as_millis() as u32, None);
        }
    }
}

/// Whether the panel is showing a `kind` stack from `anchor`'s dock.
pub(crate) fn is_showing_stack(anchor: &PopoverAnchor, kind: StackKind) -> bool {
    POPOVER.with(|p| {
        p.borrow().as_ref().is_some_and(|p| {
            p.shown
                && p.anchor.as_ref() == Some(anchor)
                && matches!(&p.content, PopoverContent::Stack { kind: k, .. } if *k == kind)
        })
    })
}

/// The pointer has come to rest on icon `index` of `anchor`'s dock:
/// `run` (which opens its panel) goes once it has stayed there for
/// [`HOVER_OPEN_MS`]. Moving to another icon replaces the wait.
pub(crate) fn schedule_hover(anchor: PopoverAnchor, index: usize, run: Box<dyn FnOnce()>) {
    let key = (anchor, index);
    let pending = INTENT.with(|i| i.borrow().as_ref().is_some_and(|(k, _)| *k == key));
    let already_open = is_open_for(&key.0) && HOVER_OPENED.with(|h| h.borrow().as_ref() == Some(&key));
    if pending || already_open {
        return;
    }
    INTENT.with(|i| *i.borrow_mut() = Some((key, run)));
    if let Some(hwnd) = timer_window() {
        // SAFETY: this module's own window; re-arming resets the wait.
        unsafe {
            SetTimer(hwnd, INTENT_TIMER, HOVER_OPEN_MS, None);
        }
    }
}

/// The pointer left `anchor`'s icons: forget a wait it started.
pub(crate) fn cancel_hover(anchor: &PopoverAnchor) {
    INTENT.with(|i| {
        let mut i = i.borrow_mut();
        if i.as_ref().is_some_and(|(k, _)| k.0 == *anchor) {
            *i = None;
        }
    });
}

fn run_hover_intent(hwnd: HWND) {
    // SAFETY: this module's own window.
    unsafe {
        let _ = KillTimer(hwnd, INTENT_TIMER);
    }
    let Some((key, run)) = INTENT.with(|i| i.borrow_mut().take()) else { return };
    run();
    HOVER_OPENED.with(|h| *h.borrow_mut() = Some(key));
}

// A pending hover or delayed click must survive replacing the panel's
// window. Reuse one hidden timer owner even before the first open.
fn timer_window() -> Option<HWND> {
    thread_local! {
        static TIMER: Cell<Option<HWND>> = const { Cell::new(None) };
    }
    TIMER.with(|timer| {
        let hwnd = timer.get().or_else(|| create_window(false))?;
        timer.set(Some(hwnd));
        Some(hwnd)
    })
}

fn create_window(composed: bool) -> Option<HWND> {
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
        let ex = if composed {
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
        Some(hwnd)
    }
}

fn panel_window(size: (i32, i32)) -> Option<(HWND, Option<GpuSurface>, bool)> {
    if gpu::is_enabled() {
        let hwnd = create_window(true)?;
        if let Some(surface) = gpu::create_surface(hwnd, size.0, size.1) {
            let backdrop = super::design::material::apply(hwnd, super::design::material::Surface::Flyout);
            return Some((hwnd, Some(surface), backdrop));
        }
        // SAFETY: this new hidden HWND has no surface, timers or owner.
        unsafe { let _ = DestroyWindow(hwnd); }
    }
    // A window with WS_EX_NOREDIRECTIONBITMAP cannot show GDI drawing.
    Some((create_window(false)?, None, false))
}

fn layout(content: &PopoverContent, dpi: u32, work: RECT) -> ((i32, i32), Vec<RECT>) {
    match content {
        PopoverContent::Windows(items) => {
            let margin = 2 * scaled(EDGE_MARGIN, dpi);
            picker_layout(items.len(), dpi, work.right - work.left - margin, work.bottom - work.top - margin)
        }
        PopoverContent::Stack { items, .. } => stack_layout(items.len(), dpi),
    }
}

/// The last pictures of the picker's windows that DWM cannot show live.
fn take_stills(content: &PopoverContent) -> Vec<Option<(i32, i32, isize)>> {
    match content {
        PopoverContent::Windows(items) => items
            .iter()
            .map(|item| {
                let live = super::thumbnails::can_preview(HWND(item.hwnd as *mut c_void));
                if live {
                    None
                } else {
                    super::last_seen::copy_of(item.hwnd)
                }
            })
            .collect(),
        PopoverContent::Stack { .. } => Vec::new(),
    }
}

fn free_stills(stills: &mut Vec<Option<(i32, i32, isize)>>) {
    for (_, _, bitmap) in stills.drain(..).flatten() {
        // SAFETY: the bitmap is a copy this panel owns.
        unsafe {
            let _ = windows::Win32::Graphics::Gdi::DeleteObject(windows::Win32::Graphics::Gdi::HBITMAP(
                bitmap as *mut c_void,
            ));
        }
    }
}

/// Points the panel's live previews at its picker windows, each fitted
/// to its card's frame in the window's own shape.
fn sync_previews() {
    let wanted = POPOVER.with(|p| {
        let p = p.borrow();
        let p = p.as_ref()?;
        let PopoverContent::Windows(items) = &p.content else { return Some((p.hwnd, Vec::new())) };
        let previews = items
            .iter()
            .skip(p.first_item())
            .zip(&p.rects)
            .filter_map(|(item, card)| {
                let source = HWND(item.hwnd as *mut c_void);
                if !super::thumbnails::can_preview(source) {
                    return None;
                }
                let mut r = RECT::default();
                // SAFETY: a plain query into a live local.
                unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(source, &mut r).ok()? };
                Some((source, fit_rect(r.right - r.left, r.bottom - r.top, preview_rect(*card, p.dpi)), None))
            })
            .collect::<Vec<_>>();
        Some((p.hwnd, previews))
    });
    if let Some((hwnd, previews)) = wanted {
        super::thumbnails::sync(hwnd, &previews);
    }
}

pub(crate) fn open(anchor: PopoverAnchor, icon: RECT, work: RECT, dpi: u32, content: PopoverContent, by_hover: bool) {
    // Already up for these very windows (the pointer came back to the
    // icon, or the icon was clicked while its hover panel showed): leave
    // it be. Opening it again collapsed it into the icon, regrew it and
    // dropped its live previews until the grow had finished.
    let already = POPOVER.with(|p| {
        let p = p.borrow();
        let p = p.as_ref()?;
        (p.shown && p.anchor.as_ref() == Some(&anchor) && same_windows(&p.content, &content))
            .then_some(p.hwnd)
    });
    if let Some(hwnd) = already {
        if !by_hover {
            // A click makes it a clicked-open panel: it takes the
            // foreground and no longer closes when the pointer leaves.
            POPOVER.with(|p| {
                if let Some(p) = p.borrow_mut().as_mut() {
                    p.by_hover = false;
                }
            });
            // SAFETY: this module's own window.
            unsafe {
                let _ = KillTimer(hwnd, HOVER_TIMER);
            }
            super::util::force_foreground(hwnd);
        }
        return;
    }
    let (size, rects) = layout(&content, dpi, work);
    let rect = popover_rect(icon, size, work, scaled(ANCHOR_GAP, dpi), scaled(EDGE_MARGIN, dpi));
    // SAFETY: a plain query.
    let foreground = unsafe { GetForegroundWindow() };

    // A smaller layout fits the existing surface. For a larger one,
    // prepare a fresh target before retiring the old panel.
    let reuse = POPOVER.with(|p| p.borrow().as_ref().is_some_and(|p| {
        p.gpu.as_ref().is_none_or(|g| g.width() >= size.0 && g.height() >= size.1)
    }));
    let replacement = if reuse {
        None
    } else {
        let Some(panel) = panel_window(size) else { return };
        Some(panel)
    };
    let old = POPOVER.with(|p| p.borrow_mut().take());
    let mut return_focus = (!foreground.is_invalid()).then_some(foreground.0 as isize);
    let panel = old.and_then(|mut old| {
        super::thumbnails::clear(old.hwnd);
        free_stills(&mut old.stills);
        if foreground == old.hwnd {
            return_focus = old.return_focus;
        }
        // SAFETY: the old panel is detached from POPOVER. The timer
        // owner for pending clicks and hover intents is independent.
        unsafe {
            let _ = KillTimer(old.hwnd, HOVER_TIMER);
            let _ = KillTimer(old.hwnd, REFRESH_TIMER);
            let _ = KillTimer(old.hwnd, ANIM_TIMER);
            if !reuse {
                super::tooltips::destroy(old.hwnd);
                drop(old.gpu);
                let _ = DestroyWindow(old.hwnd);
                return None;
            }
        }
        Some((old.hwnd, old.gpu, old.backdrop))
    });
    let Some((hwnd, gpu, backdrop)) = panel.or(replacement) else { return };
    let now = Instant::now();
    let stills = take_stills(&content);
    let picker = matches!(content, PopoverContent::Windows(_));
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
            work,
            rects,
            page: 0,
            wheel_remainder: 0,
            pos: (rect.left, rect.top),
            opened_at: now,
            by_hover,
            last_inside: now,
            keyboard: None,
            hover: None,
            pressed: None,
            glows: Vec::new(),
            return_focus,
            shown: true,
            closing_at: None,
            previews_synced: false,
            stills,
            still_bitmaps: RefCell::new(HashMap::new()),
        })
    });

    let (start, moving) = POPOVER.with(|p| {
        let mut p = p.borrow_mut();
        let Some(p) = p.as_mut() else { return (rect, false) };
        let (start, _, moving) = frame_geometry(p);
        p.previews_synced = !moving;
        (start, moving)
    });
    // Populate the surface before showing it, including on a reused window.
    paint();
    // SAFETY: `hwnd` is this module's own window.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            start.left,
            start.top,
            start.right - start.left,
            start.bottom - start.top,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        if moving {
            SetTimer(hwnd, ANIM_TIMER, motion::FRAME_INTERVAL_MS, None);
        }
        if by_hover {
            SetTimer(hwnd, HOVER_TIMER, HOVER_POLL_MS, None);
        }
        if picker {
            SetTimer(hwnd, REFRESH_TIMER, REFRESH_MS, None);
        }
    }
    // With motion disabled the picker is already full size. Register
    // live thumbnails now, without waiting for a timer message.
    if picker && !moving {
        sync_previews();
    }
    if !by_hover {
        super::util::force_foreground(hwnd);
    }
}

/// Drops picker windows that have closed: re-lays the panel out around
/// the rest, or closes it once fewer than two remain.
fn refresh_picker() {
    let changed = POPOVER.with(|p| {
        let mut p = p.borrow_mut();
        let p = p.as_mut()?;
        let PopoverContent::Windows(items) = &mut p.content else { return None };
        let before = items.len();
        let mut keep = Vec::new();
        let mut changed = false;
        for (i, item) in items.iter_mut().enumerate() {
            // SAFETY: IsIconic only queries the handle.
            let minimized = unsafe { windows::Win32::UI::WindowsAndMessaging::IsIconic(HWND(item.hwnd as _)).as_bool() };
            changed |= minimized != item.minimized;
            item.minimized = minimized;
            // SAFETY: a plain query on a handle that may have closed.
            keep.push((i, unsafe { IsWindow(HWND(item.hwnd as *mut c_void)) }.as_bool()));
        }
        if keep.iter().all(|(_, alive)| *alive) {
            return changed.then_some((before, before));
        }
        let mut index = 0;
        items.retain(|_| {
            let alive = keep[index].1;
            index += 1;
            alive
        });
        let mut stills = std::mem::take(&mut p.stills);
        let mut kept_stills = Vec::new();
        for (still, (_, alive)) in stills.drain(..).zip(&keep) {
            if *alive {
                kept_stills.push(still);
            } else {
                free_stills(&mut vec![still]);
            }
        }
        p.stills = kept_stills;
        // A freed bitmap's handle can come back for a different picture.
        p.still_bitmaps.borrow_mut().clear();
        Some((before, items.len()))
    });
    let Some((before, remaining)) = changed else { return };
    if before == remaining {
        sync_previews();
        paint();
        return;
    }
    if remaining < 2 {
        close();
        return;
    }
    let placed = POPOVER.with(|p| {
        let mut p = p.borrow_mut();
        let p = p.as_mut()?;
        // Removing cards at fixed DPI and work area can only shrink
        // the layout. Keep the existing composition target and clip it.
        let (size, rects) = layout(&p.content, p.dpi, p.work);
        let rect = popover_rect(p.icon, size, p.work, scaled(ANCHOR_GAP, p.dpi), scaled(EDGE_MARGIN, p.dpi));
        p.size = size;
        p.rects = rects;
        p.page = p.page.min(p.pages() - 1);
        p.keyboard = None;
        p.pressed = None;
        p.glows.clear();
        p.wheel_remainder = 0;
        p.pos = (rect.left, rect.top);
        p.hover = None;
        Some((p.hwnd, rect))
    });
    let Some((hwnd, rect)) = placed else { return };
    // SAFETY: this module's own window.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            SWP_NOACTIVATE,
        );
    }
    sync_previews();
    paint();
}

/// Dismisses the panel if it is open: it stops taking clicks at once and
/// shrinks back into its icon.
pub(crate) fn close() {
    let hwnd = POPOVER.with(|p| {
        let mut p = p.borrow_mut();
        let p = p.as_mut()?;
        if !p.shown {
            return None;
        }
        p.shown = false;
        p.anchor = None;
        p.hover = None;
        p.previews_synced = false;
        p.closing_at = Some(Instant::now());
        Some(p.hwnd)
    });
    if let Some(hwnd) = hwnd {
        // Live previews cannot shrink with the panel.
        super::thumbnails::clear(hwnd);
        super::tooltips::update(hwnd, "");
        // SAFETY: this module's own window; killing a timer that is not
        // set is a documented no-op.
        unsafe {
            let _ = KillTimer(hwnd, HOVER_TIMER);
            let _ = KillTimer(hwnd, REFRESH_TIMER);
        }
        ensure_frames(hwnd);
        on_frame(hwnd);
    }
}

/// The shrink has finished: the panel goes away.
fn hide(hwnd: HWND) {
    POPOVER.with(|p| {
        if let Some(p) = p.borrow_mut().as_mut() {
            p.closing_at = None;
            p.glows.clear();
            free_stills(&mut p.stills);
            p.still_bitmaps.borrow_mut().clear();
        }
    });
    // SAFETY: this module's own window.
    unsafe {
        let _ = KillTimer(hwnd, ANIM_TIMER);
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

/// How far the panel has grown (or, closing, still is) and where that
/// puts it on screen: its rect, the scale its contents draw at, and
/// whether it is still on the move. A closed-and-gone panel reports
/// `None` for the scale.
fn frame_geometry(p: &Popover) -> (RECT, Option<f32>, bool) {
    let full = RECT { left: p.pos.0, top: p.pos.1, right: p.pos.0 + p.size.0, bottom: p.pos.1 + p.size.1 };
    if p.gpu.is_none() {
        return (full, p.shown.then_some(1.0), false);
    }
    let k = ((p.icon.right - p.icon.left) as f32 / p.size.0.max(1) as f32).clamp(MIN_SCALE, 0.5);
    let duration = motion::effective_ms(FAST_MS) as f32;
    let progress = |since: Instant| {
        if duration == 0.0 {
            1.0
        } else {
            (since.elapsed().as_millis() as f32 / duration).min(1.0)
        }
    };
    let (t, moving, gone) = match p.closing_at {
        Some(at) => {
            let q = progress(at);
            (1.0 - q * q * q, q < 1.0, q >= 1.0)
        }
        None => {
            let q = progress(p.opened_at);
            (motion::ease_out_cubic(q), q < 1.0, false)
        }
    };
    let rect = grow_rect(p.icon, full, k, t);
    (rect, (!gone).then_some(k + (1.0 - k) * t), moving)
}

pub(super) fn dismiss_on(screen: RECT) {
    let local = POPOVER.with(|slot| slot.borrow().as_ref().is_some_and(|p| {
        p.shown && p.anchor == Some(PopoverAnchor::DesktopDock) &&
            super::fullscreen::contains(screen, POINT { x: p.icon.left, y: p.icon.top })
    }));
    if local { close(); }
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
    if !p.shown || frame_geometry(p).2 {
        return None;
    }
    for direction in [-1, 1] {
        if p.page_button(direction).is_some_and(|r| contains(r, x, y)) {
            return Some(Hit::Page(direction));
        }
    }
    let slot = p.rects.iter().position(|r| contains(*r, x, y))?;
    let index = p.first_item() + slot;
    if let PopoverContent::Windows(items) = &p.content {
        items.get(index)?;
        if contains(close_rect(p.rects[slot], p.dpi), x, y) {
            return Some(Hit::Close(index));
        }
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

/// Scale panel coordinates before applying the surface's BeginDraw offset.
/// DirectComposition can place even a full redraw anywhere in its atlas.
fn panel_transform(base: Matrix3x2, scale: f32) -> Matrix3x2 {
    Matrix3x2 { M11: base.M11 * scale, M12: base.M12 * scale, M21: base.M21 * scale, M22: base.M22 * scale, ..base }
}

fn paint() {
    POPOVER.with(|p| {
        let p = p.borrow();
        let Some(p) = p.as_ref() else { return };
        let Some(surface) = p.gpu.as_ref() else {
            // SAFETY: request a WM_PAINT for this panel on the UI thread.
            unsafe {
                let _ = InvalidateRect(p.hwnd, None, false);
            }
            return;
        };
        let dpi = p.dpi;
        let Some(scale) = frame_geometry(p).1 else { return };
        gpu::redraw(surface, |ctx| {
            gpu::clear_transparent(ctx);
            // The panel is laid out at full size and drawn scaled into the
            // window as it grows or shrinks.
            let mut base = Matrix3x2::default();
            // SAFETY: the context is live inside gpu::redraw's draw bracket.
            unsafe {
                ctx.GetTransform(&mut base);
                ctx.SetTransform(&panel_transform(base, scale));
            }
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
            paint_content(p, &mut c, Pictures::Gpu(ctx));
            // SAFETY: as above.
            unsafe {
                ctx.SetTransform(&base);
            }
        });
    });
}

/// SAFETY: dc must stay valid for the duration of this paint.
unsafe fn paint_opaque(p: &Popover, dc: HDC) {
    let mut c = super::canvas::GdiCanvas::new(dc, p.dpi);
    let full = RECT { left: 0, top: 0, right: p.size.0, bottom: p.size.1 };
    c.fill_rect(full, COLORREF(super::design::color::surface_raised()));
    paint_content(p, &mut c, Pictures::Gdi(dc));
}

enum Pictures<'a> {
    Gpu(&'a ID2D1DeviceContext),
    Gdi(HDC),
}

impl Pictures<'_> {
    fn icon(&self, icon: &AppIcon, rect: RECT) {
        match self {
            Self::Gpu(ctx) => icon.draw(ctx, d2d(rect)),
            Self::Gdi(dc) => {
                use windows::Win32::UI::WindowsAndMessaging::{DrawIconEx, DI_NORMAL};
                // SAFETY: the paint DC and the icon are borrowed for this call.
                unsafe {
                    let _ = DrawIconEx(
                        *dc,
                        rect.left,
                        rect.top,
                        icon.hicon(),
                        rect.right - rect.left,
                        rect.bottom - rect.top,
                        0,
                        None,
                        DI_NORMAL,
                    );
                }
            }
        }
    }

    fn still(&self, p: &Popover, still: Option<(i32, i32, isize)>, preview: RECT, radius: i32) -> bool {
        use windows::Win32::Graphics::Gdi::{CreateCompatibleDC, DeleteDC, SelectObject, StretchBlt, HBITMAP, SRCCOPY};
        let Some((w, h, handle)) = still else { return false };
        let rect = fit_rect(w, h, preview);
        let bitmap = HBITMAP(handle as *mut c_void);
        match self {
            Self::Gpu(ctx) => {
                let mut cache = p.still_bitmaps.borrow_mut();
                let image = match cache.entry(handle) {
                    std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                    std::collections::hash_map::Entry::Vacant(e) => {
                        let Some(image) = gpu::bitmap_from_hbitmap_opaque(ctx, bitmap) else { return false };
                        e.insert(image)
                    }
                };
                gpu::draw_rounded_bitmap(ctx, d2d(rect), radius as f32, image);
                true
            }
            // SAFETY: the panel owns this bitmap throughout the blit. Restore
            // the previous selection before releasing the temporary DC.
            Self::Gdi(dc) => unsafe {
                let source = CreateCompatibleDC(*dc);
                if source.is_invalid() {
                    return false;
                }
                let old = SelectObject(source, bitmap);
                let drawn = !old.is_invalid()
                    && StretchBlt(
                        *dc,
                        rect.left,
                        rect.top,
                        rect.right - rect.left,
                        rect.bottom - rect.top,
                        source,
                        0,
                        0,
                        w,
                        h,
                        SRCCOPY,
                    )
                    .as_bool();
                if !old.is_invalid() {
                    SelectObject(source, old);
                }
                let _ = DeleteDC(source);
                drawn
            },
        }
    }
}

fn paint_content(p: &Popover, c: &mut dyn Canvas, pictures: Pictures<'_>) {
    let dpi = p.dpi;
    let radius = scaled(super::design::metrics::RADIUS_CHIP, dpi);
    match &p.content {
        PopoverContent::Windows(items) => {
            if p.pages() > 1 {
                let bottom = p.size.1 - scaled(PAD, dpi);
                let footer = RECT { left: 0, right: p.size.0, top: bottom - scaled(PAGER_HEIGHT, dpi), bottom };
                let flags = DT_CENTER | windows::Win32::Graphics::Gdi::DT_VCENTER | windows::Win32::Graphics::Gdi::DT_SINGLELINE;
                c.set_font_size(super::design::typography::CAPTION_PX);
                c.set_text_color(COLORREF(super::design::color::text_muted()));
                c.text(footer, &format!("{} / {}", p.page + 1, p.pages()), flags);
                c.set_text_color(COLORREF(super::design::color::action_text()));
                for (direction, label) in [(-1, "‹ Previous"), (1, "Next ›")] {
                    if let Some(r) = p.page_button(direction) {
                        let glow = groveshell_ui_kit::hover::ease(&p.glows, Hit::Page(direction));
                        groveshell_ui_kit::hover::wash(c, r, radius, super::design::color::surface_raised(), glow);
                        c.text(r, label, flags);
                    }
                }
            }
            for ((i, item), card) in items.iter().enumerate().skip(p.first_item()).zip(&p.rects) {
                let glow = groveshell_ui_kit::hover::ease(&p.glows, Hit::Item(i))
                    .max(groveshell_ui_kit::hover::ease(&p.glows, Hit::Close(i)));
                groveshell_ui_kit::hover::wash(c, *card, radius, super::design::color::surface_raised(), glow);
                let preview = preview_rect(*card, dpi);
                c.fill_round_rect(preview, radius, COLORREF(super::design::color::surface_overlay()));
                // The last picture of a window DWM cannot show live;
                // failing that, the app's icon, which also sits under
                // a live preview until DWM's first frame.
                let still = p.stills.get(i).copied().flatten();
                if !pictures.still(p, still, preview, radius) {
                    if let Some(icon) = &item.icon {
                        let size = scaled(48, dpi);
                        let left = (preview.left + preview.right - size) / 2;
                        let top = (preview.top + preview.bottom - size) / 2;
                        pictures.icon(icon, RECT { left, top, right: left + size, bottom: top + size });
                    }
                }
                let inset = scaled(CARD_INSET, dpi);
                let line = scaled(CARD_TEXT_H / 2, dpi);
                let title = RECT {
                    left: card.left + inset,
                    top: preview.bottom + scaled(2, dpi),
                    right: close_rect(*card, dpi).left - scaled(4, dpi),
                    bottom: preview.bottom + scaled(2, dpi) + line,
                };
                c.set_font_size(super::design::typography::BODY_PX);
                c.set_text_color(COLORREF(super::design::color::text()));
                c.text(title, &item.title, DT_END_ELLIPSIS | windows::Win32::Graphics::Gdi::DT_SINGLELINE);
                if p.keyboard == Some(i) {
                    let marker = RECT { top: card.bottom - scaled(3, dpi), ..*card };
                    c.fill_round_rect(marker, scaled(1, dpi), COLORREF(super::design::color::accent()));
                }
                let detail = match (item.minimized, &item.workspace_label) {
                    (true, Some(label)) => format!("Minimized · {label}"),
                    (true, None) => "Minimized".into(),
                    _ => item.workspace_label.clone().unwrap_or_default(),
                };
                if !detail.is_empty() {
                    c.set_font_size(super::design::typography::CAPTION_PX);
                    c.set_text_color(COLORREF(super::design::color::text_muted()));
                    c.text(offset(title, line), &detail, DT_END_ELLIPSIS | windows::Win32::Graphics::Gdi::DT_SINGLELINE);
                }
                if glow > 0.0 {
                    let close = close_rect(*card, dpi);
                    let lit = groveshell_ui_kit::hover::ease(&p.glows, Hit::Close(i));
                    c.fill_ellipse(
                        close,
                        COLORREF(if lit > 0.5 { 0x002B_11C4 } else { super::design::color::surface_base() }),
                    );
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
                let t = if p.gpu.is_some() {
                    motion::ease_out_cubic(rise_progress(p.opened_at, order * STAGGER_MS))
                } else {
                    1.0
                };
                let cell = offset(*cell, ((1.0 - t) * scaled(RISE, dpi) as f32).round() as i32);
                groveshell_ui_kit::hover::wash(
                    c,
                    cell,
                    radius,
                    super::design::color::surface_raised(),
                    groveshell_ui_kit::hover::ease(&p.glows, Hit::Item(i)),
                );
                c.set_text_color(COLORREF(super::design::color::text()));
                if grid {
                    let size = scaled(TILE_ICON, dpi);
                    let cx = (cell.left + cell.right) / 2;
                    let top = cell.top + scaled(10, dpi);
                    if let Some(icon) = &item.icon {
                        pictures
                            .icon(icon, RECT { left: cx - size / 2, top, right: cx + size / 2, bottom: top + size });
                    }
                    c.set_font_size(super::design::typography::CAPTION_PX);
                    let label = RECT {
                        left: cell.left + scaled(4, dpi),
                        top: top + size + scaled(4, dpi),
                        right: cell.right - scaled(4, dpi),
                        bottom: cell.bottom - scaled(4, dpi),
                    };
                    c.text(label, &item.label, DRAW_TEXT_FORMAT(DT_CENTER.0 | DT_END_ELLIPSIS.0));
                } else {
                    let size = scaled(ROW_ICON, dpi);
                    let left = cell.left + scaled(8, dpi);
                    let top = (cell.top + cell.bottom - size) / 2;
                    if let Some(icon) = &item.icon {
                        pictures.icon(icon, RECT { left, top, right: left + size, bottom: top + size });
                    }
                    c.set_font_size(super::design::typography::BODY_PX);
                    let label =
                        RECT { left: left + size + scaled(10, dpi), right: cell.right - scaled(8, dpi), ..cell };
                    c.text(label, &item.label, DT_END_ELLIPSIS);
                }
            }
        }
    }
}

/// One frame: the panel growing or shrinking, the stack's fan and the
/// hover glows. Stops the timer once nothing is moving, and hides the
/// panel once it has shrunk away.
fn on_frame(hwnd: HWND) {
    let step = POPOVER.with(|p| {
        let mut p = p.borrow_mut();
        let p = p.as_mut()?;
        let (rect, scale, moving) = frame_geometry(p);
        let glows_moved = groveshell_ui_kit::hover::step_glows(&mut p.glows, p.hover, groveshell_ui_kit::hover::frame_step());
        let stack_len = match &p.content {
            PopoverContent::Stack { items, .. } => items.len() as u32,
            PopoverContent::Windows(_) => 0,
        };
        let fanning = p.gpu.is_some() && stack_len > 0 && rise_progress(p.opened_at, stack_len.saturating_sub(1) * STAGGER_MS) < 1.0;
        // Fully open: the live previews can go in now.
        let sync = p.shown && !moving && !p.previews_synced;
        if sync {
            p.previews_synced = true;
        }
        Some((rect, scale.is_none(), moving || fanning || glows_moved, sync))
    });
    let Some((rect, gone, busy, sync)) = step else { return };
    if gone {
        hide(hwnd);
        return;
    }
    // SAFETY: this module's own window.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            SWP_NOACTIVATE,
        );
    }
    if sync {
        sync_previews();
    }
    paint();
    if !busy {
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
    Page(i32),
}

fn change_page(delta: i32, wheel: i32) {
    let changed = POPOVER.with(|slot| {
        let mut slot = slot.borrow_mut();
        let p = slot.as_mut()?;
        if !p.shown || !p.previews_synced || p.pages() == 1 {
            return None;
        }
        let step = if wheel != 0 {
            p.wheel_remainder += wheel;
            let steps = -p.wheel_remainder / 120;
            p.wheel_remainder %= 120;
            steps
        } else {
            p.wheel_remainder = 0;
            delta
        };
        p.turn_page(step).then_some(p.hwnd)
    });
    if let Some(hwnd) = changed {
        super::tooltips::update(hwnd, "");
        sync_previews();
        paint();
    }
}

fn on_click(x: i32, y: i32) {
    let action = POPOVER.with(|p| {
        let mut p = p.borrow_mut();
        let p = p.as_mut()?;
        let pressed = p.pressed.take()?;
        if hit(p, x, y) != Some(pressed) {
            return None;
        }
        match (pressed, &p.content) {
            (Hit::Page(delta), _) => Some(Action::Page(delta)),
            (Hit::Item(i), PopoverContent::Windows(items)) => Some(Action::Pick(items.get(i)?.hwnd)),
            (Hit::Close(i), PopoverContent::Windows(items)) => Some(Action::CloseWindow(items.get(i)?.hwnd)),
            (Hit::Item(i), PopoverContent::Stack { items, .. }) => Some(Action::Open(items.get(i)?.path.clone())),
            (Hit::Close(_), PopoverContent::Stack { .. }) => None,
        }
    });
    perform(action);
}

fn perform(action: Option<Action>) {
    match action {
        Some(Action::Page(delta)) => change_page(delta, 0),
        Some(Action::Pick(hwnd)) => {
            let dash = POPOVER.with(|p| match p.borrow().as_ref().and_then(|p| p.anchor.clone()) {
                Some(PopoverAnchor::Dash { monitor }) => Some(monitor),
                _ => None,
            });
            close();
            super::dock::focus_window_from_dock(hwnd, dash.as_deref());
        }
        Some(Action::CloseWindow(hwnd)) => {
            // SAFETY: asking a window to close is what its own close
            // button does; it may decline (an unsaved document).
            unsafe {
                let _ = PostMessageW(HWND(hwnd as *mut c_void), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        Some(Action::Open(path)) => {
            let dash = POPOVER.with(|p| match p.borrow().as_ref().and_then(|p| p.anchor.clone()) {
                Some(PopoverAnchor::Dash { monitor }) => Some(monitor),
                _ => None,
            });
            close();
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
            // SAFETY: `wide` is nul-terminated and outlives the call.
            unsafe {
                let _ = ShellExecuteW(None, w!("open"), PCWSTR(wide.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
            }
            if let Some(monitor) = dash {
                super::overview::close_overview_for_launch(&monitor);
            }
        }
        None => {}
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = windows::Win32::Graphics::Gdi::PAINTSTRUCT::default();
            let dc = windows::Win32::Graphics::Gdi::BeginPaint(hwnd, &mut ps);
            POPOVER.with(|p| {
                let p = p.borrow();
                let Some(p) = p.as_ref().filter(|p| p.hwnd == hwnd && p.gpu.is_none()) else { return };
                if !dc.is_invalid() {
                    paint_opaque(p, dc);
                }
            });
            let _ = windows::Win32::Graphics::Gdi::EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = ((lparam.0 & 0xFFFF) as i16 as i32, ((lparam.0 >> 16) & 0xFFFF) as i16 as i32);
            let changed = POPOVER.with(|p| {
                let mut p = p.borrow_mut();
                let p = p.as_mut()?;
                let over = hit(p, x, y);
                p.keyboard = None;
                if std::mem::replace(&mut p.hover, over) == over {
                    return None;
                }
                // The whole name, for one cut short with an ellipsis.
                let tip = match (over, &p.content) {
                    (Some(Hit::Item(i)), PopoverContent::Stack { items, .. }) => items.get(i).map(|t| t.label.clone()),
                    (Some(Hit::Item(i)), PopoverContent::Windows(items)) => items.get(i).map(|t| t.title.clone()),
                    _ => None,
                };
                Some(tip.unwrap_or_default())
            });
            if let Some(tip) = changed {
                ensure_frames(hwnd);
                super::tooltips::update(hwnd, &tip);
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
            super::tooltips::update(hwnd, "");
            ensure_frames(hwnd);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            POPOVER.with(|slot| {
                if let Some(p) = slot.borrow_mut().as_mut() {
                    p.pressed = hit(p, lparam.0 as i16 as i32, (lparam.0 >> 16) as i16 as i32);
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = ((lparam.0 & 0xFFFF) as i16 as i32, ((lparam.0 >> 16) & 0xFFFF) as i16 as i32);
            on_click(x, y);
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            change_page(0, (wparam.0 >> 16) as i16 as i32);
            LRESULT(0)
        }
        WM_KEYDOWN if matches!(wparam.0, 35..=40) => {
            let changed = POPOVER.with(|slot| {
                slot.borrow_mut().as_mut().is_some_and(|p| p.shown && p.navigate(wparam.0))
            });
            if changed { sync_previews(); }
            super::tooltips::update(hwnd, "");
            paint();
            LRESULT(0)
        }
        WM_KEYDOWN if wparam.0 == 13 && lparam.0 & (1 << 30) == 0 => {
            let action = POPOVER.with(|slot| {
                let slot = slot.borrow();
                let p = slot.as_ref()?;
                let PopoverContent::Windows(items) = &p.content else { return None };
                let item = items.get(p.keyboard.unwrap_or_else(|| p.first_item()))?;
                (p.shown && IsWindow(HWND(item.hwnd as _)).as_bool()).then_some(Action::Pick(item.hwnd))
            });
            perform(action);
            LRESULT(0)
        }
        WM_KEYDOWN if matches!(wparam.0, 33 | 34) => {
            change_page(if wparam.0 == 33 { -1 } else { 1 }, 0);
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
        WM_TIMER if wparam.0 == DEFER_TIMER => {
            let _ = KillTimer(hwnd, DEFER_TIMER);
            if let Some(run) = DEFERRED.with(|d| d.borrow_mut().take()) {
                run();
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == INTENT_TIMER => {
            run_hover_intent(hwnd);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == REFRESH_TIMER => {
            refresh_picker();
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
    fn arrows_follow_previews_across_pages_and_stop_at_edges() {
        let mut p = test_picker(40, 144, WORK);
        for i in 0..40 {
            p.navigate(39);
            assert_eq!(p.keyboard, Some(i));
            assert!((p.first_item()..p.first_item() + p.rects.len()).contains(&i));
        }
        p.navigate(39);
        assert_eq!(p.keyboard, Some(39));
        p.navigate(36);
        assert_eq!(p.page, 0);
        p.navigate(37);
        assert_eq!(p.keyboard, Some(0));
    }

    fn test_picker(count: usize, dpi: u32, work: RECT) -> Popover {
        let items = (0..count).map(|i| PickerItem {
            hwnd: 0,
            title: format!("Window {i}"),
            minimized: false,
            workspace_label: None,
            icon: None,
        }).collect();
        let content = PopoverContent::Windows(items);
        let (size, rects) = layout(&content, dpi, work);
        let now = Instant::now();
        Popover {
            hwnd: HWND::default(),
            gpu: None,
            backdrop: false,
            anchor: None,
            icon: RECT::default(),
            content,
            dpi,
            size,
            work,
            rects,
            page: 0,
            wheel_remainder: 0,
            pos: (0, 0),
            opened_at: now,
            by_hover: true,
            last_inside: now,
            keyboard: None,
            hover: None,
            pressed: None,
            glows: Vec::new(),
            return_focus: None,
            shown: true,
            closing_at: None,
            previews_synced: false,
            stills: Vec::new(),
            still_bitmaps: RefCell::new(HashMap::new()),
        }
    }

    #[test]
    fn crowded_picker_keeps_every_window_reachable_and_close_targets_in_sync() {
        let work = RECT { left: -1280, top: 40, right: 0, bottom: 720 };
        for dpi in [96, 144, 192] {
            let mut p = test_picker(37, dpi, work);
            assert!(p.pages() > 1);
            let panel = popover_rect(RECT { left: -50, right: 0, top: 660, bottom: 710 }, p.size, work, 12, 8);
            assert!(panel.left >= work.left && panel.top >= work.top && panel.right <= work.right && panel.bottom <= work.bottom);
            let mut seen = Vec::new();
            loop {
                for card in &p.rects {
                    let item = hit(&p, card.left + 5, card.top + 5);
                    let close = close_rect(*card, dpi);
                    let button = hit(&p, close.left + 1, close.top + 1);
                    if let Some(Hit::Item(index)) = item {
                        assert_eq!(button, Some(Hit::Close(index)));
                        seen.push(index);
                    } else {
                        assert_eq!(button, None);
                    }
                }
                let Some(next) = p.page_button(1) else { break };
                assert_eq!(hit(&p, next.left + 5, next.top + 5), Some(Hit::Page(1)));
                p.pressed = Some(Hit::Close(0));
                assert!(p.turn_page(1));
                assert_eq!(p.pressed, None);
            }
            assert_eq!(seen, (0..37).collect::<Vec<_>>());
            assert!(!p.turn_page(1));
            assert!(p.turn_page(-100));
            assert_eq!(p.page, 0);
            assert!(p.page_button(-1).is_none());
        }
    }

    #[test]
    #[ignore = "exercises the native popover window procedure on a hidden test window"]
    fn hidden_picker_handles_clicks_partial_wheel_steps_and_page_keys() {
        use windows::Win32::UI::WindowsAndMessaging::SendMessageW;
        let hwnd = create_window(false).unwrap();
        let mut panel = test_picker(37, 144, RECT { right: 1280, bottom: 720, ..WORK });
        panel.hwnd = hwnd;
        panel.previews_synced = true;
        let next = panel.page_button(1).unwrap();
        let pt = LPARAM((((next.top + 4) << 16) | (next.left + 4)) as isize);
        POPOVER.with(|slot| *slot.borrow_mut() = Some(panel));
        let page = || POPOVER.with(|slot| slot.borrow().as_ref().unwrap().page);
        // SAFETY: all messages go synchronously to our own hidden HWND.
        // The fixture uses null source handles and never opens an app.
        unsafe {
            SendMessageW(hwnd, WM_LBUTTONUP, WPARAM(0), pt);
            assert_eq!(page(), 0);
            SendMessageW(hwnd, WM_LBUTTONDOWN, WPARAM(0), pt);
            SendMessageW(hwnd, WM_LBUTTONUP, WPARAM(0), pt);
            assert_eq!(page(), 1);
            for expected in [1, 1, 0] {
                SendMessageW(hwnd, WM_MOUSEWHEEL, WPARAM(40 << 16), LPARAM(0));
                assert_eq!(page(), expected);
            }
            for _ in 0..10 {
                SendMessageW(hwnd, WM_KEYDOWN, WPARAM(34), LPARAM(0));
                assert_eq!(page(), 1);
                SendMessageW(hwnd, WM_KEYDOWN, WPARAM(33), LPARAM(0));
                assert_eq!(page(), 0);
            }
            POPOVER.with(|slot| slot.borrow_mut().take());
            super::super::thumbnails::clear(hwnd);
            super::super::tooltips::destroy(hwnd);
            DestroyWindow(hwnd).unwrap();
        }
    }

    #[test]
    fn closing_a_window_never_outgrows_the_existing_surface() {
        for height in [380, 404, 540, 576, 720] {
            let mut previous = (1000, height);
            for count in (2..40).rev() {
                let (size, _) = picker_layout(count, 96, 1000, height);
                assert!(size.0 <= previous.0 && size.1 <= previous.1);
                previous = size;
            }
        }
    }

    #[test]
    fn opaque_picker_paints_both_titles_and_accepts_input_without_a_frame_tick() {
        use windows::Win32::Graphics::Gdi::{
            CreateBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetPixel, SelectObject,
        };
        let panel = test_picker(2, 144, WORK);
        let size = panel.size;
        let dpi = panel.dpi;
        // SAFETY: paint into a private memory DC. Restore the selected
        // bitmap before releasing both resources and checking the result.
        let painted = unsafe {
            let dc = CreateCompatibleDC(None);
            let bitmap = CreateBitmap(size.0, size.1, 1, 32, None);
            let old = SelectObject(dc, bitmap);
            paint_opaque(&panel, dc);
            let background = GetPixel(dc, 0, 0);
            let painted = panel.rects.iter().all(|card| {
                let r = preview_rect(*card, dpi);
                let center = GetPixel(dc, (r.left + r.right) / 2, (r.top + r.bottom) / 2);
                center != background
                    && (r.bottom..card.bottom).any(|y| (r.left..r.right).any(|x| GetPixel(dc, x, y) != background))
            });
            SelectObject(dc, old);
            let _ = DeleteObject(bitmap);
            let _ = DeleteDC(dc);
            painted
        };
        assert!(painted);
        for (i, card) in panel.rects.iter().enumerate() {
            assert_eq!(hit(&panel, card.left + 10, card.top + 10), Some(Hit::Item(i)));
        }
    }

    #[test]
    fn picker_scaling_preserves_the_surface_origin_even_at_rest() {
        let base = Matrix3x2 { M31: 1024.0, M32: 512.0, ..Matrix3x2::identity() };
        for scale in [MIN_SCALE, 0.5, 1.0] {
            let transform = panel_transform(base, scale);
            assert_eq!((transform.M31, transform.M32), (1024.0, 512.0));
            assert_eq!((transform.M11, transform.M22), (scale, scale));
        }
    }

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
        let ((w1, h1), one_row) = picker_layout(3, 96, 2000, 1000);
        assert_eq!(one_row.len(), 3);
        assert!(one_row.iter().all(|r| r.top == one_row[0].top));
        let ((w2, h2), wrapped) = picker_layout(3, 96, 500, 1000);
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

    #[test]
    fn a_preview_keeps_its_window_shape_inside_the_card() {
        let frame = RECT { left: 10, top: 10, right: 210, bottom: 134 };
        // Wide window: full width, centred vertically.
        assert_eq!(fit_rect(1600, 800, frame), RECT { left: 10, top: 22, right: 210, bottom: 122 });
        // Tall window: full height, centred horizontally.
        assert_eq!(fit_rect(500, 1000, frame), RECT { left: 79, top: 10, right: 141, bottom: 134 });
        // A degenerate source fills the frame.
        assert_eq!(fit_rect(0, 0, frame), frame);
    }

    #[test]
    fn the_panel_grows_out_of_its_icon() {
        let full = RECT { left: 100, top: 500, right: 500, bottom: 800 };
        let icon = RECT { left: 280, top: 812, right: 320, bottom: 852 };
        let start = grow_rect(icon, full, 0.25, 0.0);
        assert_eq!((start.right - start.left, start.bottom - start.top), (100, 75), "same shape, a quarter the size");
        assert_eq!(start.bottom, full.bottom, "sitting just above the icon");
        assert_eq!((start.left + start.right) / 2, 300, "centred on the icon");
        assert_eq!(grow_rect(icon, full, 0.25, 1.0), full);
        // An icon near the panel's edge keeps the small panel inside the big one.
        let edge = grow_rect(RECT { left: 90, top: 812, right: 130, bottom: 852 }, full, 0.25, 0.0);
        assert_eq!(edge.left, full.left);
    }
}
