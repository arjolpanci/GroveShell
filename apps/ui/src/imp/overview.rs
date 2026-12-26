//! The Activities overview: the GNOME-style carousel of workspace cards,
//! its open/close zoom animation, dragging (both the carousel itself and
//! individual window previews between cards), type-to-search, and all of
//! the rendering — wallpaper, window-snapshot capture/caching, and the
//! double-buffered paint routine. See the crate-level doc comment for the
//! overall design.

use std::cell::RefCell;
use std::ffi::c_void;
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreatePen, ScreenToClient,
    CreateRoundRectRgn, CreateSolidBrush, DeleteDC, DeleteObject, Ellipse, EndPaint, InvalidateRect,
    FillRect, GetDC, GetStockObject, HBITMAP, HDC, ReleaseDC, RoundRect,
    SelectClipRgn, SelectObject, SetBkMode, SetStretchBltMode, SetTextColor, StretchBlt,
    HALFTONE, HOLLOW_BRUSH, NULL_PEN, PAINTSTRUCT, PS_SOLID, SRCCOPY, TRANSPARENT,
    DT_CENTER, DT_END_ELLIPSIS, DT_SINGLELINE, DT_VCENTER,
};
use windows::Win32::Graphics::GdiPlus::{
    GdipCreateBitmapFromFile, GdipCreateFromHDC, GdipDeleteGraphics, GdipDrawImageRectI, GpBitmap,
    GpGraphics, GpImage,
};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::{
    DrawIconEx, FindWindowW, GetClassLongPtrW, GetClientRect, GetCursorPos, GetForegroundWindow,
    KillTimer, SendMessageW, SetForegroundWindow, SetLayeredWindowAttributes, SetTimer,
    ShowWindow, DI_NORMAL, GCLP_HICON, GCLP_HICONSM, HICON, ICON_BIG, ICON_SMALL, LWA_ALPHA,
    SPI_GETDESKWALLPAPER,
    SW_HIDE, SW_SHOW, SystemParametersInfoW, WM_GETICON,
};

use super::bar::{raise_bars_topmost, refresh_bar_indicator};
use super::calendar::hide_calendar;
use groveshell_motion::{Adjustment, Easing};


use super::monitors::monitors_sorted_by_x;
use super::quick_settings::hide_quick_settings;
use super::monitors::monitor_dpi;
use super::state::{scaled, STATE, ANIM_TIMER_ID, ANIM_TIMER_INTERVAL_MS};
use super::util::{draw_text_in, ease_out, force_foreground, progress_dur, raise_and_activate};
use super::workspaces::commit_workspace_switch;

/// Below this many pixels of horizontal movement, a press-and-release
/// in the overview is treated as a click (focus/cancel/jump-to-page)
/// rather than a carousel drag.
pub(crate) const CAROUSEL_DRAG_CLICK_THRESHOLD_PX: i32 = 6;
/// How long a released drag takes to snap to the nearest workspace page,
/// or a keyboard/hotkey-triggered switch takes to slide into view.
/// Milliseconds rather than a `Duration` because `motion::effective_ms`
/// both takes and returns milliseconds.
pub(crate) const CAROUSEL_SNAP_MS: u32 = 220;

/// A workspace card's width as a fraction of the overview's full
/// (virtual-screen) width — GNOME-style: big enough to read
/// comfortably, small enough that the previous/next cards visibly peek
/// in at the edges.
const CARD_WIDTH_FRACTION: f64 = 0.62;


/// Inset from a card's edges to where its window grid starts.
const CARD_CONTENT_PADDING: i32 = 28;
/// Gap between grid cells.
const THUMB_GAP: i32 = 20;
const THUMB_ICON_SIZE: i32 = 28;

/// How much a card (and everything on it) shrinks as it moves away
/// from the carousel focus, as a fraction of full size — the focused
/// workspace reads slightly larger than its neighbors, GNOME-style.
/// Driven continuously by the carousel's value, so the size change
/// eases in and out with the drag/slide instead of snapping.
///
/// Derived from `WORKSPACE_INACTIVE_SCALE` rather than being its own
/// number: this one drives hit-testing (`displayed_rect`) and the GDI
/// painter, that one drives the GPU transform. When they disagreed
/// (0.10 against GNOME's 0.06) a neighbour card was drawn 6% shrunk and
/// clicked as 10% shrunk, so a click near a visible preview's edge
/// missed it and fell through to the empty-page handler.
const CARD_UNFOCUS_SHRINK: f64 = 1.0 - super::overview_layout::WORKSPACE_INACTIVE_SCALE;
/// Corner radius of a workspace card (96-DPI, see [`scaled`]).
const CARD_CORNER_RADIUS: i32 = 20;
/// Corner radius of a window preview within a card (96-DPI).
const THUMB_CORNER_RADIUS: i32 = 8;
/// The overview's zoom-out/zoom-in open/close animation runs between
/// this scale (current card blown up to roughly monitor size —
/// `1 / CARD_WIDTH_FRACTION` makes the card's width match the
/// monitor's) and 1.0 (its normal carousel size).
const OVERVIEW_ZOOM_MAX: f64 = 1.0 / CARD_WIDTH_FRACTION;

/// How long a dragged window's ghost takes to pop in at pickup or pop
/// out at drop (see `WindowPopAnim`).
pub(crate) const WINDOW_POP_DURATION: Duration = Duration::from_millis(140);
/// How long the hover glow takes to ease to full intensity once the
/// pointer settles over a card while dragging a window.
pub(crate) const WINDOW_HOVER_GLOW_DURATION: Duration = Duration::from_millis(220);


/// One window's grid slot within its workspace's card — a fixed,
/// synthetic layout position (see `layout_grid`), *not* the window's
/// real screen position/size. All rects are `overview_hwnd`-local,
/// **page-local** (pre-carousel-shift) client-area coordinates — the
/// horizontal carousel offset is applied on top of `rect`/`icon_rect`
/// only at the moment they're pushed to DWM, painted, or hit-tested
/// (see `displayed_rect`).
pub(crate) struct ThumbAnim {
    pub(crate) hwnd: HWND,
    /// Used only for placeholder rendering.
    pub(crate) title: String,
    /// The window/app icon drawn at `icon_rect`, if one could be
    /// queried (`window_icon`) — owned by the window/class, never
    /// destroyed by this shell.
    pub(crate) icon: Option<HICON>,
    /// Which carousel page (workspace index, fixed for the lifetime of
    /// one overview session) this belongs to.
    pub(crate) page: usize,
    /// This window's grid-slot rect, aspect-fit within its cell.
    pub(crate) rect: RECT,
    /// Icon badge rect, directly below `rect`.
    pub(crate) icon_rect: RECT,
    /// Where this window actually sits on screen, in overview-client
    /// coordinates — the rect it flies out of when Activities opens and
    /// back into when it closes.
    ///
    /// `None` for a window that has no on-screen position to fly from: one
    /// parked on another workspace (hidden, so its real rect is stale) or
    /// minimized. Those just fade with the card instead, which is the
    /// honest thing to show for a window that is not actually anywhere.
    pub(crate) home: Option<RECT>,
    /// The part of the window `home` shows, in the window's own
    /// coordinates: its visible frame, without the invisible resize
    /// border, cut off at the monitor's edge. `None` with `home`.
    pub(crate) source: Option<RECT>,
}

impl ThumbAnim {
    /// Keep the slot the user clicked. Only the desktop end and its
    /// matching DWM crop change when a window comes out of minimization.
    fn update_destination(&mut self, placement: Option<(RECT, RECT)>) {
        if let Some((home, source)) = placement {
            self.home = Some(home);
            self.source = Some(source);
        }
    }
}

/// A failed initial activation can be retried. Once focus was handed
/// over, a different foreground app is a newer choice than ours.
fn keep_foreground(yield_focus: bool, foreground: HWND, overview: HWND, target: Option<HWND>) -> bool {
    yield_focus && !foreground.is_invalid() && foreground != overview && Some(foreground) != target
}

/// One workspace's card background rect — fixed once built (`page`
/// only ever moves via the carousel shift, never animated in place;
/// see the module docs on why the old "zoom from real position"
/// animation no longer applies once windows are grid-arranged instead
/// of position-accurate).
pub(crate) struct CardAnim {
    pub(crate) page: usize,
    pub(crate) rect: RECT,
}

/// An in-progress pointer drag through the carousel, started on
/// `WM_LBUTTONDOWN` while the overview is `Open`.
pub(crate) struct CarouselDrag {
    pub(crate) start_x: i32,
    /// Where the carousel sat when the press landed — the value a
    /// below-threshold "drag" is restored to before it is treated as a
    /// click.
    pub(crate) start_offset: f64,
    /// Last pointer x, so each move feeds the tracker a delta rather
    /// than an absolute position.
    pub(crate) last_x: i32,
    /// The physics. A released drag lands through the same projection a
    /// scroll fling does, so both feel alike.
    pub(crate) tracker: groveshell_motion::SwipeTracker,
    /// Furthest horizontal distance from `start_x` seen so far, used at
    /// release time to distinguish a drag from a plain click.
    pub(crate) max_delta: i32,
}

/// Everything one monitor's Activities overview needs that isn't just
/// "the window handle" — mirrors what used to be flat fields on
/// `AppState` before each monitor got its own overview. One of these
/// exists per currently-connected monitor, keyed by device name in
/// `AppState.overviews`.
pub(crate) struct OverviewInstance {
    pub(crate) hwnd: HWND,
    pub(crate) mode: OverviewMode,
    /// How open this overview is: 0.0 the desktop, 1.0 the window
    /// picker. The single value every surface derives from — see
    /// `overview_layout`.
    pub(crate) adjustment: Adjustment,
    /// Current horizontal scroll position through *this monitor's*
    /// carousel, in page units. Only meaningful while `mode` isn't
    /// `Closed`. On the same machinery as `adjustment`, so a drag, a
    /// fling and a keyboard switch all share one code path.
    pub(crate) carousel: Adjustment,
    pub(crate) carousel_drag: Option<CarouselDrag>,
    pub(crate) carousel_close_after: Option<HWND>,
    /// Focus this window once the overview has finished closing.
    pub(crate) close_after: Option<HWND>,
    /// Close once the carousel lands. Set for a sideways swipe on the
    /// desktop, which builds the overview at rest only so the
    /// workspaces can slide under the fingers.
    pub(crate) close_on_carousel_land: bool,
    /// A launch is pending or the initial activation succeeded. Respect
    /// any later foreground change instead of undoing it on the last tick.
    pub(crate) yield_focus: bool,
    /// A page rebuild was asked for while something was moving, and is
    /// owed once it settles; see `rebuild_open_overview_pages`.
    pub(crate) rebuild_deferred: bool,
    /// Whether the frame timer is running, as far as gesture input
    /// knows. `SetTimer` on a running timer restarts its countdown, so
    /// arming it on every touchpad report (one each ~8ms against a 15ms
    /// timer) kept it from ever firing: the fingers moved and nothing was
    /// drawn. Gesture input arms it only when this is clear; the tick
    /// clears it when it stops the timer.
    pub(crate) anim_armed: bool,
    pub(crate) window_drag: Option<WindowDrag>,
    pub(crate) dock_drag: Option<super::dock::DockDrag>,
    pub(crate) window_pop_anim: Option<WindowPopAnim>,
    pub(crate) hover_thumb: Option<(isize, std::time::Instant)>,
    pub(crate) dock_apps: Vec<super::dock::DockApp>,
    pub(crate) dock_hover: Option<(usize, std::time::Instant)>,
    /// The dash's wave magnification, following the pointer while it is
    /// over the dash. Kept separate from `dock_hover` (the single hovered
    /// icon, for the ring) because the wave needs the continuous pointer
    /// position and eases on its own clock.
    pub(crate) dock_wave: super::dock::DockWave,
    /// Type-to-search: the query, its results and the selection.
    pub(crate) search: super::search::sections::SearchState,
    pub(crate) search_dim: Adjustment,
    opened: bool,
    /// When the composed overview may show itself, after being opened.
    ///
    /// DWM takes a frame or two to start drawing a newly registered live
    /// preview. Shown opaque straight away, the overview's first frames
    /// had every window as a blank plate where its picture was about to
    /// be. So the window is first shown with nothing of its own visible:
    /// the previews come up exactly over the windows they are of, which
    /// changes nothing on screen, and only then does the rest appear
    /// behind them and the motion start.
    pub(crate) reveal_at: Option<Instant>,
    /// Whether revealing should also start the ease to the picker. Not
    /// for a gesture, where the fingers own the value.
    pub(crate) ease_on_reveal: bool,
    /// `None` if GPU rendering isn't available for this window (see
    /// `gpu::is_enabled`) or this specific window's DirectComposition
    /// setup failed — `paint_overview`/`repaint_overview`/
    /// `on_animation_tick` all fall back to plain GDI in that case,
    /// unchanged from before this feature existed.
    #[allow(dead_code)] // read starting in a later task (card/root GPU painting)
    pub(crate) gpu: Option<super::overview_gpu::OverviewGpuState>,
}

impl OverviewInstance {
    pub(crate) fn new(hwnd: HWND, width: i32, height: i32) -> Self {
        Self {
            hwnd,
            mode: OverviewMode::Closed,
            adjustment: Adjustment::new(0.0, 1.0, 0.0),
            // The upper bound is the page count, learned per session in
            // `build_carousel_pages`; until then a single page.
            carousel: Adjustment::new(0.0, 0.0, 0.0),
            carousel_drag: None,
            carousel_close_after: None,
            close_after: None,
            close_on_carousel_land: false,
            yield_focus: false,
            rebuild_deferred: false,
            anim_armed: false,
            window_drag: None,
            dock_drag: None,
            window_pop_anim: None,
            hover_thumb: None,
            dock_apps: Vec::new(),
            dock_hover: None,
            dock_wave: super::dock::DockWave::new(),
            search: Default::default(),
            search_dim: Adjustment::new(0., 1., 0.),
            opened: false,
            reveal_at: None,
            ease_on_reveal: false,
            gpu: super::overview_gpu::create(hwnd, width, height),
        }
    }

    /// Drops the preview hover, ring included.
    ///
    /// `hover_thumb` and the ring's visual are two halves of one state.
    /// Clearing only the field left the ring painted at its last rect —
    /// and stuck there, because the next pointer move saw "no hover
    /// before, no hover now" and had nothing to update.
    pub(crate) fn clear_thumb_hover(&mut self) {
        self.hover_thumb = None;
        // The close button belongs to the hovered preview.
        super::close_button::hide();
        if let Some(gpu) = self.gpu.as_mut() {
            super::overview_gpu::set_hover_ring(gpu, None, 0.0);
        }
    }

    /// The dragged window's ghost: which window, and where it is right
    /// now. `None` when nothing is being dragged and no drop-out pop is
    /// still shrinking.
    ///
    /// A live drag follows the cursor at full size unless a pickup pop is
    /// still growing in; once the drag ends, the drop-out pop shrinks the
    /// ghost back to nothing at the frozen release point.
    ///
    /// One place computes this because two things consume it — the live
    /// DWM preview that follows the cursor, and the still that stands in
    /// for windows DWM cannot preview.
    pub(crate) fn ghost(&self) -> Option<(isize, groveshell_motion::RectF)> {
        let (cx, cy, base_w, base_h, hwnd, pop) = match self.window_drag.as_ref() {
            Some(drag) if !drag.picked_up() => return None,
            Some(drag) => {
                let pop = match &self.window_pop_anim {
                    Some(p) if p.growing && p.hwnd == drag.hwnd => {
                        ease_out(progress_dur(p.started, WINDOW_POP_DURATION))
                    }
                    _ => 1.0,
                };
                (drag.cur_x, drag.cur_y, drag.base_w, drag.base_h, drag.hwnd, pop)
            }
            None => {
                let p = self.window_pop_anim.as_ref().filter(|p| !p.growing)?;
                let (x, y) = p.at?;
                let pop = 1.0 - ease_out(progress_dur(p.started, WINDOW_POP_DURATION));
                (x, y, p.base_w, p.base_h, p.hwnd, pop)
            }
        };
        if pop <= 0.001 {
            return None;
        }
        Some((
            hwnd,
            super::overview_layout::ghost_rect(
                cx as f64,
                cy as f64,
                base_w as f64,
                base_h as f64,
                pop,
            ),
        ))
    }
}

/// Whether this monitor's overview exists at all. How *open* it is
/// lives in `OverviewInstance::adjustment`, not here.
///
/// Until 2026-10-13 this enum carried `Opening`/`Open`/`Closing`, each
/// with its own `started: Instant`. That shape could not be driven to an
/// arbitrary point, so no gesture could track a finger, and a reversal
/// had to restart from a nominal state and visibly jumped. One
/// continuous progress value removes all three variants: opening,
/// closing, resting and being dragged are the adjustment's value plus
/// who owns it.
pub(crate) enum OverviewMode {
    Closed,
    /// Built and visible at some progress in `0.0..=1.0`. Fully hidden
    /// is `Closed`; everything else, including a half-dragged overview,
    /// is `Live`. `thumbs[].rect`/`cards[].rect` are what clicks are
    /// hit-tested against, after the carousel shift is applied.
    Live {
        thumbs: Vec<ThumbAnim>,
        cards: Vec<CardAnim>,
    },
}

impl OverviewMode {
    // An empty workspace needs a frame with no previews. A closing
    // overlay must retain its last frame until ShowWindow hides it.
    fn frame_thumbs(&self) -> Option<&[ThumbAnim]> {
        match self {
            Self::Live { thumbs, .. } => Some(thumbs),
            Self::Closed => None,
        }
    }
}

/// One window preview being dragged between cards in the overview.
pub(crate) struct WindowDrag {
    // Keep the press monitor's tolerance even when capture crosses displays.
    click_limit: i32,
    pub(crate) hwnd: isize,
    pub(crate) from_page: usize,
    pub(crate) start_x: i32,
    pub(crate) start_y: i32,
    pub(crate) cur_x: i32,
    pub(crate) cur_y: i32,
    /// Peak pointer travel, for the click-vs-drag threshold (same idea
    /// as `CarouselDrag::max_delta`).
    pub(crate) max_delta: i32,
    /// Untransformed slot size — the key into the pre-scaled snapshot
    /// cache used to paint the drag ghost.
    pub(crate) base_w: i32,
    pub(crate) base_h: i32,
    /// Which card the pointer currently sits over, and when it started
    /// sitting there — drives the hover glow's ease-in (see
    /// `WINDOW_HOVER_GLOW_DURATION`); resets whenever the hovered card
    /// changes.
    pub(crate) hover_page: Option<usize>,
    pub(crate) hover_started: Instant,
}

impl WindowDrag {
    fn pressed(hwnd: isize, from_page: usize, x: i32, y: i32, base_w: i32, base_h: i32, dpi: u32) -> Self {
        Self {
            click_limit: scaled(6, dpi),
            hwnd, from_page, start_x: x, start_y: y, cur_x: x, cur_y: y,
            max_delta: 0, base_w, base_h, hover_page: None, hover_started: Instant::now(),
        }
    }

    fn picked_up(&self) -> bool {
        self.max_delta > self.click_limit
    }

    // Peak travel keeps a drag active even if the pointer doubles back.
    fn move_to(&mut self, x: i32, y: i32) -> Option<WindowPopAnim> {
        let was_dragging = self.picked_up();
        self.cur_x = x;
        self.cur_y = y;
        let travel = (x - self.start_x).abs().max((y - self.start_y).abs());
        self.max_delta = self.max_delta.max(travel);
        (!was_dragging && self.picked_up()).then(|| WindowPopAnim {
            started: Instant::now(),
            hwnd: self.hwnd,
            base_w: self.base_w,
            base_h: self.base_h,
            at: None,
            growing: true,
        })
    }
}

/// A short pop in/out of the drag ghost: grows from nothing when a
/// window is first picked up (so it visibly "snaps out" of its
/// workspace rather than appearing full-size instantly), and shrinks
/// back to nothing at the release point when dropped (landing in the
/// new workspace or cancelling back into the old one) — both ends of
/// the drag read as a deliberate motion instead of a teleport. Driven
/// by the same `ANIM_TIMER` as the carousel/fade animations; see
/// `on_animation_tick`.
pub(crate) struct WindowPopAnim {
    pub(crate) started: Instant,
    pub(crate) hwnd: isize,
    pub(crate) base_w: i32,
    pub(crate) base_h: i32,
    /// Screen point the ghost pops in/out around. For a pickup this
    /// tracks the live cursor (read from `AppState::window_drag`
    /// while the drag is still active); for a drop the drag is already
    /// gone, so the release point is frozen here instead.
    pub(crate) at: Option<(i32, i32)>,
    /// `true` grows 0 -> full size (pickup); `false` shrinks full -> 0
    /// (drop, whether the move landed or was cancelled).
    pub(crate) growing: bool,
}

enum OverviewHit {
    Window { page: usize, hwnd: HWND },
    EmptyPage { page: usize },
}

/// The fixed, page-local rect every workspace's card occupies (GNOME-
/// style: a large card sized as a fraction of the *primary monitor's*
/// width — not the full multi-monitor virtual screen, which on a
/// multi-monitor setup is much wider than any one screen and would
/// produce a card spanning most of both monitors — vertically centered
/// in the space below the bar and above the future dock, horizontally
/// centered on the primary monitor specifically so the focused card
/// actually sits on the screen the user is looking at), plus the
/// page-to-page pitch (card width + gap) the carousel spaces pages
/// apart by. Recomputed on demand rather than cached: cheap, and
/// consistent with the rest of this module not handling live
/// display-topology changes.
pub(crate) fn card_layout(monitor: &str) -> (RECT, i32) {
    // One geometry, not two. This used to compute its own card rect from
    // CARD_WIDTH_FRACTION/CARD_MARGIN_*; `overview_layout` now owns the
    // overview's proportions (GNOME's ratios), and everything that needs
    // "where is the focused card and how far apart are pages" —
    // hit-testing, the GDI painter, the card surfaces, the grid — reads
    // it through here. Two layout systems coexisting is what made the
    // previews render at their real positions instead of their slots:
    // the card surface was stretched from one system's rect to the
    // other's, and every child inherited that stretch.
    let Some(input) = layout_input(monitor) else {
        // Monitor vanished mid-frame (hotplug race) — degrade to a
        // primary-anchored guess rather than panicking; this monitor's
        // overview is about to be torn down anyway.
        return card_layout_fallback(&monitors_sorted_by_x());
    };
    let layout = super::overview_layout::layout_for_state(
        super::overview_layout::ControlsState::WindowPicker,
        &input,
    );
    (
        RECT {
            left: layout.card.left.round() as i32,
            top: layout.card.top.round() as i32,
            right: layout.card.right.round() as i32,
            bottom: layout.card.bottom.round() as i32,
        },
        layout.pitch.round().max(1.0) as i32,
    )
}

/// Fallback for `card_layout` when the requested monitor has already
/// vanished (hotplug race): re-anchor to the primary (or first) monitor
/// so the last frame before this monitor's overview is torn down still
/// produces a sane layout instead of panicking.
fn card_layout_fallback(monitors: &[super::monitors::MonitorInfo]) -> (RECT, i32) {
    let reference = monitors.iter().find(|m| m.is_primary).or_else(|| monitors.first());
    match reference {
        // Guarded against recursing back into the vanished monitor: this
        // re-enters `card_layout` only for a monitor that is still in the
        // layout snapshot, so its `layout_input` resolves.
        Some(m) if super::monitors::layout_metrics(&m.device_name).is_some() => {
            let device_name = m.device_name.clone();
            card_layout(&device_name)
        }
        _ => (RECT { left: 0, top: 0, right: 1920, bottom: 1080 }, 1920),
    }
}

/// Arranges `windows` in a simple auto grid within `card` — GNOME-
/// style: their assigned slot, not their real screen position/size —
/// each slot aspect-fit (letterboxed, not stretched/distorted) within
/// its cell, with room left below for a small icon badge. Returns
/// `(thumbnail_slot_rect, icon_rect, window)` triples in the same
/// order as `windows`.
fn layout_grid(
    card: RECT,
    dpi: u32,
    windows: Vec<groveshell_window_model::WindowRecord>,
) -> Vec<(RECT, RECT, groveshell_window_model::WindowRecord)> {
    if windows.is_empty() {
        return Vec::new();
    }

    let padding = scaled(CARD_CONTENT_PADDING, dpi);
    let content = RECT {
        left: card.left + padding,
        top: card.top + padding,
        right: card.right - padding,
        bottom: card.bottom - padding,
    };
    let n = windows.len();
    let cols = (n as f64).sqrt().ceil().max(1.0) as i32;
    let rows = (n as i32 + cols - 1) / cols;

    let icon_size = scaled(THUMB_ICON_SIZE, dpi);
    let thumb_gap = scaled(THUMB_GAP, dpi);
    let cell_w = ((content.right - content.left).max(1)) / cols;
    let cell_h = ((content.bottom - content.top).max(1)) / rows;
    // The icon badge straddles the preview's bottom edge (centered on
    // it), so only its protruding lower half needs reserved room.
    let icon_band_h = icon_size / 2;
    let slot_w = (cell_w - thumb_gap).max(1);
    let slot_h = (cell_h - thumb_gap - icon_band_h).max(1);

    windows
        .into_iter()
        .enumerate()
        .map(|(i, window)| {
            let col = i as i32 % cols;
            let row = i as i32 / cols;
            let cell_left = content.left + col * cell_w;
            let cell_top = content.top + row * cell_h;

            let src_w = (window.rect.right - window.rect.left).max(1) as f64;
            let src_h = (window.rect.bottom - window.rect.top).max(1) as f64;
            let src_aspect = src_w / src_h;
            let slot_aspect = slot_w as f64 / slot_h as f64;
            let (fit_w, fit_h) = if src_aspect > slot_aspect {
                (slot_w, ((slot_w as f64 / src_aspect).round() as i32).max(1))
            } else {
                (((slot_h as f64 * src_aspect).round() as i32).max(1), slot_h)
            };

            let thumb_left = cell_left + (cell_w - fit_w) / 2;
            let thumb_top = cell_top + (cell_h - icon_band_h - fit_h) / 2;
            let thumb_rect = RECT {
                left: thumb_left,
                top: thumb_top,
                right: thumb_left + fit_w,
                bottom: thumb_top + fit_h,
            };

            // Centered on the preview's bottom edge — half over the
            // window, half below it (drawn after the preview, so the
            // overlap actually shows).
            let icon_left = thumb_left + (fit_w - icon_size) / 2;
            let icon_top = thumb_rect.bottom - icon_size / 2;
            let icon_rect = RECT {
                left: icon_left,
                top: icon_top,
                right: icon_left + icon_size,
                bottom: icon_top + icon_size,
            };

            (thumb_rect, icon_rect, window)
        })
        .collect()
}

/// Best-effort small icon for `hwnd` — first the window's own current
/// icon (`WM_GETICON`, which reflects e.g. a per-document icon some
/// apps set), falling back to its window class's icon. Returned handles
/// are owned by the window/class itself and must never be destroyed
/// here.
pub(crate) fn window_icon(hwnd: HWND) -> Option<HICON> {
    // SAFETY: `hwnd` is a live top-level window; both queries are
    // synchronous and read-only.
    unsafe {
        let small = SendMessageW(hwnd, WM_GETICON, WPARAM(ICON_SMALL as usize), LPARAM(0));
        if small.0 != 0 {
            return Some(HICON(small.0 as *mut c_void));
        }
        let class_icon = GetClassLongPtrW(hwnd, GCLP_HICONSM);
        if class_icon != 0 {
            return Some(HICON(class_icon as *mut c_void));
        }
        None
    }
}

/// Same idea as `window_icon`, but the window's/class's *big* icon
/// (`ICON_BIG`/`GCLP_HICON`, typically 32x32) rather than the small one
/// (typically 16x16) — for contexts that render much larger than a
/// thumbnail badge, like a running-but-unpinned app's dock entry. Falls
/// back to `window_icon`'s small icon if the window has no big icon of
/// its own, still better than nothing.
pub(crate) fn window_icon_large(hwnd: HWND) -> Option<HICON> {
    // SAFETY: same contract as `window_icon`.
    unsafe {
        let big = SendMessageW(hwnd, WM_GETICON, WPARAM(ICON_BIG as usize), LPARAM(0));
        if big.0 != 0 {
            return Some(HICON(big.0 as *mut c_void));
        }
        let class_icon = GetClassLongPtrW(hwnd, GCLP_HICON);
        if class_icon != 0 {
            return Some(HICON(class_icon as *mut c_void));
        }
    }
    window_icon(hwnd)
}

/// Where a page-local rect actually appears right now: translated by
/// the carousel scroll (page `page` sits at `(page - offset) * pitch`
/// pixels from its own local origin), then shrunk toward that page's
/// card center by how far the page is from the carousel focus (see
/// `CARD_UNFOCUS_SHRINK` — this is what makes the focused card bigger
/// than its neighbors, smoothly, since it's a pure function of
/// `offset`). Applied only at the moment a rect is painted or
/// hit-tested — never baked back into `ThumbAnim`/`CardAnim::rect`.
pub(crate) fn displayed_rect(base: RECT, page: usize, offset: f64, pitch: i32, card: RECT) -> RECT {
    let dx = (page as f64 - offset) * pitch as f64;
    let s = 1.0 - CARD_UNFOCUS_SHRINK * (page as f64 - offset).abs().min(1.0);
    let cx = (card.left + card.right) as f64 / 2.0 + dx;
    let cy = (card.top + card.bottom) as f64 / 2.0;
    let map_x = |x: i32| (cx + (x as f64 + dx - cx) * s).round() as i32;
    let map_y = |y: i32| (cy + (y as f64 - cy) * s).round() as i32;
    RECT {
        left: map_x(base.left),
        top: map_y(base.top),
        right: map_x(base.right),
        bottom: map_y(base.bottom),
    }
}

/// How far below its resting place the overview dock sits at `settle`.
///
/// `settle` is 1.0 once the dock has arrived and 0.0 when it is parked at
/// the monitor's bottom edge, where the desktop dock lives — so the dock
/// slides up into the overview and back down on close rather than
/// appearing and vanishing on the spot.
///
/// Pure, so the travel is testable without a monitor: `bar_top` is the
/// dock bar's resting top in overview-client coordinates, `monitor_bottom`
/// the overview's height.
pub(crate) fn dock_slide_offset(settle: f64, bar_top: i32, monitor_bottom: i32) -> i32 {
    let settle = settle.clamp(0.0, 1.0);
    let travel = (monitor_bottom - bar_top).max(0);
    ((travel as f64) * (1.0 - settle)).round() as i32
}

/// Scales `r` about `(anchor_x, anchor_y)` by `s` — the open/close
/// zoom transform, applied on top of `displayed_rect` at paint time
/// only (input never round-trips, so no drift).
pub(crate) fn zoom_rect(r: RECT, anchor_x: f64, anchor_y: f64, s: f64) -> RECT {
    let map_x = |x: i32| (anchor_x + (x as f64 - anchor_x) * s).round() as i32;
    let map_y = |y: i32| (anchor_y + (y as f64 - anchor_y) * s).round() as i32;
    RECT {
        left: map_x(r.left),
        top: map_y(r.top),
        right: map_x(r.right),
        bottom: map_y(r.bottom),
    }
}

/// One snap point per workspace page. Never empty: a monitor always has
/// at least the workspace it is currently showing, and an empty
/// snap-point list would make every projection and clamp a no-op.
pub(crate) fn carousel_snap_points(page_count: usize) -> Vec<f64> {
    (0..page_count.max(1)).map(|i| i as f64).collect()
}

/// How many workspace pages this monitor's overview has, and which one
/// is current — what the strip needs to lay itself out and highlight.
///
/// Takes a **shared** `STATE` borrow, and every caller is itself inside
/// one (the paint paths). That is sound — `RefCell` allows any number of
/// concurrent shared borrows — but it means this must never be changed
/// to `borrow_mut`, and must not be called from a `borrow_mut` scope:
/// either would panic. See `state::ANIMATION_SCALE` for the `Cell`
/// mirror pattern to use if it ever needs mutable access.
pub(crate) fn strip_pages(monitor: &str) -> (usize, usize) {
    STATE.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|st| st.workspaces.get(monitor))
            .map(|t| (t.workspace_ids().len(), t.current_index()))
            .unwrap_or((1, 0))
    })
}

/// Every workspace's windows as the strip outlines them: per page, the
/// visible frame of each window in overview-client coordinates, bottom
/// window first so later outlines overlap earlier ones the way the
/// windows do. Parked windows report where they will be once their
/// workspace is current again; minimized ones are left out, as they are
/// nowhere on the desktop the miniature stands for.
pub(crate) fn strip_outlines(monitor: &str) -> Vec<Vec<(isize, RECT)>> {
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic};

    let pages: Vec<Vec<isize>> = STATE.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|st| st.workspaces.get(monitor))
            .map(|t| t.workspace_ids().iter().map(|&id| t.windows_on(id)).collect())
            .unwrap_or_default()
    });
    let origin = super::monitors::monitors_sorted_by_x()
        .iter()
        .find(|m| m.device_name == monitor)
        .map(|m| m.rect)
        .unwrap_or_default();
    let stacking = z_order();

    pages
        .into_iter()
        .map(|mut hwnds| {
            hwnds.sort_by_key(|h| std::cmp::Reverse(stacking.iter().position(|s| s == h).unwrap_or(usize::MAX)));
            hwnds
                .into_iter()
                .filter_map(|h| {
                    let hwnd = HWND(h as *mut c_void);
                    // SAFETY: plain queries; a stale handle fails rather
                    // than misbehaves, and `r` is written only on success.
                    unsafe {
                        if IsIconic(hwnd).as_bool() {
                            return None;
                        }
                        let mut r = RECT::default();
                        let framed = DwmGetWindowAttribute(
                            hwnd,
                            DWMWA_EXTENDED_FRAME_BOUNDS,
                            &mut r as *mut RECT as *mut c_void,
                            core::mem::size_of::<RECT>() as u32,
                        )
                        .is_ok();
                        if !framed && GetWindowRect(hwnd, &mut r).is_err() {
                            return None;
                        }
                        let r = super::workspaces::unparked_rect(r);
                        Some((h, RECT {
                            left: r.left - origin.left,
                            top: r.top - origin.top,
                            right: r.right - origin.left,
                            bottom: r.bottom - origin.top,
                        }))
                    }
                })
                .collect()
        })
        .collect()
}

/// Which strip page `(x, y)` falls on, if any. Overview-client coords.
fn strip_hit(monitor: &str, x: i32, y: i32) -> Option<usize> {
    let input = layout_input(monitor)?;
    let layout = super::overview_layout::layout_for_state(
        super::overview_layout::ControlsState::WindowPicker,
        &input,
    );
    let (pages, _) = strip_pages(monitor);
    super::overview_layout::strip_page_at(
        layout.strip,
        pages,
        input.monitor_aspect,
        x as f64,
        y as f64,
    )
}

/// How open this monitor's overview is, 0.0 when closed or absent.
///
/// Consumed by the desktop dock in the next task.
///
/// Reads and releases the `STATE` borrow before returning, so a caller
/// may use the result while taking its own borrow — the desktop dock's
/// tick does exactly that.
#[allow(dead_code, reason = "the desktop dock reads this in the next task")]
pub(crate) fn progress(monitor: &str) -> f64 {
    STATE.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|st| st.overviews.get(monitor))
            .map(|ov| ov.adjustment.value())
            .unwrap_or(0.0)
    })
}

/// Everything `overview_layout` needs, measured for `monitor`. `None`
/// when the monitor has vanished mid-frame (hotplug race) — the caller
/// skips the frame, the same race `card_layout`'s fallback exists for.
pub(crate) fn layout_input(monitor: &str) -> Option<super::overview_layout::LayoutInput> {
    let (rect, native_dpi) = super::monitors::layout_metrics(monitor)?;
    let dpi = super::monitors::overview_dpi(native_dpi);
    let bar = scaled(super::state::bar_height_config(), native_dpi) as f64;
    let width = (rect.right - rect.left) as f64;
    let height = (rect.bottom - rect.top) as f64;
    Some(super::overview_layout::LayoutInput {
        monitor: groveshell_motion::RectF::new(0.0, 0.0, width, height),
        // Client coordinates: the overview window covers its monitor
        // exactly, so the monitor's top-left is the client origin.
        work_area: groveshell_motion::RectF::new(0.0, bar, width, height),
        dpi,
        // The search panel starts a gap below the bar and is one row
        // tall when empty (`search_layout`), so the band it occupies is
        // gap + row — not just the row. Measuring only the row left the
        // strip tucked under the panel's bottom edge.
        search_height: (super::search::panel::top(dpi) - scaled(super::state::bar_height_config(), dpi)
            + super::search::panel::empty_height(dpi)) as f64,
        dash_height: super::dock::dash_height(dpi) as f64,
        monitor_aspect: if height > 0.0 { width / height } else { 1.0 },
    })
}

/// Re-syncs the workspace tracker (see `workspaces::sync_workspaces`)
/// and builds a fresh `(cards, thumbs)` pair covering *every* current
/// workspace's page — one wallpaper-filled card each (see
/// `card_layout`), each with the workspace's windows gridded inside it
/// (see `layout_grid`). Every preview is painted from a
/// `WINDOW_SNAPSHOTS` capture: parked windows already have their
/// park-time capture, and anything without one (the current
/// workspace's on-screen windows, typically) is captured here, while
/// its pixels are still available. Used both to open the overview and
/// to refresh it in place after a workspace switch
/// (`workspaces::commit_workspace_switch` calls this rather than
/// patching the previous session's pages piecemeal).
pub(crate) fn build_carousel_pages(monitor: &str) -> (Vec<CardAnim>, Vec<ThumbAnim>, usize, Vec<super::dock::DockApp>) {
    let live = super::workspaces::sync_workspaces();

    let (workspace_ids, current_pos): (Vec<groveshell_window_model::workspace::WorkspaceId>, usize) =
        STATE.with(|s| {
            s.borrow()
                .as_ref()
                .and_then(|st| st.workspaces.get(monitor))
                .map(|t| (t.workspace_ids().to_vec(), t.current_index()))
                .unwrap_or_default()
        });

    let (card_rect, _) = card_layout(monitor);
    // The overview window covers its monitor exactly, so the monitor's
    // top-left is the client origin that screen rects convert against.
    let (monitor_rect, native_dpi) = super::monitors::layout_metrics(monitor).unwrap_or((RECT::default(), 96));
    let dpi = super::monitors::overview_dpi(native_dpi);
    let mut cards = Vec::new();
    let mut thumbs = Vec::new();
    for (page, &ws_id) in workspace_ids.iter().enumerate() {
        cards.push(CardAnim { page, rect: card_rect });

        // A page's windows come from its workspace *assignments*, not
        // from what's on screen — parked windows show up in the live
        // snapshot too, so filtering by assignment is what keeps each
        // window on its own page. The snapshot is just a lookup cache
        // here; anything not in it (e.g. a minimized-and-hidden
        // window) falls back to a direct re-inspection.
        let assigned = STATE
            .with(|s| {
                s.borrow()
                    .as_ref()
                    .and_then(|st| st.workspaces.get(monitor))
                    .map(|t| t.windows_on(ws_id))
                    .unwrap_or_default()
            });
        let windows: Vec<groveshell_window_model::WindowRecord> = assigned
            .into_iter()
            .filter_map(|hwnd| {
                live.iter()
                    .find(|w| w.hwnd == hwnd)
                    .cloned()
                    .or_else(|| groveshell_window_model::describe(hwnd))
            })
            .collect();

        for (slot_rect, icon_rect, window) in layout_grid(card_rect, dpi, windows) {
            let source = HWND(window.hwnd as *mut c_void);
            let icon = window_icon(source);

            // Parked windows were captured at park time; on-screen
            // ones (the current workspace, or another monitor's pinned
            // page) are captured now, while their pixels are still
            // renderable. Failure just means this slot paints as a
            // title chip.
            // Only windows DWM will not preview live need a still; see
            // `thumbnails::needs_still_capture`. Capturing one for every
            // window blocked the open path for ~31ms each.
            // SAFETY: a plain query; a stale handle reports false.
            let iconic = unsafe { windows::Win32::UI::WindowsAndMessaging::IsIconic(source).as_bool() };
            if iconic {
                // The latest picture kept from before it was minimized, if
                // any; refreshed every time, so a window minimized again
                // later doesn't show what it looked like the first time.
                if let Some(copy) = super::last_seen::copy_of(window.hwnd) {
                    store_window_snapshot(window.hwnd, copy);
                }
            }
            if super::thumbnails::needs_still_capture(
                super::thumbnails::can_preview(source),
                window_snapshot(window.hwnd).is_some(),
                iconic,
            ) {
                capture_window_snapshot(source);
            }

            let placement = window_home_rect(source, monitor_rect);
            thumbs.push(ThumbAnim {
                hwnd: source,
                title: window.title,
                icon,
                page,
                rect: slot_rect,
                icon_rect,
                home: placement.map(|(home, _)| home),
                source: placement.map(|(_, part)| part),
            });
        }
    }

    // Bottom window first. Previews are stacked in this order, and on
    // the desktop end of the transition they overlap exactly as their
    // windows do, so the order has to be the windows' own.
    stack_bottom_first(&mut thumbs, &z_order());

    let dock_apps = super::dock::build_dock_apps(&super::workspaces::for_dock(live));
    (cards, thumbs, current_pos, dock_apps)
}

/// Every top-level window, topmost first.
fn z_order() -> Vec<isize> {
    use windows::Win32::Foundation::BOOL;
    use windows::Win32::UI::WindowsAndMessaging::EnumWindows;
    unsafe extern "system" fn each(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` is the `Vec` passed below, alive for the
        // whole synchronous enumeration.
        let out = unsafe { &mut *(lparam.0 as *mut Vec<isize>) };
        out.push(hwnd.0 as isize);
        true.into()
    }
    let mut out: Vec<isize> = Vec::new();
    // SAFETY: `out` outlives the call; `EnumWindows` reports top-level
    // windows in z-order.
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut out as *mut Vec<isize> as isize));
    }
    out
}

/// Where a window can be seen on `monitor_rect` right now, as
/// `(home, part)`: the rect in overview-client coordinates, and the same
/// rect in the window's own coordinates. `None` if it has no meaningful
/// place there.
///
/// Used as the start/end point of the fly-out/fly-in animation, so a
/// preview lifts off the actual window and settles back onto it. A
/// hidden or minimized window is excluded: its last rect is stale and
/// flying a preview to an empty patch of desktop would be a lie. A
/// parked one is not: see the end of the function.
///
/// The rect is the window's *visible* frame. `GetWindowRect` includes an
/// invisible resize border on three sides, and a maximized window hangs
/// over the monitor's edges by that much; a preview drawn at that rect
/// starts out larger than the window it stands for.
pub(super) fn window_home_rect(source: HWND, monitor_rect: RECT) -> Option<(RECT, RECT)> {
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
    use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindowVisible};
    // SAFETY: plain queries; a stale handle fails rather than misbehaves.
    unsafe {
        if !IsWindowVisible(source).as_bool() || IsIconic(source).as_bool() {
            return None;
        }
    }
    let mut window = RECT::default();
    // SAFETY: as above; `window` is written only on success.
    if unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(source, &mut window) }.is_err() {
        return None;
    }
    let mut frame = RECT::default();
    // SAFETY: `frame` is a live out-parameter of the size passed.
    let framed = unsafe {
        DwmGetWindowAttribute(
            source,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut frame as *mut RECT as *mut c_void,
            core::mem::size_of::<RECT>() as u32,
        )
    }
    .is_ok();
    let frame = if framed { frame } else { window };
    // A window parked on another workspace is pushed off the bottom of
    // the screen. Its home is where it will be when that workspace is
    // current again, which is where its card shows it at full size: the
    // neighbour a sideways swipe on the desktop slides in.
    let shift = window.top - super::workspaces::unparked_rect(window).top;
    let up = |r: RECT| RECT { top: r.top - shift, bottom: r.bottom - shift, ..r };
    visible_placement(up(window), up(frame), monitor_rect)
}

/// The arithmetic of [`window_home_rect`]: `frame` cut off at the
/// monitor, expressed once against the monitor and once against the
/// window.
pub(crate) fn visible_placement(window: RECT, frame: RECT, monitor: RECT) -> Option<(RECT, RECT)> {
    let seen = RECT {
        left: frame.left.max(monitor.left),
        top: frame.top.max(monitor.top),
        right: frame.right.min(monitor.right),
        bottom: frame.bottom.min(monitor.bottom),
    };
    if seen.right <= seen.left || seen.bottom <= seen.top {
        return None;
    }
    let against = |origin: RECT| RECT {
        left: seen.left - origin.left,
        top: seen.top - origin.top,
        right: seen.right - origin.left,
        bottom: seen.bottom - origin.top,
    };
    Some((against(monitor), against(window)))
}

#[cfg(test)]
mod placement_tests {
    use super::*;

    fn r(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT { left, top, right, bottom }
    }

    #[test]
    fn closing_does_not_undo_a_later_focus_change() {
        let picker = HWND(1 as *mut c_void);
        let selected = HWND(2 as *mut c_void);
        let other = HWND(3 as *mut c_void);
        assert!(keep_foreground(true, other, picker, Some(selected)));
        assert!(keep_foreground(true, other, picker, None));
        assert!(!keep_foreground(false, other, picker, Some(selected)));
        assert!(!keep_foreground(true, picker, picker, Some(selected)));
        assert!(!keep_foreground(true, HWND::default(), picker, Some(selected)));
        assert!(!keep_foreground(true, selected, picker, Some(selected)));
    }

    #[test]
    fn restoring_a_minimized_preview_keeps_its_slot_and_updates_both_endpoints() {
        let slot = r(40, 100, 440, 400);
        let mut thumb = ThumbAnim {
            hwnd: HWND::default(), title: String::new(), icon: None, page: 0,
            rect: slot, icon_rect: RECT::default(), home: None, source: None,
        };
        let monitor = r(-1920, 0, 0, 1080);
        let window = r(-1807, 40, -793, 847);
        let frame = r(-1800, 40, -800, 840);
        thumb.update_destination(visible_placement(window, frame, monitor));
        thumb.update_destination(None); // A transient failed query keeps the last good bounds.
        assert_eq!(thumb.rect, slot);
        assert_eq!(thumb.home, Some(r(120, 40, 1120, 840)));
        assert_eq!(thumb.source, Some(r(7, 0, 1007, 800)));
    }

    #[test]
    fn the_invisible_border_is_left_out() {
        let window = r(93, 100, 907, 607);
        let frame = r(100, 100, 900, 600);
        let (home, part) = visible_placement(window, frame, r(0, 0, 1920, 1080)).unwrap();
        assert_eq!(home, frame);
        assert_eq!(part, r(7, 0, 807, 500));
    }

    #[test]
    fn a_maximized_window_is_cut_off_at_the_monitor() {
        let window = r(-8, -8, 1928, 1088);
        let (home, part) = visible_placement(window, window, r(0, 0, 1920, 1080)).unwrap();
        assert_eq!(home, r(0, 0, 1920, 1080));
        assert_eq!(part, r(8, 8, 1928, 1088));
    }

    #[test]
    fn home_is_relative_to_a_monitor_left_of_the_primary() {
        let monitor = r(-3072, -278, 0, 1642);
        let frame = r(-3000, 0, -2000, 500);
        let (home, part) = visible_placement(frame, frame, monitor).unwrap();
        assert_eq!(home, r(72, 278, 1072, 778));
        assert_eq!(part, r(0, 0, 1000, 500));
    }

    #[test]
    fn a_window_on_another_monitor_has_no_place_on_this_one() {
        let frame = r(2000, 0, 2500, 500);
        assert_eq!(visible_placement(frame, frame, r(0, 0, 1920, 1080)), None);
    }
}

/// How long the live previews are given to come up before the rest of
/// the overview is shown behind them. See `OverviewInstance::reveal_at`.
const REVEAL_DELAY: Duration = Duration::from_millis(40);

/// Shows the overview and fades it in (see the module docs on why
/// there's no per-window position animation anymore): builds every
/// workspace's page (`build_carousel_pages`), keeps the bars visually
/// on top of it (`HWND_TOPMOST` reassertion — the overview is topmost
/// too, and would otherwise win the z-order fight since it's shown
/// after them), and kicks off the fade timer. No-op if the overview
/// isn't currently `Closed` (already open or mid-animation).
pub(crate) fn open_overview(monitor: &str) {
    open_overview_inner(monitor, None)
}

/// Builds and shows the overview parked at `progress` instead of easing
/// it open — what a gesture needs, since the finger owns the value from
/// the first event. No-op if it is already built.
pub(crate) fn open_overview_at(monitor: &str, progress: f64) {
    open_overview_inner(monitor, Some(progress))
}

/// `animate_from` of `None` eases open; `Some(p)` parks at `p` and lets
/// the caller drive.
fn open_overview_inner(monitor: &str, park_at: Option<f64>) {
    let overview_hwnd = STATE.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|st| st.overviews.get(monitor))
            .filter(|ov| matches!(ov.mode, OverviewMode::Closed))
            .map(|ov| ov.hwnd)
    });
    let Some(overview_hwnd) = overview_hwnd else {
        return;
    };

    // The overview covers the same area any open flyout would; keeping
    // one of those open underneath it would just be confusing dead
    // state.
    hide_calendar(false);
    hide_quick_settings(false);

    let (cards, thumbs, current_pos, dock_apps) = build_carousel_pages(monitor);

    // Paint each card's GPU surface (frame/wallpaper) and build one
    // visual per preview now, while `cards`/`thumbs` are still
    // borrowable locals — they're moved into `OverviewMode::Live` below.
    STATE.with(|s| {
        if let Some(state) = s.borrow_mut().as_mut() {
            if let Some(ov) = state.overviews.get_mut(monitor) {
                if let Some(gpu) = ov.gpu.as_mut() {
                    // Static for the life of the window: painting it per
                    // rebuild cost 62ms each time, under the pointer.
                    super::overview_gpu::paint_backdrop_once(gpu);
                    super::overview_gpu::paint_desktop_if_changed(gpu, monitor);
                    super::overview_gpu::rebuild_cards(gpu, &cards);
                    super::overview_gpu::set_card_glow(gpu, monitor, None, 0.0);
                    super::overview_gpu::rebuild_thumbs(gpu, monitor_dpi(monitor), &thumbs);
                }
            }
        }
    });

    // SAFETY: no preconditions.
    let previous_foreground = unsafe { GetForegroundWindow() };
    let page_count = cards.len();

    STATE.with(|s| {
        if let Some(state) = s.borrow_mut().as_mut() {
            state.previous_foreground = previous_foreground;
            if let Some(ov) = state.overviews.get_mut(monitor) {
                ov.carousel.set_bounds(0.0, (page_count.max(1) - 1) as f64);
                ov.carousel.set_value(current_pos as f64);
                ov.carousel_drag = None;
                ov.carousel_close_after = None;
                ov.close_after = None;
                ov.close_on_carousel_land = false;
                ov.yield_focus = false;
                ov.rebuild_deferred = false;
                ov.dock_apps = dock_apps;
                ov.dock_hover = None;
                ov.dock_wave.reset();
                ov.opened = false;
                ov.mode = OverviewMode::Live { thumbs, cards };
                // Start at the desktop and ease to the picker. At 0.0
                // every preview sits exactly on its real window, so the
                // first composed frame is a picture of the desktop and
                // nothing flashes; see `overview_layout::thumb_rect`.
                let composed = ov.gpu.is_some();
                if let Some(gpu) = ov.gpu.as_ref() {
                    gpu.revealed.set(false);
                }
                ov.reveal_at = composed.then(|| Instant::now() + REVEAL_DELAY);
                ov.ease_on_reveal = false;
                match park_at {
                    Some(p) => {
                        ov.adjustment.set_value(p);
                        ov.adjustment.set_gesture_in_progress(true);
                    }
                    None if composed => {
                        ov.adjustment.set_value(0.0);
                        ov.ease_on_reveal = true;
                    }
                    None => {
                        ov.adjustment.set_value(0.0);
                        ov.adjustment.ease_to_at(
                            1.0,
                            super::design::motion::effective_ms(super::design::motion::BASE_MS),
                            Easing::OutSine,
                            Instant::now(),
                        );
                    }
                }
            }
        }
    });

    // Compose the first frame before the window is shown. Nothing fades
    // in, so the frame the window appears with has to be complete, and
    // at 0.0 it is a picture of the desktop: showing the window changes
    // nothing on screen.
    let composed = STATE.with(|s| {
        let state = s.borrow();
        let ov = state.as_ref()?.overviews.get(monitor)?;
        let gpu = ov.gpu.as_ref()?;
        super::overview_gpu::paint_root(gpu, monitor, ov);
        super::overview_gpu::paint_dash(gpu, monitor, ov);
        let (pages, current) = strip_pages(monitor);
        super::overview_gpu::paint_strip_if_changed(gpu, monitor, pages, current);
        let thumbs = ov.mode.frame_thumbs()?;
        super::overview_gpu::update_transforms(
            ov.hwnd,
            gpu,
            monitor,
            ov.carousel.value(),
            ov.adjustment.value(),
            thumbs,
            ov.ghost(),
        );
        Some(())
    });
    // SAFETY: `overview_hwnd` is a valid, process-lifetime window.
    unsafe {
        if composed.is_none() {
            let _ = SetLayeredWindowAttributes(overview_hwnd, COLORREF(0), 0, LWA_ALPHA);
        }
        let _ = ShowWindow(overview_hwnd, SW_SHOW);
        let _ = SetForegroundWindow(overview_hwnd);
        let _ = SetFocus(overview_hwnd);
        raise_bars_topmost(monitor);
        SetTimer(overview_hwnd, ANIM_TIMER_ID, ANIM_TIMER_INTERVAL_MS, None);
    }
}

/// Refreshes every page's cards/thumbnails in place (see
/// `build_carousel_pages`) without touching `carousel_offset` or
/// replaying the open animation — used after `commit_workspace_switch`
/// while the overview is already `Open`, since that can change which
/// workspace is current, how many workspaces exist (the dynamic-
/// workspace policy grows/shrinks the trailing empty one), and which
/// windows live where, all at once. Re-registers live thumbnails from
/// scratch rather than patching three kinds of drift piecemeal.
/// No-op if the overview isn't `Open`.
/// Whether anything in the overview is in motion: opening or closing,
/// following fingers, or the carousel sliding. A desktop swipe counts
/// until it has closed, landing included.
fn is_moving(ov: &OverviewInstance) -> bool {
    ov.adjustment.is_transitioning()
        || ov.adjustment.gesture_in_progress()
        || ov.carousel.is_transitioning()
        || ov.carousel.gesture_in_progress()
        || ov.close_on_carousel_land
}

/// Drops the cached-once backdrop and strip paints on every monitor's
/// overview, then repaints the ones that are open.
///
/// Call it when something those two surfaces depend on changes under
/// them — a live config reload (`overview_blur`) or an accent change
/// (the strip's current-workspace outline). Closed overviews need only
/// the gates cleared: opening one paints both anyway.
pub(crate) fn invalidate_cached_overview_paints() {
    let monitors: Vec<String> = STATE.with(|s| {
        let state = s.borrow();
        let Some(st) = state.as_ref() else { return Vec::new() };
        for ov in st.overviews.values() {
            if let Some(gpu) = ov.gpu.as_ref() {
                super::overview_gpu::invalidate_cached_paints(gpu);
            }
        }
        st.overviews.keys().cloned().collect()
    });
    for monitor in &monitors {
        rebuild_open_overview_pages(monitor);
    }
}

pub(crate) fn rebuild_open_overview_pages(monitor: &str) {
    // A rebuild walks every window, asks each for its icon and repaints
    // the dash and the backdrop. It runs whenever any window in the
    // system appears, goes or is retitled, and opening the overview
    // itself sets that off, so one used to land in the middle of most
    // opens and swipes and stall them. Nothing it changes needs to be
    // seen mid-motion, so while anything moves it waits, and
    // `on_animation_tick` runs it once everything has settled.
    let overview_hwnd = STATE.with(|s| {
        let mut state_ref = s.borrow_mut();
        let ov = state_ref.as_mut()?.overviews.get_mut(monitor)?;
        if !matches!(ov.mode, OverviewMode::Live { .. }) {
            return None;
        }
        if is_moving(ov) {
            ov.rebuild_deferred = true;
            return None;
        }
        ov.rebuild_deferred = false;
        Some(ov.hwnd)
    });
    let Some(overview_hwnd) = overview_hwnd else {
        return;
    };

    let (cards, thumbs, _current_pos, dock_apps) = build_carousel_pages(monitor);

    // Paint each card's GPU surface (frame/wallpaper) and rebuild the
    // preview visuals now, while `cards`/`thumbs` are still borrowable
    // locals — they're moved into `OverviewMode::Live` below.
    let gpu_updated = STATE.with(|s| {
        let mut state = s.borrow_mut();
        let ov = state.as_mut()?.overviews.get_mut(monitor)?;
        let carousel_offset = ov.carousel.value();
        let progress = ov.adjustment.value();
        // Read before `ov.gpu` is borrowed mutably below.
        let ghost = ov.ghost();
        let gpu = ov.gpu.as_mut()?;
        super::overview_gpu::paint_backdrop_once(gpu);
        super::overview_gpu::paint_desktop_if_changed(gpu, monitor);
        super::overview_gpu::rebuild_cards(gpu, &cards);
        super::overview_gpu::set_card_glow(gpu, monitor, None, 0.0);
        super::overview_gpu::rebuild_thumbs(gpu, monitor_dpi(monitor), &thumbs);
        // Newly created/repositioned visuals sit at their default
        // identity transform (top-left of the window) until something
        // calls `update_transforms` — this function can run while the
        // overview is idly open with `ANIM_TIMER` already stopped
        // (workspace add/remove, window dragged to another card), so it
        // must place them itself rather than wait for the next tick.
        //
        // At the overview's *current* progress, and against the pages
        // just built. This runs whenever any window in the system is
        // shown, hidden or retitled, which is often in the middle of an
        // open or a close. It used to place everything at progress 1.0
        // against the previous pages: for one frame every preview was in
        // its grid slot, then the next tick put it back in flight. That
        // was the jump on a quick double tap of the Windows key.
        super::overview_gpu::update_transforms(ov.hwnd, gpu, monitor, carousel_offset, progress, &thumbs, ghost);
        Some(())
    });

    STATE.with(|s| {
        if let Some(state) = s.borrow_mut().as_mut() {
            if let Some(ov) = state.overviews.get_mut(monitor) {
                if matches!(ov.mode, OverviewMode::Live { .. }) {
                    ov.mode = OverviewMode::Live { thumbs, cards };
                    ov.dock_apps = dock_apps;
                }
            }
        }
    });

    // `dock_apps` just changed above — the GPU branch that ran earlier
    // (card content only) predates this assignment, so it can't have
    // painted the new dock. Repaint the root surface's chrome now that
    // `ov.dock_apps` is current; a no-op (falls through to the GDI
    // fallback below) when GPU isn't available for this window.
    let gpu_dock_updated = STATE.with(|s| {
        let state = s.borrow();
        let ov = state.as_ref()?.overviews.get(monitor)?;
        let gpu = ov.gpu.as_ref()?;
        super::overview_gpu::paint_root(gpu, monitor, ov);
        super::overview_gpu::paint_dash(gpu, monitor, ov);
        {
            let (pages, current) = strip_pages(monitor);
            super::overview_gpu::paint_strip_if_changed(gpu, monitor, pages, current);
        }
        Some(())
    });

    if gpu_updated.is_none() || gpu_dock_updated.is_none() {
        repaint_overview(overview_hwnd);
    }
}

/// Starts the fade-out, then hides the overview and focuses
/// `focus_after` (or restores whatever was focused before Activities
/// was opened, if `None`) once it finishes. Works whether the overview
/// is currently `Open` (idle) or still `Opening` (interrupts it
/// smoothly from its current alpha — no-op only if already `Closed` or
/// already `Closing`).
pub(crate) fn close_overview(monitor: &str, focus_after: Option<HWND>) {
    close_overview_inner(monitor, focus_after, false);
}

/// Closes the overview for something just launched from it. Nothing is
/// raised as it eases out, and once it is gone the window the launch
/// opened keeps the front if it has already taken it: putting the
/// previous window back over a new one was the last thing a launch did.
pub(crate) fn close_overview_for_launch(monitor: &str) {
    close_overview_inner(monitor, None, true);
}

fn close_overview_inner(monitor: &str, focus_after: Option<HWND>, launching: bool) {
    super::dock_popover::on_anchor_gone(&super::dock_popover::PopoverAnchor::Dash { monitor: monitor.to_string() });
    // Before the borrow below (`interrupt` takes its own): a live scroll
    // gesture must be dropped, or its idle timer fires ~50ms from now
    // and eases the adjustment back to wherever the tracker had reached,
    // re-opening the overview the user just dismissed.
    super::gestures::interrupt(monitor);
    let overview_hwnd = STATE.with(|s| {
        let mut state_ref = s.borrow_mut();
        let state = state_ref.as_mut()?;
        let previous_foreground = state.previous_foreground;
        // Mirrors the same fallback the close *completion* handler uses
        // once the animation finishes (see `on_animation_tick`'s
        // `Completion::Closed` arm): only anchor on the pre-Activities
        // window if it's still on the workspace being closed onto,
        // otherwise there's no specific window to zoom toward.
        let previous_still_here = state.workspaces.get(monitor).is_some_and(|t| {
            !previous_foreground.0.is_null()
                && super::thumbnails::can_preview(previous_foreground)
                && t.workspace_of(previous_foreground.0 as isize) == Some(t.current_id())
        });
        // Last resort before falling back to the card's plain geometric
        // center: any window actually on the workspace being closed onto
        // (its first, for lack of a tracked "most recently active" per
        // workspace) — covers clicking empty card space on a *different*
        // workspace than the one Activities opened on, where `focus_after`
        // is `None` and the pre-Activities window has been left behind on
        // the old workspace. Anchoring on some real window there still
        // reads as "zooming into this workspace" instead of a generic
        // shrink toward empty space.
        // The topmost of them, as the desktop will show it.
        let any_window_here = state.workspaces.get(monitor).and_then(|t| {
            let here = t.windows_on(t.current_id());
            let stacking = z_order();
            here.iter()
                .copied()
                .filter(|&raw| super::thumbnails::can_preview(HWND(raw as *mut c_void)))
                .min_by_key(|h| stacking.iter().position(|z| z == h).unwrap_or(usize::MAX))
                .map(|raw| HWND(raw as *mut c_void))
        });
        let anchor_target =
            focus_after.or_else(|| previous_still_here.then_some(previous_foreground)).or(any_window_here);

        let ov = state.overviews.get_mut(monitor)?;

        if matches!(ov.mode, OverviewMode::Closed) {
            return None;
        }
        // The overview stays `Live` while it eases back out — it is torn
        // down when the adjustment reaches 0.0, in `on_animation_tick`'s
        // `Completion::Closed` arm.
        ov.close_after = focus_after;
        ov.yield_focus = launching;
        ov.close_on_carousel_land = false;
        ov.ease_on_reveal = false;
        // Already at the desktop, as after a sideways swipe there: easing
        // from 0 to 0 would only hold a still picture over the screen.
        let duration = if ov.adjustment.value() <= f64::EPSILON {
            0
        } else {
            super::design::motion::effective_ms(super::design::motion::BASE_MS)
        };
        ov.adjustment.ease_to_at(0.0, duration, Easing::OutQuad, Instant::now());
        // Any in-progress drag/slide/search is moot once we're easing
        // back out.
        ov.carousel_drag = None;
        // The scroll gesture is moot too, and leaving it live is worse
        // than untidy: its idle timer would fire ~50ms later and ease
        // the adjustment back to wherever the tracker had got to,
        // re-opening the overview the user just dismissed.
        ov.adjustment.set_gesture_in_progress(false);
        ov.carousel.clear_transition();
        ov.carousel_close_after = None;
        ov.window_drag = None;
        ov.window_pop_anim = None;
        ov.clear_thumb_hover();
        ov.dock_hover = None;
        ov.dock_wave.reset();
        ov.search = Default::default();
        ov.search_dim.set_value(0.);
        Some((ov.hwnd, anchor_target, duration))
    });

    let Some((overview_hwnd, anchor_target, duration)) = overview_hwnd else {
        return;
    };

    super::thumbnails::set_hidden(overview_hwnd, false);

    // Bring the window we are closing onto to the front *now*, before
    // the fade, so the overview eases off a desktop that already looks
    // the way it will when the animation ends. Doing it only at the end
    // was what made a window that had not been on top "plop" into place
    // after the animation instead of rising during it.
    //
    // This activates the window, which hands it the foreground while the
    // overview is still animating. That is safe here — the overview does
    // not dismiss on deactivation (`WM_ACTIVATE` only auto-hides the
    // calendar and quick-settings flyouts), and the close is already
    // committed, so it no longer needs key input. A z-order-only raise
    // would be gentler but is not available; see `raise_and_activate`.
    //
    // `anchor_target`, not `focus_after`: the same fallback chain the
    // completion handler activates through, so closing onto the
    // pre-Activities window (clicking empty card space, or tapping Win
    // again) rises during the animation too, not just an explicitly
    // clicked preview.
    //
    // Raising the window is not enough on its own: what is on screen
    // until the end is the overview, whose previews are stacked as the
    // windows were when it opened. They are restacked too, or the
    // window rises only once the overview is gone.
    if let Some(target) = anchor_target.filter(|_| !launching) {
        // Windows may publish the restored frame a compositor tick late.
        // Save its intended placement before SW_RESTORE changes the flags.
        let fallback = if !super::thumbnails::can_preview(target) {
            super::genie::normal_rect(target)
        } else {
            None
        };
        raise_and_activate(target);
        // A desktop swipe already painted its landing frame. Keep that
        // image until hide instead of swapping in a newly unparked surface.
        if duration > 0 {
            restack_previews(monitor, target, fallback, duration);
        }
        // SAFETY: foreground query only. Retry at handoff only if Windows
        // declined the initial request or focus returns to the overview.
        let activated = unsafe { GetForegroundWindow() == target };
        STATE.with(|s| {
            if let Some(ov) = s.borrow_mut().as_mut().and_then(|st| st.overviews.get_mut(monitor)) {
                ov.yield_focus = activated;
            }
        });
    }

    // SAFETY: `overview_hwnd` is a valid, process-lifetime window.
    unsafe {
        SetTimer(overview_hwnd, ANIM_TIMER_ID, ANIM_TIMER_INTERVAL_MS, None);
    }
}

/// Stacks the open overview's previews as the windows are stacked now,
/// with `top` above the rest whether or not Windows has raised it yet.
fn restack_previews(monitor: &str, top: HWND, fallback: Option<RECT>, duration: u32) {
    let area = super::monitors::monitors_sorted_by_x().into_iter()
        .find(|m| m.device_name == monitor).map(|m| m.rect);
    let restored = area.and_then(|m| window_home_rect(top, m)
        .or_else(|| fallback.and_then(|r| visible_placement(r, r, m))));
    let stacking = z_order();
    STATE.with(|s| {
        let mut state_ref = s.borrow_mut();
        let ov = state_ref.as_mut()?.overviews.get_mut(monitor)?;
        let OverviewMode::Live { thumbs, .. } = &mut ov.mode else {
            return None;
        };
        if let Some(selected) = thumbs.iter_mut().find(|t| t.hwnd == top) {
            selected.update_destination(restored);
        }
        stack_bottom_first(thumbs, &stacking);
        // Stable, so everything else keeps the order just given.
        thumbs.sort_by_key(|t| t.hwnd == top);
        if let Some(gpu) = ov.gpu.as_mut() {
            super::overview_gpu::rebuild_thumbs(gpu, monitor_dpi(monitor), thumbs);
            super::overview_gpu::update_transforms(
                ov.hwnd, gpu, monitor, ov.carousel.value(), ov.adjustment.value(), thumbs, None,
            );
        }
        // A slow SW_RESTORE and the first live surface upload shouldn't
        // consume the flight. Honor reduced motion and a reentrant reopen.
        if ov.adjustment.transition_target() == Some(0.0) {
            ov.adjustment.ease_to_at(0.0, duration, Easing::OutQuad, Instant::now());
        }
        Some(())
    });
}

/// Orders `thumbs` bottom window first, by `stacking` (topmost first).
fn stack_bottom_first(thumbs: &mut [ThumbAnim], stacking: &[isize]) {
    thumbs.sort_by_key(|t| {
        std::cmp::Reverse(stacking.iter().position(|h| *h == t.hwnd.0 as isize).unwrap_or(usize::MAX))
    });
}

/// Toggles `monitor`'s Activities overview open/closed — the single
/// entry point the bar's Activities click, the Win-key tap, and hot
/// corners all call through. No-op if that monitor has no overview
/// instance (mid-teardown during hotplug, Task 10).
/// What a toggle should do, given where this monitor's overview
/// currently is.
enum ToggleAction {
    Open,
    Close,
    /// Already built and on its way out — ease straight back to the
    /// picker instead of rebuilding. Without this a toggle during the
    /// close animation is swallowed (the overview is still `Live`, so
    /// `open_overview` declines) and the user has to wait out an
    /// animation they already changed their mind about.
    Reopen,
}

pub(crate) fn toggle_overview_for(monitor: &str) {
    let action = STATE.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|st| st.overviews.get(monitor))
            .map(|ov| match ov.mode {
                OverviewMode::Closed => ToggleAction::Open,
                OverviewMode::Live { .. } if ov.adjustment.transition_target() == Some(0.0) => {
                    ToggleAction::Reopen
                }
                OverviewMode::Live { .. } => ToggleAction::Close,
            })
    });
    match action {
        Some(ToggleAction::Open) => open_overview(monitor),
        Some(ToggleAction::Close) => close_overview(monitor, None),
        Some(ToggleAction::Reopen) => reopen_overview(monitor),
        None => {}
    }
}

/// Reverses an in-flight close: the pages are still built and the
/// previews are still mid-flight, so this only turns the adjustment
/// around. It eases from wherever the close actually got to, which is
/// the whole point of one continuous progress value.
fn reopen_overview(monitor: &str) {
    let overview_hwnd = STATE.with(|s| {
        let mut state_ref = s.borrow_mut();
        let state = state_ref.as_mut()?;
        let ov = state.overviews.get_mut(monitor)?;
        ov.yield_focus = false;
        ov.close_after = None;
        ov.adjustment.ease_to_at(
            1.0,
            super::design::motion::effective_ms(super::design::motion::BASE_MS),
            Easing::OutSine,
            Instant::now(),
        );
        Some(ov.hwnd)
    });
    if let Some(overview_hwnd) = overview_hwnd {
        // SAFETY: `overview_hwnd` is a valid, process-lifetime window.
        unsafe {
            // The interrupted close may already have activated its target.
            let _ = SetForegroundWindow(overview_hwnd);
            let _ = SetFocus(overview_hwnd);
            SetTimer(overview_hwnd, ANIM_TIMER_ID, ANIM_TIMER_INTERVAL_MS, None);
        }
    }
}

/// A right-click while the overview is open: only dock icons have any
/// right-click behavior right now — hit-tests the same `dock_layout`
/// slots the plain click/hover paths already use, and shows the
/// context menu for whichever one (if any) was clicked.
pub(crate) fn on_overview_right_click(monitor: &str, x: i32, y: i32) {
    tracing::info!(monitor, x, y, "on_overview_right_click");
    let search_row = STATE.with(|s| {
        let state = s.borrow();
        let ov = state.as_ref()?.overviews.get(monitor)?;
        if !ov.search.is_active() {
            return None;
        }
        let layout = super::search::panel::panel_layout(monitor, &ov.search);
        Some((ov.hwnd, super::search::panel::row_at(&layout, x, y)))
    });
    if let Some((overview_hwnd, row)) = search_row {
        if let Some(row) = row {
            super::search::show_row_menu(monitor, overview_hwnd, row);
        }
        return;
    }
    let hit = STATE.with(|s| {
        let state = s.borrow();
        let st = state.as_ref()?;
        let ov = st.overviews.get(monitor)?;
        if !matches!(ov.mode, OverviewMode::Live { .. }) {
            tracing::info!("on_overview_right_click: overview not Open, ignoring");
            return None;
        }
        let geo = super::dock::dash_geometry(monitor, &ov.dock_apps, &ov.dock_wave);
        tracing::info!(dock_apps = ov.dock_apps.len(), "on_overview_right_click: dock layout");
        let index = super::dock::dash_hit(&geo, x, y)?;
        Some((ov.hwnd, index))
    });
    match hit {
        Some((overview_hwnd, index)) => {
            tracing::info!(index, "on_overview_right_click: hit dock slot, showing menu");
            super::dock::show_context_menu(monitor, overview_hwnd, index);
        }
        None => tracing::info!("on_overview_right_click: no dock slot hit"),
    }
}

/// Hit-tests a click against the overview's current thumbnail/card
/// rects across *every* carousel page (only meaningful while `Open`),
/// applying each page's current carousel shift first. Clicking a
/// window focuses it, switching to its workspace first if it isn't
/// already current. Clicking empty space on a *different* page just
/// re-centers the carousel there (like clicking a workspace thumbnail
/// in GNOME) without closing the overview. Clicking empty space on the
/// current page, or missing everything, cancels — the pre-existing
/// behavior.
pub(crate) fn on_overview_click(monitor: &str, x: i32, y: i32) {
    // An active search owns clicks: a result row activates it, a click
    // elsewhere in the panel does nothing, and anywhere else dismisses
    // the search (but not the overview).
    let searching = STATE.with(|s| {
        let state = s.borrow();
        let ov = state.as_ref()?.overviews.get(monitor)?;
        ov.search.is_active().then(|| super::search::panel::panel_layout(monitor, &ov.search))
    });
    if let Some(layout) = searching {
        if let Some(page) = strip_hit(monitor, x, y) {
            super::search::on_key(monitor, super::search::Key::Escape);
            snap_carousel_to(monitor, page, None);
            return;
        }
        if let Some(index) = layout.actions.iter().position(|r| x >= r.left && x < r.right && y >= r.top && y < r.bottom) {
            super::search::shortcut_action(monitor, index);
        } else if let Some(row) = super::search::panel::row_at(&layout, x, y) {
            super::search::activate_row(monitor, row, false, false);
        } else {
            let p = layout.panel;
            let inside = x >= p.left && x < p.right && y >= p.top && y < p.bottom;
            if !inside {
                super::search::on_key(monitor, super::search::Key::Escape);
            }
        }
        return;
    }

    // The strip sits above every card, in its own band — a click there
    // switches workspace and never reaches the hit-testing below.
    if let Some(page) = strip_hit(monitor, x, y) {
        snap_carousel_to(monitor, page, None);
        return;
    }

    // Dock hit-testing next: a click there launches/focuses instead of
    // ever reaching card/thumbnail hit-testing below (the dock sits in
    // the bottom margin, outside any card, so there's no real overlap —
    // this is just the natural place to check first).
    let dock_hit = STATE.with(|s| {
        let state = s.borrow();
        let st = state.as_ref()?;
        let ov = st.overviews.get(monitor)?;
        if !matches!(ov.mode, OverviewMode::Live { .. }) {
            return None;
        }
        let geo = super::dock::dash_geometry(monitor, &ov.dock_apps, &ov.dock_wave);
        super::dock::dash_hit(&geo, x, y)
    });
    if let Some(index) = dock_hit {
        super::dock::activate_dock_app(monitor, index);
        return;
    }

    let (hit, current) = STATE.with(|s| {
        let state = s.borrow();
        let Some(st) = state.as_ref() else {
            return (None, 0);
        };
        let current = st.workspaces.get(monitor).map(|t| t.current_index()).unwrap_or(0);
        let Some(ov) = st.overviews.get(monitor) else {
            return (None, current);
        };
        let OverviewMode::Live { thumbs, cards } = &ov.mode else {
            return (None, current);
        };
        let (card_rect, pitch) = card_layout(monitor);
        let thumb_hit = thumbs.iter().find_map(|th| {
            let r = displayed_rect(th.rect, th.page, ov.carousel.value(), pitch, card_rect);
            (x >= r.left && x < r.right && y >= r.top && y < r.bottom)
                .then_some(OverviewHit::Window { page: th.page, hwnd: th.hwnd })
        });
        // A precise rect-containment test here leaves the *gap* between
        // adjacent cards as dead space that falls through to "close the
        // overview" — with only two workspaces the neighboring card is
        // a thin sliver at the screen edge, so a click aimed at it very
        // easily lands a few pixels short, in that gap, and closes
        // instead of switching. Snapping to the nearest page along the
        // carousel axis instead (same math `carousel_offset` itself
        // uses) tiles the whole row with no dead zones between cards —
        // only genuinely outside the outermost card, or outside the
        // cards' vertical band entirely, still falls through.
        let hit = thumb_hit.or_else(|| {
            if !cards.is_empty() && y >= card_rect.top && y < card_rect.bottom {
                let card_center_x = (card_rect.left + card_rect.right) / 2;
                let approx_offset = ov.carousel.value() + (x - card_center_x) as f64 / pitch as f64;
                let max_page = st
                    .workspaces
                    .get(monitor)
                    .map(|t| t.workspace_ids().len())
                    .unwrap_or(0)
                    .saturating_sub(1);
                let page = approx_offset.round().clamp(0.0, max_page as f64) as usize;
                ((approx_offset - page as f64).abs() <= 0.5).then_some(OverviewHit::EmptyPage { page })
            } else {
                None
            }
        });
        (hit, current)
    });

    match hit {
        Some(OverviewHit::Window { page, hwnd }) if page == current => close_overview(monitor, Some(hwnd)),
        Some(OverviewHit::Window { page, hwnd }) => snap_carousel_to(monitor, page, Some(hwnd)),
        Some(OverviewHit::EmptyPage { page }) if page != current => snap_carousel_to(monitor, page, None),
        _ => close_overview(monitor, None),
    }
}

/// Starts tracking a drag; only takes effect while the overview is
/// idle-`Open` (matching the existing hit-testing gate — no dragging
/// mid zoom-animation). A press on a preview arms a window drag.
/// Movement beyond click tolerance picks it up. Empty space
/// begins a carousel drag.
pub(crate) fn on_overview_drag_start(monitor: &str, x: i32, y: i32) {
    // The click that starts this drag just re-activated (and re-raised)
    // the overview — put the bars back on top of it.
    raise_bars_topmost(monitor);
    if super::search::editor::mouse_down(monitor, x, y) {
        return;
    }
    // Resolved before the mutable borrow below: `strip_pages` takes its
    // own shared borrow, and a shared borrow taken inside a `borrow_mut`
    // scope panics.
    let page_count = strip_pages(monitor).0;
    let overview_hwnd = STATE.with(|s| {
        let mut state_ref = s.borrow_mut();
        let state = state_ref.as_mut()?;
        let ov = state.overviews.get_mut(monitor)?;
        if !matches!(ov.mode, OverviewMode::Live { .. }) {
            return None;
        }
        // While searching, presses belong to the results panel
        // (handled as clicks on release), not to dragging.
        if ov.search.is_active() {
            return None;
        }
        // A press on a **pinned** dock icon starts a reorder/drag-to-open
        // drag; a press on a running-but-unpinned icon (or missing the
        // dock entirely) falls through unchanged — handled entirely as
        // a click on release (see `on_overview_click`).
        let geo = super::dock::dash_geometry(monitor, &ov.dock_apps, &ov.dock_wave);
        let dock_hit = super::dock::dash_hit(&geo, x, y);
        if let Some(index) = dock_hit {
            let is_pinned = ov.dock_apps.get(index).is_some_and(|a| a.launch_path.is_some());
            if is_pinned {
                ov.clear_thumb_hover();
                ov.dock_drag = Some(super::dock::DockDrag {
                    start_x: x,
                    start_y: y,
                    cur_x: x,
                    cur_y: y,
                    max_delta: 0,
                    from_index: index,
                    icon: ov.dock_apps.get(index).and_then(|a| a.icon.clone()),
                });
                return Some(ov.hwnd);
            }
            return None;
        }
        let thumb = {
            let OverviewMode::Live { thumbs, .. } = &ov.mode else {
                unreachable!()
            };
            let (card_rect, pitch) = card_layout(monitor);
            thumbs.iter().find_map(|th| {
                let r = displayed_rect(th.rect, th.page, ov.carousel.value(), pitch, card_rect);
                (x >= r.left && x < r.right && y >= r.top && y < r.bottom).then(|| {
                    (
                        th.hwnd.0 as isize,
                        th.page,
                        th.rect.right - th.rect.left,
                        th.rect.bottom - th.rect.top,
                    )
                })
            })
        };
        // Either kind of drag replaces the plain-hover glow with its
        // own hover feedback (per-window ghost/pop, or per-card glow).
        ov.clear_thumb_hover();
        match thumb {
            Some((hwnd, from_page, base_w, base_h)) => {
                let dpi = super::monitors::layout_metrics(monitor).map_or(96, |(_, dpi)| dpi);
                ov.window_drag = Some(WindowDrag::pressed(hwnd, from_page, x, y, base_w, base_h, dpi));
                ov.window_pop_anim = None;
                Some(ov.hwnd)
            }
            None => {
                ov.carousel_drag = Some(CarouselDrag {
                    start_x: x,
                    start_offset: ov.carousel.value(),
                    last_x: x,
                    tracker: {
                        let mut t = groveshell_motion::SwipeTracker::new(
                            groveshell_motion::InputKind::Touchpad,
                        );
                        // `allow_long_swipes` stays false: one hard flick
                        // may advance one page, never three. One page of
                        // progress is one card pitch of pointer travel, so
                        // the card under the cursor stays under it.
                        t.confirm_swipe(
                            card_layout(monitor).1.max(1) as f64,
                            carousel_snap_points(page_count),
                            ov.carousel.value(),
                            ov.carousel.value().round(),
                        );
                        t
                    },
                    max_delta: 0,
                });
                Some(ov.hwnd)
            }
        }
    });

    if let Some(overview_hwnd) = overview_hwnd {
        // SAFETY: `overview_hwnd` is a valid, process-lifetime window.
        // Capturing the mouse here means the drag keeps receiving
        // `WM_MOUSEMOVE`/`WM_LBUTTONUP` even if the pointer strays
        // outside this monitor's overview window mid-drag (e.g. a fast
        // drag toward a second monitor) — without it, the button-up
        // lands on whatever window the cursor happens to be over
        // instead, so `on_overview_drag_end` never runs here and
        // `window_drag`/`carousel_drag`/`dock_drag` stay set forever,
        // which in turn makes `on_overview_hover` a permanent no-op
        // (its early-return guard) — hover glow looks stuck until
        // something else (closing/reopening the overview) resets it.
        unsafe {
            SetCapture(overview_hwnd);
        }
    }
}

/// Repaints just the card(s) affected by a whole-card hover-glow change
/// (a real window drag hovering a different card) — at most the
/// previously-hovered and newly-hovered card, deduplicated, instead of
/// a blanket redraw of every card visual on every mouse move.
fn repaint_card_hover_diff(
    gpu: &super::overview_gpu::OverviewGpuState,
    monitor: &str,
    new_page: Option<usize>,
    intensity: f64,
) {
    super::overview_gpu::set_card_glow(gpu, monitor, new_page, intensity);
}

/// Repaints just the card(s) affected by a per-thumbnail hover-glow
/// change (plain browsing, not dragging) — at most the card holding the
/// previously-hovered thumbnail and the card holding the newly-hovered
/// one, deduplicated (usually the same card, meaning one repaint).
pub(crate) fn on_overview_drag_move(monitor: &str, x: i32, y: i32) {
    if super::search::editor::drag(monitor, x, false) { return; }
    let destination = STATE.with(|s| {
        s.borrow().as_ref()?.overviews.get(monitor)?.window_drag.as_ref()?;
        drop_destination(monitor, x, y)
    });
    enum MoveKind {
        Window { pickup: bool },
        Dock,
        Carousel,
    }
    let result = STATE.with(|s| {
        let mut state_ref = s.borrow_mut();
        let state = state_ref.as_mut()?;
        let workspace_count = state
            .workspaces
            .get(monitor)
            .map(|t| t.workspace_ids().len())
            .unwrap_or(0);
        let ov = state.overviews.get_mut(monitor)?;

        if let Some(drag) = ov.dock_drag.as_mut() {
            drag.cur_x = x;
            drag.cur_y = y;
            let travel = (x - drag.start_x).abs().max((y - drag.start_y).abs());
            drag.max_delta = drag.max_delta.max(travel);
            return Some((ov.hwnd, MoveKind::Dock));
        }

        if let Some(drag) = ov.window_drag.as_mut() {
            let pop = drag.move_to(x, y);
            if !drag.picked_up() {
                return None;
            }
            let pickup = pop.is_some();
            if pickup {
                ov.window_pop_anim = pop;
            }
            if drag.hover_page != destination {
                drag.hover_page = destination;
                drag.hover_started = Instant::now();
            }
            return Some((ov.hwnd, MoveKind::Window { pickup }));
        }

        let drag = ov.carousel_drag.as_mut()?;
        drag.max_delta = drag.max_delta.max((x - drag.start_x).abs());
        // The tracker takes deltas, and clamps to one snap point either
        // side of where the drag began — the swipe distance it was armed
        // with is DPI-scaled, since `x` is in physical pixels and the
        // same real pointer travel yields more of them on a high-DPI
        // display.
        let step = (drag.last_x - x) as f64;
        drag.last_x = x;
        let value = drag.tracker.append_event(now_ms(), step);
        ov.carousel.set_value(value);
        let _ = workspace_count;
        Some((ov.hwnd, MoveKind::Carousel))
    });
    let Some((overview_hwnd, kind)) = result else {
        return;
    };
    if matches!(kind, MoveKind::Window { pickup: true }) {
        // SAFETY: the live overview owns this timer. State is released
        // before starting it on the first move past click tolerance.
        unsafe {
            SetTimer(overview_hwnd, ANIM_TIMER_ID, ANIM_TIMER_INTERVAL_MS, None);
        }
    }
    let gpu_updated = STATE.with(|s| {
        let state = s.borrow();
        let ov = state.as_ref()?.overviews.get(monitor)?;
        let gpu = ov.gpu.as_ref()?;
        let thumbs: &[ThumbAnim] = match &ov.mode {
            OverviewMode::Live { thumbs, .. } => thumbs,
            OverviewMode::Closed => &[],
        };
        super::overview_gpu::update_transforms(
            ov.hwnd,
            gpu,
            monitor,
            ov.carousel.value(),
            ov.adjustment.value(),
            thumbs,
            ov.ghost(),
        );
        match kind {
            MoveKind::Window { .. } => {
                // A real window drag: the ghost follows the cursor (root
                // content) and the card currently under it gets the
                // whole-card hover glow (card content — see
                // `overview_gpu::HoverTarget`). Only the previously- and
                // newly-hovered card (at most two, usually the same one)
                // are repainted, not every card visual.
                super::overview_gpu::paint_root(gpu, monitor, ov);
                super::overview_gpu::paint_dash(gpu, monitor, ov);
                {
                    let (pages, current) = strip_pages(monitor);
                    super::overview_gpu::paint_strip_if_changed(gpu, monitor, pages, current);
                }
                if let Some(drag) = ov.window_drag.as_ref() {
                    let intensity = ease_out(progress_dur(drag.hover_started, WINDOW_HOVER_GLOW_DURATION));
                    repaint_card_hover_diff(gpu, monitor, drag.hover_page, intensity);
                }
            }
            MoveKind::Dock => {
                // The dock-drag ghost lives on root content; the
                // carousel position/zoom never changes during a dock
                // drag, so `update_transforms` above is the only other
                // thing this tick needs.
                super::overview_gpu::paint_root(gpu, monitor, ov);
                super::overview_gpu::paint_dash(gpu, monitor, ov);
                {
                    let (pages, current) = strip_pages(monitor);
                    super::overview_gpu::paint_strip_if_changed(gpu, monitor, pages, current);
                }
            }
            MoveKind::Carousel => {}
        }
        Some(())
    });
    if gpu_updated.is_none() {
        repaint_overview(overview_hwnd);
    }
}

/// Plain pointer movement with no button held: tracks which window
/// preview (if any) sits under the cursor so it can get the same
/// ease-in glow as the drag-hover highlight, just so you can see what
/// you're about to click. A no-op while a carousel or window drag is
/// in progress — those already show their own hover feedback.
pub(crate) fn on_overview_hover(monitor: &str, x: i32, y: i32) {
    if super::search::editor::hover(monitor, x, y) { return; }
    super::dock::on_dash_hover(monitor, x, y);
    let result = STATE.with(|s| {
        let mut state_ref = s.borrow_mut();
        let state = state_ref.as_mut()?;
        let ov = state.overviews.get_mut(monitor)?;
        if ov.carousel_drag.is_some() || ov.window_drag.is_some() {
            return None;
        }
        let OverviewMode::Live { thumbs, .. } = &ov.mode else {
            return None;
        };
        // Previews only hover once the overview has settled open. While it
        // eases in or out (or a gesture holds it part-way) the previews are
        // in flight, but the ring and close button are placed at their
        // resting rects, so they landed in the wrong place. Worse, a hover
        // picked up during the close animation outlived the overview: the
        // overview stays `Live` until it reaches 0.0, nothing cleared the
        // hover after that, and hiding the overview leaves its owned close
        // button showing, clickable over the desktop.
        let settled = !ov.adjustment.is_transitioning()
            && !ov.adjustment.gesture_in_progress()
            && (1.0 - ov.adjustment.value()).abs() <= f64::EPSILON;
        if !settled {
            if ov.hover_thumb.is_some() {
                ov.clear_thumb_hover();
            }
            return None;
        }

        // The wave follows the pointer anywhere over the dash, risen
        // icons included, and lies flat while an icon is being dragged so
        // the drop position matches the dash as drawn. The hit-test then
        // runs on the dash as it is about to be drawn.
        let over_dash = {
            let geo = super::dock::dash_geometry(monitor, &ov.dock_apps, &ov.dock_wave);
            super::dock::dash_contains(&geo, x, y)
        };
        let wave_changed = ov.dock_wave.set_pointer((over_dash && ov.dock_drag.is_none()).then_some(x));
        let geo = super::dock::dash_geometry(monitor, &ov.dock_apps, &ov.dock_wave);
        // Dock icons take priority: a dock icon is never also a window
        // preview, so at most one of `hovered`/`dock_hit` is ever Some.
        let dock_hit = super::dock::dash_hit(&geo, x, y);

        // While a query is typed the search panel covers the previews.
        let hovered = if dock_hit.is_some() || ov.search.is_active() {
            None
        } else {
            let (card_rect, pitch) = card_layout(monitor);
            thumbs.iter().find_map(|th| {
                let r = displayed_rect(th.rect, th.page, ov.carousel.value(), pitch, card_rect);
                (x >= r.left && x < r.right && y >= r.top && y < r.bottom).then_some(th.hwnd.0 as isize)
            })
        };

        let old_hover = ov.hover_thumb.map(|(hwnd, _)| hwnd);
        let mut changed = wave_changed;
        if old_hover != hovered {
            ov.hover_thumb = hovered.map(|hwnd| (hwnd, Instant::now()));
            changed = true;
        }
        if ov.dock_hover.map(|(i, _)| i) != dock_hit {
            ov.dock_hover = dock_hit.map(|i| (i, Instant::now()));
            changed = true;
        }
        if changed {
            Some((ov.hwnd, old_hover, hovered))
        } else {
            None
        }
    });
    let Some((overview_hwnd, old_hover, new_hover)) = result else {
        return;
    };
    // SAFETY: `overview_hwnd` is a valid, process-lifetime window; keeps
    // the glow easing in even if the pointer stops moving the instant
    // it lands on a preview.
    unsafe {
        SetTimer(overview_hwnd, ANIM_TIMER_ID, ANIM_TIMER_INTERVAL_MS, None);
    }
    let gpu_updated = STATE.with(|s| {
        let state = s.borrow();
        let ov = state.as_ref()?.overviews.get(monitor)?;
        let gpu = ov.gpu.as_ref()?;
        let thumbs: &[ThumbAnim] = match &ov.mode {
            OverviewMode::Live { thumbs, .. } => thumbs,
            OverviewMode::Closed => &[],
        };
        super::overview_gpu::update_transforms(
            ov.hwnd,
            gpu,
            monitor,
            ov.carousel.value(),
            ov.adjustment.value(),
            thumbs,
            ov.ghost(),
        );
        // Dock hover is root content — repaint the chrome surface.
        super::overview_gpu::paint_root(gpu, monitor, ov);
        super::overview_gpu::paint_dash(gpu, monitor, ov);
        {
            let (pages, current) = strip_pages(monitor);
            super::overview_gpu::paint_strip_if_changed(gpu, monitor, pages, current);
        }
        Some(())
    });
    // The ring is driven separately: it needs the gpu state mutably, and
    // holding a mutable borrow across the painting above would mean no
    // other read could run inside it.
    let _ = old_hover;
    // The close button follows the hovered preview, at the rect the pointer
    // was hit-tested against, in screen coordinates (the overview window
    // covers its monitor).
    let button = STATE.with(|s| {
        let state = s.borrow();
        let ov = state.as_ref()?.overviews.get(monitor)?;
        let OverviewMode::Live { thumbs, .. } = &ov.mode else { return None };
        let th = thumbs.iter().find(|t| Some(t.hwnd.0 as isize) == new_hover)?;
        let (card_rect, pitch) = card_layout(monitor);
        let r = displayed_rect(th.rect, th.page, ov.carousel.value(), pitch, card_rect);
        let origin = super::monitors::monitors_sorted_by_x().iter().find(|m| m.device_name == monitor).map(|m| m.rect)?;
        let screen = RECT { left: r.left + origin.left, top: r.top + origin.top, right: r.right + origin.left, bottom: r.bottom + origin.top };
        Some((ov.hwnd, th.hwnd, screen))
    });
    match button {
        Some((owner, target, rect)) => super::close_button::show(owner, monitor, target, rect),
        None => super::close_button::hide(),
    }
    STATE.with(|s| {
        let mut state = s.borrow_mut();
        let ov = state.as_mut()?.overviews.get_mut(monitor)?;
        let intensity = ov
            .hover_thumb
            .map(|(_, started)| ease_out(progress_dur(started, WINDOW_HOVER_GLOW_DURATION)))
            .unwrap_or(0.0);
        let hovered = new_hover;
        let slot = match &ov.mode {
            OverviewMode::Live { thumbs, .. } => hovered.and_then(|hwnd| {
                thumbs.iter().find(|t| t.hwnd.0 as isize == hwnd).map(|t| (hwnd, t.rect))
            }),
            OverviewMode::Closed => None,
        };
        let gpu = ov.gpu.as_mut()?;
        super::overview_gpu::set_hover_ring(
            gpu,
            slot.map(|(hwnd, r)| {
                (monitor_dpi(monitor), hwnd, groveshell_motion::RectF::new(r.left as f64, r.top as f64, r.right as f64, r.bottom as f64))
            }),
            intensity,
        );
        Some(())
    });
    if gpu_updated.is_none() {
        repaint_overview(overview_hwnd);
    }
}

/// Ends whichever drag is active (or, if none — the button went down
/// outside `Open`, or never moved past the click threshold — dispatches
/// a plain click instead). A window drag released over a *different*
/// card moves the window to that workspace; a carousel drag snaps to
/// whichever page ended up nearest the release point.
pub(crate) fn on_overview_drag_end(monitor: &str, x: i32, y: i32) {
    if super::search::editor::drag(monitor, x, true) { return; }
    // Consume any in-progress drag from state BEFORE releasing capture.
    // `ReleaseCapture` synchronously delivers `WM_CAPTURECHANGED` to this
    // window, and its handler (`on_overview_capture_lost`) clears exactly
    // these three fields — the safety net for genuine mid-drag capture
    // theft (Alt+Tab, a system dialog). If we released capture first, that
    // re-entrant handler would wipe the very drag we're about to act on,
    // and every drop / carousel-release would be misread as a plain click
    // (the window "snaps back"). Taking the state out first leaves the
    // handler a harmless no-op here, while still protecting the real
    // capture-loss case, where these fields are still set.
    let (dock_drag, window_drag, carousel_drag) = STATE.with(|s| {
        s.borrow_mut()
            .as_mut()
            .and_then(|st| st.overviews.get_mut(monitor))
            .map(|ov| (ov.dock_drag.take(), ov.window_drag.take(), ov.carousel_drag.take()))
            .unwrap_or((None, None, None))
    });
    // SAFETY: releasing capture this window may or may not actually
    // hold is a documented no-op in the latter case; matches the
    // `SetCapture` call in `on_overview_drag_start`.
    unsafe {
        let _ = ReleaseCapture();
    }

    if let Some(drag) = dock_drag {
        if drag.max_delta <= CAROUSEL_DRAG_CLICK_THRESHOLD_PX {
            on_overview_click(monitor, x, y);
        } else {
            super::dock::on_dock_drag_end(monitor, drag, x, y);
        }
        return;
    }

    if let Some(drag) = window_drag {
        if !drag.picked_up() {
            on_overview_click(monitor, x, y);
        } else {
            on_window_drop(monitor, drag, x, y);
        }
        return;
    }

    let Some(drag) = carousel_drag else {
        on_overview_click(monitor, x, y);
        return;
    };

    if drag.max_delta <= CAROUSEL_DRAG_CLICK_THRESHOLD_PX {
        // Not actually a drag — a tiny nudge from drag_move may have
        // moved carousel_offset by a pixel or two; put it back exactly
        // before treating this as an ordinary click.
        STATE.with(|s| {
            if let Some(state) = s.borrow_mut().as_mut() {
                if let Some(ov) = state.overviews.get_mut(monitor) {
                    ov.carousel.set_value(drag.start_offset);
                }
            }
        });
        on_overview_click(monitor, x, y);
        return;
    }

    // Land where the release's own momentum projects, not simply on the
    // nearest page: a flick carries, a slow release settles.
    let mut drag = drag;
    let end = drag.tracker.end_from_history(now_ms());
    let max_index = STATE.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|st| st.workspaces.get(monitor))
            .map(|t| t.workspace_ids().len())
            .unwrap_or(0)
            .saturating_sub(1)
    });
    let target = end.end_progress.round().clamp(0.0, max_index as f64) as usize;
    snap_carousel_over(monitor, target, None, end.duration_ms);
}

/// Milliseconds for gesture velocity. Not `GetTickCount64`: its ~15.6 ms
/// granularity stamps several mouse moves with one time and skews the
/// release velocity.
fn now_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Drops any in-progress drag without treating it as a click or a
/// drop, then repaints — the safety net for `WM_CAPTURECHANGED` firing
/// mid-drag (something else, e.g. Alt+Tab or a system dialog, stole
/// mouse capture before `WM_LBUTTONUP` reached this window). Without
/// this, `window_drag`/`carousel_drag`/`dock_drag` would stay set
/// forever, permanently blocking `on_overview_hover` via its early-
/// return guard — the same "hover looks stuck" failure mode
/// `on_overview_drag_start`'s `SetCapture` call already guards against
/// for the ordinary cross-monitor-drag case.
pub(crate) fn on_overview_capture_lost(monitor: &str) {
    let overview_hwnd = STATE.with(|s| {
        let mut state_ref = s.borrow_mut();
        let ov = state_ref.as_mut()?.overviews.get_mut(monitor)?;
        ov.search.editor.dragging = false;
        if ov.window_drag.is_none() && ov.carousel_drag.is_none() && ov.dock_drag.is_none() {
            return None;
        }
        ov.window_drag = None;
        ov.carousel_drag = None;
        ov.dock_drag = None;
        ov.window_pop_anim = None;
        Some(ov.hwnd)
    });
    if let Some(hwnd) = overview_hwnd {
        let composed = STATE.with(|s| {
            let state = s.borrow();
            let ov = state.as_ref()?.overviews.get(monitor)?;
            let gpu = ov.gpu.as_ref()?;
            let OverviewMode::Live { thumbs, .. } = &ov.mode else { return None };
            super::overview_gpu::set_card_glow(gpu, monitor, None, 0.);
            super::overview_gpu::paint_root(gpu, monitor, ov);
            super::overview_gpu::update_transforms(hwnd, gpu, monitor, ov.carousel.value(), ov.adjustment.value(), thumbs, None);
            Some(())
        });
        if composed.is_none() { repaint_overview(hwnd); }
    }
}

/// The glow and the release must agree even in a gap beside a card.
fn drop_destination(monitor: &str, x: i32, y: i32) -> Option<usize> {
    if let Some(page) = strip_hit(monitor, x, y) { return Some(page); }
    let (card, pitch) = card_layout(monitor);
    if y < card.top || y >= card.bottom || pitch <= 0 { return None; }
    STATE.with(|s| {
        let state = s.borrow();
        let state = state.as_ref()?;
        let ov = state.overviews.get(monitor)?;
        let OverviewMode::Live { cards, .. } = &ov.mode else { return None };
        let last = cards.len().checked_sub(1)?;
        let center = (card.left + card.right) / 2;
        let position = ov.carousel.value() + (x - center) as f64 / pitch as f64;
        let page = position.round().clamp(0., last as f64);
        ((position - page).abs() <= 0.5).then_some(page as usize)
    })
}

/// A window preview was dragged and released at `(x, y)`: if that's
/// over a different workspace's card, reassign the window there and
/// park/unpark it to match (it physically belongs on screen only while
/// its workspace is current). Released anywhere else, the drag just
/// cancels — the ghost disappears and the preview stays put.
fn on_window_drop(monitor: &str, drag: WindowDrag, x: i32, y: i32) {
    let destination = drop_destination(monitor, x, y);
    let moved = STATE.with(|s| {
        let target = destination?;
        let mut state_ref = s.borrow_mut();
        let state = state_ref.as_mut()?;
        let tracker = state.workspaces.get_mut(monitor)?;
        if target == drag.from_page {
            return None;
        }
        tracker.move_window_to_index(drag.hwnd, target)?;
        Some((target, tracker.current_index()))
    });

    // Either way — landed on a new workspace or cancelled back onto its
    // own — the ghost pops back out of existence at the release point,
    // mirroring the pop-in at pickup, rather than just vanishing.
    let overview_hwnd = STATE.with(|s| {
        let mut state_ref = s.borrow_mut();
        let state = state_ref.as_mut()?;
        let ov = state.overviews.get_mut(monitor)?;
        ov.window_pop_anim = Some(WindowPopAnim {
            started: Instant::now(),
            hwnd: drag.hwnd,
            base_w: drag.base_w,
            base_h: drag.base_h,
            at: Some((x, y)),
            growing: false,
        });
        Some(ov.hwnd)
    });

    STATE.with(|s| {
        let state = s.borrow();
        if let Some(gpu) = state.as_ref().and_then(|st| st.overviews.get(monitor)).and_then(|ov| ov.gpu.as_ref()) {
            super::overview_gpu::set_card_glow(gpu, monitor, None, 0.);
        }
    });
    let Some((target, current)) = moved else {
        // Cancelled: nothing to reassign, just let the pop-out play.
        if let Some(overview_hwnd) = overview_hwnd {
            // SAFETY: `overview_hwnd` is a valid, process-lifetime window.
            unsafe {
                SetTimer(overview_hwnd, ANIM_TIMER_ID, ANIM_TIMER_INTERVAL_MS, None);
            }
            let gpu_repainted = STATE.with(|s| {
                let state = s.borrow();
                let ov = state.as_ref()?.overviews.get(monitor)?;
                let gpu = ov.gpu.as_ref()?;
                super::overview_gpu::paint_root(gpu, monitor, ov);
                super::overview_gpu::paint_dash(gpu, monitor, ov);
                {
                    let (pages, current) = strip_pages(monitor);
                    super::overview_gpu::paint_strip_if_changed(gpu, monitor, pages, current);
                }
                Some(())
            });
            if gpu_repainted.is_none() {
                repaint_overview(overview_hwnd);
            }
        }
        return;
    };

    let hwnd = HWND(drag.hwnd as *mut c_void);
    if target == current {
        super::workspaces::unpark_window(hwnd);
    } else {
        super::workspaces::park_window(hwnd);
    }
    rebuild_open_overview_pages(monitor);
    refresh_bar_indicator();

    if let Some(overview_hwnd) = overview_hwnd {
        // SAFETY: `overview_hwnd` is a valid, process-lifetime window.
        unsafe {
            SetTimer(overview_hwnd, ANIM_TIMER_ID, ANIM_TIMER_INTERVAL_MS, None);
        }
    }
}

/// Left/Right arrow keys while the overview is idle-`Open`: slide the
/// carousel by one workspace, same as the global hotkeys but without
/// leaving the overview.
pub(crate) fn on_overview_arrow(monitor: &str, delta: i32) {
    let target = STATE.with(|s| {
        let state = s.borrow();
        let st = state.as_ref()?;
        let ov = st.overviews.get(monitor)?;
        if !matches!(ov.mode, OverviewMode::Live { .. }) {
            return None;
        }
        let tracker = st.workspaces.get(monitor)?;
        Some(tracker.clamped_relative_index(delta))
    });
    if let Some(target) = target {
        snap_carousel_to(monitor, target, None);
    }
}

/// Commits to `target_index` immediately and starts a smooth visual
/// slide of the carousel to center on it (only if the overview is
/// idle-`Open`; otherwise the switch still happens, just with nothing
/// to animate). If `close_after` is `Some`, the overview closes
/// (focusing that window) once the slide lands.
pub(crate) fn snap_carousel_to(monitor: &str, target_index: usize, close_after: Option<HWND>) {
    snap_carousel_over(monitor, target_index, close_after, CAROUSEL_SNAP_MS);
}

/// Whether the overview closes once its carousel lands; see
/// `OverviewInstance::close_on_carousel_land`.
pub(crate) fn set_close_on_carousel_land(monitor: &str, close: bool) {
    STATE.with(|s| {
        if let Some(ov) = s.borrow_mut().as_mut().and_then(|st| st.overviews.get_mut(monitor)) {
            ov.close_on_carousel_land = close;
        }
    });
}

/// `snap_carousel_to` over `duration_ms` — a released drag or fling
/// passes the tracker's velocity-matched duration so the landing
/// carries on at the speed the pointer let go.
pub(crate) fn snap_carousel_over(
    monitor: &str,
    target_index: usize,
    close_after: Option<HWND>,
    duration_ms: u32,
) {
    // A swipe on the desktop switches when it lands, just before the
    // overview goes. Switching parks every window being left, which
    // takes a picture of each one; done here, at the release, that
    // stalled the slide halfway. The overview covers the screen until
    // then, so nothing shows the desktop is behind.
    let switch_on_land = STATE.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|st| st.overviews.get(monitor))
            .is_some_and(|ov| ov.close_on_carousel_land)
    });
    let duration = super::design::motion::effective_ms(duration_ms);
    if switch_on_land && duration == 0 {
        // An instant adjustment never transitions, so no tick will
        // report carousel_done. Finish the handoff here.
        commit_workspace_switch(monitor, target_index);
        close_overview(monitor, close_after);
        return;
    }
    if !switch_on_land {
        commit_workspace_switch(monitor, target_index);
    }

    let overview_hwnd = STATE.with(|s| {
        let mut state_ref = s.borrow_mut();
        let state = state_ref.as_mut()?;
        let ov = state.overviews.get_mut(monitor)?;
        if !matches!(ov.mode, OverviewMode::Live { .. }) {
            return None;
        }
        let from = ov.carousel.value();
        let to = target_index as f64;
        ov.carousel_drag = None;
        // A swipe on the desktop closes when the carousel lands, so it
        // has to land even when it is already there.
        if (from - to).abs() < 0.001 && close_after.is_none() && !ov.close_on_carousel_land {
            ov.carousel.clear_transition();
            return None;
        }
        ov.carousel.ease_to_at(
            to,
            duration,
            Easing::OutCubic,
            Instant::now(),
        );
        ov.carousel_close_after = close_after;
        Some(ov.hwnd)
    });

    if let Some(overview_hwnd) = overview_hwnd {
        // SAFETY: `overview_hwnd` is a valid, process-lifetime window.
        unsafe {
            SetTimer(overview_hwnd, ANIM_TIMER_ID, ANIM_TIMER_INTERVAL_MS, None);
        }
    }
}

/// Queues a repaint of the overview — everything it shows (cards,
/// snapshots, chips, icons) is read fresh from state and transformed
/// at paint time, so an invalidate is all a position/zoom change ever
/// needs. `erase = false`: this fires on every drag `WM_MOUSEMOVE`,
/// and `paint_overview` fully repaints (double-buffered) each time —
/// erasing first just added a background flash, visible as flicker.
pub(crate) fn repaint_overview(overview_hwnd: HWND) {
    // SAFETY: `overview_hwnd` is a valid, process-lifetime window.
    unsafe {
        let _ = InvalidateRect(overview_hwnd, None, false);
    }
}

/// Focuses a window picked in search: switches to its workspace first if
/// it lives on another one, then closes the overview onto it.
pub(crate) fn focus_window_from_search(monitor: &str, handle: HWND) {
    let hwnd = handle.0 as isize;
    let target = STATE.with(|s| {
        let state_ref = s.borrow();
        let st = state_ref.as_ref()?;
        let tracker = st.workspaces.get(monitor)?;
        let id = tracker.workspace_of(hwnd)?;
        let page = tracker.index_of(id)?;
        Some((page, tracker.current_index()))
    });
    match target {
        Some((page, current)) if page != current && super::design::motion::effective_ms(CAROUSEL_SNAP_MS) == 0 => {
            commit_workspace_switch(monitor, page);
            close_overview(monitor, Some(handle));
        }
        Some((page, current)) if page != current => snap_carousel_to(monitor, page, Some(handle)),
        _ => close_overview(monitor, Some(handle)),
    }
}

/// A printable keystroke (or Enter) while the overview is
/// open — GNOME-style type-to-search, no click into a box needed.
pub(crate) fn on_overview_char(monitor: &str, ch: u32) {
    match ch {
        // Enter opens the selected result; Ctrl+Enter arrives as a line
        // feed and opens its folder instead.
        0x0D => {
            super::search::on_key(monitor, super::search::Key::Enter { open_folder: false });
            return;
        }
        0x0A => {
            super::search::on_key(monitor, super::search::Key::Enter { open_folder: true });
            return;
        }
        _ => {}
    }
    super::search::editor::on_char(monitor, ch as u16);
}

fn retarget_search(dim: &mut Adjustment, active: bool, ms: u32, now: Instant) {
    let target = if active { 1. } else { 0. };
    if ms == 0 { dim.set_value(target); return; }
    if dim.transition_target().unwrap_or(dim.value()) != target {
        dim.tick(now);
        dim.ease_to_at(target, ms, Easing::OutSine, now);
    }
}

/// Repaints what search draws on: the chrome surface (or, without a GPU,
/// the whole overview).
pub(crate) fn repaint_chrome(monitor: &str) {
    let Some((overview_hwnd, searching, start_timer)) = STATE.with(|s| {
        let mut state = s.borrow_mut();
        let ov = state.as_mut()?.overviews.get_mut(monitor)?;
        if ov.search.is_active() && ov.hover_thumb.is_some() {
            ov.clear_thumb_hover();
        }
        let active = ov.search.is_active();
        let was_running = ov.search_dim.is_transitioning();
        let duration = if ov.gpu.as_ref().is_some_and(|g| g.scrim.is_some()) {
            super::design::motion::effective_ms(super::design::motion::FAST_MS)
        } else { 0 };
        retarget_search(&mut ov.search_dim, active, duration, Instant::now());
        Some((ov.hwnd, active, !was_running && ov.search_dim.is_transitioning()))
    }) else {
        return;
    };
    if start_timer {
        // SAFETY: timer belongs to the live overview and stops when motion settles.
        if unsafe { SetTimer(overview_hwnd, ANIM_TIMER_ID, ANIM_TIMER_INTERVAL_MS, None) } == 0 {
            STATE.with(|s| {
                if let Some(ov) = s.borrow_mut().as_mut().and_then(|st| st.overviews.get_mut(monitor)) {
                    ov.search_dim.set_value(if searching { 1. } else { 0. });
                }
            });
        }
    }
    super::thumbnails::set_hidden(overview_hwnd, searching);
    let gpu_repainted = STATE.with(|s| {
        let state = s.borrow();
        let ov = state.as_ref()?.overviews.get(monitor)?;
        let gpu = ov.gpu.as_ref()?;
        super::overview_gpu::paint_root(gpu, monitor, ov);
        Some(())
    });
    if gpu_repainted.is_none() {
        repaint_overview(overview_hwnd);
    }
}

pub(crate) fn paint_overview(hwnd: HWND, monitor: &str) {
    let content = STATE.with(|s| {
        let state = s.borrow();
        let st = state.as_ref()?;
        let ov = st.overviews.get(monitor)?;
        let (cards, thumbs) = match &ov.mode {
            OverviewMode::Live { cards, thumbs } => (cards, thumbs),
            OverviewMode::Closed => return None,
        };
        let (card_rect, pitch) = card_layout(monitor);

        // This is the GDI fallback — the shape the overview takes when
        // the process has no GPU at all. It cannot fly previews
        // individually, so it keeps the whole-surface zoom it always
        // had, now driven by the adjustment instead of its own clock:
        // "current card blown up to monitor size" at the closed end,
        // normal carousel size at the open end, about the card's centre.
        let p = ov.adjustment.value();
        let zoom = OVERVIEW_ZOOM_MAX + (1.0 - OVERVIEW_ZOOM_MAX) * p;
        let (anchor_x, anchor_y) = (
            (card_rect.left + card_rect.right) as f64 / 2.0,
            (card_rect.top + card_rect.bottom) as f64 / 2.0,
        );
        let place = |base: RECT, page: usize| {
            let r = displayed_rect(base, page, ov.carousel.value(), pitch, card_rect);
            zoom_rect(r, anchor_x, anchor_y, zoom)
        };

        // How far through the open/close transition the window previews
        // are, as a 0..1 "settled in the grid" value: 0 means sitting on
        // the real window, 1 means fully laid out in the grid. Opening
        // runs 0 -> 1 and closing 1 -> 0, so each preview lifts off its
        // real window and lands back on it.
        let settle = p;
        let fly = |th: &ThumbAnim| {
            let grid = place(th.rect, th.page);
            // A window with no real on-screen position (parked on another
            // workspace, or minimized) has nowhere to fly from, so it
            // just rides the card's zoom like before.
            let Some(home) = th.home.filter(|_| settle < 0.999) else {
                return grid;
            };
            let lerp = |from: i32, to: i32| {
                (from as f64 + (to as f64 - from as f64) * settle).round() as i32
            };
            RECT {
                left: lerp(home.left, grid.left),
                top: lerp(home.top, grid.top),
                right: lerp(home.right, grid.right),
                bottom: lerp(home.bottom, grid.bottom),
            }
        };

        // Hover glow: the card currently under the pointer while a real
        // window drag is in progress, with its ease-in intensity —
        // computed before `cards` below is shadowed by its transformed
        // (page-less) form.
        let hover_glow = ov.window_drag.as_ref().and_then(|d| {
            if !d.picked_up() {
                return None;
            }
            let page = d.hover_page?;
            let card = cards.iter().find(|c| c.page == page)?;
            let intensity = ease_out(progress_dur(d.hover_started, WINDOW_HOVER_GLOW_DURATION));
            Some((place(card.rect, card.page), intensity))
        });

        let cards = cards.iter().map(|c| place(c.rect, c.page)).collect::<Vec<_>>();
        // A window mid-pop (pickup growing in, or drop-out shrinking
        // away) is never rendered in its normal grid slot at the same
        // time as its ghost — one or the other, never both. A window
        // being dragged (past the click threshold) is excluded the
        // same way, for the same reason.
        let excluded_hwnd = ov
            .window_pop_anim
            .as_ref()
            .map(|p| p.hwnd)
            .or_else(|| {
                ov.window_drag
                    .as_ref()
                    .filter(|d| d.picked_up())
                    .map(|d| d.hwnd)
            });

        // Every window preview is one of our snapshots (park-time for
        // parked windows, open-time for the current workspace's — see
        // `build_carousel_pages`); a title chip is the last-resort
        // fallback when no capture succeeded. Alongside the displayed
        // rect, each entry carries its *base* (untransformed) slot
        // size — the size the pre-scaled bitmap cache is keyed on.
        let mut previews = Vec::new();
        let mut snapshots: Vec<(RECT, i32, i32, isize)> = Vec::new();
        let mut placeholders: Vec<(RECT, String)> = Vec::new();
        for th in thumbs.iter() {
            let hwnd = th.hwnd.0 as isize;
            if excluded_hwnd == Some(hwnd) {
                continue;
            }
            let rect = fly(th);
            previews.push((th.hwnd, rect, th.source));
            if window_snapshot(hwnd).is_some() {
                snapshots.push((rect, th.rect.right - th.rect.left, th.rect.bottom - th.rect.top, hwnd));
            } else {
                placeholders.push((rect, th.title.clone()));
            }
        }
        let icons = thumbs
            .iter()
            .filter(|th| excluded_hwnd != Some(th.hwnd.0 as isize))
            .filter_map(|th| {
                // The badge rides along with its preview, keeping its
                // offset below the slot, so it does not detach mid-flight.
                th.icon.map(|icon| {
                    let grid = place(th.rect, th.page);
                    let flown = fly(th);
                    let badge = place(th.icon_rect, th.page);
                    (
                        RECT {
                            left: badge.left + (flown.left - grid.left),
                            top: badge.top + (flown.top - grid.top),
                            right: badge.right + (flown.right - grid.right),
                            bottom: badge.bottom + (flown.bottom - grid.bottom),
                        },
                        icon,
                    )
                })
            })
            .collect::<Vec<_>>();

        // The ghost itself: a live drag follows the cursor at full size
        // unless a pickup pop is still growing in (then it scales up
        // from nothing); once the drag ends, a drop-out pop shrinks it
        // back to nothing at the frozen release point. `None` once
        // neither is active.
        let ghost = if let Some(drag) = ov
            .window_drag
            .as_ref()
            .filter(|d| d.picked_up())
        {
            let scale = match &ov.window_pop_anim {
                Some(p) if p.growing && p.hwnd == drag.hwnd => {
                    ease_out(progress_dur(p.started, WINDOW_POP_DURATION))
                }
                _ => 1.0,
            };
            Some((drag.cur_x, drag.cur_y, drag.base_w, drag.base_h, drag.hwnd, scale))
        } else {
            ov.window_pop_anim.as_ref().filter(|p| !p.growing).and_then(|p| {
                let (x, y) = p.at?;
                let scale = 1.0 - ease_out(progress_dur(p.started, WINDOW_POP_DURATION));
                Some((x, y, p.base_w, p.base_h, p.hwnd, scale))
            })
        };
        // The plain (not-dragging) hover glow around whichever preview
        // the pointer currently sits on, if any.
        let thumb_hover_glow = ov.hover_thumb.and_then(|(hovered_hwnd, started)| {
            let th = thumbs.iter().find(|t| t.hwnd.0 as isize == hovered_hwnd)?;
            let intensity = ease_out(progress_dur(started, WINDOW_HOVER_GLOW_DURATION));
            Some((place(th.rect, th.page), intensity))
        });

        // The dock: bar rect, one (slot, icon, window_count) triple per
        // entry with an icon, the hover glow for whichever slot the
        // pointer sits on, if any, and the pinned/running-unpinned
        // divider rect (GNOME/macOS-dash-style), if there's one to
        // draw. Page-local like everything else above (`dock_layout`
        // already accounts for the card's own position), so no
        // `place()` transform — the dock doesn't carousel-shift or zoom
        // with the cards.
        // The dash as drawn, wave and all (see `dock::dash_geometry`);
        // its icon rects are what the pointer was hit-tested against.
        let geo = super::dock::dash_geometry(monitor, &ov.dock_apps, &ov.dock_wave);
        let dock_bar_rect = super::dock::round_rect(geo.bar);

        // The dock flies in and out with the windows: it slides up from
        // the monitor's bottom edge — where the desktop dock sits — into
        // its overview position, and back down on close, instead of
        // appearing and vanishing on the spot.
        //
        // Deliberately measured against the screen edge rather than the
        // desktop dock's own window: that keeps the two dock
        // implementations uncoupled, works the same when `dock_mode` is
        // `"overview"` and there is no desktop dock at all, and lands in
        // the same place either way because a desktop dock seats flush at
        // that edge.
        let dock_settle = p;
        let monitor_bottom = super::monitors::monitors_sorted_by_x()
            .iter()
            .find(|m| m.device_name == monitor)
            .map(|m| m.rect.bottom - m.rect.top)
            .unwrap_or(dock_bar_rect.bottom);
        let dock_dy = dock_slide_offset(dock_settle, dock_bar_rect.top, monitor_bottom);
        let slide = |r: RECT| RECT { top: r.top + dock_dy, bottom: r.bottom + dock_dy, ..r };
        let dock_bar_rect = slide(dock_bar_rect);
        let dock_divider = geo.divider.map(|d| slide(super::dock::round_rect(d)));
        let dock_icons: Vec<(RECT, RECT, HICON, usize)> = ov
            .dock_apps
            .iter()
            .enumerate()
            .filter_map(|(i, app)| {
                let icon = *geo.icons.get(i)?;
                let dots = super::dock::dot_anchor(icon, *geo.resting.get(i)?);
                app.icon.as_ref().map(|h| (slide(super::dock::round_rect(icon)), slide(dots), h.hicon(), app.windows.len()))
            })
            .collect();
        let dock_hover_glow = ov.dock_hover.and_then(|(i, started)| {
            let rect = super::dock::ring_rect(*geo.icons.get(i)?, monitor_dpi(monitor));
            let intensity = ease_out(progress_dur(started, WINDOW_HOVER_GLOW_DURATION));
            Some((slide(super::dock::round_rect(rect)), intensity))
        });
        let dock = (!ov.dock_apps.is_empty()).then_some((dock_bar_rect, dock_icons, dock_hover_glow, dock_divider));

        // Always shown (so people know it's there — see the module
        // docs) rather than only once typing starts; the results
        // dropdown underneath it only appears once there's an actual
        // query (see the paint site).
        let search = ov.search.clone();
        let dock_drag_ghost = ov.dock_drag.as_ref().and_then(|drag| {
            drag.icon.as_ref().map(|icon| (drag.cur_x, drag.cur_y, icon.hicon()))
        });
        Some((cards, previews, snapshots, placeholders, icons, ghost, hover_glow, thumb_hover_glow, dock, search, dock_drag_ghost))
    });

    // Double-buffered: everything is composed into a memory bitmap and
    // blitted to the screen in one `BitBlt`. Painting straight to the
    // window DC drew the backdrop, wallpaper, chips, and icons as
    // separately visible steps — flicker on every drag `WM_MOUSEMOVE`.
    // The paired `WM_ERASEBKGND` handler returns nonzero for this
    // window (see `wndproc`) since the backdrop fill happens here.
    //
    // SAFETY: `hwnd` is the window currently processing `WM_PAINT`;
    // all GDI objects created here are torn down before returning.
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);

        let mut client = RECT::default();
        let _ = GetClientRect(hwnd, &mut client);
        let (w, h) = (client.right.max(1), client.bottom.max(1));
        let mem = CreateCompatibleDC(hdc);
        let buffer = overview_back_buffer(hdc, w, h);
        let previous = SelectObject(mem, buffer);

        // Dark backdrop (GDI fallback path only — the GPU path renders a
        // blurred, dimmed wallpaper here instead, see
        // `overview_gpu::paint_backdrop`). Darker than the old flat grey
        // so the fallback still reads as a focused, recessed overview.
        let backdrop_brush = CreateSolidBrush(COLORREF(0x00141418));
        FillRect(mem, &client, backdrop_brush);
        let _ = DeleteObject(backdrop_brush);

        if let Some((cards, previews, snapshots, placeholders, icons, ghost, hover_glow, thumb_hover_glow, dock, search, dock_drag_ghost)) = content {
            let dpi = monitor_dpi(monitor);
            let card_radius = scaled(CARD_CORNER_RADIUS, dpi);
            let thumb_radius = scaled(THUMB_CORNER_RADIUS, dpi);
            let dock_radius = scaled(super::dock::DOCK_CORNER_RADIUS, dpi);
            // Cheap stretch mode for all per-frame scaling — sources
            // are already HALFTONE-prescaled to ~the right size.
            SetStretchBltMode(mem, windows::Win32::Graphics::Gdi::COLORONCOLOR);

            // Cards: drop shadow, then wallpaper clipped to a rounded
            // rect (flat fallback fill underneath in case the
            // wallpaper failed to load — a card should never look like
            // a hole in the UI).
            let fallback_brush = CreateSolidBrush(COLORREF(0x00302010));
            for rect in &cards {
                draw_shadow(mem, *rect, card_radius, 6);
                let clip = CreateRoundRectRgn(
                    rect.left,
                    rect.top,
                    rect.right + 1,
                    rect.bottom + 1,
                    card_radius * 2,
                    card_radius * 2,
                );
                SelectClipRgn(mem, clip);
                FillRect(mem, rect, fallback_brush);
                draw_wallpaper_into(monitor, mem, *rect);
                SelectClipRgn(mem, windows::Win32::Graphics::Gdi::HRGN(std::ptr::null_mut()));
                let _ = DeleteObject(clip);
            }
            let _ = DeleteObject(fallback_brush);

            // Hover glow: a light-blue outline easing in around whatever
            // card the pointer sits over while dragging a window (see
            // `WindowDrag::hover_page`/`hover_started`).
            if let Some((rect, intensity)) = hover_glow {
                if intensity > 0.001 {
                    draw_glow_border(mem, rect, card_radius, intensity);
                }
            }

            // Window previews: shadow, then the pre-scaled snapshot
            // (see `slot_scaled_snapshot` — per-frame stretching of
            // the full-size captures was a large part of the lag)
            // into its (already aspect-fit — see `layout_grid`) slot,
            // clipped to a smaller rounded rect. `COLORONCOLOR` here:
            // the per-frame ratio is near 1:1, where it's visually
            // fine and much cheaper than HALFTONE.
            if !snapshots.is_empty() {
                let src = CreateCompatibleDC(hdc);
                SetStretchBltMode(mem, windows::Win32::Graphics::Gdi::COLORONCOLOR);
                for (rect, base_w, base_h, hwnd) in &snapshots {
                    let Some(bitmap) = slot_scaled_snapshot(*hwnd, *base_w, *base_h) else {
                        continue;
                    };
                    draw_shadow(mem, *rect, thumb_radius, 4);
                    let clip = CreateRoundRectRgn(
                        rect.left,
                        rect.top,
                        rect.right + 1,
                        rect.bottom + 1,
                        thumb_radius * 2,
                        thumb_radius * 2,
                    );
                    SelectClipRgn(mem, clip);
                    let previous_src = SelectObject(src, HBITMAP(bitmap as *mut c_void));
                    let (dst_w, dst_h) = (rect.right - rect.left, rect.bottom - rect.top);
                    if dst_w == *base_w && dst_h == *base_h {
                        let _ = BitBlt(mem, rect.left, rect.top, dst_w, dst_h, src, 0, 0, SRCCOPY);
                    } else {
                        let _ = StretchBlt(
                            mem, rect.left, rect.top, dst_w, dst_h, src, 0, 0, *base_w, *base_h,
                            SRCCOPY,
                        );
                    }
                    SelectObject(src, previous_src);
                    SelectClipRgn(mem, windows::Win32::Graphics::Gdi::HRGN(std::ptr::null_mut()));
                    let _ = DeleteObject(clip);
                }
                let _ = DeleteDC(src);
            }

            // Live sources normally have no snapshot. Submit the whole
            // grid so parking, clipping and failures match the GPU path.
            super::thumbnails::sync(hwnd, &previews);

            // Placeholder chips: fallback for windows with no snapshot
            // (capture failed, window died, or it was minimized when
            // parked) — just their last-known title.
            let chip_brush = CreateSolidBrush(COLORREF(super::design::color::surface_overlay()));
            let null_pen = GetStockObject(NULL_PEN);
            SetBkMode(mem, TRANSPARENT);
            SetTextColor(mem, COLORREF(super::design::color::text()));
            for (rect, title) in &placeholders {
                draw_shadow(mem, *rect, thumb_radius, 4);
                let previous_brush = SelectObject(mem, chip_brush);
                let previous_pen = SelectObject(mem, null_pen);
                let _ = RoundRect(
                    mem,
                    rect.left,
                    rect.top,
                    rect.right,
                    rect.bottom,
                    thumb_radius * 2,
                    thumb_radius * 2,
                );
                SelectObject(mem, previous_pen);
                SelectObject(mem, previous_brush);
                draw_text_in(
                    mem,
                    *rect,
                    title,
                    DT_SINGLELINE | DT_VCENTER | DT_CENTER | DT_END_ELLIPSIS,
                );
            }
            let _ = DeleteObject(chip_brush);

            for (rect, icon) in &icons {
                let size = rect.right - rect.left;
                let _ = DrawIconEx(mem, rect.left, rect.top, *icon, size, size, 0, None, DI_NORMAL);
            }

            // Plain hover glow: just browsing, not dragging anything —
            // a light-blue outline easing in around whatever preview
            // the pointer currently sits on.
            if let Some((rect, intensity)) = thumb_hover_glow {
                if intensity > 0.001 {
                    draw_glow_border(mem, rect, thumb_radius, intensity);
                }
            }

            // The dock: a rounded bar (shadow, then fill, matching the
            // rest of the overview's chrome) along the bottom of the
            // focused card, one icon per entry with a small dot beneath
            // any that are currently running, then its own hover glow.
            if let Some((bar_rect, dock_icons, dock_hover_glow, dock_divider)) = dock {
                draw_shadow(mem, bar_rect, dock_radius, 4);
                let dock_brush = CreateSolidBrush(COLORREF(super::design::color::surface_raised()));
                let null_pen = GetStockObject(NULL_PEN);
                let previous_brush = SelectObject(mem, dock_brush);
                let previous_pen = SelectObject(mem, null_pen);
                let _ = RoundRect(
                    mem,
                    bar_rect.left,
                    bar_rect.top,
                    bar_rect.right,
                    bar_rect.bottom,
                    dock_radius * 2,
                    dock_radius * 2,
                );
                SelectObject(mem, previous_pen);
                SelectObject(mem, previous_brush);
                let _ = DeleteObject(dock_brush);

                // GNOME/macOS-dash-style divider between the pinned
                // section (left) and the running-but-unpinned section
                // (right), if there's one to draw.
                if let Some(divider) = dock_divider {
                    let divider_brush = CreateSolidBrush(COLORREF(super::design::color::stroke()));
                    FillRect(mem, &divider, divider_brush);
                    let _ = DeleteObject(divider_brush);
                }

                let running_dot_brush = CreateSolidBrush(COLORREF(super::design::color::text()));
                let running_dot_radius = super::dock::dock_running_dot_radius(dpi);
                let running_dot_gap = scaled(super::dock::DOCK_RUNNING_DOT_GAP, dpi);
                for (draw_rect, base_rect, icon, window_count) in &dock_icons {
                    let size = draw_rect.right - draw_rect.left;
                    let _ = DrawIconEx(mem, draw_rect.left, draw_rect.top, *icon, size, size, 0, None, DI_NORMAL);
                    if *window_count > 4 {
                        let icon = windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
                            left: draw_rect.left as f32, top: draw_rect.top as f32,
                            right: draw_rect.right as f32, bottom: draw_rect.bottom as f32,
                        };
                        super::dock::paint_count(&mut super::canvas::GdiCanvas::new(mem, dpi), icon, *window_count, dpi);
                    }
                    let previous = SelectObject(mem, running_dot_brush);
                    for dot in super::dock::running_dot_rects(*base_rect, *window_count, running_dot_radius, running_dot_gap) {
                        let _ = Ellipse(mem, dot.left, dot.top, dot.right, dot.bottom);
                    }
                    SelectObject(mem, previous);
                }
                let _ = DeleteObject(running_dot_brush);

                if let Some((rect, intensity)) = dock_hover_glow {
                    if intensity > 0.001 {
                        draw_glow_border(mem, rect, thumb_radius, intensity);
                    }
                }
            }

            if let Some(input) = layout_input(monitor) {
                use super::canvas::Canvas;
                use super::overview_layout::{layout_for_progress, strip_outline, strip_slots};
                use groveshell_motion::RectF;
                let (count, current) = strip_pages(monitor);
                let slots = strip_slots(layout_for_progress(1., &input).strip, count, input.monitor_aspect);
                let outlines = strip_outlines(monitor);
                let mut live = Vec::new();
                let mut canvas = super::canvas::GdiCanvas::new(mem, dpi);
                let rect = |r: RectF| RECT { left: r.left.round() as i32, top: r.top.round() as i32,
                    right: r.right.round() as i32, bottom: r.bottom.round() as i32 };
                for (page, slot) in slots.into_iter().enumerate() {
                    canvas.fill_round_rect(rect(slot), scaled(4,dpi), COLORREF(super::design::color::surface_overlay()));
                    for &(h, r) in outlines.get(page).map(Vec::as_slice).unwrap_or_default() {
                        let window = RectF::new(r.left as f64, r.top as f64, r.right as f64, r.bottom as f64);
                        let Some(o) = strip_outline(window, input.monitor, slot) else { continue };
                        let source = HWND(h as _);
                        canvas.fill_round_rect(rect(o), scaled(2,dpi), COLORREF(super::design::color::text_muted()));
                        if super::thumbnails::can_preview(source) { live.push((source, rect(o), None)); }
                    }
                    if page == current {
                        canvas.stroke_round_rect(rect(slot), scaled(4,dpi), COLORREF(super::design::color::accent()), 2.);
                    }
                }
                super::thumbnails::sync_strip(hwnd, &live);
            }
            let layout = super::search::panel::panel_layout(monitor, &search);
            draw_shadow(mem, layout.panel, thumb_radius, 4);
            // SAFETY: the back buffer DC remains live throughout painting.
            super::search::panel::paint_results(
                &mut super::canvas::GdiCanvas::new(mem, dpi), &layout, &search, dpi, |_, _| false,
            );

            // The dragged window's ghost, last so it rides above all.
            // `scale` eases 0 -> 1 on pickup and 1 -> 0 on drop (see
            // `WindowPopAnim`); the ghost's nominal size is 3/5 of its
            // grid slot, so `scale` shrinks that further rather than
            // ever exceeding it.
            if let Some((cx, cy, base_w, base_h, drag_hwnd, scale)) = ghost {
                if scale > 0.001 {
                    if let Some(bitmap) = slot_scaled_snapshot(drag_hwnd, base_w, base_h) {
                        let gw = ((base_w * 3 / 5) as f64 * scale).round() as i32;
                        let gh = ((base_h * 3 / 5) as f64 * scale).round() as i32;
                        let rect = RECT {
                            left: cx - gw / 2,
                            top: cy - gh / 2,
                            right: cx + gw / 2,
                            bottom: cy + gh / 2,
                        };
                        draw_shadow(mem, rect, thumb_radius, 4);
                        let src = CreateCompatibleDC(hdc);
                        let previous_src = SelectObject(src, HBITMAP(bitmap as *mut c_void));
                        let _ = StretchBlt(
                            mem,
                            rect.left,
                            rect.top,
                            gw,
                            gh,
                            src,
                            0,
                            0,
                            base_w,
                            base_h,
                            SRCCOPY,
                        );
                        SelectObject(src, previous_src);
                        let _ = DeleteDC(src);
                    }
                }
            }

            // The dock-drag ghost: a plain icon following the cursor,
            // no pop-in/out animation (unlike the window-drag ghost) —
            // simpler by design, since a dock icon isn't a captured
            // window snapshot.
            if let Some((gx, gy, icon)) = dock_drag_ghost {
                let size = scaled(40, dpi);
                let _ = DrawIconEx(mem, gx - size / 2, gy - size / 2, icon, size, size, 0, None, DI_NORMAL);
            }
        }

        let _ = BitBlt(hdc, 0, 0, w, h, mem, 0, 0, SRCCOPY);
        SelectObject(mem, previous);
        let _ = DeleteDC(mem);
        let _ = EndPaint(hwnd, &ps);
    }
}

/// Fakes a soft drop shadow under a rounded rect: concentric *hollow*
/// rounded-rect rings (2px pens — the content drawn on top covers the
/// interior anyway, and filling each layer repainted the whole card
/// area several times per frame, a measurable part of the animation
/// cost), biased a few pixels downward, stepping from the overview
/// backdrop (0x404040) toward near-black as they close in on `rect`.
/// GDI has no alpha blur; against the flat backdrop this layered
/// approximation is indistinguishable at a glance. Must be drawn
/// *before* the content that casts it.
///
/// SAFETY: `hdc` must be a valid memory DC currently being painted into.
pub(crate) unsafe fn draw_shadow(hdc: HDC, rect: RECT, radius: i32, layers: i32) {
    let hollow_brush = GetStockObject(HOLLOW_BRUSH);
    let previous_brush = SelectObject(hdc, hollow_brush);
    for i in 0..layers {
        // Outermost ring first (largest, faintest).
        let spread = layers - i;
        let t = (i + 1) as f64 / layers as f64;
        let channel = (0x40 as f64 + (0x1C as f64 - 0x40 as f64) * t).round() as u32;
        let pen = CreatePen(PS_SOLID, 2, COLORREF(channel | (channel << 8) | (channel << 16)));
        let previous_pen = SelectObject(hdc, pen);
        let _ = RoundRect(
            hdc,
            rect.left - spread,
            rect.top - spread + 3,
            rect.right + spread,
            rect.bottom + spread + 3,
            (radius + spread) * 2,
            (radius + spread) * 2,
        );
        SelectObject(hdc, previous_pen);
        let _ = DeleteObject(pen);
    }
    SelectObject(hdc, previous_brush);
}

/// A light-blue glow ring just outside a card's edge, for the
/// drag-hover highlight — the same hollow-rings trick as `draw_shadow`,
/// but tinted blue and with `intensity` (0..1, the glow's ease-in
/// progress) fading every ring toward the backdrop color instead of a
/// fixed brightness, so the whole glow visibly grows in rather than
/// snapping on at full strength.
///
/// SAFETY: `hdc` must be a valid memory DC currently being painted into.
unsafe fn draw_glow_border(hdc: HDC, rect: RECT, radius: i32, intensity: f64) {
    const LAYERS: i32 = 5;
    let hollow_brush = GetStockObject(HOLLOW_BRUSH);
    let previous_brush = SelectObject(hdc, hollow_brush);
    for i in 0..LAYERS {
        let spread = i + 1;
        // Innermost ring brightest; backdrop gray (0x40) faded toward a
        // light blue (0x60A8FF), then the whole ring's alpha-equivalent
        // scaled by `intensity` by blending further back toward 0x40.
        let t = 1.0 - (i as f64 / LAYERS as f64);
        let mix = |backdrop: u32, full: u32| -> u32 {
            let eased = backdrop as f64 + (full as f64 - backdrop as f64) * t * intensity;
            eased.round().clamp(0.0, 255.0) as u32
        };
        let r = mix(0x40, 0x60);
        let g = mix(0x40, 0xA8);
        let b = mix(0x40, 0xFF);
        let pen = CreatePen(PS_SOLID, 2, COLORREF(r | (g << 8) | (b << 16)));
        let previous_pen = SelectObject(hdc, pen);
        let _ = RoundRect(
            hdc,
            rect.left - spread,
            rect.top - spread,
            rect.right + spread,
            rect.bottom + spread,
            (radius + spread) * 2,
            (radius + spread) * 2,
        );
        SelectObject(hdc, previous_pen);
        let _ = DeleteObject(pen);
    }
    SelectObject(hdc, previous_brush);
}

thread_local! {
    /// The overview's reusable back buffer (`(width, height, HBITMAP)`).
    /// Allocating a fresh full-virtual-screen bitmap (tens of MB) on
    /// every `WM_PAINT` was measurable jank at drag-repaint rates;
    /// recreated only if the client size changes.
    static OVERVIEW_BACK_BUFFER: RefCell<Option<(i32, i32, isize)>> = const { RefCell::new(None) };
}

/// SAFETY: `hdc` must be a valid device context; the returned HBITMAP
/// is owned by the cache and must not be deleted by the caller.
unsafe fn overview_back_buffer(hdc: HDC, w: i32, h: i32) -> HBITMAP {
    if let Some((cw, ch, handle)) = OVERVIEW_BACK_BUFFER.with(|c| *c.borrow()) {
        if cw == w && ch == h {
            return HBITMAP(handle as *mut c_void);
        }
        let _ = DeleteObject(HBITMAP(handle as *mut c_void));
    }
    let buffer = CreateCompatibleBitmap(hdc, w, h);
    OVERVIEW_BACK_BUFFER.with(|c| *c.borrow_mut() = Some((w, h, buffer.0 as isize)));
    buffer
}

thread_local! {
    /// Cached wallpaper bitmap handle: `Some(0)` means "looked it up
    /// already and there isn't one" (or GDI+ failed), distinct from
    /// not-yet-looked-up (`None`).
    static WALLPAPER_BITMAP: RefCell<Option<isize>> = const { RefCell::new(None) };
}

/// Lazily loads and caches the real desktop wallpaper via GDI+ (loaded
/// once per process — this module doesn't handle a live wallpaper
/// change). `None` if the wallpaper path lookup or GDI+ decode fails,
/// in which case callers fall back to a flat color.
fn wallpaper_bitmap() -> Option<*mut GpBitmap> {
    if let Some(cached) = WALLPAPER_BITMAP.with(|c| *c.borrow()) {
        return (cached != 0).then_some(cached as *mut GpBitmap);
    }
    let bitmap = load_wallpaper_bitmap();
    WALLPAPER_BITMAP.with(|c| *c.borrow_mut() = Some(bitmap.map(|b| b as isize).unwrap_or(0)));
    bitmap
}

fn load_wallpaper_bitmap() -> Option<*mut GpBitmap> {
    let mut path_buf = [0u16; 260];
    // SAFETY: `path_buf` is `MAX_PATH`-sized and outlives this
    // synchronous call.
    unsafe {
        SystemParametersInfoW(
            SPI_GETDESKWALLPAPER,
            path_buf.len() as u32,
            Some(path_buf.as_mut_ptr() as *mut c_void),
            Default::default(),
        )
        .ok()?;
    }
    let len = path_buf.iter().position(|&c| c == 0).unwrap_or(0);
    if len == 0 {
        return None;
    }

    let mut bitmap: *mut GpBitmap = std::ptr::null_mut();
    // SAFETY: `path_buf` is nul-terminated (already true within the
    // first `len` characters via the position above; the buffer itself
    // is nul-terminated at worst at its own end) for the duration of
    // this call; `bitmap` is written by GDI+ only on success.
    let status = unsafe { GdipCreateBitmapFromFile(PCWSTR(path_buf.as_ptr()), &mut bitmap) };
    (status.0 == 0 && !bitmap.is_null()).then_some(bitmap)
}

thread_local! {
    /// The wallpaper pre-scaled to card size as a plain GDI `HBITMAP`
    /// (`(width, height, handle)`). GDI+'s interpolated rescale of a
    /// multi-megapixel source is far too slow to run once per card per
    /// paint — it made the overview visibly draw in vertical strips and
    /// drop to a few fps while dragging — so it runs once per card
    /// size here and every paint after that is a cheap `BitBlt`.
    /// Every card shares one size (see `card_layout`), so a single
    /// entry suffices; it's re-rendered only if the size changes.
    static WALLPAPER_SCALED: RefCell<Option<(i32, i32, isize)>> = const { RefCell::new(None) };
}

fn scaled_wallpaper(width: i32, height: i32) -> Option<isize> {
    if let Some((w, h, handle)) = WALLPAPER_SCALED.with(|c| *c.borrow()) {
        if w == width && h == height {
            return Some(handle);
        }
        // SAFETY: `handle` is an HBITMAP created below on this same
        // thread and owned exclusively by this cache.
        unsafe {
            let _ = DeleteObject(HBITMAP(handle as *mut c_void));
        }
        WALLPAPER_SCALED.with(|c| *c.borrow_mut() = None);
    }

    let source = wallpaper_bitmap()?;
    // SAFETY: standard create-select-draw-restore GDI sequence on
    // handles created and torn down entirely within this call (except
    // `bitmap`, whose ownership moves into the cache); `source` was
    // loaded once at startup and never freed/moved.
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(screen);
        let bitmap = CreateCompatibleBitmap(screen, width, height);
        let previous = SelectObject(mem, bitmap);

        let mut graphics: *mut GpGraphics = std::ptr::null_mut();
        let ok = GdipCreateFromHDC(mem, &mut graphics).0 == 0 && !graphics.is_null();
        if ok {
            let _ = GdipDrawImageRectI(graphics, source as *mut GpImage, 0, 0, width, height);
            let _ = GdipDeleteGraphics(graphics);
        }

        SelectObject(mem, previous);
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);

        if !ok {
            let _ = DeleteObject(bitmap);
            return None;
        }
        let handle = bitmap.0 as isize;
        WALLPAPER_SCALED.with(|c| *c.borrow_mut() = Some((width, height, handle)));
        Some(handle)
    }
}

thread_local! {
    /// The wallpaper aggressively downscaled to a tiny canvas
    /// (`(width, height, handle)`), the source for the overview's
    /// gorgeous blurred backdrop. Upscaling this small bitmap back to
    /// full-screen with linear interpolation (see
    /// `overview_gpu::paint_backdrop`) is what turns it into a soft,
    /// even, GNOME-style blur — far cheaper and more reliable than a
    /// real Gaussian-blur effect, and it only re-renders when the target
    /// size changes. Separate from `WALLPAPER_SCALED` so the two caches
    /// (card-size vs. tiny-backdrop) never evict each other.
    ///
    /// It holds several sizes, not one. The workspace strip asks for a
    /// miniature-sized copy and the backdrop for a tinier one, so a
    /// single slot made them evict each other and re-render the
    /// wallpaper on every paint — ~50ms for the strip alone.
    static WALLPAPER_BACKDROP: RefCell<Vec<(i32, i32, isize)>> = const { RefCell::new(Vec::new()) };
}

/// A tiny, smoothly-downscaled copy of the desktop wallpaper, sized
/// `width`×`height` (both expected to be small — a few dozen px). Cached;
/// re-rendered only when the requested size changes. `None` if the
/// wallpaper couldn't be loaded, in which case the backdrop falls back to
/// a solid dim fill.
pub(crate) fn backdrop_small_wallpaper(width: i32, height: i32) -> Option<HBITMAP> {
    let (width, height) = (width.max(1), height.max(1));
    if let Some(handle) = WALLPAPER_BACKDROP.with(|c| {
        c.borrow().iter().find(|(w, h, _)| *w == width && *h == height).map(|(_, _, hb)| *hb)
    }) {
        return Some(HBITMAP(handle as *mut c_void));
    }

    let source = wallpaper_bitmap()?;
    // SAFETY: standard create-select-draw-restore GDI sequence on handles
    // created and torn down entirely within this call (except `bitmap`,
    // whose ownership moves into the cache); `source` was loaded once at
    // startup and never freed/moved.
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(screen);
        let bitmap = CreateCompatibleBitmap(screen, width, height);
        let previous = SelectObject(mem, bitmap);

        let mut graphics: *mut GpGraphics = std::ptr::null_mut();
        let ok = GdipCreateFromHDC(mem, &mut graphics).0 == 0 && !graphics.is_null();
        if ok {
            let _ = GdipDrawImageRectI(graphics, source as *mut GpImage, 0, 0, width, height);
            let _ = GdipDeleteGraphics(graphics);
        }

        SelectObject(mem, previous);
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);

        if !ok {
            let _ = DeleteObject(bitmap);
            return None;
        }
        let handle = bitmap.0 as isize;
        WALLPAPER_BACKDROP.with(|c| {
            let mut cache = c.borrow_mut();
            // A handful of distinct sizes is all this ever sees (the
            // backdrop's, and one per strip-miniature size). Evict the
            // oldest beyond that rather than grow without bound.
            if cache.len() >= 4 {
                let (_, _, old) = cache.remove(0);
                // SAFETY: an HBITMAP created by this function and owned
                // exclusively by this cache.
                let _ = DeleteObject(HBITMAP(old as *mut c_void));
            }
            cache.push((width, height, handle));
        });
        Some(HBITMAP(handle as *mut c_void))
    }
}

/// Draws the wallpaper to fill `rect` exactly. The expensive GDI+
/// rescale runs only when the *base* card size changes (see
/// `scaled_wallpaper` — one cache entry, stable across frames); an
/// animated rect (zoom/focus scaling changes card sizes every frame)
/// is served by a cheap `StretchBlt` from that cached base bitmap.
/// Keying the cache on the animated size instead was a
/// full-wallpaper-rescale-per-card-per-frame — single-digit fps.
/// No-op (leaves whatever fallback fill was already painted there) if
/// the wallpaper couldn't be loaded.
fn draw_wallpaper_into(monitor: &str, hdc: HDC, rect: RECT) {
    let (base_card, _) = card_layout(monitor);
    let (base_w, base_h) = (base_card.right - base_card.left, base_card.bottom - base_card.top);
    let Some(handle) = scaled_wallpaper(base_w, base_h) else {
        return;
    };
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    // SAFETY: `hdc` is a valid device context for the duration of this
    // call; `handle` is the cache-owned HBITMAP, alive until the next
    // size change.
    unsafe {
        let mem = CreateCompatibleDC(hdc);
        let previous =
            SelectObject(mem, HBITMAP(handle as *mut c_void));
        if width == base_w && height == base_h {
            let _ = BitBlt(hdc, rect.left, rect.top, width, height, mem, 0, 0, SRCCOPY);
        } else {
            let _ = StretchBlt(
                hdc, rect.left, rect.top, width, height, mem, 0, 0, base_w, base_h, SRCCOPY,
            );
        }
        SelectObject(mem, previous);
        let _ = DeleteDC(mem);
    }
}

/// The wallpaper pre-scaled to `rect`'s size (see `scaled_wallpaper`),
/// as a raw GDI handle for the GPU path's WIC bridge. `None` if the
/// wallpaper couldn't be loaded — callers already handle that as
/// "leave the flat fallback fill showing."
pub(crate) fn wallpaper_hbitmap_for(monitor: &str, rect: RECT) -> Option<HBITMAP> {
    let (base_card, _) = card_layout(monitor);
    let (base_w, base_h) = (base_card.right - base_card.left, base_card.bottom - base_card.top);
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    if width != base_w || height != base_h {
        // The card's own surface is always created at its natural
        // (unscrolled) size — see `rebuild_cards` — so this path only
        // triggers if a card's rect and the reference card_layout ever
        // disagree, which would itself be a bug; fail safe (flat fill)
        // rather than stretch here, since GPU content is drawn once at
        // natural size, not per-frame like the old GDI zoom path.
        return None;
    }
    scaled_wallpaper(base_w, base_h).map(|h| HBITMAP(h as *mut c_void))
}

/// The wallpaper stretched to `width` by `height`: the stand-in for a
/// card's picture until a capture of the real desktop arrives.
pub(crate) fn wallpaper_hbitmap_sized(width: i32, height: i32) -> Option<HBITMAP> {
    scaled_wallpaper(width, height).map(|h| HBITMAP(h as *mut c_void))
}

/// Repaints every overview's picture of the desktop from the newest
/// capture.
pub(crate) fn repaint_desktops() {
    STATE.with(|s| {
        let state = s.borrow();
        let Some(st) = state.as_ref() else { return };
        for (monitor, ov) in &st.overviews {
            if let Some(gpu) = ov.gpu.as_ref() {
                super::overview_gpu::paint_desktop_if_changed(gpu, monitor);
            }
        }
    });
}

thread_local! {
    /// Per-window `PrintWindow` captures taken at park time, keyed by
    /// hwnd: `(width, height, HBITMAP)`. A parked window's snapshot is
    /// exactly its last on-screen appearance, so painting it in the
    /// overview is indistinguishable from a live thumbnail until the
    /// app would have next repainted anyway. Dropped (and the bitmap
    /// destroyed) on unpark, on prune of a dead window, and never
    /// duplicated — a re-capture replaces the old entry.
    static WINDOW_SNAPSHOTS: RefCell<std::collections::BTreeMap<isize, (i32, i32, isize)>> =
        const { RefCell::new(std::collections::BTreeMap::new()) };
}

pub(crate) fn window_snapshot(hwnd: isize) -> Option<(i32, i32, isize)> {
    WINDOW_SNAPSHOTS.with(|s| s.borrow().get(&hwnd).copied())
}

/// Keeps `(width, height, bitmap)` as `hwnd`'s snapshot, taking ownership
/// of the bitmap and replacing any snapshot it had.
pub(crate) fn store_window_snapshot(hwnd: isize, snapshot: (i32, i32, isize)) {
    drop_window_snapshot(hwnd);
    WINDOW_SNAPSHOTS.with(|s| {
        s.borrow_mut().insert(hwnd, snapshot);
    });
}

pub(crate) fn drop_window_snapshot(hwnd: isize) {
    if let Some((_, _, bitmap)) = WINDOW_SNAPSHOTS.with(|s| s.borrow_mut().remove(&hwnd)) {
        // SAFETY: the handle was created by `capture_window_snapshot`
        // on this thread and is owned exclusively by the map.
        unsafe {
            let _ = DeleteObject(HBITMAP(bitmap as *mut c_void));
        }
    }
    if let Some((_, _, bitmap)) = SCALED_SNAPSHOTS.with(|s| s.borrow_mut().remove(&hwnd)) {
        // SAFETY: same ownership story, created by `slot_scaled_snapshot`.
        unsafe {
            let _ = DeleteObject(HBITMAP(bitmap as *mut c_void));
        }
    }
}

thread_local! {
    /// Per-window snapshots pre-scaled (once, with HALFTONE quality)
    /// to their overview grid-slot size, keyed by hwnd. The full-size
    /// capture in `WINDOW_SNAPSHOTS` is multi-megapixel; stretching it
    /// per window per frame was a large part of the overview's
    /// animation cost. Per-frame painting stretches from *this* small
    /// bitmap instead (near-1:1 during zoom/focus scaling, so cheap
    /// and visually clean). Re-derived whenever the slot size changes
    /// (layout/grid changes) and dropped alongside the full capture.
    static SCALED_SNAPSHOTS: RefCell<std::collections::BTreeMap<isize, (i32, i32, isize)>> =
        const { RefCell::new(std::collections::BTreeMap::new()) };
}

/// The window's snapshot pre-scaled to `(w, h)` — served from cache
/// when the size matches, rebuilt from the full capture otherwise.
pub(crate) fn slot_scaled_snapshot(hwnd: isize, w: i32, h: i32) -> Option<isize> {
    if w <= 0 || h <= 0 {
        return None;
    }
    if let Some((cw, ch, handle)) = SCALED_SNAPSHOTS.with(|s| s.borrow().get(&hwnd).copied()) {
        if cw == w && ch == h {
            return Some(handle);
        }
        // SAFETY: cache-owned HBITMAP created below on this thread.
        unsafe {
            let _ = DeleteObject(HBITMAP(handle as *mut c_void));
        }
        SCALED_SNAPSHOTS.with(|s| s.borrow_mut().remove(&hwnd));
    }

    let (src_w, src_h, src_handle) = window_snapshot(hwnd)?;
    // SAFETY: standard create-select-stretch-restore GDI sequence on
    // locally created handles; `bitmap`'s ownership moves into the
    // cache on success.
    unsafe {
        let screen = GetDC(None);
        let src = CreateCompatibleDC(screen);
        let dst = CreateCompatibleDC(screen);
        let bitmap = CreateCompatibleBitmap(screen, w, h);
        let previous_src = SelectObject(src, HBITMAP(src_handle as *mut c_void));
        let previous_dst = SelectObject(dst, bitmap);
        SetStretchBltMode(dst, HALFTONE);
        let ok = StretchBlt(dst, 0, 0, w, h, src, 0, 0, src_w, src_h, SRCCOPY).as_bool();
        SelectObject(src, previous_src);
        SelectObject(dst, previous_dst);
        let _ = DeleteDC(src);
        let _ = DeleteDC(dst);
        ReleaseDC(None, screen);

        if !ok {
            let _ = DeleteObject(bitmap);
            return None;
        }
        let handle = bitmap.0 as isize;
        SCALED_SNAPSHOTS.with(|s| {
            s.borrow_mut().insert(hwnd, (w, h, handle));
        });
        Some(handle)
    }
}

/// Drops snapshots for every window not in `tracked` — dead windows
/// are pruned from the workspace tracker without passing through
/// `unpark_window`, so their bitmaps would otherwise leak.
pub(crate) fn retain_window_snapshots(tracked: &[isize]) {
    let stale: Vec<isize> = WINDOW_SNAPSHOTS.with(|s| {
        s.borrow()
            .keys()
            .filter(|hwnd| !tracked.contains(hwnd))
            .copied()
            .collect()
    });
    for hwnd in stale {
        drop_window_snapshot(hwnd);
    }
}

/// Captures `hwnd`'s current on-screen appearance into the snapshot
/// store. Must run *before* the window is parked — `PrintWindow` with
/// `PW_RENDERFULLCONTENT` (undocumented-but-stable flag 2, the one
/// that goes through DWM and so handles D3D/DComp-rendered content)
/// asks the app/DWM for current pixels, which is exactly what stops
/// being available once the window is off-screen. Best-effort: on any
/// failure the window simply has no snapshot and its overview slot
/// falls back to a live-thumbnail attempt or a title chip.
pub(crate) fn capture_window_snapshot(hwnd: HWND) {
    // SAFETY: create-select-print-restore on locally created GDI
    // handles; `bitmap`'s ownership moves into the store on success.
    unsafe {
        let mut rect = RECT::default();
        if windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rect).is_err() {
            return;
        }
        let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
        if w <= 0 || h <= 0 || groveshell_common::recovery::is_parked(rect) {
            // An off-screen browser may already have discarded its surface.
            return;
        }
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(screen);
        let bitmap = CreateCompatibleBitmap(screen, w, h);
        let previous = SelectObject(mem, bitmap);
        let ok = PrintWindow(hwnd, mem, PRINT_WINDOW_FLAGS(2)).as_bool();
        SelectObject(mem, previous);
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);

        if !ok {
            let _ = DeleteObject(bitmap);
            return;
        }
        drop_window_snapshot(hwnd.0 as isize);
        WINDOW_SNAPSHOTS.with(|s| {
            s.borrow_mut().insert(hwnd.0 as isize, (w, h, bitmap.0 as isize));
        });
    }
}

/// Advances whichever animation is in flight by one tick: the
/// `Opening`/`Closing` whole-window fade, and/or an independent
/// in-flight carousel slide (these can run at the same time, or a
/// carousel slide can run on its own while the overview just sits
/// `Open`) — or finalizes either once it reaches the end.
pub(crate) fn on_animation_tick(monitor: &str) {
    enum Completion {
        Opened,
        Closed { focus_after: Option<HWND>, yield_focus: bool },
    }

    let result = STATE.with(|s| {
        let mut state_ref = s.borrow_mut();
        let state = state_ref.as_mut()?;
        let ov = state.overviews.get_mut(monitor)?;

        // A restoring app can adjust its bounds after ShowWindow returns.
        // Follow only the chosen window, without rebuilding the grid.
        if let (Some(target), OverviewMode::Live { thumbs, .. }) = (ov.close_after, &mut ov.mode) {
            if let Some(thumb) = thumbs.iter_mut().find(|t| t.hwnd == target) {
                let mut area = RECT::default();
                // SAFETY: the live overview covers exactly its monitor.
                if unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(ov.hwnd, &mut area) }.is_ok() {
                    thumb.update_destination(window_home_rect(target, area));
                }
            }
        }

        let now = Instant::now();
        if ov.reveal_at.is_some_and(|at| now >= at) {
            ov.reveal_at = None;
            if let Some(gpu) = ov.gpu.as_ref() {
                gpu.revealed.set(true);
            }
            if std::mem::take(&mut ov.ease_on_reveal) {
                ov.adjustment.ease_to_at(
                    1.0,
                    super::design::motion::effective_ms(super::design::motion::BASE_MS),
                    Easing::OutSine,
                    now,
                );
            }
        }
        let waiting_to_reveal = ov.reveal_at.is_some();
        let carousel_was_running = ov.carousel.is_transitioning();
        let carousel_running = ov.carousel.tick(now);
        let carousel_done = carousel_was_running && !carousel_running;

        // The window pop (pickup grow-in / drop shrink-out) just needs
        // to expire once its duration elapses — `paint_overview` reads
        // `started`/`growing` directly and computes the current scale
        // itself, so there's nothing to advance here, only to clear.
        if let Some(anim) = &ov.window_pop_anim {
            if progress_dur(anim.started, WINDOW_POP_DURATION) >= 1.0 {
                ov.window_pop_anim = None;
            }
        }

        // One path, where there used to be three near-identical arms.
        // Opening, closing and resting are all just "where is the
        // adjustment, and is anything still driving it".
        let live = matches!(ov.mode, OverviewMode::Live { .. });
        let fade_running = ov.adjustment.tick(now);
        let progress = ov.adjustment.value();
        let gesture = ov.adjustment.gesture_in_progress();

        let completion = if live && !fade_running && !gesture && !waiting_to_reveal {
            if progress <= f64::EPSILON {
                ov.mode = OverviewMode::Closed;
                // Hiding the overview does not hide the close button it
                // owns, so the hover goes explicitly, ring and button both.
                ov.clear_thumb_hover();
                Some(Completion::Closed {
                    focus_after: ov.close_after.take(),
                    yield_focus: std::mem::take(&mut ov.yield_focus),
                })
            } else if !ov.opened && (1.0 - progress).abs() <= f64::EPSILON {
                ov.opened = true;
                Some(Completion::Opened)
            } else {
                None
            }
        } else {
            None
        };

        // The GDI fallback still fades the whole layered window; the
        // GPU path drives per-visual transforms from `progress` instead.
        let fade_alpha = live.then(|| (progress.clamp(0.0, 1.0) * 255.0).round() as u8);

        let carousel_close_after = if carousel_done { ov.carousel_close_after.take() } else { None };
        let close_on_land = carousel_done && std::mem::take(&mut ov.close_on_carousel_land);
        // Both hover glows (per-card while dragging a window, per-thumb
        // while just browsing) ease in continuously, so the timer needs
        // to keep running for those too, not just for the pop animation.
        let card_hover_easing = ov
            .window_drag
            .as_ref()
            .is_some_and(|d| d.hover_page.is_some() && progress_dur(d.hover_started, WINDOW_HOVER_GLOW_DURATION) < 1.0);
        let thumb_hover_easing = ov
            .hover_thumb
            .is_some_and(|(_, started)| progress_dur(started, WINDOW_HOVER_GLOW_DURATION) < 1.0);
        let dock_hover_easing = ov.dock_wave.is_easing()
            || ov
                .dock_hover
                .is_some_and(|(_, started)| progress_dur(started, WINDOW_HOVER_GLOW_DURATION) < 1.0);
        let pop_active = ov.window_pop_anim.is_some();
        let keep_timer = ov.search_dim.tick(now) | fade_running
            || waiting_to_reveal
            || carousel_running
            || ov.adjustment.gesture_in_progress()
            // Fingers on the carousel set its value directly, so it is
            // never `transitioning` while they move.
            || ov.carousel.gesture_in_progress()
            || pop_active
            || card_hover_easing
            || thumb_hover_easing
            || dock_hover_easing;
        if !keep_timer {
            ov.anim_armed = false;
        }
        Some((
            ov.hwnd,
            fade_alpha,
            progress,
            ov.carousel.value(),
            completion,
            carousel_close_after,
            close_on_land,
            keep_timer,
            pop_active,
            card_hover_easing,
            thumb_hover_easing,
            dock_hover_easing,
        ))
    });

    let Some((
        overview_hwnd,
        fade_alpha,
        progress,
        carousel_offset,
        completion,
        carousel_close_after,
        close_on_land,
        keep_timer,
        pop_active,
        card_hover_easing,
        thumb_hover_easing,
        dock_hover_easing,
    )) = result
    else {
        return;
    };

    if let Some(alpha) = fade_alpha {
        // Only the GDI fallback fades as a whole. The composed overview
        // is opaque throughout: fading it over the desktop showed two of
        // everything at once, the real windows standing still under
        // previews of themselves in flight, with the sharp wallpaper
        // dissolving into the blurred one.
        let composed = STATE.with(|s| {
            s.borrow().as_ref().and_then(|st| st.overviews.get(monitor)).is_some_and(|ov| ov.gpu.is_some())
        });
        if !composed {
            // SAFETY: `overview_hwnd` is a valid, process-lifetime window
            // already created with `WS_EX_LAYERED`.
            unsafe {
                let _ = SetLayeredWindowAttributes(overview_hwnd, COLORREF(0), alpha, LWA_ALPHA);
            }
        }
    }

    // Repaint with whatever `carousel_offset`/zoom this tick produced,
    // whether or not the fade alpha changed.
    let gpu_updated = STATE.with(|s| {
        let state = s.borrow();
        let ov = state.as_ref()?.overviews.get(monitor)?;
        let gpu = ov.gpu.as_ref()?;
        let thumbs = ov.mode.frame_thumbs()?;
        if let Some(layer) = &gpu.scrim {
            super::gpu::set_opacity_uncommitted(layer, ov.search_dim.value() as f32 * 0.94);
        }
        super::overview_gpu::update_transforms(ov.hwnd, gpu, monitor, carousel_offset, progress, thumbs, ov.ghost());
        // The drag-pop ghost's scale and the dock's hover-glow both
        // ease continuously while active, so — unlike every other
        // root/card repaint in this module — this one *does* need to
        // run on the per-tick path, but only while one of those is
        // actually in flight (gated the same way `keep_timer` is),
        // never for plain carousel motion.
        if pop_active || dock_hover_easing {
            super::overview_gpu::paint_root(gpu, monitor, ov);
            super::overview_gpu::paint_dash(gpu, monitor, ov);
            {
                let (pages, current) = strip_pages(monitor);
                super::overview_gpu::paint_strip_if_changed(gpu, monitor, pages, current);
            }
        }
        if card_hover_easing || thumb_hover_easing {
            if let OverviewMode::Live { .. } = &ov.mode {
                if card_hover_easing {
                    if let Some(page) = ov.window_drag.as_ref().and_then(|d| d.hover_page) {
                        let intensity = ov
                            .window_drag
                            .as_ref()
                            .map(|d| ease_out(progress_dur(d.hover_started, WINDOW_HOVER_GLOW_DURATION)))
                            .unwrap_or(0.0);
                        super::overview_gpu::set_card_glow(gpu, monitor, Some(page), intensity);
                    }
                }
            }
        }
        Some(())
    });
    if gpu_updated.is_none() && fade_alpha.is_some() {
        repaint_overview(overview_hwnd);
    }

    // Ease the hover ring. Its surface is already painted, so this is a
    // single `SetOpacity` per frame — the reason the ring stopped being
    // a per-tick repaint of the hovered window's capture.
    if thumb_hover_easing {
        STATE.with(|s| {
            let mut state = s.borrow_mut();
            let ov = state.as_mut()?.overviews.get_mut(monitor)?;
            let (hwnd, started) = ov.hover_thumb?;
            let intensity = ease_out(progress_dur(started, WINDOW_HOVER_GLOW_DURATION));
            let slot = match &ov.mode {
                OverviewMode::Live { thumbs, .. } => {
                    thumbs.iter().find(|t| t.hwnd.0 as isize == hwnd).map(|t| t.rect)
                }
                OverviewMode::Closed => None,
            }?;
            let gpu = ov.gpu.as_mut()?;
            super::overview_gpu::set_hover_ring(
                gpu,
                Some((
                    monitor_dpi(monitor), hwnd,
                    groveshell_motion::RectF::new(
                        slot.left as f64,
                        slot.top as f64,
                        slot.right as f64,
                        slot.bottom as f64,
                    ),
                )),
                intensity,
            );
            Some(())
        });
    }

    if !keep_timer {
        // SAFETY: `overview_hwnd` is a valid, process-lifetime window.
        unsafe {
            let _ = KillTimer(overview_hwnd, ANIM_TIMER_ID);
        }
    }

    if let Some(completion) = completion {
        match completion {
            Completion::Opened => {
                // An overview opened by a gesture was built from a
                // background message, where the plain
                // `SetForegroundWindow` in `open_overview_inner` is
                // refused. It then sat fully open without the keyboard:
                // typing went to the application underneath instead of
                // the search field, and Escape did nothing.
                // SAFETY: a plain query.
                if unsafe { GetForegroundWindow() } != overview_hwnd {
                    tracing::debug!("overview.opened: taking the foreground");
                    super::util::force_foreground(overview_hwnd);
                    // SAFETY: `overview_hwnd` is a valid, process-lifetime
                    // window on this thread.
                    unsafe {
                        let _ = SetFocus(overview_hwnd);
                    }
                }
                // Hover is ignored until the overview settles, so a pointer
                // already resting on a preview gets its ring and close
                // button now rather than on its next move.
                let mut cursor = POINT::default();
                // SAFETY: plain queries against our own window.
                let at_cursor = unsafe {
                    GetCursorPos(&mut cursor).is_ok() && ScreenToClient(overview_hwnd, &mut cursor).as_bool()
                };
                if at_cursor {
                    on_overview_hover(monitor, cursor.x, cursor.y);
                }
            }
            Completion::Closed { focus_after, yield_focus } => {
                // Read before hiding, which hands the foreground on.
                // SAFETY: a plain query.
                let foreground = unsafe { GetForegroundWindow() };
                // Hide first so DWM cannot present the bare backing
                // surface between unregistering the previews and hiding.
                // SAFETY: `overview_hwnd` is a valid, process-lifetime
                // window.
                unsafe {
                    let _ = ShowWindow(overview_hwnd, SW_HIDE);
                }
                // ShowWindow can dispatch messages. A reopened picker
                // owns the registrations and foreground again.
                let still_closed = STATE.with(|s| {
                    s.borrow().as_ref().and_then(|st| st.overviews.get(monitor))
                        .is_some_and(|ov| ov.hwnd == overview_hwnd && matches!(ov.mode, OverviewMode::Closed))
                });
                if !still_closed {
                    return;
                }
                super::thumbnails::clear(overview_hwnd);
                // The moment nobody is looking at the card is the moment
                // to take a fresh picture for it.
                super::request_desktop_capture();

                // Whatever we do next — refocus a specific window, hand
                // focus to the desktop, or nothing at all — Windows can
                // still decide on its own, a few milliseconds later, to
                // reactivate whatever real application window was
                // legitimately active before all this (confirmed live:
                // the user's terminal, still on the workspace they just
                // left). `on_foreground_changed` would otherwise
                // dutifully follow that back and silently undo the
                // switch. There's no specific stale window to filter out
                // here — it's whatever the OS hands focus back to — so
                // this is a blanket cooldown on the whole follow
                // behavior instead, covering both this handoff and
                // whatever Windows does immediately after it.
                super::workspaces::suppress_foreground_follow(Duration::from_millis(500));

                // `previous_foreground` was captured when the overview
                // *opened* — if the user has since switched to a
                // different workspace inside it (e.g. landed on an empty
                // one with nothing to explicitly focus), refocusing that
                // stale window would land back on the wrong workspace.
                // Only fall back to it if it's still on the workspace
                // we're actually closing onto.
                let target = focus_after.or_else(|| {
                    STATE.with(|s| {
                        let st = s.borrow();
                        let st = st.as_ref()?;
                        let prev = st.previous_foreground;
                        let tracker = st.workspaces.get(monitor)?;
                        (!prev.0.is_null()
                            && prev != overview_hwnd
                            && super::thumbnails::can_preview(prev)
                            && tracker.workspace_of(prev.0 as isize)
                                == Some(tracker.current_id()))
                        .then_some(prev)
                    })
                });
                if keep_foreground(yield_focus, foreground, overview_hwnd, target) {
                    // A launch may have arrived under the overview. Its
                    // live surface can animate now without covering the picker.
                    super::placement::animate_foreground();
                } else if let Some(target) = target {
                    if foreground != target {
                        raise_and_activate(target);
                    }
                    super::dock::finish_navigation(target);
                } else {
                    // Nothing on the workspace we're closing onto to
                    // focus — hand focus to the desktop itself rather
                    // than leaving some unrelated window as foreground.
                    // SAFETY: `w!("Progman")` is a well-known, permanent
                    // system window class; a lookup failure just means
                    // this best-effort nudge doesn't happen.
                    if let Ok(desktop) = unsafe { FindWindowW(w!("Progman"), None) } {
                        force_foreground(desktop);
                    }
                }
            }
        }
    }

    // A carousel slide that just landed on a page reached by clicking
    // one of its thumbnails (`snap_carousel_to(_, Some(hwnd))`) closes
    // the overview onto that window, same as clicking a current-page
    // thumbnail does directly.
    if close_on_land {
        // Both swipes and dock navigation defer parking until the slide lands.
        commit_workspace_switch(monitor, carousel_offset.round().max(0.0) as usize);
        close_overview(monitor, carousel_close_after);
    } else if let Some(hwnd) = carousel_close_after {
        close_overview(monitor, Some(hwnd));
    } else if !keep_timer {
        // Settled: whatever rebuild was held back while it moved.
        let owed = STATE.with(|s| {
            s.borrow().as_ref().and_then(|st| st.overviews.get(monitor)).is_some_and(|ov| ov.rebuild_deferred)
        });
        if owed {
            rebuild_open_overview_pages(monitor);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Clicks are hit-tested against `displayed_rect`, previews are
    /// drawn by `update_transforms`. If those two disagree about how
    /// much a neighbouring card shrinks, a click near a visible
    /// neighbour preview's edge misses it and falls through to the
    /// empty-page handler, switching page instead of focusing a window.
    #[test]
    fn hit_testing_and_rendering_shrink_a_neighbour_card_identically() {
        let card = RECT { left: 0, top: 0, right: 1000, bottom: 500 };
        // One full page away: fully unfocused.
        let displayed = displayed_rect(card, 1, 0.0, 1000, card);
        let drawn_scale = super::super::overview_layout::WORKSPACE_INACTIVE_SCALE;
        let hit_scale = (displayed.right - displayed.left) as f64 / 1000.0;
        assert!(
            (hit_scale - drawn_scale).abs() < 0.001,
            "hit-test scale {hit_scale} must match the drawn scale {drawn_scale}"
        );
    }

    /// Review Focus 1, against the grid that is actually used. The
    /// coverage used to sit on `overview_layout::grid_slots`, a second
    /// grid implementation that nothing rendered from; that duplicate is
    /// gone, so the assertion moves onto `layout_grid`.
    #[test]
    fn an_empty_workspace_grids_no_previews_without_dividing_by_zero() {
        let card = RECT { left: 0, top: 0, right: 1000, bottom: 600 };
        assert!(layout_grid(card, 96, Vec::new()).is_empty());
    }

    #[test]
    fn snap_points_are_one_per_page_in_ascending_order() {
        assert_eq!(carousel_snap_points(3), vec![0.0, 1.0, 2.0]);
        assert_eq!(carousel_snap_points(1), vec![0.0]);
    }

    #[test]
    fn a_workspace_set_of_zero_still_yields_one_point() {
        // A monitor always has at least the current workspace; an empty
        // snap-point list would make every projection a no-op.
        assert_eq!(carousel_snap_points(0), vec![0.0]);
    }

    #[test]
    fn a_carousel_drag_cannot_skip_a_page() {
        let mut t = groveshell_motion::SwipeTracker::new(groveshell_motion::InputKind::Touchpad);
        t.confirm_swipe(480.0, carousel_snap_points(5), 2.0, 2.0);
        t.update(10_000.0);
        assert_eq!(t.progress(), 3.0, "one page past the start, no further");
    }

    #[test]
    fn a_carousel_flick_lands_on_the_next_page() {
        let mut t = groveshell_motion::SwipeTracker::new(groveshell_motion::InputKind::Touchpad);
        t.confirm_swipe(480.0, carousel_snap_points(5), 2.0, 2.0);
        t.update(100.0);
        assert_eq!(t.end(3.0).end_progress, 3.0);
    }

    #[test]
    fn search_reverses_without_restarting_on_each_keystroke() {
        let mut dim = Adjustment::new(0., 1., 0.);
        let start = Instant::now();
        super::retarget_search(&mut dim, true, 100, start);
        super::retarget_search(&mut dim, true, 100, start + Duration::from_millis(40));
        let mid = start + Duration::from_millis(50);
        dim.tick(mid);
        let level = dim.value();
        assert!(level > 0.6 && level < 0.8);
        super::retarget_search(&mut dim, false, 100, mid);
        assert_eq!(dim.value(), level);
        super::retarget_search(&mut dim, true, 0, mid);
        assert_eq!(dim.value(), 1.);
        assert!(!dim.is_transitioning());
    }

    #[test]
    fn preview_click_and_pointer_jitter_leave_the_window_in_its_slot() {
        let mut drag = WindowDrag::pressed(123, 0, 100, 100, 320, 180, 96);
        assert!(!drag.picked_up());
        let limit = CAROUSEL_DRAG_CLICK_THRESHOLD_PX;
        for (x, y) in [(100, 100), (101, 99), (100 - limit, 100 + limit), (100, 100)] {
            assert!(drag.move_to(x, y).is_none());
            assert!(!drag.picked_up());
        }
    }

    #[test]
    fn preview_drag_picks_up_once_even_when_the_pointer_doubles_back() {
        let past = CAROUSEL_DRAG_CLICK_THRESHOLD_PX + 1;
        for (x, y) in [(past, 0), (0, -past)] {
            let mut drag = WindowDrag::pressed(123, 0, 0, 0, 320, 180, 96);
            let pop = drag.move_to(x, y).unwrap();
            assert!(pop.growing && pop.hwnd == 123);
            assert!(drag.move_to(0, 0).is_none());
            assert!(drag.picked_up());
            assert!(drag.move_to(x, y).is_none());
        }
    }

    #[test]
    fn preview_pickup_uses_the_press_monitors_scale() {
        for dpi in [96, 120, 144, 192, 240] {
            let mut drag = WindowDrag::pressed(1, 0, 0, 0, 320, 180, dpi);
            for dp in [4, 6] {
                assert!(drag.move_to(scaled(dp, dpi), -scaled(dp, dpi)).is_none());
                assert!(!drag.picked_up());
            }
            assert!(drag.move_to(0, scaled(6, dpi) + 1).is_some());
            assert!(drag.picked_up());
        }
    }

    #[test]
    fn closing_a_swipe_does_not_submit_an_empty_workspace_frame() {
        let mut mode = OverviewMode::Live { thumbs: vec![], cards: vec![] };
        assert!(mode.frame_thumbs().unwrap().is_empty());
        mode = OverviewMode::Closed;
        assert!(mode.frame_thumbs().is_none());
    }

    #[test]
    fn a_closed_overview_rests_at_zero_progress() {
        let mut adj = Adjustment::new(0.0, 1.0, 0.0);
        assert_eq!(adj.value(), 0.0);
        assert!(!adj.tick(Instant::now()));
    }

    #[test]
    fn opening_then_immediately_closing_eases_from_where_it_got_to() {
        let now = Instant::now();
        let mut adj = Adjustment::new(0.0, 1.0, 0.0);
        adj.ease_to_at(1.0, 250, Easing::OutSine, now);
        adj.tick(now + Duration::from_millis(60));
        let partway = adj.value();
        assert!(partway > 0.0 && partway < 1.0);

        // Reversing must not jump to a nominal state first — this is
        // precisely what the old Opening/Closing split could not do.
        adj.ease_to_at(0.0, 250, Easing::OutQuad, now + Duration::from_millis(60));
        assert_eq!(adj.value(), partway);
        adj.tick(now + Duration::from_millis(80));
        assert!(adj.value() < partway);
    }

    #[test]
    fn dock_slide_parks_at_the_screen_edge_and_arrives_at_rest() {
        // Resting bar top 1200 on a 1440-tall monitor: fully settled it
        // sits where it belongs; fully unsettled it is pushed the whole
        // way down to the bottom edge, where the desktop dock is.
        assert_eq!(dock_slide_offset(1.0, 1200, 1440), 0);
        assert_eq!(dock_slide_offset(0.0, 1200, 1440), 240);
    }

    #[test]
    fn dock_slide_is_monotonic() {
        let mut previous = i32::MAX;
        for step in 0..=10 {
            let offset = dock_slide_offset(step as f64 / 10.0, 1200, 1440);
            assert!(offset <= previous, "dock slid backwards at step {step}");
            previous = offset;
        }
    }

    #[test]
    fn dock_slide_clamps_out_of_range_progress() {
        assert_eq!(dock_slide_offset(-1.0, 1200, 1440), 240);
        assert_eq!(dock_slide_offset(2.0, 1200, 1440), 0);
    }

    #[test]
    fn dock_slide_never_lifts_a_dock_that_already_sits_below_the_edge() {
        // Degenerate geometry must not push the dock *up* off the screen.
        assert_eq!(dock_slide_offset(0.0, 1500, 1440), 0);
    }
}
