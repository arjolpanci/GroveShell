//! The opt-in persistent desktop dock (spec §5.3 / §7). Off by default
//! (`dock_mode = "overview"`); `"always"` shows a floating dock at the
//! bottom of the primary monitor, `"autohide"` slides it away and reveals
//! it when the pointer hits the bottom edge.
//!
//! Deliberately a **floating, top-most overlay** — it does *not* register
//! an AppBar or reserve work area. Reserving a strip is what can strand the
//! desktop when a window mis-registers (the project has fought exactly that
//! with the taskbar), and a persistent dock doesn't need it: it simply
//! floats over the bottom of the screen like a GNOME dash. This keeps the
//! risky work-area machinery out of an opt-in surface entirely.
//!
//! This module owns the reveal state machine and geometry (pure, tested);
//! the window creation/paint wiring lives alongside it and reuses the
//! overview dock's app model (`dock::build_dock_apps`) rather than
//! duplicating icon logic.

use std::ffi::c_void;
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::ID2D1DeviceContext;
use windows::Win32::UI::Shell::{
    SHAppBarMessage, ShellExecuteW, ABE_BOTTOM, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS,
    ABN_POSCHANGED, APPBARDATA,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DestroyMenu, GetCursorPos, IsIconic, KillTimer,
    SetForegroundWindow, SetTimer, SetWindowPos, ShowWindow, TrackPopupMenu,
    MF_STRING, SWP_NOACTIVATE, SW_SHOWNA, SW_SHOWNORMAL, TPM_LEFTALIGN, TPM_RETURNCMD,
    TPM_TOPALIGN, DestroyWindow, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};

use super::design::motion::{self, BASE_MS};
use super::dock::DockApp;
use super::gpu::{self, GpuSurface};

/// Timer id for the desktop dock's own animation/autohide tick (distinct
/// from the overview's `ANIM_TIMER_ID` and the others in `movesize`/
/// `workspaces`).
pub(crate) const DOCK_TIMER_ID: usize = 6;
const DOCK_TIMER_INTERVAL_MS: u32 = motion::FRAME_INTERVAL_MS;
/// How close to the screen's bottom edge the pointer must get to reveal an
/// autohidden dock (96-DPI band).
const REVEAL_BAND: i32 = 3;


/// Custom AppBar callback message the shell registers with `ABM_NEW` for an
/// `"always"` dock, so Windows can notify it of edge/position recalculation
/// (`ABN_POSCHANGED`, e.g. another AppBar appearing or a resolution change).
/// Routed to the dock in `wndproc`.
pub(crate) const APPBAR_CALLBACK_MSG: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 0x1D;

/// Right-click menu command ids.
const MENU_PIN: u32 = 1;
const MENU_OPEN_NEW: u32 = 2;

/// 96-DPI layout metrics for the floating desktop dock. Deliberately a
/// touch roomier than the overview dock (`dock.rs`) so it reads as a
/// first-class, macOS-style dock rather than a compact dash.
pub(crate) const ICON_GAP: i32 = 12;
pub(crate) const PAD_X: i32 = 14;
pub(crate) const PAD_Y: i32 = 10;
pub(crate) const CORNER_RADIUS: i32 = 22;
/// Gap between the dock panel's bottom and the monitor's work-area bottom.
pub(crate) const MARGIN_BOTTOM: i32 = 10;
/// The default peak magnification (`dock.magnification_amount`), which
/// the geometry tests are written against.
#[cfg(test)]
const MAX_SCALE: f32 = 1.65;

/// The desktop dock's peak magnification for the dock settings: flat when
/// magnification is off.
pub(crate) fn desktop_max_scale(features: &groveshell_config::DockConfig) -> f32 {
    if features.magnification {
        features.magnification_amount
    } else {
        1.0
    }
}
/// How high a bouncing icon hops (96-DPI).
const BOUNCE_HEIGHT: i32 = 14;
/// Running-indicator dot radius (96-DPI).
pub(crate) const RUNNING_DOT_RADIUS: i32 = 3;

/// Follow the wave horizontally, keeping the row in the bottom padding.
fn desktop_dots(
    slot: D2D_RECT_F,
    geo: &PanelGeometry,
    dpi: u32,
    count: usize,
    radius: i32,
) -> impl Iterator<Item = RECT> {
    let cx = ((slot.left + slot.right) / 2.0).round() as i32;
    let cy = geo.baseline_bottom + (geo.window_h - geo.baseline_bottom) / 2;
    let gap = super::state::scaled(super::dock::DOCK_RUNNING_DOT_GAP, dpi);
    super::dock::running_dot_row(cx, cy, count, radius, gap)
}

/// The dock's fixed (resting) panel geometry in the dock window's own
/// local coordinates, plus each icon's baseline center-x. The window is
/// sized taller and a little wider than the panel so magnified icons can
/// grow upward out of the panel and outward at the ends without being
/// clipped — the classic dock "the icon pops above the tray" look.
///
/// Returns `(panel_rect, icon_centers, baseline_bottom, window_w,
/// window_h)`, all DPI-scaled. `baseline_bottom` is the local y that every
/// icon's *bottom* edge sits on; icons grow upward from it as they
/// magnify. Pure and total (clamps an empty dock to one slot) so it's unit
/// testable without a live monitor.
pub(crate) fn panel_geometry(app_count: usize, icon_size_ref: i32, dpi: u32, max_scale: f32) -> PanelGeometry {
    let scaled = |v: i32| super::state::scaled(v, dpi);
    let icon = super::state::scaled(icon_size_ref, dpi).max(1);
    let gap = scaled(ICON_GAP);
    let pad_x = scaled(PAD_X);
    let pad_y = scaled(PAD_Y);

    let count = app_count.max(1) as i32;
    let panel_w = count * icon + (count - 1).max(0) * gap + pad_x * 2;
    let panel_h = icon + pad_y * 2;

    let max_icon = (icon as f32 * max_scale).ceil() as i32;
    // Side headroom for the panel at the wave's widest spread (it widens
    // with the row, see `panel_at`); top headroom so a crest icon grows
    // fully above the panel.
    let side_pad = max_spread(count, icon, gap, max_scale) + 1;
    let top_pad = (max_icon - icon).max(0) + pad_y;
    let window_w = panel_w + side_pad * 2;
    let window_h = panel_h + top_pad;

    let panel_left = side_pad;
    let panel_top = window_h - panel_h;
    let panel_rect = RECT {
        left: panel_left,
        top: panel_top,
        right: panel_left + panel_w,
        bottom: window_h,
    };
    let baseline_bottom = window_h - pad_y;

    let mut centers = Vec::with_capacity(count as usize);
    let first_center = panel_left + pad_x + icon / 2;
    for i in 0..count {
        centers.push(first_center + i * (icon + gap));
    }

    PanelGeometry { panel_rect, centers, baseline_bottom, window_w, window_h, icon, max_scale }
}

/// How far past either end of its resting row the wave can push a row of
/// `count` icons, over every pointer position along it.
fn max_spread(count: i32, icon: i32, gap: i32, max_scale: f32) -> i32 {
    let slots: Vec<RECT> = (0..count)
        .map(|i| RECT { left: i * (icon + gap), top: 0, right: i * (icon + gap) + icon, bottom: icon })
        .collect();
    let (row_left, row_right) = (slots[0].left, slots[slots.len() - 1].right);
    let mut spread = 0.0f32;
    for cursor in (row_left - icon)..=(row_right + icon) {
        let rects = super::dock::magnify_row(&slots, Some(cursor as f32), 1.0, max_scale);
        spread = spread
            .max(row_left as f32 - rects[0].left)
            .max(rects[rects.len() - 1].right - row_right as f32);
    }
    spread.ceil() as i32
}

/// Result of [`panel_geometry`] — see its doc comment.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PanelGeometry {
    pub(crate) panel_rect: RECT,
    pub(crate) centers: Vec<i32>,
    pub(crate) baseline_bottom: i32,
    pub(crate) window_w: i32,
    pub(crate) window_h: i32,
    /// The resting (un-magnified) icon size, DPI-scaled.
    pub(crate) icon: i32,
    /// Peak magnification the window was sized for.
    pub(crate) max_scale: f32,
}

/// The dock window's resting top-left y within `bounds` (the monitor's
/// physical rect). An `"always"` dock seats **flush** against the bottom
/// edge — it reserves a work-area strip there (see
/// [`reserved_strip_height`]) so it reads as part of the desktop like the
/// taskbar, and its magnified icons overflow up out of the window over
/// whatever window is behind. An `"autohide"` dock keeps a small floating
/// gap since it reserves nothing and slides away.
fn dock_base_top(bounds: RECT, window_h: i32, autohidden: bool, dpi: u32) -> i32 {
    if autohidden {
        bounds.bottom - super::state::scaled(MARGIN_BOTTOM, dpi) - window_h
    } else {
        bounds.bottom - window_h
    }
}

/// Each icon's rect for the current pointer position: the shared dock
/// wave (`dock::magnify_row`) over this dock's resting row, with the
/// pointer at window-local `cursor_x`. `progress` (0..1) eases the whole
/// effect in and out. Pure.
pub(crate) fn wave_icon_rects(geo: &PanelGeometry, cursor_x: Option<i32>, progress: f32) -> Vec<D2D_RECT_F> {
    let slots: Vec<RECT> = geo
        .centers
        .iter()
        .map(|&cx| RECT {
            left: cx - geo.icon / 2,
            top: geo.baseline_bottom - geo.icon,
            right: cx - geo.icon / 2 + geo.icon,
            bottom: geo.baseline_bottom,
        })
        .collect();
    super::dock::magnify_row(&slots, cursor_x.map(|x| x as f32), progress, geo.max_scale)
}

/// The panel behind icons drawn at `rects`: the resting panel, widened
/// as far as the wave has spread the row so no icon hangs off its ends.
pub(crate) fn panel_at(geo: &PanelGeometry, rects: &[D2D_RECT_F], dpi: u32) -> D2D_RECT_F {
    let pad_x = super::state::scaled(PAD_X, dpi) as f32;
    let mut panel = to_d2d(geo.panel_rect);
    if let (Some(first), Some(last)) = (rects.first(), rects.last()) {
        panel.left = panel.left.min(first.left - pad_x);
        panel.right = panel.right.max(last.right + pad_x);
    }
    panel
}

/// Which icon the pointer at window-local `x` is on, against the icons
/// as drawn (see `dock::row_index_at`), so a click lands on the icon the
/// pointer is visibly over, mid-wave included.
pub(crate) fn icon_at(rects: &[D2D_RECT_F], x: i32) -> Option<usize> {
    super::dock::row_index_at(rects, x as f32)
}

/// Intellihide: whether an autohide dock whose revealed panel is
/// `dock` (screen coordinates) may stay up, given the windows on screen
/// as (rect, is full-screen). It may while none of them overlaps it; a
/// full-screen window always sends it away.
pub(crate) fn should_stay_revealed(dock: RECT, windows: &[(RECT, bool)]) -> bool {
    windows.iter().all(|(r, fullscreen)| {
        !fullscreen && (r.right <= dock.left || r.left >= dock.right || r.bottom <= dock.top || r.top >= dock.bottom)
    })
}

/// The ordinary application windows on screen, as (rect, full-screen on
/// `monitor`), for intellihide. Leaves out the desktop, tool windows,
/// cloaked windows (other virtual desktops, suspended UWP apps) and the
/// shell's own surfaces.
fn on_screen_windows(monitor: RECT) -> Vec<(RECT, bool)> {
    use windows::Win32::Foundation::{BOOL, LPARAM};
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowLongW, GetWindowRect, IsWindowVisible, GWL_EXSTYLE,
    };

    struct Found {
        monitor: RECT,
        windows: Vec<(RECT, bool)>,
    }
    unsafe extern "system" fn each(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` is the `Found` passed to `EnumWindows` below,
        // alive for the whole enumeration.
        let found = unsafe { &mut *(lparam.0 as *mut Found) };
        // SAFETY: plain queries on a window handed to us by the system.
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return BOOL(1);
            }
            if GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0 {
                return BOOL(1);
            }
            let mut cloaked = 0u32;
            let _ = DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                &mut cloaked as *mut u32 as *mut c_void,
                std::mem::size_of::<u32>() as u32,
            );
            if cloaked != 0 {
                return BOOL(1);
            }
            let mut class = [0u16; 64];
            let len = GetClassNameW(hwnd, &mut class) as usize;
            let class = String::from_utf16_lossy(&class[..len]);
            if matches!(class.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd")
                || class.starts_with("GroveShell")
            {
                return BOOL(1);
            }
            let mut r = RECT::default();
            if GetWindowRect(hwnd, &mut r).is_ok() {
                found.windows.push((r, super::last_seen::is_fullscreen(r, found.monitor)));
            }
        }
        BOOL(1)
    }
    let mut found = Found { monitor, windows: Vec::new() };
    // SAFETY: `found` outlives the synchronous enumeration.
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut found as *mut Found as isize));
    }
    found.windows
}

/// What a file drag at screen `(x, y)` is over on the desktop dock
/// `dock`. The icon under it magnifies as if hovered.
pub(crate) fn drop_slot_at(dock: HWND, x: i32, y: i32) -> super::dock_drop::DropSlot {
    use super::dock_drop::DropSlot;
    let mut pt = POINT { x, y };
    // SAFETY: a plain conversion into a live local.
    let _ = unsafe { windows::Win32::Graphics::Gdi::ScreenToClient(dock, &mut pt) };
    super::state::STATE.with(|s| {
        // An OLE callback: if the dock is busy elsewhere, take the drag as
        // over nothing rather than borrow it twice.
        let Ok(mut state) = s.try_borrow_mut() else { return DropSlot::Nothing };
        let Some(d) = state.as_mut().and_then(|st| st.docks.iter_mut().find(|d| d.hwnd == dock)) else {
            return DropSlot::Nothing;
        };
        d.cursor_x = Some(pt.x);
        d.wave_x = Some(pt.x);
        let Some(i) = icon_at(&d.icon_rects(), pt.x) else { return DropSlot::Nothing };
        if let Some(app) = d.apps.get(i) {
            return DropSlot::App { index: i, launch: app.launch_path.clone(), windows: app.windows.clone() };
        }
        match d.extras.get(i - d.apps.len()) {
            Some(super::dock_extras::Extra::RecycleBin) => DropSlot::RecycleBin,
            _ => DropSlot::Nothing,
        }
    })
}

/// Where a window's app sits on the desktop dock, for the genie.
pub(crate) struct DockIcon {
    /// The icon at rest, with the dock shown, in screen coordinates.
    pub(crate) rect: RECT,
    pub(crate) key: String,
}

/// A desktop dock's icons at rest, published whenever its contents
/// change, so the genie can find a window's icon without reaching into
/// `STATE`: a dock click runs with the dock taken out of it. There is a
/// dock per monitor, so one of these each.
struct Layout {
    dock: isize,
    monitor: RECT,
    /// Each app's windows, its executable, its bounce key, and its icon's rect
    /// on screen.
    apps: Vec<(Vec<isize>, Option<String>, String, RECT)>,
}

thread_local! {
    static LAYOUTS: std::cell::RefCell<Vec<Layout>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Autohide docks that stay up for a while, by monitor: a window is
    /// being played into them.
    static HOLDS: std::cell::RefCell<Vec<(RECT, Instant)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The icon in the dock on `monitor` for window `hwnd` (matched by
/// window, else by executable `exe`).
fn find_icon(layouts: &[Layout], hwnd: isize, exe: Option<&str>, monitor: RECT) -> Option<DockIcon> {
    let layout = layouts.iter().find(|l| l.monitor == monitor)?;
    let app = layout
        .apps
        .iter()
        .find(|a| a.0.contains(&hwnd))
        .or_else(|| layout.apps.iter().find(|a| exe.is_some() && a.1.as_deref() == exe))?;
    Some(DockIcon { rect: app.3, key: app.2.clone() })
}

/// Whether the autohide dock on `monitor` is being held up.
fn held(monitor: RECT) -> bool {
    HOLDS.with(|h| h.borrow().iter().any(|(m, until)| *m == monitor && Instant::now() < *until))
}

/// The icon, in the desktop dock on `monitor`, of `hwnd`'s app. That
/// dock, if it autohides, comes up for the length of the effect so the
/// window has somewhere to land.
pub(crate) fn icon_for_window(hwnd: isize, monitor: RECT) -> Option<DockIcon> {
    let exe = groveshell_window_model::describe(hwnd).and_then(|w| w.exe_name).map(|e| e.to_lowercase());
    let found = LAYOUTS.with(|l| find_icon(&l.borrow(), hwnd, exe.as_deref(), monitor))?;
    let until = Instant::now() + Duration::from_millis(900);
    HOLDS.with(|h| {
        let mut holds = h.borrow_mut();
        holds.retain(|(m, t)| *m != monitor && Instant::now() < *t);
        holds.push((monitor, until));
    });
    Some(found)
}

/// A file drag has left the desktop dock `dock`, or dropped: its icons
/// settle back.
pub(crate) fn end_drop_hover(dock: HWND) {
    super::state::STATE.with(|s| {
        let Ok(mut state) = s.try_borrow_mut() else { return };
        if let Some(d) = state.as_mut().and_then(|st| st.docks.iter_mut().find(|d| d.hwnd == dock)) {
            d.cursor_x = None;
        }
    });
}

/// Autohide reveal phases. `Shown`/`Hidden` are the resting states;
/// `Revealing`/`Hiding` are the sliding transitions.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RevealPhase {
    Hidden,
    Revealing,
    Shown,
    Hiding,
}

/// The autohide reveal state machine. Driven by pointer hot-edge hits and
/// leaves, advanced by `tick`.
pub(crate) struct AutoHide {
    pub(crate) phase: RevealPhase,
    started: Instant,
    duration: Duration,
}

impl AutoHide {
    pub(crate) fn new() -> Self {
        Self { phase: RevealPhase::Hidden, started: Instant::now(), duration: Duration::ZERO }
    }

    /// The pointer reached the bottom hot-edge: start revealing (or cancel
    /// an in-progress hide, snapping back to fully shown).
    pub(crate) fn on_hot_edge(&mut self) {
        match self.phase {
            RevealPhase::Hidden => self.begin(RevealPhase::Revealing),
            RevealPhase::Hiding => self.phase = RevealPhase::Shown,
            _ => {}
        }
    }

    /// The pointer left the dock (after a dwell): start hiding.
    pub(crate) fn on_leave(&mut self) {
        if matches!(self.phase, RevealPhase::Shown | RevealPhase::Revealing) {
            self.begin(RevealPhase::Hiding);
        }
    }

    fn begin(&mut self, transient: RevealPhase) {
        let ms = motion::effective_ms(BASE_MS);
        self.started = Instant::now();
        self.duration = Duration::from_millis(ms as u64);
        if ms == 0 {
            self.phase = terminal_of(transient);
        } else {
            self.phase = transient;
        }
    }

    /// Advances to `now`, completing `Revealing→Shown` / `Hiding→Hidden`,
    /// and returns the eased 0..1 progress of the current transition (1.0
    /// when resting).
    pub(crate) fn tick(&mut self, now: Instant) -> f32 {
        match self.phase {
            RevealPhase::Shown | RevealPhase::Hidden => 1.0,
            RevealPhase::Revealing | RevealPhase::Hiding => {
                let raw = if self.duration.is_zero() {
                    1.0
                } else {
                    (now.saturating_duration_since(self.started).as_secs_f32()
                        / self.duration.as_secs_f32())
                    .clamp(0.0, 1.0)
                };
                if raw >= 1.0 {
                    self.phase = terminal_of(self.phase);
                    return 1.0;
                }
                motion::ease_out_cubic(raw)
            }
        }
    }

    pub(crate) fn is_animating(&self) -> bool {
        matches!(self.phase, RevealPhase::Revealing | RevealPhase::Hiding)
    }

    /// Vertical offset (px) to draw the dock at for the current phase and
    /// tick progress `p`: `0` fully shown, `height` fully hidden below the
    /// screen edge. Revealing slides up (`height→0`), Hiding slides down.
    pub(crate) fn offset(&self, p: f32, height: i32) -> i32 {
        let h = height as f32;
        let off = match self.phase {
            RevealPhase::Shown => 0.0,
            RevealPhase::Hidden => h,
            RevealPhase::Revealing => h * (1.0 - p),
            RevealPhase::Hiding => h * p,
        };
        off.round() as i32
    }

    /// The dock's vertical offset once the overview is taken into
    /// account: its own autohide offset, then pushed the rest of the way
    /// off screen as the overview arrives.
    ///
    /// Autohide keeps owning hot-edge and leave behaviour — that is its
    /// own concern and unchanged. What changes is that its result is no
    /// longer the *only* input to where the dock sits: the overview's
    /// dash takes over the bottom of the screen, so the desktop dock
    /// gets out of the way on the same number that brings the dash in.
    pub(crate) fn combined_offset(&self, p: f32, height: i32, overview_progress: f32) -> i32 {
        let own = self.offset(p, height) as f32;
        let overview = overview_progress.clamp(0.0, 1.0);
        let off = own + (height as f32 - own) * overview;
        off.round() as i32
    }

    /// Forces the reveal phase directly — used at dock creation to set the
    /// initial resting state (Shown for always, Hidden for autohide) and by
    /// tests.
    pub(crate) fn force(&mut self, phase: RevealPhase) {
        self.phase = phase;
    }
}

fn terminal_of(transient: RevealPhase) -> RevealPhase {
    match transient {
        RevealPhase::Revealing => RevealPhase::Shown,
        RevealPhase::Hiding => RevealPhase::Hidden,
        other => other,
    }
}

/// The live floating desktop dock: its window, GPU surface, the reveal
/// state machine, the current app model, and the transient interaction
/// state (pointer position, hovered icon, eased wave progress). One of
/// these exists in `AppState.dock` whenever `dock_mode` is `"always"` or
/// `"autohide"`; `"overview"` leaves it `None`.
pub(crate) struct DockWindow {
    pub(crate) hwnd: HWND,
    gpu: Option<GpuSurface>,
    autohide: AutoHide,
    apps: Vec<DockApp>,
    /// The fixed items after the apps (Downloads, Recycle Bin), and their
    /// icons. They take the row's last slots, after a divider.
    extras: Vec<super::dock_extras::Extra>,
    extra_icons: Vec<Option<std::rc::Rc<super::app_icons::AppIcon>>>,
    /// Whether the Recycle Bin was full when last looked at.
    bin_full: bool,
    /// How many icons were glowing for attention at the last frame.
    glows: usize,
    was_bouncing: bool,
    /// Intellihide's last look: whether no window covers the revealed
    /// dock, so it may stay up.
    uncovered: bool,
    /// The monitor's full physical bounds (screen coords) the dock is laid
    /// out against — it seats flush at `bounds.bottom` and reserves a strip
    /// there, so it positions against the real bottom edge, not the (bar-
    /// and old-taskbar-adjusted) work area.
    work: RECT,
    dpi: u32,
    /// Configured resting icon size (96-DPI reference), from
    /// `dock_icon_size`.
    icon_size_ref: i32,
    /// `"always"` or `"autohide"`.
    autohidden: bool,
    /// Whether this dock registered a reserving Windows AppBar (`ABM_NEW`)
    /// so maximized windows stop above it. Only `"always"` docks do; it
    /// must be released with `ABM_REMOVE` on teardown or the reserved strip
    /// strands the desktop.
    appbar: bool,
    geo: PanelGeometry,
    /// Resting top-left of the window on screen (fully shown).
    base_left: i32,
    base_top: i32,
    /// Pointer x in window-local coords while it's over the dock, else
    /// `None` (a flat, resting dock).
    cursor_x: Option<i32>,
    /// Where the wave is centred: the pointer's last x over the dock,
    /// kept after it leaves so the wave settles around that spot instead
    /// of snapping flat.
    wave_x: Option<i32>,
    /// Eased 0..1 magnification progress — the wave fades in when the
    /// pointer arrives and out when it leaves, rather than snapping.
    wave: f32,
    /// Last window rect we positioned to, so `tick` only calls
    /// `SetWindowPos` when it actually moved.
    last_offset: i32,
    /// Frame counter, driving the slow app-refresh cadence.
    ticks: u64,
    /// The icon the pointer rests on and since when, for opening its
    /// window picker on hover; and whether that rest already opened it.
    hover_icon: Option<(usize, Instant)>,
    hover_opened: bool,
    /// Cheap signature of the last-seen running-window set + pinned list,
    /// so the periodic refresh skips the expensive `build_dock_apps` (COM
    /// shortcut/icon resolution) when nothing actually changed.
    last_sig: u64,
}

/// A cheap order-independent-enough fold of the running windows and pins,
/// used to detect whether the dock's contents changed since last refresh.
fn contents_signature(live: &[groveshell_window_model::WindowRecord], pin_count: usize) -> u64 {
    let mut sig = 1469598103934665603u64 ^ (live.len() as u64).wrapping_shl(1);
    for w in live {
        sig = (sig ^ (w.hwnd as u64)).wrapping_mul(1099511628211);
    }
    sig ^ (pin_count as u64).wrapping_shl(48)
}

impl DockWindow {
    /// Creates a floating dock window on the monitor whose `work` area is
    /// given, for the given mode (`"always"` or `"autohide"` — any other
    /// value is treated as always-shown). `None` if window creation fails,
    /// in which case the shell simply runs without a persistent dock,
    /// unchanged.
    pub(crate) fn create(
        hinstance: windows::Win32::Foundation::HINSTANCE,
        work: RECT,
        dpi: u32,
        icon_size_ref: i32,
        mode: &str,
    ) -> Option<DockWindow> {
        let live = super::workspaces::for_dock(groveshell_window_model::snapshot());
        let sig = contents_signature(&live, super::dock::pinned_paths().len());
        let apps = super::dock::build_dock_apps(&live);
        let extras = super::dock_extras::extras(&super::state::dock_features(), true);
        let extra_icons = extras.iter().map(|&e| super::dock_extras::icon(e)).collect();
        let max_scale = desktop_max_scale(&super::state::dock_features());
        let geo = panel_geometry(apps.len() + extras.len(), icon_size_ref, dpi, max_scale);
        let autohidden = mode == "autohide";
        let base_left = work.left + (work.right - work.left - geo.window_w) / 2;
        let base_top = dock_base_top(work, geo.window_h, autohidden, dpi);

        // SAFETY: standard top-most tool-window creation; `hinstance` is the
        // process module handle. `WS_EX_NOACTIVATE` keeps clicks from
        // stealing focus from the app the user is working in.
        //
        // `WS_EX_NOREDIRECTIONBITMAP` is what makes the dock's own
        // transparency real. This window is much taller and wider than the
        // visible panel — the extra is headroom for the magnification wave
        // — and `paint` clears all of it with `gpu::clear_transparent`.
        // Without this style that cleared headroom is still backed by an
        // opaque GDI redirection bitmap, which is what showed up as a
        // black rectangle around and behind the dock. It also lets the DWM
        // backdrop set below show through the panel.
        //
        // Only safe on the GPU path: with no redirection bitmap there is
        // nothing for GDI to paint into, so if DirectComposition is
        // unavailable the dock would be invisible rather than merely
        // opaque. Gated on `gpu::is_enabled`, then re-checked against the
        // per-window surface below.
        let translucent = gpu::is_enabled();
        let ex_style = |translucent: bool| {
            if translucent {
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP
            } else {
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE
            }
        };
        let create = |translucent: bool| unsafe {
            CreateWindowExW(
                ex_style(translucent),
                w!("GroveShellDock"),
                w!("GroveShell Dock"),
                WS_POPUP,
                base_left,
                base_top,
                geo.window_w,
                geo.window_h,
                None,
                None,
                hinstance,
                None,
            )
            .ok()
        };

        let mut hwnd = create(translucent)?;
        let mut gpu = gpu::create_surface(hwnd, geo.window_w, geo.window_h);
        if translucent && gpu.is_none() {
            // A per-window DirectComposition failure after the global
            // check is real (the overview has hit
            // `DCOMPOSITION_ERROR_WINDOW_ALREADY_COMPOSED` since
            // 2026-07-30). Rebuild opaque rather than leave an invisible
            // dock.
            tracing::warn!(
                "dock DirectComposition surface failed; rebuilding the window opaque"
            );
            // SAFETY: `hwnd` was created by this function and has no
            // outstanding references yet.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            hwnd = create(false)?;
            gpu = gpu::create_surface(hwnd, geo.window_w, geo.window_h);
        }

        // No DWM backdrop here on purpose: it applies to the whole window
        // rect, and this window is much larger than the visible panel
        // (headroom for the wave), so the material would paint a large
        // rectangle around the dock. The panel paints its own translucent
        // fill instead — see `glass::paint_dock`.

        let mut autohide = AutoHide::new();
        autohide.force(if autohidden { RevealPhase::Hidden } else { RevealPhase::Shown });

        let mut dock = DockWindow {
            hwnd,
            gpu,
            autohide,
            apps,
            extras,
            extra_icons,
            bin_full: super::dock_extras::recycle_bin_full(),
            glows: 0,
            was_bouncing: false,
            uncovered: false,
            work,
            dpi,
            icon_size_ref,
            autohidden,
            appbar: false,
            geo,
            base_left,
            base_top,
            cursor_x: None,
            wave_x: None,
            wave: 0.0,
            last_offset: -1,
            ticks: 0,
            hover_icon: None,
            hover_opened: false,
            last_sig: sig,
        };
        // Only an "always" dock reserves screen space; an "autohide" dock
        // slides away and must not (an auto-hidden reservation is dead
        // strip). Registering the AppBar is what makes maximized windows
        // stop above the dock like they do above the Start taskbar.
        if !autohidden {
            dock.register_appbar();
        }
        dock.reposition(true);
        if !autohidden {
            if let Some(surface) = &dock.gpu {
                gpu::enter(surface, super::state::scaled(16, dpi) as f32, motion::effective_ms(BASE_MS));
            }
        }
        dock.repaint();
        dock.publish_layout();
        super::dock_drop::register(hwnd);
        if super::state::dock_features().explorer_stack {
            super::quick_access::prefetch(Duration::from_secs(2));
        }

        // SAFETY: `hwnd` was just created; `SW_SHOWNA` shows without
        // activating (matching `WS_EX_NOACTIVATE`).
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNA);
            SetTimer(hwnd, DOCK_TIMER_ID, DOCK_TIMER_INTERVAL_MS, None);
        }
        Some(dock)
    }

    /// Rebuilds the app model and geometry when the running-window set,
    /// pins, or configured icon size actually changed since last time —
    /// short-circuiting the expensive `build_dock_apps` (COM shortcut/icon
    /// resolution) otherwise, so the timer stays cheap. Recreates the GPU
    /// surface if the window resized (a different app count). Returns
    /// whether anything changed (so the caller repaints/repositions).
    fn refresh(&mut self, icon_size_ref: i32) -> bool {
        let live = super::workspaces::for_dock(groveshell_window_model::snapshot());
        let sig = contents_signature(&live, super::dock::pinned_paths().len());
        if icon_size_ref == self.icon_size_ref && sig == self.last_sig {
            return false;
        }
        self.last_sig = sig;
        self.icon_size_ref = icon_size_ref;
        self.apps = super::dock::build_dock_apps(&live);

        let old = (self.geo.window_w, self.geo.window_h);
        let max_scale = desktop_max_scale(&super::state::dock_features());
        self.geo = panel_geometry(self.apps.len() + self.extras.len(), self.icon_size_ref, self.dpi, max_scale);
        self.base_left = self.work.left + (self.work.right - self.work.left - self.geo.window_w) / 2;
        self.base_top = dock_base_top(self.work, self.geo.window_h, self.autohidden, self.dpi);
        // A resized window needs a surface at the new size, or the panel
        // would be clipped/misplaced against a stale-sized surface.
        if old != (self.geo.window_w, self.geo.window_h) {
            // Drop the old surface/target first: a window can hold only one
            // DirectComposition target, so creating the new one while the
            // old still lives would fail.
            self.gpu = None;
            self.gpu = gpu::create_surface(self.hwnd, self.geo.window_w, self.geo.window_h);
            if self.gpu.is_none() {
                // Don't leave it dead. Before this retry a single failed
                // recreate was permanent: the dock painted nothing from
                // then on, which showed as the bare window — the "black
                // rectangle behind the dock" that appeared at random,
                // because this path only runs when the app count changes
                // and the window resizes. `tick` now retries.
                tracing::warn!("dock surface recreate failed after resize; will retry on tick");
            }
        }
        self.publish_layout();
        // Force a reposition next tick (window moved/resized).
        self.last_offset = -1;
        true
    }

    /// Publishes where each app's icon rests on screen, for the genie.
    fn publish_layout(&self) {
        let slots = wave_icon_rects(&self.geo, None, 0.0);
        let apps = self
            .apps
            .iter()
            .zip(&slots)
            .map(|(app, slot)| {
                // A pinned app with no window yet is matched by the program
                // its shortcut starts, so a window that opened since the
                // last refresh still finds its icon.
                let exe = app
                    .windows
                    .first()
                    .and_then(|&w| groveshell_window_model::describe(w))
                    .and_then(|w| w.exe_name)
                    .map(|e| e.to_lowercase())
                    .or_else(|| app.launch_path.as_deref().and_then(super::dock::shortcut_exe_name));
                let rect = RECT {
                    left: self.base_left + slot.left.round() as i32,
                    top: self.base_top + slot.top.round() as i32,
                    right: self.base_left + slot.right.round() as i32,
                    bottom: self.base_top + slot.bottom.round() as i32,
                };
                (app.windows.clone(), exe, super::dock::bounce_key(app), rect)
            })
            .collect();
        let dock = self.hwnd.0 as isize;
        LAYOUTS.with(|l| {
            let mut layouts = l.borrow_mut();
            layouts.retain(|layout| layout.dock != dock);
            layouts.push(Layout { dock, monitor: self.work, apps });
        });
    }

    /// Re-acquires the DirectComposition surface if it is missing.
    ///
    /// A surface can go away mid-session (a resize whose recreate failed,
    /// or device loss). Without this the dock would stay blank for the
    /// rest of the session; with `WS_EX_NOREDIRECTIONBITMAP` it would be
    /// invisible rather than merely unpainted, so recovering matters more,
    /// not less.
    fn ensure_surface(&mut self) {
        if self.gpu.is_some() || !gpu::is_enabled() {
            return;
        }
        self.gpu = gpu::create_surface(self.hwnd, self.geo.window_w, self.geo.window_h);
        if self.gpu.is_some() {
            tracing::info!("dock DirectComposition surface recovered");
        }
    }

    /// Moves/resizes the window for the current autohide slide offset.
    /// `force` bypasses the "only if it moved" guard (used at creation and
    /// after a geometry change).
    fn reposition(&mut self, force: bool) {
        let p = 1.0; // resting; `tick` passes eased progress via `slide_offset`
        let offset = self.autohide.offset(p, self.geo.window_h);
        self.apply_offset(offset, force);
    }

    fn apply_offset(&mut self, offset: i32, force: bool) {
        if !force && offset == self.last_offset {
            return;
        }
        self.last_offset = offset;
        // SAFETY: move our live dock without changing focus or fullscreen stacking.
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                None,
                self.base_left,
                self.base_top + offset,
                self.geo.window_w,
                self.geo.window_h,
                SWP_NOACTIVATE | windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER,
            );
        }
    }

    /// The height (physical px) of the work-area strip the dock reserves —
    /// exactly its resting panel height, so maximized windows stop at the
    /// panel's top edge while the magnified icons overflow above it.
    fn reserved_strip_height(&self) -> i32 {
        self.geo.panel_rect.bottom - self.geo.panel_rect.top
    }

    /// Registers the dock as a bottom Windows AppBar (`ABM_NEW`) and claims
    /// its strip (`ABM_SETPOS`), so the system reserves that space and
    /// maximized windows stop above it — the persistent, system-respected
    /// reservation a bare `SPI_SETWORKAREA` can't provide (it gets reverted
    /// on any AppBar recalculation). Idempotent-ish: only called once, at
    /// creation, for an `"always"` dock.
    fn register_appbar(&mut self) {
        let mut abd = APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            hWnd: self.hwnd,
            uCallbackMessage: APPBAR_CALLBACK_MSG,
            ..Default::default()
        };
        // SAFETY: `abd` is a live local for the duration of each call; `hWnd`
        // is the just-created dock window.
        let registered = unsafe { SHAppBarMessage(ABM_NEW, &mut abd) } != 0;
        if !registered {
            return;
        }
        self.appbar = true;
        self.set_appbar_pos();
    }

    /// Asks the system for (and commits) the dock's reserved bottom strip
    /// via `ABM_QUERYPOS` + `ABM_SETPOS`. Run at registration and again on
    /// every `ABN_POSCHANGED` so the reservation survives another AppBar
    /// appearing or a resolution change.
    fn set_appbar_pos(&mut self) {
        if !self.appbar {
            return;
        }
        let strip = self.reserved_strip_height();
        let mut abd = APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            hWnd: self.hwnd,
            uEdge: ABE_BOTTOM,
            rc: RECT {
                left: self.work.left,
                top: self.work.bottom - strip,
                right: self.work.right,
                bottom: self.work.bottom,
            },
            ..Default::default()
        };
        // SAFETY: `abd` outlives both synchronous calls. `ABM_QUERYPOS`
        // adjusts `rc` for any other edge-sharing AppBars; we then pin the
        // strip back to our height at the (possibly moved) bottom before
        // `ABM_SETPOS` commits the reservation.
        unsafe {
            SHAppBarMessage(ABM_QUERYPOS, &mut abd);
            abd.rc.top = abd.rc.bottom - strip;
            SHAppBarMessage(ABM_SETPOS, &mut abd);
        }
    }

    /// Handles an `ABN_POSCHANGED` AppBar notification: re-commit our strip
    /// so the reservation holds after whatever recalculation fired it.
    pub(crate) fn on_appbar_notify(&mut self, notification: u32) {
        if notification == ABN_POSCHANGED {
            self.set_appbar_pos();
        }
    }

    /// Releases the AppBar reservation (`ABM_REMOVE`). Must run before the
    /// window is destroyed or the reserved strip lingers as dead space.
    fn remove_appbar(&mut self) {
        if !self.appbar {
            return;
        }
        self.appbar = false;
        let mut abd = APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            hWnd: self.hwnd,
            ..Default::default()
        };
        // SAFETY: `abd` is a live local for the duration of the call.
        unsafe {
            SHAppBarMessage(ABM_REMOVE, &mut abd);
        }
    }

    /// Repaints the dock surface: the rounded panel, each icon at its
    /// current wave size, and running-indicator dots.
    fn repaint(&self) {
        let Some(surface) = self.gpu.as_ref() else { return };
        let rects = self.icon_rects();
        let panel_rect = panel_at(&self.geo, &rects, self.dpi);
        let radius = super::state::scaled(CORNER_RADIUS, self.dpi) as f32;
        let dot_radius = super::state::scaled(RUNNING_DOT_RADIUS, self.dpi);
        let apps = &self.apps;
        let extra_icons = &self.extra_icons;
        let hop = super::state::scaled(BOUNCE_HEIGHT, self.dpi) as f32;

        gpu::redraw(surface, |ctx: &ID2D1DeviceContext| {
            // The window is taller than the panel (headroom for magnified
            // icons); everything above the panel must stay transparent so
            // the dock reads as a floating bar, not a dark box.
            gpu::clear_transparent(ctx);
            // Translucent, not opaque: the dock reads as glass over the
            // desktop instead of a solid slab. Deliberately a D2D alpha
            // fill rather than the DWM backdrop — the backdrop would cover
            // this window's whole rect, and the window is much larger than
            // the panel to leave headroom for the wave, so the material
            // would show as a big rectangle around the dock.
            super::glass::paint_dock(ctx, self.dpi, panel_rect, radius);

            // No hover plate behind the icon: the magnification itself is
            // the hover feedback (macOS-style). A plate drawn at the
            // magnified icon's rect rose *above* the panel with the icon,
            // reading as a gray box jumping up behind it and breaking the
            // "only the icon moves, the platform stays put" feel.
            for (app, slot) in apps.iter().zip(rects.iter()) {
                if let Some(icon) = app.icon.as_ref() {
                    let key = super::dock::bounce_key(app);
                    if super::dock_bounce::glowing(&key) {
                        // An app asking for attention keeps a soft accent
                        // glow behind its icon until its window is seen.
                        let grow = (slot.right - slot.left) * 0.12;
                        let glow = D2D_RECT_F {
                            left: slot.left - grow,
                            top: slot.top - grow,
                            right: slot.right + grow,
                            bottom: slot.bottom + grow,
                        };
                        gpu::fill_rounded_rect_alpha(ctx, glow, grow * 3.0, super::design::color::accent(), 0.35);
                    }
                    let lift = super::dock_bounce::offset(&key) * hop;
                    let raised = D2D_RECT_F { top: slot.top - lift, bottom: slot.bottom - lift, ..*slot };
                    icon.draw(ctx, raised);
                }
                super::dock::paint_count(&mut groveshell_ui_kit::canvas::D2DCanvas::new(ctx, self.dpi), *slot, app.windows.len(), self.dpi);
                for dot in desktop_dots(*slot, &self.geo, self.dpi, app.windows.len(), dot_radius) {
                    gpu::fill_rounded_rect(ctx, to_d2d(dot), dot_radius as f32, super::design::color::accent());
                }
            }
            // The fixed items take the last slots, after a hairline in the
            // gap that separates them from the apps.
            let extra_rects = rects.get(apps.len()..).unwrap_or(&[]);
            if let (Some(first), Some(last_app)) = (extra_rects.first(), rects.get(apps.len().wrapping_sub(1))) {
                let x = (last_app.right + first.left) / 2.0;
                let inset = (first.bottom - first.top) * 0.15;
                gpu::fill_rect_alpha(
                    ctx,
                    D2D_RECT_F { left: x - 0.5, top: first.top + inset, right: x + 0.5, bottom: first.bottom - inset },
                    super::design::color::stroke(),
                    0.9,
                );
            }
            for (icon, slot) in extra_icons.iter().zip(extra_rects) {
                if let Some(icon) = icon {
                    icon.draw(ctx, *slot);
                }
            }
        });
    }

    /// Pointer moved to window-local `(x, y)`: track it for the wave.
    pub(crate) fn on_mouse_move(&mut self, x: i32, y: i32) -> String {
        self.cursor_x = Some(x);
        self.wave_x = Some(x);
        let rects = self.icon_rects();
        let Some(i) = icon_at(&rects, x) else { return String::new() };
        if (y as f32) < rects[i].top || y as f32 >= rects[i].bottom { return String::new(); }
        self.apps.get(i).map(|app| app.name.clone()).unwrap_or_default()
    }

    /// The icons as drawn this frame. Clicks are hit-tested against the
    /// same rects, so they land on the icon the pointer is visibly on.
    fn icon_rects(&self) -> Vec<D2D_RECT_F> {
        wave_icon_rects(&self.geo, self.wave_x, self.wave)
    }

    /// A click at window-local `x` on the icon under it: see
    /// `dock::click_action`.
    pub(crate) fn on_click(&mut self, x: i32) {
        let Some(i) = icon_at(&self.icon_rects(), x) else { return };
        let Some(app) = self.apps.get(i) else {
            self.on_extra_click(i - self.apps.len());
            return;
        };
        let features = super::state::dock_features();
        if features.explorer_stack && super::quick_access::is_explorer(app) {
            if let Some(rect) = self.icon_rects().get(i).copied() {
                let (origin, work, _) = super::dock::screen_context(self.hwnd);
                let icon = super::dock::to_screen(rect, origin);
                let anchor = super::dock_popover::PopoverAnchor::DesktopDock;
                if super::dock::explorer_stack_click(anchor, icon, work, self.dpi) {
                    return;
                }
            }
        }
        // SAFETY: a plain query.
        let foreground = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() }.0 as isize;
        let action = super::dock::click_action(
            &app.windows,
            // Clicking across displays should locate the active window,
            // even when that app already owns keyboard focus.
            Some(foreground).filter(|&h| super::monitors::monitor_key_of_window(HWND(h as _))
                == super::monitors::monitor_key_of_window(self.hwnd)),
            super::dock::last_focused(&app.windows),
            features.window_picker,
            features.click_minimizes_focused,
        );
        match action {
            super::dock::ClickAction::Picker => self.open_picker(i, false),
            super::dock::ClickAction::Focus(hwnd) | super::dock::ClickAction::Cycle(hwnd) => {
                super::dock::focus_window_from_dock(hwnd, None)
            }
            super::dock::ClickAction::Minimize(hwnd) => super::genie::minimize_from_dock(hwnd),
            super::dock::ClickAction::Launch => {
                super::dock_bounce::start_launch(super::dock::bounce_key(app));
                if let Some(path) = &app.launch_path {
                    super::dock::launch_new_instance(path);
                }
            }
        }
    }

    /// A middle-click at window-local `x`: a new window of the pinned app
    /// under it.
    pub(crate) fn on_middle_click(&mut self, x: i32) {
        if !super::state::dock_features().middle_click_new_window {
            return;
        }
        let Some(i) = icon_at(&self.icon_rects(), x) else { return };
        if let Some(path) = self.apps.get(i).and_then(|a| a.launch_path.as_deref()) {
            super::dock::launch_new_instance(path);
        }
    }

    /// A scroll of `delta` at window-local `x`: moves through the windows
    /// of the app under it.
    pub(crate) fn on_wheel(&mut self, x: i32, delta: i32) {
        let Some(i) = icon_at(&self.icon_rects(), x) else { return };
        if let Some(app) = self.apps.get(i) {
            super::dock::scroll_app(&app.windows, delta, None);
        }
    }

    /// A click on the fixed item `extra` places after the apps.
    fn on_extra_click(&mut self, extra: usize) {
        let Some(&kind) = self.extras.get(extra) else { return };
        let Some(rect) = self.icon_rects().get(self.apps.len() + extra).copied() else { return };
        match kind {
            super::dock_extras::Extra::Downloads => {
                if super::dock_fan::click_closes() {
                    super::dock_fan::close();
                    return;
                }
                super::dock_popover::close();
                let (origin, work, _) = super::dock::screen_context(self.hwnd);
                super::dock_fan::open(
                    super::dock::to_screen(rect, origin),
                    work,
                    self.dpi,
                    super::dock_extras::downloads_items(),
                );
            }
            super::dock_extras::Extra::RecycleBin => {
                // SAFETY: a fire-and-forget shell open of a static name.
                unsafe {
                    let _ = ShellExecuteW(
                        HWND(std::ptr::null_mut()),
                        w!("open"),
                        w!("shell:RecycleBinFolder"),
                        PCWSTR::null(),
                        PCWSTR::null(),
                        SW_SHOWNORMAL,
                    );
                }
            }
        }
    }

    /// Opens the window picker above icon `index`.
    fn open_picker(&mut self, index: usize, by_hover: bool) {
        let Some(rect) = self.icon_rects().get(index).copied() else { return };
        let Some(app) = self.apps.get(index) else { return };
        let items = super::dock::picker_items(&app.windows, app.icon.clone());
        if items.len() < 2 {
            return;
        }
        let (origin, work, _) = super::dock::screen_context(self.hwnd);
        super::dock_popover::open(
            super::dock_popover::PopoverAnchor::DesktopDock,
            super::dock::to_screen(rect, origin),
            work,
            self.dpi,
            super::dock_popover::PopoverContent::Windows(items),
            by_hover,
        );
    }

    /// Opens the picker once the pointer has rested on an icon with
    /// several windows, if hovering is set to.
    fn update_hover_picker(&mut self) {
        let features = super::state::dock_features();
        let over = self.cursor_x.and_then(|x| icon_at(&self.icon_rects(), x));
        if over != self.hover_icon.map(|(i, _)| i) {
            self.hover_icon = over.map(|i| (i, Instant::now()));
            self.hover_opened = false;
        }
        let Some((index, since)) = self.hover_icon else { return };
        let ready = since.elapsed() >= Duration::from_millis(super::dock_popover::HOVER_OPEN_MS as u64);
        let several = self.apps.get(index).is_some_and(|a| a.windows.len() >= 2);
        if features.window_picker && features.picker_on_hover && ready && several && !self.hover_opened {
            self.hover_opened = true;
            self.open_picker(index, true);
        }
    }

    /// Looks at the Recycle Bin again and swaps its icon when it has gone
    /// from empty to full or back.
    fn refresh_bin(&mut self) {
        let Some(slot) = self.extras.iter().position(|&e| e == super::dock_extras::Extra::RecycleBin) else {
            return;
        };
        let full = super::dock_extras::recycle_bin_full();
        if full != self.bin_full {
            self.bin_full = full;
            self.extra_icons[slot] = super::app_icons::for_stock(super::dock_extras::bin_stock_icon(full));
            self.repaint();
        }
    }

    /// The Recycle Bin's menu: open it, or empty it when there is
    /// something in it.
    fn bin_menu(&mut self) {
        const OPEN: u32 = 1;
        const EMPTY: u32 = 2;
        let full = super::dock_extras::recycle_bin_full();
        // SAFETY: a standard, synchronous popup-menu sequence; `menu` is
        // destroyed on every path before returning.
        let cmd = unsafe {
            let Ok(menu) = CreatePopupMenu() else { return };
            let _ = AppendMenuW(menu, MF_STRING, OPEN as usize, w!("Open"));
            let empty_flags = if full { MF_STRING } else { MF_STRING | windows::Win32::UI::WindowsAndMessaging::MF_GRAYED };
            let _ = AppendMenuW(menu, empty_flags, EMPTY as usize, w!("Empty Recycle Bin"));
            let mut point = POINT::default();
            let _ = GetCursorPos(&mut point);
            let _ = SetForegroundWindow(self.hwnd);
            let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN, point.x, point.y, 0, self.hwnd, None);
            let _ = DestroyMenu(menu);
            cmd.0 as u32
        };
        match cmd {
            OPEN => {
                if let Some(index) = self.extras.iter().position(|&e| e == super::dock_extras::Extra::RecycleBin) {
                    self.on_extra_click(index);
                }
            }
            EMPTY => super::dock_extras::empty_recycle_bin(self.hwnd),
            _ => {}
        }
        self.refresh_bin();
    }

    /// A right-click at window-local `x`: pin/unpin (and "open new window")
    /// for the icon under it, via the same persisted pinned list the
    /// overview dash uses — so the two surfaces stay in sync. A running-
    /// but-unpinned entry (no launch path) gets no menu, matching the
    /// overview dock.
    pub(crate) fn on_right_click(&mut self, x: i32) {
        let Some(i) = icon_at(&self.icon_rects(), x) else { return };
        if self.extras.get(i.wrapping_sub(self.apps.len())) == Some(&super::dock_extras::Extra::RecycleBin)
            && i >= self.apps.len()
        {
            self.bin_menu();
            return;
        }
        let Some(launch_path) = self.apps.get(i).and_then(|a| a.launch_path.clone()) else {
            return;
        };

        // SAFETY: a standard, synchronous popup-menu sequence; `menu` is
        // destroyed on every path before returning.
        unsafe {
            let Ok(menu) = CreatePopupMenu() else { return };
            let is_pinned = super::dock::pinned_paths().contains(&launch_path);
            let pin_label = if is_pinned { w!("Unpin from dock") } else { w!("Pin to dock") };
            let _ = AppendMenuW(menu, MF_STRING, MENU_PIN as usize, pin_label);
            let _ = AppendMenuW(menu, MF_STRING, MENU_OPEN_NEW as usize, w!("Open new window"));

            let mut point = POINT::default();
            let _ = GetCursorPos(&mut point);
            // A top-most `WS_EX_NOACTIVATE` window must be foregrounded for
            // `TrackPopupMenu` to stay open — same dance the overview dock
            // does for its menu.
            let _ = SetForegroundWindow(self.hwnd);
            let cmd = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN,
                point.x,
                point.y,
                0,
                self.hwnd,
                None,
            );
            let _ = DestroyMenu(menu);

            match cmd.0 as u32 {
                MENU_PIN => {
                    if is_pinned {
                        super::dock::unpin_app(&launch_path);
                    } else {
                        super::dock::pin_app(launch_path);
                    }
                }
                MENU_OPEN_NEW => super::dock::launch_new_instance(&launch_path),
                _ => {}
            }
        }

        // Reflect a pin/unpin immediately (the slow refresh would catch it
        // within ~1s anyway, but this feels instant).
        let (icon_size, _) = super::state::dock_config();
        if self.refresh(icon_size) {
            self.reposition(true);
        }
        self.repaint();
    }

    pub(super) fn bounds(&self) -> RECT {
        self.work
    }

    /// One animation frame: advance the autohide slide, ease the wave
    /// toward its target (magnified while hovered, flat otherwise), refresh
    /// the app model periodically, and repaint/reposition only when
    /// something actually changed.
    pub(crate) fn tick(&mut self) {
        if super::fullscreen::covered(self.work) {
            // Neither the bottom edge nor an expired hover may bring the
            // dock back over a game. Leave the AppBar reservation alone.
            self.cursor_x = None;
            self.wave_x = None;
            self.hover_icon = None;
            self.hover_opened = false;
            return;
        }
        self.ticks = self.ticks.wrapping_add(1);
        self.ensure_surface();
        let tick_count = self.ticks;
        let now = Instant::now();

        // The dock gets no `WM_MOUSELEAVE` plumbing; poll the global
        // pointer so the wave recedes once it leaves the window. Autohide
        // needs this too: intellihide can keep the dock up after the
        // pointer has gone, and the wave stayed raised over the last icon.
        let mut pt = POINT::default();
        // SAFETY: `GetCursorPos` writes a plain out-param.
        if unsafe { GetCursorPos(&mut pt).is_ok() } {
            let over = pt.x >= self.base_left
                && pt.x < self.base_left + self.geo.window_w
                && pt.y >= self.base_top
                // Down to the screen edge: under an autohide dock's
                // floating gap is still the dock, not leaving it.
                && pt.y < (self.base_top + self.geo.window_h).max(self.work.bottom);
            if !over {
                self.cursor_x = None;
            }
        }
        // Autohide reveal/hide driven by the global pointer position.
        if self.autohidden {
            self.update_autohide();
        }
        self.update_hover_picker();
        let slide_p = self.autohide.tick(now);
        // The desktop dock gets out of the way on the same number that
        // brings the overview's dash in, so the two cross over instead of
        // one popping as the other arrives.
        let overview_p = self.overview_progress();
        let offset = self.autohide.combined_offset(slide_p, self.geo.window_h, overview_p);

        // Ease the wave toward its target. When hidden/hiding, force it flat.
        let shown = matches!(self.autohide.phase, RevealPhase::Shown | RevealPhase::Revealing);
        let target = if shown && self.cursor_x.is_some() { 1.0 } else { 0.0 };
        let prev_wave = self.wave;
        // ~120ms ease at 16ms/frame: step ~0.13 toward target.
        let step = 0.16_f32;
        if (self.wave - target).abs() <= step {
            self.wave = target;
        } else if self.wave < target {
            self.wave += step;
        } else {
            self.wave -= step;
        }

        // Periodically pick up newly-opened/closed apps and pin changes
        // (every ~1s). `refresh` is a cheap no-op when nothing changed.
        if tick_count % 128 == 0 {
            self.refresh_bin();
        }
        if tick_count % 64 == 0 {
            let (icon_size, _) = super::state::dock_config();
            if self.refresh(icon_size) {
                self.reposition(true);
                self.repaint();
            }
        }

        let moved = offset != self.last_offset;
        if moved {
            self.apply_offset(offset, false);
        }
        // Repaint if the wave progress changed, we're mid-slide, or the
        // pointer is currently over the dock (so the crest follows it
        // horizontally even when the overall progress is steady at 1.0).
        let wave_changed = (self.wave - prev_wave).abs() > f32::EPSILON;
        // Mid-overview-transition counts as animating: the dock is still
        // sliding even when its own autohide phase is at rest.
        let overview_moving = overview_p > f32::EPSILON && overview_p < 1.0 - f32::EPSILON;
        for app in self.apps.iter().filter(|a| !a.windows.is_empty()) {
            super::dock_bounce::stop_launch(&super::dock::bounce_key(app));
        }
        if super::dock_bounce::glow_count() > 0 {
            let alive: Vec<String> =
                self.apps.iter().filter(|a| !a.windows.is_empty()).map(super::dock::bounce_key).collect();
            super::dock_bounce::retain_attention(&alive);
        }
        let glows = super::dock_bounce::glow_count();
        // Repaint the landing frame even after the pointer has left.
        let active = super::dock_bounce::any_active();
        let bouncing = std::mem::replace(&mut self.was_bouncing, active) || active;
        let glow_changed = std::mem::replace(&mut self.glows, glows) != glows;
        if wave_changed
            || moved
            || overview_moving
            || bouncing
            || glow_changed
            || self.autohide.is_animating()
            || self.cursor_x.is_some()
        {
            self.repaint();
        }
    }


    /// How open the Activities overview is on the monitor this dock sits
    /// on, 0.0 when it is closed.
    ///
    /// Matched by the dock's own bounds rather than stored at creation:
    /// the dock is rebuilt on hotplug and config changes, and a stale
    /// device name would silently bind it to a monitor that no longer
    /// exists. Reads and releases `STATE` before returning, so the
    /// caller may hold its own borrow (see `overview::progress`).
    fn overview_progress(&self) -> f32 {
        let monitors = super::monitors::monitors_sorted_by_x();
        let device = monitors
            .iter()
            .find(|m| {
                m.rect.left <= self.work.left
                    && m.rect.right >= self.work.right
                    && m.rect.top <= self.work.top
                    && m.rect.bottom >= self.work.bottom
            })
            .or_else(|| monitors.iter().find(|m| m.is_primary))
            .map(|m| m.device_name.clone());
        device.map(|d| super::overview::progress(&d) as f32).unwrap_or(0.0)
    }

    /// The panel's top edge in window-local coordinates — the boundary
    /// `wndproc` uses to make the empty headroom above the panel
    /// click-through (see the dock's `WM_NCHITTEST` handling).
    pub(crate) fn panel_top_local(&self) -> i32 {
        self.geo.panel_rect.top
    }

    /// Decides reveal vs. hide for autohide mode from the live cursor
    /// position: reveal when the pointer hits the bottom edge under the
    /// dock's footprint; hide once it leaves that footprint.
    fn update_autohide(&mut self) {
        let mut pt = POINT::default();
        // SAFETY: `GetCursorPos` writes a plain out-param; no preconditions.
        let ok = unsafe { GetCursorPos(&mut pt).is_ok() };
        if !ok {
            return;
        }
        let in_x = pt.x >= self.base_left && pt.x < self.base_left + self.geo.window_w;
        // A panel open above an icon keeps the dock up: the pointer is on
        // its way to (or in) the panel, not leaving the dock.
        let over_footprint = (in_x && pt.y >= self.base_top)
            || super::dock_popover::is_open_for(&super::dock_popover::PopoverAnchor::DesktopDock)
            // The fan stands on the dock: while any of it shows, on its
            // way back too, the dock stays up under it.
            || super::dock_fan::is_showing()
            || held(self.work);
        let at_edge =
            in_x && pt.y >= self.work.bottom - super::state::scaled(REVEAL_BAND, self.dpi);
        // Intellihide looks at the windows a few times a second, not every
        // frame: enumerating them is the costly part.
        if super::state::dock_features().intellihide {
            if self.ticks.is_multiple_of(8) {
                let revealed = RECT {
                    left: self.base_left + self.geo.panel_rect.left,
                    top: self.base_top + self.geo.panel_rect.top,
                    right: self.base_left + self.geo.panel_rect.right,
                    bottom: self.base_top + self.geo.panel_rect.bottom,
                };
                self.uncovered = should_stay_revealed(revealed, &on_screen_windows(self.work));
            }
        } else {
            self.uncovered = false;
        }

        match self.autohide.phase {
            RevealPhase::Hidden | RevealPhase::Hiding => {
                if at_edge || self.uncovered || held(self.work) {
                    self.autohide.on_hot_edge();
                }
            }
            RevealPhase::Shown | RevealPhase::Revealing => {
                if !over_footprint && !self.uncovered {
                    self.autohide.on_leave();
                    self.cursor_x = None;
                }
            }
        }
    }

    /// Tears the window down (timer + window). Called when switching to
    /// `"overview"` mode on a live config reload.
    pub(crate) fn destroy(&mut self) {
        super::dock_popover::on_anchor_gone(&super::dock_popover::PopoverAnchor::DesktopDock);
        super::dock_fan::on_anchor_gone();
        super::dock_drop::revoke(self.hwnd);
        let dock = self.hwnd.0 as isize;
        LAYOUTS.with(|l| l.borrow_mut().retain(|layout| layout.dock != dock));
        // Release the reserved strip first — a lingering AppBar reservation
        // strands the desktop even after the window is gone.
        self.remove_appbar();
        // SAFETY: `self.hwnd` is the live dock window; killing its timer and
        // destroying it is a standard teardown.
        unsafe {
            let _ = KillTimer(self.hwnd, DOCK_TIMER_ID);
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(self.hwnd);
        }
    }
}

fn to_d2d(r: RECT) -> D2D_RECT_F {
    D2D_RECT_F {
        left: r.left as f32,
        top: r.top as f32,
        right: r.right as f32,
        bottom: r.bottom as f32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_dots_track_the_icon_and_count_windows_at_each_dpi() {
        for dpi in [96, 144, 192] {
            let geo = panel_geometry(3, 48, dpi, 1.5);
            let slot = D2D_RECT_F { left: 80.0, right: 160.0, top: 0.0, bottom: 80.0 };
            let radius = super::super::state::scaled(RUNNING_DOT_RADIUS, dpi);
            for count in 0..=5 {
                let dots: Vec<_> = desktop_dots(slot, &geo, dpi, count, radius).collect();
                assert_eq!(dots.len(), count.min(4));
                if count > 0 {
                    assert_eq!(dots[0].left + dots.last().unwrap().right, 240);
                    assert!(dots[0].top >= geo.baseline_bottom && dots[0].bottom <= geo.window_h);
                    assert!(dots.windows(2).all(|pair| pair[0].right < pair[1].left));
                }
            }
        }
    }

    #[test]
    fn a_shown_dock_with_no_overview_sits_at_its_resting_place() {
        let mut a = AutoHide::new();
        a.force(RevealPhase::Shown);
        assert_eq!(a.combined_offset(1.0, 80, 0.0), 0);
    }

    #[test]
    fn the_overview_pushes_a_shown_dock_fully_off_screen() {
        let mut a = AutoHide::new();
        a.force(RevealPhase::Shown);
        assert_eq!(a.combined_offset(1.0, 80, 1.0), 80);
    }

    #[test]
    fn a_half_open_overview_pushes_the_dock_half_way_down() {
        let mut a = AutoHide::new();
        a.force(RevealPhase::Shown);
        assert_eq!(a.combined_offset(1.0, 80, 0.5), 40);
    }

    #[test]
    fn an_already_hidden_dock_is_not_pushed_past_the_edge() {
        let mut a = AutoHide::new();
        a.force(RevealPhase::Hidden);
        assert_eq!(a.combined_offset(1.0, 80, 1.0), 80, "never beyond fully hidden");
        assert_eq!(a.combined_offset(1.0, 80, 0.0), 80);
    }

    #[test]
    fn overview_progress_is_clamped() {
        let mut a = AutoHide::new();
        a.force(RevealPhase::Shown);
        assert_eq!(a.combined_offset(1.0, 80, -1.0), 0);
        assert_eq!(a.combined_offset(1.0, 80, 4.0), 80);
    }

    #[test]
    fn hot_edge_from_hidden_starts_revealing_or_shows() {
        let mut a = AutoHide::new();
        a.on_hot_edge();
        assert!(matches!(a.phase, RevealPhase::Revealing | RevealPhase::Shown));
    }

    #[test]
    fn leave_from_shown_starts_hiding_or_hides() {
        let mut a = AutoHide::new();
        a.force(RevealPhase::Shown);
        a.on_leave();
        assert!(matches!(a.phase, RevealPhase::Hiding | RevealPhase::Hidden));
    }

    #[test]
    fn hot_edge_cancels_an_in_progress_hide() {
        let mut a = AutoHide::new();
        a.force(RevealPhase::Hiding);
        a.on_hot_edge();
        assert_eq!(a.phase, RevealPhase::Shown);
    }

    #[test]
    fn offset_is_zero_when_shown_and_full_when_hidden() {
        let mut a = AutoHide::new();
        a.force(RevealPhase::Shown);
        assert_eq!(a.offset(1.0, 60), 0);
        a.force(RevealPhase::Hidden);
        assert_eq!(a.offset(1.0, 60), 60);
    }

    #[test]
    fn revealing_slides_up_from_hidden_toward_shown() {
        let mut a = AutoHide::new();
        a.force(RevealPhase::Revealing);
        assert_eq!(a.offset(0.0, 60), 60); // just started: fully down
        assert_eq!(a.offset(1.0, 60), 0); // complete: fully up
    }

    #[test]
    fn panel_geometry_spaces_centers_by_one_pitch() {
        let geo = panel_geometry(3, 48, 96, MAX_SCALE);
        assert_eq!(geo.centers.len(), 3);
        let pitch = geo.centers[1] - geo.centers[0];
        assert_eq!(geo.centers[2] - geo.centers[1], pitch);
        // Pitch is one icon plus one gap at this DPI.
        assert_eq!(pitch, 48 + ICON_GAP);
    }

    #[test]
    fn panel_geometry_window_is_taller_and_wider_than_the_panel() {
        let geo = panel_geometry(5, 48, 96, MAX_SCALE);
        let panel_w = geo.panel_rect.right - geo.panel_rect.left;
        let panel_h = geo.panel_rect.bottom - geo.panel_rect.top;
        assert!(geo.window_w > panel_w, "window needs side headroom for end-icon magnification");
        assert!(geo.window_h > panel_h, "window needs top headroom for the wave crest");
    }

    #[test]
    fn panel_geometry_clamps_an_empty_dock_to_one_slot() {
        let geo = panel_geometry(0, 48, 96, MAX_SCALE);
        assert_eq!(geo.centers.len(), 1);
        assert!(geo.window_w > 0 && geo.window_h > 0);
    }

    #[test]
    fn wave_icons_never_overlap_at_any_cursor_position() {
        let geo = panel_geometry(6, 48, 96, MAX_SCALE);
        let span_left = geo.centers[0] - geo.icon / 2;
        let span_right = geo.centers[geo.centers.len() - 1] + geo.icon / 2;
        for cursor in (span_left - 40)..(span_right + 40) {
            let rects = wave_icon_rects(&geo, Some(cursor), 1.0);
            for pair in rects.windows(2) {
                assert!(pair[0].right <= pair[1].left, "icons overlap at cursor {cursor}");
            }
        }
    }

    #[test]
    fn the_window_holds_the_dock_at_its_widest_spread() {
        // The wave widens the row (and the panel with it) instead of
        // squeezing the neighbours, so the window's headroom has to fit
        // the panel at full spread with the pointer anywhere along it.
        for count in [1, 3, 6, 10] {
            let geo = panel_geometry(count, 48, 96, MAX_SCALE);
            let pad_x = PAD_X as f32;
            let span_left = geo.centers[0] - geo.icon / 2;
            let span_right = geo.centers[geo.centers.len() - 1] + geo.icon / 2;
            for cursor in (span_left - 40)..(span_right + 40) {
                let rects = wave_icon_rects(&geo, Some(cursor), 1.0);
                let panel = panel_at(&geo, &rects, 96);
                assert!(panel.left >= 0.0 && panel.right <= geo.window_w as f32, "{count} icons clip at cursor {cursor}");
                assert!(rects[0].left - pad_x >= 0.0);
                assert!(rects.iter().all(|r| r.top >= 0.0), "crest clips the top at cursor {cursor}");
            }
        }
    }

    #[test]
    fn the_panel_rests_at_its_resting_rect() {
        let geo = panel_geometry(4, 48, 96, MAX_SCALE);
        let rects = wave_icon_rects(&geo, None, 1.0);
        let panel = panel_at(&geo, &rects, 96);
        let rest = geo.panel_rect;
        assert_eq!((panel.left, panel.right), (rest.left as f32, rest.right as f32));
    }

    #[test]
    fn wave_with_no_cursor_leaves_every_icon_at_rest() {
        let geo = panel_geometry(4, 48, 96, MAX_SCALE);
        let rects = wave_icon_rects(&geo, None, 1.0);
        for r in &rects {
            assert_eq!(r.right - r.left, geo.icon as f32);
            assert_eq!(r.bottom, geo.baseline_bottom as f32);
        }
    }

    #[test]
    fn wave_magnifies_the_icon_under_the_cursor_the_most() {
        let geo = panel_geometry(5, 48, 96, MAX_SCALE);
        let rects = wave_icon_rects(&geo, Some(geo.centers[2]), 1.0);
        let widths: Vec<f32> = rects.iter().map(|r| r.right - r.left).collect();
        assert!(widths[2] > widths[1]);
        assert!(widths[2] > widths[3]);
        for r in &rects {
            assert_eq!(r.bottom, geo.baseline_bottom as f32);
        }
    }

    #[test]
    fn icon_at_follows_the_drawn_icons() {
        let geo = panel_geometry(3, 48, 96, MAX_SCALE);
        let resting = wave_icon_rects(&geo, None, 0.0);
        assert_eq!(icon_at(&resting, geo.centers[0]), Some(0));
        assert_eq!(icon_at(&resting, geo.centers[2]), Some(2));
        assert_eq!(icon_at(&resting, geo.centers[0] - 1000), None);
        assert_eq!(icon_at(&resting, geo.centers[2] + 1000), None);
        // Mid-wave, the icon under the pointer is the one hit.
        for cursor in (geo.centers[0] - 20)..(geo.centers[2] + 20) {
            let rects = wave_icon_rects(&geo, Some(cursor), 1.0);
            if let Some(i) = icon_at(&rects, cursor) {
                let r = rects[i];
                let next = rects.get(i + 1).map(|n| n.left).unwrap_or(r.right);
                let prev = if i > 0 { rects[i - 1].right } else { r.left };
                assert!(cursor as f32 >= (prev + r.left) / 2.0 - 1.0 && (cursor as f32) < (r.right + next) / 2.0 + 1.0);
            }
        }
    }

    #[test]
    fn magnification_off_is_flat() {
        let geo = panel_geometry(4, 48, 96, 1.0);
        let resting = wave_icon_rects(&geo, None, 0.0);
        assert_eq!(wave_icon_rects(&geo, Some(geo.centers[1]), 1.0), resting);
    }

    #[test]
    fn max_scale_follows_the_switches() {
        let mut features = groveshell_config::DockConfig::default();
        assert!((desktop_max_scale(&features) - 1.65).abs() < 1e-6);
        assert!((super::super::dock::dash_max_scale(&features) - 1.5005).abs() < 1e-3);
        features.magnification_amount = 2.0;
        assert!((desktop_max_scale(&features) - 2.0).abs() < 1e-6);
        features.magnification = false;
        assert_eq!(desktop_max_scale(&features), 1.0);
        assert_eq!(super::super::dock::dash_max_scale(&features), 1.0);
    }

    #[test]
    fn a_bigger_magnification_makes_room_above_the_panel() {
        let small = panel_geometry(4, 48, 96, 1.2);
        let big = panel_geometry(4, 48, 96, 2.0);
        assert!(big.window_h > small.window_h && big.window_w > small.window_w);
    }

    const DOCK: RECT = RECT { left: 700, top: 980, right: 1220, bottom: 1070 };

    #[test]
    fn no_windows_stays_revealed() {
        assert!(should_stay_revealed(DOCK, &[]));
    }

    #[test]
    fn overlapping_window_hides() {
        assert!(!should_stay_revealed(DOCK, &[(RECT { left: 0, top: 0, right: 1000, bottom: 1000 }, false)]));
    }

    #[test]
    fn window_above_dock_does_not_hide() {
        assert!(should_stay_revealed(DOCK, &[(RECT { left: 0, top: 0, right: 1920, bottom: 980 }, false)]));
    }

    #[test]
    fn fullscreen_window_always_hides() {
        assert!(!should_stay_revealed(DOCK, &[(RECT { left: 0, top: 0, right: 10, bottom: 10 }, true)]));
    }

    #[test]
    fn each_monitor_finds_its_own_docks_icon() {
        let a = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let b = RECT { left: 1920, top: 0, right: 3840, bottom: 1080 };
        let icon_a = RECT { left: 900, top: 1000, right: 948, bottom: 1048 };
        let icon_b = RECT { left: 2820, top: 1000, right: 2868, bottom: 1048 };
        let layouts = vec![
            Layout { dock: 1, monitor: a, apps: vec![(vec![7], Some("app.exe".into()), "app".into(), icon_a)] },
            Layout { dock: 2, monitor: b, apps: vec![(vec![8], Some("app.exe".into()), "app".into(), icon_b)] },
        ];
        // A window of the app on monitor B goes into B's icon, matched by
        // executable, whichever dock published last.
        let found = find_icon(&layouts, 9, Some("app.exe"), b).unwrap();
        assert_eq!(found.rect, icon_b);
        assert_eq!(find_icon(&layouts, 7, None, a).unwrap().rect, icon_a);
        let elsewhere = RECT { left: -1920, top: 0, right: 0, bottom: 1080 };
        assert!(find_icon(&layouts, 7, None, elsewhere).is_none());
    }
}
