//! The per-monitor top bar: painting, the AppBar work-area reservation,
//! and dispatching clicks on each bar's Activities/workspace-dots/
//! clock/Quick-Settings regions.

use std::cell::Cell;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateSolidBrush, DeleteDC, DeleteObject,
    FillRect, RoundRect, SelectObject, SetBkMode, SetTextColor, SRCCOPY,
    BeginPaint, EndPaint, PAINTSTRUCT, TRANSPARENT, DT_CENTER, DT_SINGLELINE, DT_VCENTER,
    GetStockObject, NULL_PEN,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::{
    SHAppBarMessage, ABE_TOP, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS, APPBARDATA,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, TrackMouseEvent, TRACKMOUSEEVENT, TME_LEAVE, VK_LBUTTON,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, HWND_TOPMOST, SWP_NOMOVE, SWP_NOSIZE, SWP_NOACTIVATE, SetWindowPos,
};

use super::icons::{draw_icon, volume_icon, Icon};
use super::quick_settings::{battery_detail, BatteryDetail, get_mute, get_volume_percent, toggle_quick_settings};
use super::overview::OverviewMode;
use super::state::STATE;
use super::util::{bar_font, draw_text_in, blend_toward_white};
use super::calendar::clock_text;
use super::calendar::toggle_calendar;

/// This file's own DPI-scaling entry point, used instead of
/// `state::scaled` directly: every 96-DPI constant in this file
/// (including `state::BAR_HEIGHT` itself, used below for `bar_h`) was
/// tuned against the bar's *original* fixed height, so scaling by DPI
/// alone left every icon/glyph/dot the same size when the user grew the
/// bar via the Top Bar settings page's height slider — only the window
/// grew, recentring the same-size contents in extra empty space. Scaling
/// every constant by `bar_content_scale()` first (the ratio between the
/// configured height and the tuned baseline) before the usual DPI scale
/// makes the bar's contents actually grow with it.
pub(super) fn scaled(v: i32, dpi: u32) -> i32 {
    super::state::scaled((v as f64 * super::state::bar_content_scale()).round() as i32, dpi)
}

/// The bar's height in physical pixels, read off the window itself.
///
/// Everything in the bar is centred on half of this, so it has to be the
/// height the window really is, not one computed again from the config:
/// a computed one drifts from the real window whenever the two are
/// derived differently (the GPU painter once used plain DPI scaling and
/// laid a 32px bar out as 24px, leaving every item high).
pub(super) fn bar_height(hwnd: HWND, dpi: u32) -> i32 {
    let mut client = RECT::default();
    // SAFETY: plain query; `client` is written only on success.
    let ok = unsafe { windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut client) }.is_ok();
    if ok && client.bottom > 0 {
        client.bottom
    } else {
        scaled(super::state::BAR_HEIGHT, dpi)
    }
}

/// 96-DPI layout of the status pill (Wi-Fi/volume/battery glyphs) that
/// replaced the old plain "42% Quick Settings" text label — one click
/// target for the whole pill, same as GNOME's single combined status
/// menu rather than a separate flyout per icon.
const QS_PILL_HEIGHT: i32 = 20;
const QS_PILL_PADDING_X: i32 = 8;
pub(super) const QS_ICON_SIZE: i32 = 15;
const QS_ICON_GAP: i32 = 10;
// The reading and charging mark share one stable battery silhouette.
const BATTERY_WIDTH: i32 = 31;
const BATTERY_HEIGHT: i32 = 12;
pub(super) const QS_PILL_RADIUS: i32 = 10;
const QS_PILL_RIGHT_MARGIN: i32 = 2;

/// Opacity of the bar's hover plate on the Direct2D path. The GDI painter
/// draws it opaque because it has no choice; over the Acrylic backdrop a
/// translucent plate reads as a highlight rather than a patch.
pub(super) const BAR_HOVER_ALPHA: f32 = 0.9;

/// The tray-overflow chevron, sitting just left of the status pill. The
/// settings and power buttons that used to sit between them live in the
/// control center's footer now, as GNOME keeps them.
const TRAY_CHEVRON_WIDTH: i32 = 26;
const TRAY_CHEVRON_SIZE: i32 = 16;
const TRAY_CHEVRON_GAP: i32 = 4;

/// The tray chevron's rect, just left of the status pill — a pure
/// function of the pill's rect so paint and hit-test agree.
pub(super) fn tray_chevron_rect(pill: RECT, dpi: u32, bar_h: i32) -> RECT {
    let w = scaled(TRAY_CHEVRON_WIDTH, dpi);
    let gap = scaled(TRAY_CHEVRON_GAP, dpi);
    RECT { left: pill.left - gap - w, top: 0, right: pill.left - gap, bottom: bar_h }
}

pub(super) fn language_rect(pill: RECT, dpi: u32, bar_h: i32, has_tray: bool) -> Option<RECT> {
    let anchor = if has_tray { tray_chevron_rect(pill, dpi, bar_h) } else { pill };
    super::keyboard_layout::bounds(anchor, dpi, bar_h)
}

pub(super) fn paint_chevron(c: &mut impl super::canvas::Canvas, target: RECT, dpi: u32) {
    let size = scaled(TRAY_CHEVRON_SIZE, dpi);
    let top = target.top + (target.bottom - target.top - size) / 2;
    let rect = RECT { top, bottom: top + size, ..target };
    c.set_text_color(COLORREF(super::design::color::text()));
    if super::design::typography::icon_font_available() {
        c.glyph(rect, super::glyph::CHEVRON_DOWN);
    } else {
        c.set_font_size(TRAY_CHEVRON_SIZE);
        c.text(target, "\u{25BC}", DT_CENTER | DT_VCENTER | DT_SINGLELINE);
    }
}

/// Sixteen units square: the size applications draw their notification
/// icons at, so the picture they send is shown pixel for pixel.
pub(super) fn tray_icon_rect(chevron: RECT, dpi: u32, index: usize) -> RECT {
    let size = scaled(16, dpi);
    let anchor = super::keyboard_layout::bounds(chevron, dpi, chevron.bottom).unwrap_or(chevron);
    let right = anchor.left - scaled(6, dpi) - index as i32 * scaled(24, dpi);
    let top = (chevron.bottom - size) / 2;
    RECT { left: right - size, top, right, bottom: top + size }
}

pub(crate) fn on_tray_context(hwnd: HWND, x: i32) {
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let mut client = RECT::default();
    unsafe { let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut client); }
    let h = bar_height(hwnd, dpi);
    if let Some(BarRegion::TrayIcon(index)) = region_at(x, dpi, client.right, h, Controls::new(true, false), 0) { super::tray_icons::invoke(index, true); }
}

/// The status pill's own rect and its three icon slots, in physical
/// pixels at `dpi` — a pure function of `bar_width`/`dpi` so painting
/// and hit-testing can never disagree, same pattern as the overview's
/// `card_layout`.
pub(super) fn qs_pill_layout(bar_width: i32, dpi: u32, bar_h: i32) -> (RECT, [RECT; 3]) {
    let icon = scaled(QS_ICON_SIZE, dpi);
    let gap = scaled(QS_ICON_GAP, dpi);
    let pad_x = scaled(QS_PILL_PADDING_X, dpi);
    let pill_h = scaled(QS_PILL_HEIGHT, dpi);
    let pill_w = pad_x * 2 + icon * 2 + gap * 2 + scaled(BATTERY_WIDTH, dpi);
    let right_margin = scaled(QS_PILL_RIGHT_MARGIN, dpi);
    let pill = RECT {
        left: bar_width - right_margin - pill_w,
        top: (bar_h - pill_h) / 2,
        right: bar_width - right_margin,
        bottom: (bar_h - pill_h) / 2 + pill_h,
    };
    let icon_top = pill.top + (pill_h - icon) / 2;
    let mut slots = [RECT::default(); 3];
    for (i, slot) in slots.iter_mut().enumerate() {
        let left = pill.left + pad_x + i as i32 * (icon + gap);
        *slot = RECT { left, top: icon_top, right: left + icon, bottom: icon_top + icon };
    }
    let top = (bar_h - scaled(BATTERY_HEIGHT, dpi)) / 2;
    slots[2] = RECT { top, bottom: top + scaled(BATTERY_HEIGHT, dpi), right: pill.right - pad_x, ..slots[2] };
    (pill, slots)
}

fn battery_label(status: Option<BatteryDetail>) -> String {
    status.map(|d| d.percent.min(100).to_string()).unwrap_or_else(|| "AC".into())
}

pub(super) fn paint_battery(
    c: &mut impl super::canvas::Canvas,
    slot: RECT,
    status: Option<BatteryDetail>,
    dpi: u32,
) {
    use super::design::color;
    let s = |n| scaled(n, dpi);
    let label = battery_label(status);
    let text = COLORREF(color::text());
    c.set_font_size(scaled(10, 96));
    let flags = DT_CENTER | DT_VCENTER | DT_SINGLELINE;
    let Some(BatteryDetail { percent: pct, charging, plugged_in, .. }) = status else {
        c.set_text_color(text);
        c.text(slot, &label, flags);
        return;
    };
    let body = RECT { right: slot.right - s(3), ..slot };
    let mid = (body.top + body.bottom) / 2;
    let terminal = RECT { left: body.right + s(1), top: mid - s(2), right: slot.right, bottom: mid + s(2) };
    let tint = charging && !groveshell_ui_kit::runtime::high_contrast();
    let fill = if tint { COLORREF(color::rgb(0x56DB83)) } else { text };
    let ink = if tint { COLORREF(0) } else { COLORREF(color::surface_base()) };
    c.fill_round_rect(terminal, s(1), fill);
    // Keep digits legible across the entire range. The dim portion and
    // charge fill share the same contrasting foreground.
    c.fill_round_rect(body, s(3), if tint { COLORREF(color::rgb(0x59AF76)) } else { COLORREF(color::text_muted()) });
    if pct > 0 {
        let right = body.left + ((body.right - body.left) * i32::from(pct.min(100)) + 50) / 100;
        if right > body.left {
            c.push_clip(RECT { right, ..body });
            c.fill_round_rect(body, s(3), fill);
            c.pop_clip();
        }
    }
    c.set_text_color(ink);
    let mut digits = body;
    if charging || plugged_in {
        let size = s(9);
        digits.right -= size;
        let bolt = RECT { left: digits.right - s(1), right: body.right - s(1), top: mid - size / 2, bottom: mid - size / 2 + size };
        if super::design::typography::icon_font_available() {
            c.glyph(bolt, "\u{E945}");
        } else {
            c.text(bolt, "\u{26A1}\u{FE0E}", flags);
        }
    }
    c.text(digits, &label, flags);
}

/// Hit-test region for the painted (not native controls — there isn't
/// enough vertical room in the bar for real button chrome) bar labels.
pub(crate) const ACTIVITIES_LABEL_X: i32 = 8;
pub(crate) const ACTIVITIES_LABEL_WIDTH: i32 = 72;
pub(crate) const QS_LABEL_MARGIN: i32 = 8;

/// Bar-side workspace indicator: a row of small dots to the right of
/// "Activities," with the current workspace in the accent color.
const WS_DOTS_X: i32 = ACTIVITIES_LABEL_X + ACTIVITIES_LABEL_WIDTH + 8;
const WS_DOT_SLOT_WIDTH: i32 = 14;
const WS_DOT_RADIUS: i32 = 3;

pub(super) struct Controls {
    pub(super) status: bool,
    tray: bool,
    show_date: bool,
}

impl Controls {
    pub(super) fn new(primary: bool, all_monitors: bool) -> Self {
        Self { status: primary || all_monitors, tray: primary, show_date: true }
    }
}

pub(super) fn controls_for(primary: bool) -> Controls {
    STATE.with(|s| {
        let state = s.borrow();
        let all = state.as_ref().is_some_and(|st| st.config.appearance.clock_and_controls_on_all_monitors);
        let mut controls = Controls::new(primary, all);
        controls.show_date = state.as_ref().is_none_or(|st| st.config.appearance.show_clock_date);
        controls
    })
}

/// A bar's clickable regions — shared between `on_bar_click` (dispatch),
/// `on_bar_hover` (hover highlight + hand cursor), and `paint_bar` (the
/// highlight itself), so all three agree on where a click target
/// actually is. `Activities`/`Workspace` exist on every monitor's bar; the
/// tray is primary-bar-only (see `region_at`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BarRegion {
    Activities,
    Workspace(usize),
    Clock,
    QsPill,
    KeyboardLayout,
    TrayChevron,
    TrayIcon(usize),
}

/// Keep the entire slot clickable even as its dot grows. The outer ring
/// distinguishes hover from the current workspace without relying on hue.
pub(super) fn paint_workspace_dots(
    canvas: &mut dyn super::canvas::Canvas,
    dpi: u32,
    bar_h: i32,
    count: usize,
    current: usize,
    hovered: Option<BarRegion>,
) {
    use super::design::color;

    let slot = scaled(WS_DOT_SLOT_WIDTH, dpi);
    let first = scaled(WS_DOTS_X, dpi) + slot / 2;
    let cy = bar_h / 2;
    for index in 0..count {
        let cx = first + index as i32 * slot;
        let circle = |r: i32| RECT { left: cx - r, top: cy - r, right: cx + r, bottom: cy + r };
        let hot = hovered == Some(BarRegion::Workspace(index));
        if hot {
            let width = scaled(1, dpi).max(1);
            let ring = slot / 2 - width;
            canvas.stroke_round_rect(circle(ring), ring, COLORREF(color::text()), width as f32);
        }
        let radius = scaled(WS_DOT_RADIUS + i32::from(hot), dpi);
        let fill = if index == current {
            color::accent()
        } else if hot {
            color::text()
        } else {
            color::text_muted()
        };
        canvas.fill_round_rect(circle(radius), radius, COLORREF(fill));
    }
}

pub(super) fn clock_layout(width: i32, dpi: u32, h: i32, controls: &Controls) -> (RECT, bool) {
    // The font follows DPI alone. Leave room for tray icons on small displays.
    let (pill, _) = qs_pill_layout(width, dpi, h);
    let anchor = if controls.tray { tray_chevron_rect(pill, dpi, h) } else { pill };
    let mut edge = super::keyboard_layout::bounds(anchor, dpi, h).unwrap_or(anchor).left;
    if controls.tray {
        edge -= super::tray_icons::count() as i32 * scaled(24, dpi);
    }
    let space = (edge - width / 2 - scaled(4, dpi)).max(0);
    let date = controls.show_date && space >= super::state::scaled(90, dpi);
    let half = space.min(super::state::scaled(if date { 101 } else { 65 }, dpi));
    (RECT { left: width / 2 - half, right: width / 2 + half, top: 0, bottom: h }, date)
}

/// Which clickable region (if any) `x` falls under, given this bar's
/// width, DPI, enabled controls and current workspace count — a pure function
/// of the same inputs `paint_bar` lays out from, so painting, hit-
/// testing, and hover can never disagree.
fn region_at(x: i32, dpi: u32, bar_width: i32, bar_h: i32, controls: Controls, workspace_count: usize) -> Option<BarRegion> {
    if (scaled(ACTIVITIES_LABEL_X, dpi)..scaled(ACTIVITIES_LABEL_X + ACTIVITIES_LABEL_WIDTH, dpi)).contains(&x) {
        return Some(BarRegion::Activities);
    }
    let dots_x = scaled(WS_DOTS_X, dpi);
    let dot_slot_w = scaled(WS_DOT_SLOT_WIDTH, dpi);
    let dots_width = workspace_count as i32 * dot_slot_w;
    if (dots_x..dots_x + dots_width).contains(&x) {
        return Some(BarRegion::Workspace(((x - dots_x) / dot_slot_w) as usize));
    }
    if !controls.status {
        return None;
    }
    let (clock, _) = clock_layout(bar_width, dpi, bar_h, &controls);
    if (clock.left..clock.right).contains(&x) {
        return Some(BarRegion::Clock);
    }
    let (pill, _) = qs_pill_layout(bar_width, dpi, bar_h);
    if (pill.left..pill.right).contains(&x) {
        return Some(BarRegion::QsPill);
    }
    if language_rect(pill, dpi, bar_h, controls.tray).is_some_and(|r| (r.left..r.right).contains(&x)) {
        return Some(BarRegion::KeyboardLayout);
    }
    if controls.tray {
        let chevron = tray_chevron_rect(pill, dpi, bar_h);
        if (chevron.left..chevron.right).contains(&x) {
            return Some(BarRegion::TrayChevron);
        }
        for index in 0..super::tray_icons::count() {
            let rect = tray_icon_rect(chevron, dpi, index);
            if (rect.left..rect.right).contains(&x) { return Some(BarRegion::TrayIcon(index)); }
        }
    }
    None
}

// A pop-up anchored to a bar button closes on the *mouse-down* of a
// click — Win32 deactivates a flyout, and `TrackPopupMenu` dismisses the
// session menu, before the button is ever released — while the bar
// dispatches its own clicks on `WM_LBUTTONUP` (see `on_bar_click`). With
// nothing remembering that dismissal, the release of the very click that
// closed a pop-up opens it straight back up, so a bar button can never
// read as a toggle.
//
// [`note_popup_click_dismissed`] records the anchor whose pop-up an
// in-progress click just closed; the `on_bar_click` that click ends in
// consumes the record and does nothing, leaving the pop-up closed.
//
// A `Cell` thread-local rather than a field on `STATE`: this is written
// from flyout `wndproc` paths that already borrow `STATE` elsewhere in
// the same call, and a nested `RefCell` borrow panics.
thread_local! {
    static CLICK_DISMISSED: Cell<Option<(BarRegion, Instant)>> = const { Cell::new(None) };
}

/// How long a recorded dismissal can still swallow a click. The release
/// it belongs to lands one click-hold later, and *any* bar click consumes
/// the record regardless — so this only bounds the single case where that
/// release never reaches a bar at all: press the button, drag off the
/// bar, release there.
const DISMISS_GRACE: Duration = Duration::from_secs(1);

/// Records that `anchor`'s pop-up was just dismissed by a click still in
/// progress: the left button is still down, and it went down on `anchor`
/// itself. Both conditions matter — a keyboard dismiss (Escape) or a
/// click that landed anywhere else must leave the next click free to open
/// the pop-up again.
pub(crate) fn note_popup_click_dismissed(popup: HWND, anchor: BarRegion) {
    if !left_button_down() || region_under_cursor(popup) != Some(anchor) {
        return;
    }
    CLICK_DISMISSED.with(|cell| cell.set(Some((anchor, Instant::now()))));
}

/// Whether a click on `region` is the release of the click that dismissed
/// that region's own pop-up. Pure, so the toggle rule is testable without
/// a message loop.
fn dismissal_swallows(
    record: Option<(BarRegion, Instant)>,
    region: BarRegion,
    now: Instant,
) -> bool {
    match record {
        Some((anchor, at)) => {
            anchor == region && now.saturating_duration_since(at) < DISMISS_GRACE
        }
        None => false,
    }
}

/// `GetAsyncKeyState`, not `GetKeyState`: the latter reports the input
/// state as of the last message this thread *retrieved*, and a pop-up is
/// deactivated before the bar's own `WM_LBUTTONDOWN` is ever dispatched —
/// so mid-click it still reads the button as up. The async state is the
/// physical one, which is what "a click is in progress" means here.
fn left_button_down() -> bool {
    // SAFETY: `GetAsyncKeyState` is a precondition-free system call.
    unsafe { (GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000) != 0 }
}

/// The bar region under the mouse cursor right now, on whichever bar it
/// is over. `region_at` wants a bar-local x, and a dismissal is noticed
/// from a pop-up's own `wndproc` — which has no click coordinates of its
/// own — so the point comes from the cursor instead.
fn region_under_cursor(popup: HWND) -> Option<BarRegion> {
    let mut pt = POINT::default();
    // SAFETY: `GetCursorPos` only writes through `pt` for this call.
    unsafe { GetCursorPos(&mut pt) }.ok()?;
    // Clicking the same control on another monitor should open it there.
    use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MonitorFromWindow, MONITOR_DEFAULTTONEAREST};
    // SAFETY: the popup is handling deactivation and pt is in screen coordinates.
    unsafe {
        if MonitorFromWindow(popup, MONITOR_DEFAULTTONEAREST) != MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) {
            return None;
        }
    }
    let (hwnd, bar_left, bar_width, is_primary, monitor) = STATE.with(|s| {
        s.borrow().as_ref().and_then(|st| {
            st.bars
                .iter()
                .find(|b| {
                    (b.rect.left..b.rect.right).contains(&pt.x)
                        && (b.rect.top..b.rect.bottom).contains(&pt.y)
                })
                .map(|b| {
                    (b.hwnd, b.rect.left, b.rect.right - b.rect.left, b.is_primary, b.monitor.clone())
                })
        })
    })?;
    // SAFETY: `hwnd` came from the live bar list a moment ago.
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let bar_h = bar_height(hwnd, dpi);
    let workspace_count = STATE
        .with(|s| {
            s.borrow()
                .as_ref()
                .and_then(|st| st.workspaces.get(monitor.as_str()))
                .map(|t| t.workspace_ids().len())
        })
        .unwrap_or(0);
    region_at(pt.x - bar_left, dpi, bar_width, bar_h, controls_for(is_primary), workspace_count)
}

/// Registers `bar_hwnd` as a top-edge AppBar and reserves a
/// `bar_height`-tall strip of the monitor at `(x, y)` for it, returning
/// the rect the system assigned (per `ABM_SETPOS` semantics, this is
/// what the caller should actually move/resize the window to). Every
/// other top-level window's maximize/work-area layout on that monitor
/// is recalculated by the system as a side effect, exactly as it is
/// for the real taskbar.
///
/// SAFETY: `bar_hwnd` must be a live window for the duration of this
/// call; `SHAppBarMessage` only reads/writes through the `APPBARDATA`
/// pointer for the duration of each call.
pub(crate) unsafe fn register_appbar(bar_hwnd: HWND, x: i32, y: i32, width: i32, bar_height: i32) -> RECT {
    let mut abd = APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        hWnd: bar_hwnd,
        uCallbackMessage: super::desktop_dock::APPBAR_CALLBACK_MSG,
        ..Default::default()
    };
    SHAppBarMessage(ABM_NEW, &mut abd);
    position_appbar(bar_hwnd, x, y, width, bar_height)
}

/// SAFETY: the caller owns this live, already registered AppBar.
pub(super) unsafe fn position_appbar(bar_hwnd: HWND, x: i32, y: i32, width: i32, bar_height: i32) -> RECT {
    let mut abd = APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        hWnd: bar_hwnd,
        ..Default::default()
    };

    abd.uEdge = ABE_TOP;
    abd.rc = RECT {
        left: x,
        top: y,
        right: x + width,
        bottom: y + bar_height,
    };
    // ABM_QUERYPOS lets other appbars adjust the proposed rect (e.g. if
    // the Windows taskbar already sits at the top of this monitor);
    // our height is fixed regardless, so only `bottom` is reasserted
    // afterward.
    SHAppBarMessage(ABM_QUERYPOS, &mut abd);
    abd.rc.bottom = abd.rc.top + bar_height;

    SHAppBarMessage(ABM_SETPOS, &mut abd);
    abd.rc
}

/// SAFETY: `bar_hwnd` was previously registered by [`register_appbar`];
/// calling this after that registration is gone (e.g. twice) is a
/// documented no-op on the shell's side, not undefined behavior.
pub(crate) unsafe fn unregister_appbar(bar_hwnd: HWND) {
    let mut abd = APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        hWnd: bar_hwnd,
        ..Default::default()
    };
    SHAppBarMessage(ABM_REMOVE, &mut abd);
}

/// Paints a bar. Activities + workspace dots now paint on every
/// monitor's bar, each reading its own monitor's `WorkspaceTracker` via
/// `st.workspaces.get(monitor)`.
/// There are no native `BUTTON` controls for any of these — at this bar
/// height a real push button's chrome leaves no room for legible text,
/// so this is flat painted text hit-tested in `WM_LBUTTONUP` instead
/// (see `on_bar_click`).
pub(crate) fn paint_bar(hwnd: HWND, is_primary: bool, monitor: &str) {
    // SAFETY: `hwnd` is the window currently processing `WM_PAINT`, so
    // it's guaranteed valid for the duration of this call; `ps` is a
    // local that outlives the paired `BeginPaint`/`EndPaint` call.
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let window_dc = BeginPaint(hwnd, &mut ps);

        // Paint into a back buffer, never straight to the window. The
        // clock timer invalidates this bar once a second, and the first
        // thing the paint does is fill the whole background; drawing that
        // directly to the window makes the fill visible as a flash before
        // the icons land on top of it — a flicker once a second, worst on
        // the status-pill icons, which is exactly what the `bErase: false`
        // at the clock-timer call site in `mod.rs` exists to avoid. Quick
        // Settings already buffers this way for the same reason.
        let mut client = RECT::default();
        let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut client);
        let buffer = CreateCompatibleDC(window_dc);
        let buffer_bitmap = CreateCompatibleBitmap(window_dc, client.right, client.bottom);
        let previous_bitmap = SelectObject(buffer, buffer_bitmap);
        let hdc = buffer;

        let dpi = GetDpiForWindow(hwnd).max(96);
        let bar_h = bar_height(hwnd, dpi);
        let bar_width = STATE
            .with(|s| {
                s.borrow().as_ref().and_then(|st| {
                    st.bars.iter().find(|b| b.hwnd == hwnd).map(|b| b.rect.right - b.rect.left)
                })
            })
            .unwrap_or(0);

        // The bar paints its own background rather than leaning on the
        // window class's brush, which was a solid color fixed at
        // registration time and so could never follow a live theme
        // change. Filling here also replaces the class-brush erase as the
        // thing that clears the previous frame's hover highlight, which is
        // why the class is now registered with a null brush.
        //
        // This fill is also why the Acrylic backdrop set in
        // `design::material` is not visible on the bar: GDI has no alpha
        // channel, so every painted pixel is opaque and DWM's material
        // never shows through. Verified live. Making the material visible
        // needs the Direct2D port tracked as a follow-up in the spec.
        let background = CreateSolidBrush(COLORREF(super::design::color::surface_base()));
        FillRect(hdc, &RECT { left: 0, top: 0, right: bar_width, bottom: bar_h }, background);
        let _ = DeleteObject(background);

        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, COLORREF(super::design::color::text()));
        // The DC's default font is the fixed-size legacy "System"
        // font, which neither scales with DPI nor matches the rest
        // of the OS — use Segoe UI sized to the bar's monitor.
        let font = bar_font(dpi);
        let previous_font = SelectObject(hdc, font);
        let format = DT_SINGLELINE | DT_VCENTER | DT_CENTER;

        let hovered_region = STATE.with(|s| {
            s.borrow()
                .as_ref()
                .and_then(|st| st.hovered_bar_region)
                .filter(|(hover_hwnd, _)| *hover_hwnd == hwnd)
                .map(|(_, region)| region)
        });
        let draw_hover_highlight = |hdc: windows::Win32::Graphics::Gdi::HDC, rect: RECT, radius: i32| {
            let highlight = CreateSolidBrush(blend_toward_white(super::design::color::surface_base(), 0.15));
            let previous_brush = SelectObject(hdc, highlight);
            let previous_pen = SelectObject(hdc, GetStockObject(NULL_PEN));
            let _ = RoundRect(hdc, rect.left, rect.top, rect.right, rect.bottom, radius * 2, radius * 2);
            SelectObject(hdc, previous_pen);
            SelectObject(hdc, previous_brush);
            let _ = DeleteObject(highlight);
        };

        // Activities button + workspace dots: every monitor's bar now,
        // each reading its own monitor's tracker.
        let activities_rect = RECT {
            left: scaled(ACTIVITIES_LABEL_X, dpi),
            top: 0,
            right: scaled(ACTIVITIES_LABEL_X + ACTIVITIES_LABEL_WIDTH, dpi),
            bottom: bar_h,
        };
        if hovered_region == Some(BarRegion::Activities) {
            draw_hover_highlight(hdc, activities_rect, scaled(6, dpi));
        }
        draw_text_in(hdc, activities_rect, "Activities", format);

        let (workspace_count, current_index) = STATE
            .with(|s| {
                s.borrow()
                    .as_ref()
                    .and_then(|st| st.workspaces.get(monitor))
                    .map(|t| (t.workspace_ids().len(), t.current_index()))
            })
            .unwrap_or((0, 0));
        // SAFETY: the canvas only borrows this paint pass's live DC.
        paint_workspace_dots(
            &mut super::canvas::GdiCanvas::new(hdc, dpi),
            dpi, bar_h, workspace_count, current_index, hovered_region,
        );

        let controls = controls_for(is_primary);
        if controls.status {
            let (clock_rect, date) = clock_layout(bar_width, dpi, bar_h, &controls);
            if hovered_region == Some(BarRegion::Clock) {
                draw_hover_highlight(hdc, clock_rect, scaled(6, dpi));
            }
            draw_text_in(hdc, clock_rect, &clock_text(date), format);

            let (pill, slots) = qs_pill_layout(bar_width, dpi, bar_h);
            if hovered_region == Some(BarRegion::QsPill) {
                draw_hover_highlight(hdc, pill, scaled(QS_PILL_RADIUS, dpi));
            }

            let glyph_color = COLORREF(super::design::color::text());
            let wifi_icon = if super::control_state::snapshot().wifi.unwrap_or(false) { Icon::Wifi } else { Icon::WifiOff };
            draw_icon(hdc, slots[0], wifi_icon, glyph_color);
            let vol_icon = volume_icon(get_mute().unwrap_or(false), get_volume_percent().unwrap_or(0));
            draw_icon(hdc, slots[1], vol_icon, glyph_color);
            paint_battery(
                &mut super::canvas::GdiCanvas::new(hdc, dpi), slots[2], battery_detail(), dpi,
            );

            if let Some(rect) = language_rect(pill, dpi, bar_h, is_primary) {
                if hovered_region == Some(BarRegion::KeyboardLayout) {
                    draw_hover_highlight(hdc, rect, scaled(6, dpi));
                }
                super::keyboard_layout::paint(&mut super::canvas::GdiCanvas::new(hdc, dpi), rect);
            }
            if is_primary {
                let chevron = tray_chevron_rect(pill, dpi, bar_h);
                if hovered_region == Some(BarRegion::TrayChevron) {
                    draw_hover_highlight(hdc, chevron, scaled(6, dpi));
                }
                paint_chevron(&mut super::canvas::GdiCanvas::new(hdc, dpi), chevron, dpi);
                for index in 0..super::tray_icons::count() {
                    let rect = tray_icon_rect(chevron, dpi, index);
                    if hovered_region == Some(BarRegion::TrayIcon(index)) { draw_hover_highlight(hdc, rect, scaled(4, dpi)); }
                    super::tray_icons::paint(hdc, index, rect);
                }
            }
        }

        SelectObject(hdc, previous_font);
        let _ = DeleteObject(font);
        // One blit of the finished frame; nothing partially drawn is ever
        // on screen.
        let _ = BitBlt(
            window_dc,
            0,
            0,
            client.right,
            client.bottom,
            buffer,
            0,
            0,
            SRCCOPY,
        );
        SelectObject(buffer, previous_bitmap);
        let _ = DeleteObject(buffer_bitmap);
        let _ = DeleteDC(buffer);

        let _ = EndPaint(hwnd, &ps);
    }
}

/// Dispatches a click on a bar to whichever painted region it landed
/// in (see `paint_bar` for the same layout, including the DPI scaling
/// both must agree on). Activities + workspace dots are handled on
/// every monitor's bar.
pub(crate) fn on_bar_click(hwnd: HWND, x: i32, is_primary: bool, monitor: &str) {
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let bar_width = STATE.with(|s| {
        s.borrow().as_ref().and_then(|st| {
            st.bars.iter().find(|b| b.hwnd == hwnd).map(|b| b.rect.right - b.rect.left)
        })
    });
    let Some(bar_width) = bar_width else {
        return;
    };
    let bar_h = bar_height(hwnd, dpi);
    let workspace_count = STATE
        .with(|s| s.borrow().as_ref().and_then(|st| st.workspaces.get(monitor)).map(|t| t.workspace_ids().len()))
        .unwrap_or(0);

    let region = region_at(x, dpi, bar_width, bar_h, controls_for(is_primary), workspace_count);
    // Every bar click consumes a pending dismissal, so at most the one
    // click that closed a pop-up is ever swallowed.
    let dismissed = CLICK_DISMISSED.with(|cell| cell.take());
    if region.is_some_and(|r| dismissal_swallows(dismissed, r, Instant::now())) {
        return;
    }

    match region {
        Some(BarRegion::Activities) => super::overview::toggle_overview_for(monitor),
        Some(BarRegion::Workspace(index)) => {
            let overview_open = STATE
                .with(|s| {
                    s.borrow().as_ref().and_then(|st| st.overviews.get(monitor))
                        .map(|ov| matches!(ov.mode, OverviewMode::Live { .. }))
                })
                .unwrap_or(false);
            if overview_open {
                super::overview::snap_carousel_to(monitor, index, None);
            } else {
                super::workspaces::commit_workspace_switch(monitor, index);
            }
        }
        Some(BarRegion::Clock) => toggle_calendar(hwnd, monitor),
        Some(BarRegion::QsPill) => toggle_quick_settings(hwnd, monitor),
        Some(BarRegion::KeyboardLayout) => {
            let (pill, _) = qs_pill_layout(bar_width, dpi, bar_h);
            if let Some(rect) = language_rect(pill, dpi, bar_h, is_primary) {
                super::keyboard_layout::menu(hwnd, rect);
            }
        }
        Some(BarRegion::TrayIcon(index)) => super::tray_icons::invoke(index, false),
        Some(BarRegion::TrayChevron) => {
            // The hidden-icons panel hangs from the chevron. It needs the
            // chevron's screen rect and this bar's monitor span, which
            // the bar's own rect provides.
            let (pill, _) = qs_pill_layout(bar_width, dpi, bar_h);
            let chevron = tray_chevron_rect(pill, dpi, bar_h);
            if let Some((bar_left, bar_top, bar_right, bar_bottom)) = STATE.with(|s| {
                s.borrow().as_ref().and_then(|st| {
                    st.bars.iter().find(|b| b.hwnd == hwnd).map(|b| (b.rect.left, b.rect.top, b.rect.right, b.rect.bottom))
                })
            }) {
                let screen = RECT {
                    left: bar_left + chevron.left,
                    top: bar_top,
                    right: bar_left + chevron.right,
                    bottom: bar_bottom,
                };
                super::tray_overflow::toggle(screen, bar_left, bar_right);
            }
        }
        None => {}
    }
}

/// Opens `groveshell-settings`'s settings window: asks an already-running
/// instance to show it over IPC, or launches a fresh one if none is
/// running. A freshly launched instance detects `ui` is already up (see
/// `apps/settings/src/imp/process.rs`'s `groveshell_already_running`) and
/// skips spawning a duplicate watchdog/host/ui trio — so this is safe to
/// call regardless of whether GroveShell was originally started via
/// `groveshell-settings.exe` or `scripts/dev-start.ps1`. Opened at `page`
/// (a page id such as `"search"`) when given.
pub(crate) fn open_settings_page(page: Option<&str>) {
    // The settings process is about to raise a window in answer to a
    // click it did not receive. Windows only lets it take the foreground
    // if the process that did receive the click says so; otherwise the
    // window opens behind whatever is in front and its taskbar button
    // flashes instead.
    // SAFETY: no preconditions. Fails harmlessly if this process is not
    // currently allowed to set the foreground either.
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(
            windows::Win32::UI::WindowsAndMessaging::ASFW_ANY,
        );
    }
    if let Ok(mut conn) = groveshell_ipc::pipe::connect("groveshell-settings") {
        let envelope = groveshell_ipc::Envelope::new(
            "groveshell-ui",
            groveshell_ipc::message_type::SETTINGS_SHOW,
            match page {
                Some(page) => serde_json::json!({ "page": page }),
                None => serde_json::json!({}),
            },
        );
        if groveshell_ipc::framing::write_envelope(&mut conn, &envelope).is_ok() {
            return;
        }
    }

    let Ok(mut exe) = std::env::current_exe() else {
        tracing::error!("could not resolve current_exe to find groveshell-settings.exe");
        return;
    };
    exe.pop();
    exe.push("groveshell-settings.exe");
    // `--show`: a fresh instance otherwise starts as a tray icon only,
    // and the gear had to be pressed a second time to get a window.
    let mut command = std::process::Command::new(&exe);
    command.arg("--show");
    if let Some(page) = page {
        command.args(["--page", page]);
    }
    if let Err(e) = command.spawn() {
        tracing::error!(error = ?e, path = ?exe, "failed to launch groveshell-settings.exe");
    }
}

/// Track each control on its own monitor. TrackMouseEvent arms a one-shot
/// WM_MOUSELEAVE so the highlight clears when the pointer leaves the bar.
pub(crate) fn on_bar_hover(hwnd: HWND, x: i32, is_primary: bool, monitor: &str) {
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let bar_width = STATE.with(|s| {
        s.borrow().as_ref().and_then(|st| {
            st.bars.iter().find(|b| b.hwnd == hwnd).map(|b| b.rect.right - b.rect.left)
        })
    });
    let Some(bar_width) = bar_width else {
        return;
    };
    let bar_h = bar_height(hwnd, dpi);
    let workspace_count = STATE
        .with(|s| s.borrow().as_ref().and_then(|st| st.workspaces.get(monitor)).map(|t| t.workspace_ids().len()))
        .unwrap_or(0);
    let region = region_at(x, dpi, bar_width, bar_h, controls_for(is_primary), workspace_count);

    let tip = match region {
        Some(BarRegion::Activities) => "Activities (Windows key)".into(),
        Some(BarRegion::Workspace(index)) => format!("Workspace {} (Ctrl + Alt + Left / Right)", index + 1),
        Some(BarRegion::Clock) => "Open calendar".into(),
        Some(BarRegion::QsPill) => format!("Control center\nVolume: {}%{}", get_volume_percent().unwrap_or(0), if get_mute() == Some(true) { " (muted)" } else { "" }),
        Some(BarRegion::KeyboardLayout) => super::keyboard_layout::tip(),
        Some(BarRegion::TrayChevron) => "Show hidden notification icons".into(),
        Some(BarRegion::TrayIcon(index)) => super::tray_icons::name(index),
        None => String::new(),
    };
    super::tooltips::update(hwnd, &tip);

    let changed = STATE.with(|s| {
        let mut state_ref = s.borrow_mut();
        let Some(state) = state_ref.as_mut() else {
            return false;
        };
        let new_value = region.map(|r| (hwnd, r));
        if state.hovered_bar_region == new_value {
            return false;
        }
        state.hovered_bar_region = new_value;
        true
    });
    if changed {
        // SAFETY: `hwnd` is the bar window currently handling this move.
        // `bErase: true` is required for *correctness*, not just cleanliness:
        // `paint_bar` draws with `SetBkMode(TRANSPARENT)` and never fills the
        // bar background itself, so the only thing that clears a previously
        // drawn hover highlight is the class-brush erase `BeginPaint` does
        // when the update region was invalidated with erase requested. With
        // `bErase: false` the old rounded highlight was left painted on the
        // bar after the pointer moved off a region (the reported "hover
        // never fades out" bug). Erasing only fires here on an actual
        // hover-state *change* (guarded by `changed`), not every pixel of
        // movement, so there's no continuous flicker.
        unsafe {
            let _ = windows::Win32::Graphics::Gdi::InvalidateRect(hwnd, None, true);
        }
    }
    // Always re-arm: Windows only fires one `WM_MOUSELEAVE` per
    // `TrackMouseEvent` call, so this needs to run on every move within
    // the bar (regardless of which region, if any, is hovered) to keep
    // tracking active for whenever the pointer actually leaves.
    // SAFETY: a plain, fully-initialized local struct passed by pointer
    // only for the duration of this call.
    unsafe {
        let mut tme = TRACKMOUSEEVENT {
            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: hwnd,
            dwHoverTime: 0,
        };
        let _ = TrackMouseEvent(&mut tme);
    }
}

/// Clears the hover highlight once the pointer actually leaves the bar
/// (see `on_bar_hover`).
pub(crate) fn on_bar_mouse_leave(hwnd: HWND) {
    let changed = STATE.with(|s| {
        let mut state_ref = s.borrow_mut();
        let Some(state) = state_ref.as_mut() else {
            return false;
        };
        if state.hovered_bar_region.map_or(true, |(h, _)| h != hwnd) {
            return false;
        }
        state.hovered_bar_region = None;
        true
    });
    if changed {
        // SAFETY: `hwnd` is the bar window that just received
        // `WM_MOUSELEAVE`. `bErase: true` so the class-brush erase clears
        // the highlight that was under the pointer — see `on_bar_hover`.
        unsafe {
            let _ = windows::Win32::Graphics::Gdi::InvalidateRect(hwnd, None, true);
        }
    }
}

/// Repaints every monitor's bar so its workspace dots pick up the change.
/// Every monitor paints its own Activities/dots from its own monitor's
/// `STATE.workspaces` entry (see this file's top-of-file doc comment), so
/// invalidating only `primary_bar_hwnd` left non-primary bars showing
/// stale dots until something else happened to repaint them.
pub(crate) fn refresh_bar_indicator() {
    let bar_hwnds: Vec<HWND> = STATE.with(|s| {
        s.borrow()
            .as_ref()
            .map(|st| st.bars.iter().map(|b| b.hwnd).collect())
            .unwrap_or_default()
    });
    // SAFETY: every bar hwnd is a valid, process-lifetime window.
    // `bErase: false` — only the workspace dots changed, not the bar's
    // static background; erasing anyway flickers on every switch.
    unsafe {
        for bar_hwnd in bar_hwnds {
            let _ = windows::Win32::Graphics::Gdi::InvalidateRect(bar_hwnd, None, false);
        }
    }
}

/// Puts the local bar back above the overview within the topmost band.
/// Needed once at open (the overview is shown and activated *after*
/// the bars) and again every time the overview is clicked — mouse
/// activation re-raises the overview above its topmost siblings, which
/// is exactly how the bar "stopped rendering" the moment a drag
/// started.
pub(crate) fn raise_bars_topmost(monitor: &str) {
    let bar_hwnds: Vec<HWND> = STATE.with(|s| {
        s.borrow()
            .as_ref()
            .map(|st| st.bars.iter().filter(|b| b.monitor == monitor).map(|b| b.hwnd).collect())
            .unwrap_or_default()
    });
    // SAFETY: every bar hwnd is a valid, process-lifetime window.
    unsafe {
        for bar_hwnd in bar_hwnds {
            let _ = SetWindowPos(
                bar_hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_and_time_share_one_centered_clock_target() {
        for dpi in [96, 144, 192, 240] {
            let h = scaled(24, dpi);
            let mut controls = Controls::new(false, true);
            let (full, date) = clock_layout(3840, dpi, h, &controls);
            assert!(date);
            assert_eq!(full.left + full.right, 3840);
            assert!(region_at(full.left, dpi, 3840, h, Controls::new(false, true), 0) == Some(BarRegion::Clock));
            controls.show_date = false;
            let (short, date) = clock_layout(3840, dpi, h, &controls);
            assert!(!date && short.left > full.left);
            let width = scaled(390, dpi);
            let (compact, date) = clock_layout(width, dpi, h, &Controls::new(true, false));
            assert!(!date);
            assert!(compact.right <= tray_chevron_rect(qs_pill_layout(width, dpi, h).0, dpi, h).left);
        }
    }

    #[test]
    fn status_targets_follow_monitor_choice_while_tray_stays_primary() {
        for dpi in [96, 144, 192, 240] {
            let h = scaled(32, dpi);
            let (pill, _) = qs_pill_layout(3840, dpi, h);
            let tray = tray_chevron_rect(pill, dpi, h);
            for primary in [false, true] {
                for all in [false, true] {
                    let hit = |x| region_at(x, dpi, 3840, h, Controls::new(primary, all), 0);
                    assert!(hit(1920) == (primary || all).then_some(BarRegion::Clock));
                    assert!(hit(pill.left) == (primary || all).then_some(BarRegion::QsPill));
                    assert!(hit(tray.left) == primary.then_some(BarRegion::TrayChevron));
                }
            }
        }
    }

    #[test]
    fn workspace_hover_and_click_share_each_full_slot() {
        for dpi in [96, 120, 144, 192, 240] {
            let start = scaled(WS_DOTS_X, dpi);
            let slot = scaled(WS_DOT_SLOT_WIDTH, dpi);
            let h = scaled(super::super::state::BAR_HEIGHT, dpi);
            for primary in [false, true] {
                let hit = |x, count| region_at(x, dpi, 3840, h, Controls::new(primary, false), count);
                assert!(hit(start - 1, 3).is_none());
                assert!(hit(start, 0).is_none());
                for index in 0..3 {
                    let left = start + index * slot;
                    for x in left..left + slot {
                        assert!(hit(x, 3) == Some(BarRegion::Workspace(index as usize)));
                    }
                }
                assert!(hit(start + 3 * slot, 3).is_none());
                assert!(hit(start + slot, 1).is_none());
            }
        }
    }

    fn reading(percent: u8, charging: bool, plugged_in: bool) -> Option<BatteryDetail> {
        Some(BatteryDetail { percent, charging, plugged_in, seconds_left: None })
    }

    #[test]
    fn battery_readings_stay_inside_the_icon_on_the_fallback_renderer() {
        use windows::Win32::Graphics::Gdi::{CreateDIBSection, GdiFlush, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS};

        let original_height = super::super::state::bar_height_config();
        for (height_dip, dpi) in [24, 32].into_iter().flat_map(|h| [96, 120, 144, 192, 240].map(|dpi| (h, dpi))) {
            super::super::state::set_bar_height_config(height_dip);
            let width = scaled(64, dpi);
            let height = scaled(24, dpi);
            let battery = qs_pill_layout(width, dpi, height).1[2];
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            // SAFETY: this test owns the memory DC and DIB. Copy the pixels
            // after flushing GDI, then deselect the bitmap before deleting it.
            let render = |status| unsafe {
                let dc = CreateCompatibleDC(None);
                let mut bits = std::ptr::null_mut();
                let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
                let old = SelectObject(dc, bitmap);
                let len = (width * height) as usize;
                std::ptr::write_bytes(bits.cast::<u32>(), 0, len);
                SetBkMode(dc, TRANSPARENT);
                paint_battery(&mut super::super::canvas::GdiCanvas::new(dc, dpi), battery, status, dpi);
                let _ = GdiFlush();
                let pixels = std::slice::from_raw_parts(bits.cast::<u32>(), len).to_vec();
                SelectObject(dc, old);
                let _ = DeleteObject(bitmap);
                let _ = DeleteDC(dc);
                pixels
            };
            let charged = render(reading(100, true, true));
            let ordinary = render(reading(100, false, false));
            let full = render(reading(100, false, true));
            // No green tint at full charge, so check the bolt itself.
            let bolt_right = battery.right - scaled(3, dpi) - scaled(1, dpi);
            let bolt_left = bolt_right - scaled(9, dpi);
            let has_ink = |left, right| full.iter().enumerate().any(|(i, pixel)| {
                let (x, y) = (i as i32 % width, i as i32 / width);
                (left..right).contains(&x) && (battery.top + scaled(3, dpi)..battery.bottom - scaled(3, dpi)).contains(&y)
                    && (*pixel & 255) < 128
            });
            assert!(has_ink(battery.left + scaled(2, dpi), bolt_left), "missing digits at {dpi} dpi");
            assert!(has_ink(bolt_left, bolt_right), "missing bolt at {dpi} dpi");
            assert!(full.iter().zip(&ordinary).enumerate().any(|(i, (a, b))| {
                (bolt_left..bolt_right).contains(&(i as i32 % width)) && a != b
            }), "missing bolt at {dpi} dpi");
            assert!(charged != ordinary);
            for image in [charged, full, ordinary, render(reading(7, false, false)), render(reading(54, true, true))] {
                for (i,pixel) in image.into_iter().enumerate() {
                    if pixel != 0 {
                        let (x,y) = (i as i32 % width, i as i32 / width);
                        assert!((battery.left..battery.right).contains(&x) && (battery.top..battery.bottom).contains(&y));
                    }
                }
            }
        }
        super::super::state::set_bar_height_config(original_height);
    }

    #[test]
    fn hover_only_changes_pixels_in_the_target_workspace() {
        use windows::Win32::Graphics::Gdi::{CreateDIBSection, GdiFlush, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS};

        for dpi in [96, 144, 192] {
            let start = scaled(WS_DOTS_X, dpi);
            let slot = scaled(WS_DOT_SLOT_WIDTH, dpi);
            let width = start + 3 * slot;
            let height = scaled(super::super::state::BAR_HEIGHT, dpi);
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            // SAFETY: this test owns the memory DC and DIB. Copy the pixels
            // after flushing GDI, then deselect the bitmap before deleting it.
            let render = |hover| unsafe {
                let dc = CreateCompatibleDC(None);
                let mut bits = std::ptr::null_mut();
                let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
                let old = SelectObject(dc, bitmap);
                let len = (width * height) as usize;
                std::ptr::write_bytes(bits.cast::<u32>(), 0, len);
                paint_workspace_dots(&mut super::super::canvas::GdiCanvas::new(dc, dpi), dpi, height, 3, 1, hover);
                let _ = GdiFlush();
                let pixels = std::slice::from_raw_parts(bits.cast::<u32>(), len).to_vec();
                SelectObject(dc, old);
                let _ = DeleteObject(bitmap);
                let _ = DeleteDC(dc);
                pixels
            };
            let idle = render(None);
            for index in 0..3 {
                let hovered = render(Some(BarRegion::Workspace(index)));
                assert_ne!(idle, hovered);
                let left = start + index as i32 * slot;
                for (i, (a, b)) in idle.iter().zip(&hovered).enumerate() {
                    if a != b {
                        assert!((left..left + slot).contains(&(i as i32 % width)));
                    }
                }
            }
        }
    }

    #[test]
    fn the_click_that_dismissed_a_popup_does_not_reopen_it() {
        let now = Instant::now();
        assert!(dismissal_swallows(Some((BarRegion::Clock, now)), BarRegion::Clock, now));
    }

    #[test]
    fn a_click_on_a_different_button_still_opens_it() {
        let now = Instant::now();
        assert!(!dismissal_swallows(Some((BarRegion::Clock, now)), BarRegion::QsPill, now));
    }

    #[test]
    fn a_stale_dismissal_never_swallows_a_later_click() {
        let now = Instant::now();
        let stale = now
            .checked_sub(DISMISS_GRACE + Duration::from_millis(1))
            .expect("machine has been up longer than the grace period");
        assert!(!dismissal_swallows(Some((BarRegion::Clock, stale)), BarRegion::Clock, now));
    }

    #[test]
    fn a_plain_click_with_nothing_dismissed_opens_the_popup() {
        assert!(!dismissal_swallows(None, BarRegion::QsPill, Instant::now()));
    }

    #[test]
    fn battery_reading_fits_inside_the_icon_even_while_charging() {
        assert_eq!(battery_label(None), "AC");
        assert_eq!(battery_label(reading(0, false, false)), "0");
        assert_eq!(battery_label(reading(57, false, false)), "57");
        assert_eq!(battery_label(reading(100, true, true)), "100");
    }

    #[test]
    fn battery_ends_at_the_pill_padding_without_a_spare_label_slot() {
        for dpi in [96, 120, 144, 192, 240] {
            let h = scaled(24, dpi);
            let (pill, slots) = qs_pill_layout(3840, dpi, h);
            let battery = slots[2];
            assert_eq!(battery.right, pill.right - scaled(QS_PILL_PADDING_X, dpi));
            assert_eq!(battery.right - battery.left, scaled(BATTERY_WIDTH, dpi));
            assert!((2 * (battery.bottom - battery.top) - h).abs() <= 1);
            assert!((3840 - battery.right - scaled(10, dpi)).abs() <= 1);
            assert!((battery.top + battery.bottom - h).abs() <= 1);
            for x in [battery.left, battery.right - 1] {
                assert!(region_at(x, dpi, 3840, h, Controls::new(false, true), 0) == Some(BarRegion::QsPill));
            }
        }
    }

    #[test]
    fn the_tray_chevron_sits_just_left_of_the_pill() {
        for dpi in [96, 144] {
            let h = scaled(super::super::state::BAR_HEIGHT, dpi);
            let (pill, _) = qs_pill_layout(1920, dpi, h);
            let chevron = tray_chevron_rect(pill, dpi, h);
            assert!(chevron.right - chevron.left >= scaled(24, dpi));
            assert!(scaled(TRAY_CHEVRON_SIZE, dpi) < h);
            assert_eq!(chevron.right, pill.left - scaled(TRAY_CHEVRON_GAP, dpi));
            let centre = (chevron.left + chevron.right) / 2;
            assert!(
                region_at(centre, dpi, 1920, h, Controls::new(true, false), 0) == Some(BarRegion::TrayChevron),
                "the chevron's spot is taken by something else at {dpi} dpi"
            );
            let between = (chevron.right + pill.left) / 2;
            assert!(region_at(between, dpi, 1920, h, Controls::new(true, false), 0).is_none(), "the gap hits something at {dpi} dpi");
        }
    }
}
