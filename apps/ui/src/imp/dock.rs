//! The Activities overview's dock: GNOME-dash-style row of app icons
//! along the bottom of the focused card, built fresh each time the
//! overview opens or rebuilds. This is the *in-overview* dash; the
//! opt-in always-visible/autohiding desktop dock (the `dock_mode`
//! setting) lives in `desktop_dock` and reuses this module's app model
//! (`build_dock_apps`) and pinned list so pins and running indicators
//! stay consistent across both surfaces.
//!
//! Two sources feed it:
//! - **Pinned apps**: GroveShell's own persisted list (see
//!   `dock_pins.rs`), seeded once from the real Windows taskbar's pinned
//!   shortcuts on first run and independent of it from then on — pinning
//!   or unpinning here never touches the real taskbar.
//! - **Running-but-unpinned apps**: one entry per distinct executable
//!   among currently-tracked windows that didn't already match a
//!   pinned shortcut, so nothing running is ever left off the dock.
//!
//! A click focuses (running — cycling through its windows on repeat
//! clicks, see `next_window`) or launches (pinned, not running) an
//! entry. Right-click offers pin/unpin and "open new window" for pinned
//! entries (see `show_context_menu`). Dragging a **pinned** entry
//! reorders the dock, or (dropped on a workspace card) launches it
//! assigned to that workspace (see `DockDrag`/`on_dock_drag_end`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use windows::core::{w, Interface, PCWSTR};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Storage::FileSystem::WIN32_FIND_DATAW;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER, IPersistFile, STGM_READ};
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, SetForegroundWindow, TrackPopupMenu,
    MF_STRING, TPM_LEFTALIGN, TPM_RETURNCMD, TPM_TOPALIGN,
};

use super::state::scaled;

/// 96-DPI dock layout metrics.
const DOCK_ICON_GAP: i32 = 20;
const DOCK_PADDING_X: i32 = 14;
const DOCK_PADDING_Y: i32 = 10;
/// Gap between the dock bar's bottom edge and the bottom of the card
/// margin reserved for it (see `CARD_MARGIN_BOTTOM` in `overview.rs`) —
/// small and GNOME-dash-like, sitting close to the screen's bottom edge
/// rather than floating in the middle of the reserved margin band.
const DOCK_MARGIN_BOTTOM: i32 = 8;
pub(crate) const DOCK_CORNER_RADIUS: i32 = 18;
const DOCK_RUNNING_DOT_RADIUS: i32 = 3;
/// Gap on each side of the divider between the pinned section (left)
/// and the running-but-unpinned section (right) — GNOME/macOS-dash-
/// style. Only inserted when both sections are non-empty.
const DOCK_DIVIDER_GAP: i32 = 10;
const DOCK_DIVIDER_WIDTH: i32 = 2;
/// Above this many open windows, an app's dock entry stops adding more
/// running-indicator dots — beyond a few, the dot row stops being
/// useful information and would otherwise grow the dock unboundedly.
pub(crate) const DOCK_MAX_RUNNING_DOTS: usize = 4;
pub(crate) const DOCK_RUNNING_DOT_GAP: i32 = 4;
/// Hard cap so a very cluttered taskbar/desktop can't turn the dock
/// into an unreadable strip spanning the whole card.
const DOCK_MAX_APPS: usize = 14;

/// One dock entry: a pinned shortcut, a running-but-unpinned app, or
/// both at once (a pinned app that's also currently running).
pub(crate) struct DockApp {
    pub(crate) name: String,
    pub(crate) icon: Option<std::rc::Rc<super::app_icons::AppIcon>>,
    /// The pinned shortcut's own path, `ShellExecute`-launched directly
    /// (letting Explorer's own shortcut resolution handle working
    /// directory, arguments, elevation prompts, and so on) — `None` for
    /// a running-but-unpinned entry, which can only ever be focused.
    pub(crate) launch_path: Option<PathBuf>,
    /// Currently-tracked windows for this app, if any; a click focuses
    /// the first one instead of launching when this is non-empty.
    pub(crate) windows: Vec<isize>,
}

pub(crate) fn count_badge(icon: D2D_RECT_F, count: usize, dpi: u32) -> Option<(D2D_RECT_F, String)> {
    if count <= 4 { return None; }
    let label = count.to_string();
    let height = scaled(16, dpi) as f32;
    let width = height + scaled(6, dpi) as f32 * (label.len() - 1) as f32;
    Some((D2D_RECT_F { left: icon.right - width, right: icon.right, top: icon.top, bottom: icon.top + height }, label))
}

pub(crate) fn paint_count(c: &mut impl groveshell_ui_kit::canvas::Canvas, icon: D2D_RECT_F, count: usize, dpi: u32) {
    use super::design::color;
    use windows::Win32::Foundation::COLORREF;
    use windows::Win32::Graphics::Gdi::{DT_CENTER, DT_SINGLELINE, DT_VCENTER};
    if let Some((r, text)) = count_badge(icon, count, dpi) {
        let r = round_rect(r);
        c.fill_round_rect(r, (r.bottom - r.top) / 2, COLORREF(color::accent()));
        c.set_text_color(COLORREF(color::accent_text()));
        c.set_font_size(11);
        c.text(r, &text, DT_CENTER | DT_SINGLELINE | DT_VCENTER);
    }
}

#[test]
fn badges_show_the_exact_count_above_the_dot_limit() {
    let icon = D2D_RECT_F { left: 0., top: 0., right: 48., bottom: 48. };
    assert!(count_badge(icon, 4, 96).is_none());
    assert_eq!(count_badge(icon, 12, 96).unwrap().1, "12");
}

/// How many of `apps` are pinned (left of the divider, GNOME/macOS-
/// dash-style) — `build_dock_apps` always places pinned entries first,
/// so this is just a count, not a search.
pub(crate) fn pinned_count(apps: &[DockApp]) -> usize {
    apps.iter().filter(|a| a.launch_path.is_some()).count()
}

/// The dock bar's left edge given a work area's horizontal span, the
/// bar's total content width, and a horizontal alignment — "left"/"right"
/// hug the work area's exact edge; any unrecognized alignment string
/// falls back to "center" rather than panicking, since `Config::validate()`
/// is the actual gate on invalid values and this function must stay total.
pub(crate) fn anchor_x(work_area_left: i32, work_area_right: i32, content_w: i32, alignment: &str) -> i32 {
    match alignment {
        "left" => work_area_left,
        "right" => (work_area_right - content_w).max(work_area_left),
        _ => (work_area_left + work_area_right) / 2 - content_w / 2,
    }
}

/// The page-local dock bar rect, each icon's slot within it, and (if
/// there's at least one pinned entry *and* at least one running-but-
/// unpinned entry) the vertical divider rect separating them —
/// horizontally centered under the focused card, sitting in the
/// bottom-margin gap `card_layout` already reserves for it. Self-
/// contained like `card_layout`, for the same reason: cheap to
/// recompute, and this module doesn't handle live display-topology
/// changes either. `pinned_count` must be the number of the first
/// `pinned_count` slots (by index) that are pinned entries — the rest
/// are running-unpinned, matching `pinned_count()`'s own contract.

/// The dash bar's height in physical pixels at the current icon size —
/// the one measurement `overview_layout` needs from the dock, kept here
/// so the two cannot drift apart. Same arithmetic as `dock_layout`'s
/// `bar_h`, which is the authority.
pub(crate) fn dash_height(dpi: u32) -> i32 {
    let (icon_size_cfg, _) = super::state::dock_config();
    scaled(icon_size_cfg, dpi) + scaled(DOCK_PADDING_Y, dpi) * 2
}

pub(crate) fn dock_layout(monitor: &str, pinned_count: usize, total_count: usize) -> (RECT, Vec<RECT>, Option<RECT>) {
    let (card_rect, _) = super::overview::card_layout(monitor);
    let dpi = super::monitors::monitor_dpi(monitor);
    // Reads the re-entrancy-safe mirror, never `STATE` directly — this is
    // called from deep inside code that may already hold `STATE`'s borrow
    // (e.g. `overview::on_overview_hover`), and re-borrowing it here
    // panicked every time the mouse moved over an open overview. See
    // `state::DOCK_ICON_SIZE`'s doc comment.
    let (icon_size_cfg, alignment) = super::state::dock_config();
    let icon_size = scaled(icon_size_cfg, dpi);
    let gap = scaled(DOCK_ICON_GAP, dpi);
    let pad_x = scaled(DOCK_PADDING_X, dpi);
    let pad_y = scaled(DOCK_PADDING_Y, dpi);
    let divider_gap = scaled(DOCK_DIVIDER_GAP, dpi);
    let divider_width = scaled(DOCK_DIVIDER_WIDTH, dpi);

    let count = total_count.max(1) as i32;
    let has_divider = pinned_count > 0 && pinned_count < total_count;
    let content_w = count * icon_size
        + (count - 1).max(0) * gap
        + if has_divider { divider_gap * 2 + divider_width } else { 0 };
    let bar_w = content_w + pad_x * 2;
    let bar_h = icon_size + pad_y * 2;

    let bar_left = anchor_x(card_rect.left, card_rect.right, bar_w, &alignment);
    // The dash sits where `overview_layout` puts it, not "below the card
    // plus a margin". The card is sized by that same layout, which
    // already reserves the dash's band underneath it — deriving the dash
    // from the card's bottom as well pushed it off the screen edge.
    let bar_bottom = super::overview::layout_input(monitor)
        .map(|input| {
            let l = super::overview_layout::layout_for_state(
                super::overview_layout::ControlsState::WindowPicker,
                &input,
            );
            l.dash.bottom.round() as i32 - scaled(DOCK_MARGIN_BOTTOM, dpi)
        })
        .unwrap_or(card_rect.bottom);
    let bar_top = bar_bottom - bar_h;

    let bar_rect = RECT {
        left: bar_left,
        top: bar_top,
        right: bar_left + bar_w,
        bottom: bar_bottom,
    };

    let mut slots = Vec::with_capacity(count as usize);
    let mut divider_rect = None;
    let mut x = bar_left + pad_x;
    for i in 0..count {
        if has_divider && i as usize == pinned_count {
            x += divider_gap;
            divider_rect = Some(RECT {
                left: x,
                top: bar_top + pad_y / 2,
                right: x + divider_width,
                bottom: bar_bottom - pad_y / 2,
            });
            x += divider_width + divider_gap;
        }
        slots.push(RECT {
            left: x,
            top: bar_top + pad_y,
            right: x + icon_size,
            bottom: bar_top + pad_y + icon_size,
        });
        x += icon_size + gap;
    }
    (bar_rect, slots, divider_rect)
}

/// Peak magnification of the overview dash icon directly under the
/// pointer — a touch gentler than the persistent dock's crest, since the
/// dash sits inside the busier overview.
/// How much of the desktop dock's magnification the dash uses: a little
/// less, so the default 1.65 comes out at its long-standing 1.5.
const DASH_SCALE_SHARE: f32 = 0.77;

/// The dash's peak magnification for the dock settings: flat when
/// magnification is off.
pub(crate) fn dash_max_scale(features: &groveshell_config::DockConfig) -> f32 {
    if features.magnification {
        1.0 + (features.magnification_amount - 1.0) * DASH_SCALE_SHARE
    } else {
        1.0
    }
}

/// A dock row's icons with the macOS-style wave applied, as the rects to
/// draw them at.
///
/// Each icon grows with a Gaussian falloff of its *resting* centre's
/// distance to `cursor_x`, peaking at `max_scale`, and stays square and
/// bottom-anchored so it rises out of the bar. Growth pushes the neighbours outward instead of being taken
/// out of them: no icon is ever drawn smaller than it rests, and every
/// gap (including the wider one around the pinned/running divider) keeps
/// its resting width. The row is then placed so the point under the
/// pointer stays under the pointer, which is what keeps the highlighted
/// and clicked icon the one the pointer is visibly on (see
/// [`row_index_at`]).
///
/// `progress` (0..1) eases the whole effect in and out; at 0, or with no
/// cursor, the result is the resting row. `slots` must be equal-sized
/// and in left-to-right order, as `dock_layout` returns them. Pure.
pub(crate) fn magnify_row(slots: &[RECT], cursor_x: Option<f32>, progress: f32, max_scale: f32) -> Vec<D2D_RECT_F> {
    let resting = |s: &RECT| D2D_RECT_F {
        left: s.left as f32,
        top: s.top as f32,
        right: s.right as f32,
        bottom: s.bottom as f32,
    };
    let progress = progress.clamp(0.0, 1.0);
    let (Some(cursor), false) = (cursor_x, progress == 0.0 || slots.is_empty()) else {
        return slots.iter().map(resting).collect();
    };

    let base = (slots[0].right - slots[0].left).max(1) as f32;
    let sigma = base * 1.3;
    let widths: Vec<f32> = slots
        .iter()
        .map(|s| {
            let centre = (s.left + s.right) as f32 / 2.0;
            let x = (cursor - centre) / sigma;
            let target = 1.0 + (max_scale - 1.0) * (-0.5 * x * x).exp();
            base * (1.0 + (target - 1.0) * progress)
        })
        .collect();
    let gaps: Vec<f32> = slots.windows(2).map(|p| (p[1].left - p[0].right) as f32).collect();

    // Left edges of the magnified row, relative to its own start.
    let mut lefts = Vec::with_capacity(slots.len());
    let mut x = 0.0;
    for (i, w) in widths.iter().enumerate() {
        lefts.push(x);
        x += w + gaps.get(i).copied().unwrap_or(0.0);
    }

    // Where the pointer's resting position lands in the magnified row:
    // proportionally inside an icon, one-to-one across a gap or past
    // either end. Continuous across every boundary, so the row never
    // jumps as the pointer moves.
    let n = slots.len();
    let first = slots[0].left as f32;
    let last = slots[n - 1].right as f32;
    let mapped = if cursor < first {
        cursor - first
    } else if cursor >= last {
        lefts[n - 1] + widths[n - 1] + (cursor - last)
    } else {
        let k = slots.iter().rposition(|s| s.left as f32 <= cursor).unwrap_or(0);
        let into = cursor - slots[k].left as f32;
        if into < base {
            lefts[k] + into / base * widths[k]
        } else {
            lefts[k] + widths[k] + (into - base)
        }
    };
    let origin = cursor - mapped;

    slots
        .iter()
        .zip(lefts.iter().zip(&widths))
        .map(|(s, (&left, &w))| D2D_RECT_F {
            left: origin + left,
            top: s.bottom as f32 - w,
            right: origin + left + w,
            bottom: s.bottom as f32,
        })
        .collect()
}

/// Which of a row's drawn icons the pointer at `x` is on: the icon it is
/// over, or across a gap whichever icon is nearer, so moving between two
/// icons hands the hover straight from one to the other instead of
/// dropping it. `None` past either end of the row.
pub(crate) fn row_index_at(rects: &[D2D_RECT_F], x: f32) -> Option<usize> {
    let (first, last) = (rects.first()?, rects.last()?);
    if x < first.left || x >= last.right {
        return None;
    }
    let i = rects.windows(2).position(|p| x < (p[0].right + p[1].left) / 2.0).unwrap_or(rects.len() - 1);
    Some(i)
}

/// How long the dash's wave takes to rise when the pointer arrives and to
/// settle when it leaves.
const DASH_WAVE_MS: u64 = super::design::motion::FAST_MS as u64;

/// The dash's wave magnification over time: where it is centred and how
/// far it has risen.
///
/// The centre outlives the pointer. When the pointer leaves, the wave
/// settles back around the spot it left from rather than snapping flat,
/// so leaving the dash looks like the reverse of arriving.
pub(crate) struct DockWave {
    cursor: Option<f32>,
    from: f32,
    to: f32,
    started: std::time::Instant,
}

impl DockWave {
    pub(crate) fn new() -> Self {
        Self { cursor: None, from: 0.0, to: 0.0, started: std::time::Instant::now() }
    }

    /// How far the wave has risen, 0..1, eased.
    pub(crate) fn progress(&self) -> f32 {
        let t = super::util::progress_dur(self.started, std::time::Duration::from_millis(DASH_WAVE_MS));
        self.from + (self.to - self.from) * super::util::ease_out(t) as f32
    }

    /// The x the wave is centred on, kept while it settles after the
    /// pointer has gone.
    pub(crate) fn cursor(&self) -> Option<f32> {
        self.cursor
    }

    /// Whether the wave is still rising or settling, so the caller keeps
    /// its animation timer running.
    pub(crate) fn is_easing(&self) -> bool {
        self.started.elapsed() < std::time::Duration::from_millis(DASH_WAVE_MS) && self.from != self.to
    }

    /// The pointer is at `x` over the dash, or (`None`) no longer over
    /// it. Returns whether anything visible changed.
    pub(crate) fn set_pointer(&mut self, x: Option<i32>) -> bool {
        match x {
            Some(x) => {
                let moved = self.cursor != Some(x as f32);
                self.cursor = Some(x as f32);
                self.retarget(1.0) || moved
            }
            None => self.retarget(0.0),
        }
    }

    /// Flat at once, with no settle: for a dash that is being rebuilt or
    /// closed.
    pub(crate) fn reset(&mut self) {
        *self = Self::new();
    }

    fn retarget(&mut self, to: f32) -> bool {
        if self.to == to {
            return false;
        }
        self.from = self.progress();
        self.to = to;
        self.started = std::time::Instant::now();
        true
    }
}

/// The dash as it is drawn right now: the bar, each icon's magnified
/// rect, the divider, and each icon's resting slot (where its
/// running dots sit vertically).
///
/// The bar grows with the wave so magnified icons never hang off its
/// ends. Every hit-test goes through [`dash_hit`] on this same value, so
/// what is highlighted and clicked is always what is drawn.
pub(crate) struct DashGeometry {
    pub(crate) bar: D2D_RECT_F,
    pub(crate) icons: Vec<D2D_RECT_F>,
    pub(crate) resting: Vec<RECT>,
    pub(crate) divider: Option<D2D_RECT_F>,
}

pub(crate) fn dash_geometry(monitor: &str, apps: &[DockApp], wave: &DockWave) -> DashGeometry {
    let pinned = pinned_count(apps);
    let (bar, resting, divider) = dock_layout(monitor, pinned, apps.len());
    let icons = magnify_row(&resting, wave.cursor(), wave.progress(), dash_max_scale(&super::state::dock_features()));
    let pad_x = scaled(DOCK_PADDING_X, super::monitors::monitor_dpi(monitor)) as f32;
    let mut bar = D2D_RECT_F { left: bar.left as f32, top: bar.top as f32, right: bar.right as f32, bottom: bar.bottom as f32 };
    if let (Some(first), Some(last)) = (icons.first(), icons.last()) {
        bar.left = bar.left.min(first.left - pad_x);
        bar.right = bar.right.max(last.right + pad_x);
    }
    // The divider stays centred in the gap it sits in, wherever the wave
    // has moved that gap to.
    let divider = divider.and_then(|d| {
        let (before, after) = (icons.get(pinned.checked_sub(1)?)?, icons.get(pinned)?);
        let half = (d.right - d.left) as f32 / 2.0;
        let centre = (before.right + after.left) / 2.0;
        Some(D2D_RECT_F { left: centre - half, top: d.top as f32, right: centre + half, bottom: d.bottom as f32 })
    });
    DashGeometry { bar, icons, resting, divider }
}

/// Whether `(x, y)` is over the dash at all: the bar, or the part of a
/// magnified icon that has risen above it. Leaving the bar's top edge
/// onto a risen icon must still count, or the icon would shrink back out
/// from under the pointer the moment it reached it.
pub(crate) fn dash_contains(geo: &DashGeometry, x: i32, y: i32) -> bool {
    let (x, y) = (x as f32, y as f32);
    let in_bar = x >= geo.bar.left && x < geo.bar.right && y >= geo.bar.top && y < geo.bar.bottom;
    in_bar || geo.icons.iter().any(|r| x >= r.left && x < r.right && y >= r.top && y < geo.bar.bottom)
}

/// The dash icon under `(x, y)`, if any — see [`row_index_at`] for how
/// the gaps between icons are shared out.
pub(crate) fn dash_hit(geo: &DashGeometry, x: i32, y: i32) -> Option<usize> {
    if !dash_contains(geo, x, y) {
        return None;
    }
    row_index_at(&geo.icons, x as f32)
}

/// An icon's rect converted for GDI, rounded to the nearest pixel.
pub(crate) fn round_rect(r: D2D_RECT_F) -> RECT {
    RECT { left: r.left.round() as i32, top: r.top.round() as i32, right: r.right.round() as i32, bottom: r.bottom.round() as i32 }
}

/// The rect an icon's running dots are centred under: the icon's drawn
/// span, at its resting slot's height. The dots follow their icon
/// sideways as the wave spreads the row, but stay on the bar.
pub(crate) fn dot_anchor(icon: D2D_RECT_F, resting: RECT) -> RECT {
    let drawn = round_rect(icon);
    RECT { left: drawn.left, right: drawn.right, ..resting }
}

/// Gap between a hovered icon and the ring drawn around it (96-DPI), so
/// the ring frames the art instead of cutting into icons that fill
/// their whole square.
const DOCK_RING_GAP: i32 = 3;

/// The hover ring's rect for an icon drawn at `icon`.
pub(crate) fn ring_rect(icon: D2D_RECT_F, dpi: u32) -> D2D_RECT_F {
    let gap = scaled(DOCK_RING_GAP, dpi) as f32;
    D2D_RECT_F { left: icon.left - gap, top: icon.top - gap, right: icon.right + gap, bottom: icon.bottom + gap }
}

/// Whether a dock entry should show a running-indicator dot beneath it.
pub(crate) fn dock_running_dot_radius(dpi: u32) -> i32 {
    scaled(DOCK_RUNNING_DOT_RADIUS, dpi)
}

/// Rects for up to `DOCK_MAX_RUNNING_DOTS` running-indicator dots
/// beneath `slot` (an icon's own rect), evenly spaced and centered
/// under the icon — GNOME/macOS-dash-style: one dot per open window,
/// capped so a very multi-windowed app doesn't grow the dock. Pure
/// (radius/gap supplied by the caller, already DPI-scaled) so it's
/// testable without a live monitor.
pub(crate) fn running_dot_rects(slot: RECT, window_count: usize, radius: i32, gap: i32) -> Vec<RECT> {
    running_dot_row((slot.left + slot.right) / 2, slot.bottom + radius + 2, window_count, radius, gap).collect()
}

/// Both docks share the count cap and spacing, but place the row at
/// different heights. Keep the desktop magnification path allocation-free.
pub(crate) fn running_dot_row(
    cx: i32,
    cy: i32,
    window_count: usize,
    radius: i32,
    gap: i32,
) -> impl Iterator<Item = RECT> {
    let n = window_count.min(DOCK_MAX_RUNNING_DOTS);
    let diameter = radius * 2;
    let total_w = n as i32 * diameter + (n as i32 - 1).max(0) * gap;
    let start_x = cx - total_w / 2;
    (0..n as i32).map(move |i| {
        let dx = start_x + i * (diameter + gap);
        RECT { left: dx, top: cy - radius, right: dx + diameter, bottom: cy + radius }
    })
}

thread_local! {
    /// GroveShell's own pinned-app list — the authoritative source for
    /// `build_dock_apps`'s pinned entries from now on (see
    /// `dock_pins.rs`'s module doc for why this isn't the real
    /// taskbar's pin folder anymore). Loaded once at startup via
    /// `init_pinned_list`.
    static PINNED_PATHS: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
}

/// Loads the persisted pinned list (seeding it from the real taskbar's
/// current pins if this is the first run — falling back to
/// `default_pins()` if the real taskbar has nothing pinned either, so a
/// fresh profile never starts with a genuinely empty dock) into
/// `PINNED_PATHS`. Must run once, at startup, before the first
/// `build_dock_apps` call.
pub(crate) fn init_pinned_list() {
    let Some(path) = super::dock_pins::pins_file_path() else { return };
    let pins = super::dock_pins::load_or_seed(&path, || {
        let taskbar = taskbar_pinned_shortcuts();
        if taskbar.is_empty() {
            default_pins()
        } else {
            taskbar
        }
    });
    PINNED_PATHS.with(|p| *p.borrow_mut() = pins);
}

/// Sensible defaults when there's nothing to seed the pinned list from
/// (a fresh profile with no real taskbar pins found): File Explorer, a
/// browser (Edge, since it ships with every Windows install), and
/// Windows Settings — each included only if it actually exists on this
/// machine, since a broken pin pointing at nothing would be worse than
/// an empty dock.
fn default_pins() -> Vec<PathBuf> {
    let windir = std::env::var_os("WINDIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let explorer = windir.join("explorer.exe");
    let settings = windir.join(r"ImmersiveControlPanel\SystemSettings.exe");
    let edge = ["ProgramFiles(x86)", "ProgramFiles"]
        .iter()
        .filter_map(|var| std::env::var_os(var).map(PathBuf::from))
        .map(|p| p.join(r"Microsoft\Edge\Application\msedge.exe"))
        .find(|p| p.exists());

    [Some(explorer), edge, Some(settings)]
        .into_iter()
        .flatten()
        .filter(|p| p.exists())
        .collect()
}

/// The current pinned list, in order — read by `build_dock_apps`.
pub(crate) fn pinned_paths() -> Vec<PathBuf> {
    PINNED_PATHS.with(|p| p.borrow().clone())
}

fn persist_pinned_paths(pins: &[PathBuf]) {
    if let Some(path) = super::dock_pins::pins_file_path() {
        super::dock_pins::save(&path, pins);
    }
}

/// Adds `path` to the end of the pinned list (a no-op if already
/// pinned) and persists it.
pub(crate) fn pin_app(path: PathBuf) {
    PINNED_PATHS.with(|p| {
        let mut pins = p.borrow_mut();
        if !pins.contains(&path) {
            pins.push(path);
            persist_pinned_paths(&pins);
        }
    });
}

/// Removes `path` from the pinned list, if present, and persists it.
pub(crate) fn unpin_app(path: &Path) {
    PINNED_PATHS.with(|p| {
        let mut pins = p.borrow_mut();
        if let Some(i) = pins.iter().position(|p| p == path) {
            pins.remove(i);
            persist_pinned_paths(&pins);
        }
    });
}

/// Resolves a `.lnk` shortcut's real target path via `IShellLinkW`,
/// rather than trying to match running windows against the shortcut
/// file itself — the target's executable name is what actually shows
/// up as a window's `exe_name`. If `lnk_path` isn't actually a `.lnk`
/// (e.g. one of `default_pins`'s raw `.exe` paths), it already *is* the
/// target — returned as-is rather than fed through `IShellLinkW`, which
/// only understands real shortcut files.
/// The executable name a pinned shortcut stands for, lowercased, used to
/// match the shortcut against live windows.
///
/// `GetPath` is the obvious source but it is empty for some system
/// shortcuts — File Explorer's pinned `.lnk` is the one that matters here:
/// it is a virtual/IDList shortcut with no filesystem target, so `GetPath`
/// yields nothing. Without a fallback the pin claims none of its windows,
/// and every Explorer window then lands in the running-but-unpinned
/// section as a *second* Explorer icon next to the pin.
///
/// The shortcut's icon location is the reliable second source: a
/// shortcut's icon almost always lives in the executable it launches
/// (`explorer.exe` for File Explorer), so its file stem is the exe name.
pub(crate) fn shortcut_exe_name(lnk_path: &Path) -> Option<String> {
    let from_target = resolve_shortcut_target(lnk_path)
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()));
    if let Some(exe) = from_target.filter(|e| e.ends_with(".exe")) {
        return Some(exe);
    }
    shortcut_icon_location(lnk_path)
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()))
        .filter(|e| e.ends_with(".exe"))
}

/// The path `IShellLinkW::GetIconLocation` reports for a shortcut, if any.
fn shortcut_icon_location(lnk_path: &Path) -> Option<PathBuf> {
    // SAFETY: same COM contract as `resolve_shortcut_target` — every call
    // is synchronous and its result consumed before returning.
    unsafe {
        let shell_link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let persist_file: IPersistFile = shell_link.cast().ok()?;
        let wide: Vec<u16> = lnk_path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        persist_file.Load(PCWSTR(wide.as_ptr()), STGM_READ).ok()?;

        let mut buf = [0u16; 260];
        let mut index: i32 = 0;
        shell_link.GetIconLocation(&mut buf, &mut index).ok()?;
        let len = buf.iter().position(|&c| c == 0).unwrap_or(0);
        (len > 0).then(|| PathBuf::from(String::from_utf16_lossy(&buf[..len])))
    }
}

fn resolve_shortcut_target(lnk_path: &Path) -> Option<PathBuf> {
    if !lnk_path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("lnk")) {
        return Some(lnk_path.to_path_buf());
    }
    // SAFETY: every call here is synchronous and its result fully
    // consumed before returning; no aliasing or lifetime hazards beyond
    // the ordinary COM contract already relied on elsewhere (volume
    // control uses the same pattern).
    unsafe {
        let shell_link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let persist_file: IPersistFile = shell_link.cast().ok()?;
        let wide: Vec<u16> = lnk_path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        persist_file.Load(PCWSTR(wide.as_ptr()), STGM_READ).ok()?;

        let mut buf = [0u16; 260];
        let mut find_data = WIN32_FIND_DATAW::default();
        shell_link.GetPath(&mut buf, &mut find_data, 0).ok()?;
        let len = buf.iter().position(|&c| c == 0).unwrap_or(0);
        (len > 0).then(|| PathBuf::from(String::from_utf16_lossy(&buf[..len])))
    }
}

fn taskbar_pinned_shortcuts() -> Vec<PathBuf> {
    let Some(appdata) = std::env::var_os("APPDATA") else {
        return Vec::new();
    };
    let dir = PathBuf::from(appdata).join(r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut shortcuts: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("lnk")))
        .collect();
    shortcuts.sort();
    shortcuts
}

/// Builds the dock's contents fresh: pinned shortcuts (in whatever
/// order the filesystem lists them — matching the real taskbar's exact
/// pin order isn't attempted, since that lives in an undocumented
/// registry blob) first, each annotated with any currently-tracked
/// windows that resolve to the same target executable, followed by one
/// entry per remaining running app that has no pinned shortcut at all.
/// `current` (in whatever order it comes, such as window stacking order)
/// rearranged to keep the order things first appeared in: those already
/// in `previous` stay in that order, newcomers follow in `current`'s
/// order, and what is no longer in `current` is dropped.
pub(crate) fn stable_order<T: PartialEq + Clone>(previous: &[T], current: &[T]) -> Vec<T> {
    let mut order: Vec<T> = previous.iter().filter(|p| current.contains(p)).cloned().collect();
    for c in current {
        if !order.contains(c) {
            order.push(c.clone());
        }
    }
    order
}

thread_local! {
    /// The order running apps (by group key) and windows first appeared
    /// in. Window stacking order changes with every click, and a dock
    /// following it would shuffle under the pointer.
    static APP_ORDER: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static WINDOW_ORDER: RefCell<Vec<isize>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn build_dock_apps(live: &[groveshell_window_model::WindowRecord]) -> Vec<DockApp> {
    // Windows in the order they first appeared, not stacking order.
    let hwnds: Vec<isize> = live.iter().map(|w| w.hwnd).collect();
    let window_order = WINDOW_ORDER.with(|o| {
        let order = stable_order(&o.borrow(), &hwnds);
        *o.borrow_mut() = order.clone();
        order
    });
    let mut live: Vec<&groveshell_window_model::WindowRecord> = live.iter().collect();
    live.sort_by_key(|w| window_order.iter().position(|&h| h == w.hwnd));
    let mut apps = Vec::new();
    let mut claimed = vec![false; live.len()];

    for lnk in pinned_paths() {
        if apps.len() >= DOCK_MAX_APPS {
            break;
        }
        let target_path = resolve_shortcut_target(&lnk);
        let target_exe = shortcut_exe_name(&lnk);
        let windows: Vec<isize> = match &target_exe {
            Some(exe) => live
                .iter()
                .enumerate()
                .filter_map(|(i, w)| {
                    let matches = !claimed[i]
                        && w.exe_name.as_deref().is_some_and(|e| e.to_lowercase() == *exe);
                    if matches {
                        claimed[i] = true;
                    }
                    matches.then_some(w.hwnd)
                })
                .collect(),
            None => Vec::new(),
        };
        // The shell renders a shortcut as its app, without the arrow
        // overlay, and resolves virtual shortcuts like File Explorer's
        // (whose target path is empty) on its own. The target is only a
        // fallback for a shortcut the shell cannot render.
        let icon = super::app_icons::for_path(&lnk)
            .or_else(|| target_path.as_deref().and_then(super::app_icons::for_path));
        apps.push(DockApp {
            icon,
            name: lnk.file_stem().unwrap_or_default().to_string_lossy().into_owned(),
            launch_path: Some(lnk),
            windows,
        });
    }

    // Remaining (unclaimed) windows, grouped by exe — one dock entry
    // per distinct running app that isn't already pinned.
    //
    // "App" is the exe for an ordinary window and the AppUserModelID for
    // a UWP frame, which all share one host process (see `app_identity`).
    let keys: Vec<Option<String>> = live
        .iter()
        .map(|w| super::app_identity::group_key(&w.class, w.exe_name.as_deref(), w.hwnd))
        .collect();
    // Running apps in the order they first appeared.
    let running: Vec<String> = keys
        .iter()
        .enumerate()
        .filter(|(i, _)| !claimed[*i])
        .filter_map(|(_, k)| k.clone())
        .fold(Vec::new(), |mut acc, k| {
            if !acc.contains(&k) {
                acc.push(k);
            }
            acc
        });
    let app_order = APP_ORDER.with(|o| {
        let order = stable_order(&o.borrow(), &running);
        *o.borrow_mut() = order.clone();
        order
    });
    for key in &app_order {
        if apps.len() >= DOCK_MAX_APPS {
            break;
        }
        let key = key.as_str();
        let Some(i) = (0..live.len()).find(|&i| !claimed[i] && keys[i].as_deref() == Some(key)) else {
            continue;
        };
        let window = live[i];
        let windows: Vec<isize> = live
            .iter()
            .enumerate()
            .filter(|(j, _)| !claimed[*j] && keys[*j].as_deref() == Some(key))
            .map(|(_, w)| w.hwnd)
            .collect();
        let icon = super::app_icons::for_window(window.hwnd, window.pid);
        apps.push(DockApp {
            icon,
            name: window.exe_name.as_deref().and_then(|exe| std::path::Path::new(exe).file_stem())
                .map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| window.title.clone()),
            launch_path: None,
            windows,
        });
    }

    apps
}

thread_local! {
    /// Last-focused window per dock entry, keyed by the entry's
    /// lowercased exe name (the same key `build_dock_apps` already uses
    /// to group windows into one entry, for both pinned and running-
    /// unpinned entries) — lets repeat clicks on a multi-window app
    /// cycle through its windows instead of always refocusing the
    /// first one. Cleared implicitly by just going stale (an exe key
    /// for an app that's no longer running simply never gets read
    /// again); no explicit eviction needed.
    static LAST_FOCUSED: RefCell<HashMap<String, isize>> = RefCell::new(HashMap::new());
}

/// The window to focus next in `windows`, given whichever one was last
/// focused (or `None` if this entry has never been clicked, or its
/// previously-focused window closed) — advances past `last_focused` and
/// wraps around; falls back to the first window if `last_focused` isn't
/// (or no longer is) in `windows`.
pub(crate) fn next_window(windows: &[isize], last_focused: Option<isize>) -> Option<isize> {
    if windows.is_empty() {
        return None;
    }
    let Some(last) = last_focused else {
        return Some(windows[0]);
    };
    match windows.iter().position(|&w| w == last) {
        Some(i) => Some(windows[(i + 1) % windows.len()]),
        None => Some(windows[0]),
    }
}

/// Whether clicking an app with `window_count` windows shows the window
/// picker rather than going straight to a window.
pub(crate) fn wants_picker(window_count: usize, picker_enabled: bool) -> bool {
    picker_enabled && window_count >= 2
}

/// The picker's windows in the order it shows them: those on the current
/// workspace first, then the rest, each in `windows`' own order and
/// labelled with its workspace. `info` gives a window's (is it on the
/// current workspace, its workspace label), or `None` for a window that
/// has closed, which is left out.
pub(crate) fn picker_order(
    windows: &[isize],
    info: impl Fn(isize) -> Option<(bool, String)>,
) -> Vec<(isize, Option<String>)> {
    let known: Vec<(isize, bool, String)> =
        windows.iter().filter_map(|&h| info(h).map(|(current, label)| (h, current, label))).collect();
    let here = known.iter().filter(|(_, current, _)| *current).map(|(h, _, _)| (*h, None));
    let elsewhere = known.iter().filter(|(_, current, _)| !*current).map(|(h, _, label)| (*h, Some(label.clone())));
    here.chain(elsewhere).collect()
}

/// `picker_order`'s windows as the popover shows them, each with its
/// title and `icon`.
pub(crate) fn picker_items(
    windows: &[isize],
    icon: Option<std::rc::Rc<super::app_icons::AppIcon>>,
) -> Vec<super::dock_popover::PickerItem> {
    // Read under one borrow, then decided outside it.
    let places: HashMap<isize, (bool, String)> = super::state::STATE.with(|s| {
        let state = s.borrow();
        let Some(st) = state.as_ref() else { return HashMap::new() };
        windows
            .iter()
            .filter_map(|&h| {
                let monitor = st.workspaces.monitor_of_window(h)?;
                let tracker = st.workspaces.get(&monitor)?;
                let index = tracker.index_of(tracker.workspace_of(h)?)?;
                Some((h, (index == tracker.current_index(), format!("Workspace {}", index + 1))))
            })
            .collect()
    });
    let info = |h: isize| {
        // SAFETY: a plain query on a handle that may have closed.
        if !unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(HWND(h as *mut c_void)) }.as_bool() {
            return None;
        }
        // A window the workspaces do not track is wherever the user is.
        Some(places.get(&h).cloned().unwrap_or((true, String::new())))
    };
    picker_order(windows, info)
        .into_iter()
        .map(|(hwnd, workspace_label)| super::dock_popover::PickerItem {
            hwnd,
            // SAFETY: query only. The picker refreshes this if the state changes.
            minimized: unsafe { windows::Win32::UI::WindowsAndMessaging::IsIconic(HWND(hwnd as _)).as_bool() },
            title: groveshell_window_model::describe(hwnd).map(|w| w.title).unwrap_or_default(),
            workspace_label,
            icon: icon.clone(),
        })
        .collect()
}

/// The key `LAST_FOCUSED` files a window under: its app's lowercased exe.
fn focus_key(hwnd: isize) -> String {
    groveshell_window_model::describe(hwnd).and_then(|w| w.exe_name).map(|e| e.to_lowercase()).unwrap_or_default()
}

/// A dock entry's identity for its bounces: its pinned shortcut, or
/// for a running-but-unpinned app, its executable.
pub(crate) fn bounce_key(app: &DockApp) -> String {
    match (&app.launch_path, app.windows.first()) {
        (Some(path), _) => path.to_string_lossy().to_lowercase(),
        (None, Some(&hwnd)) => focus_key(hwnd),
        (None, None) => String::new(),
    }
}

/// Records `hwnd` as its app's last-focused window, so cycling carries on
/// from it.
pub(crate) fn remember_focus(hwnd: isize) {
    let key = focus_key(hwnd);
    LAST_FOCUSED.with(|m| {
        m.borrow_mut().insert(key, hwnd);
    });
}

/// The window `windows`' app last had focused through the dock.
pub(crate) fn last_focused(windows: &[isize]) -> Option<isize> {
    let key = windows.first().map(|&h| focus_key(h)).unwrap_or_default();
    LAST_FOCUSED.with(|m| m.borrow().get(&key).copied())
}

/// What a click on a desktop dock icon does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ClickAction {
    Focus(isize),
    Minimize(isize),
    Picker,
    Cycle(isize),
    Launch,
}

/// Decides a click on an app with `windows`, given the foreground window,
/// the app's last-focused one, and the picker and click-to-minimize
/// switches. Clicking the app already in front minimizes it when it has
/// one window, or when the picker is off; with several windows and the
/// picker on, the picker opens instead.
pub(crate) fn click_action(
    windows: &[isize],
    foreground: Option<isize>,
    last: Option<isize>,
    picker: bool,
    minimize_focused: bool,
) -> ClickAction {
    let Some(&first) = windows.first() else { return ClickAction::Launch };
    let focused = foreground.filter(|f| windows.contains(f));
    if windows.len() >= 2 && picker {
        return ClickAction::Picker;
    }
    if let (Some(f), true) = (focused, minimize_focused) {
        return ClickAction::Minimize(f);
    }
    if windows.len() == 1 {
        return ClickAction::Focus(first);
    }
    ClickAction::Cycle(next_window(windows, last).unwrap_or(first))
}

/// The dock position Super plus key `vk` picks: 1 to 9 are the first to
/// ninth apps.
pub(crate) fn hotkey_index(vk: u32) -> Option<usize> {
    (0x31..=0x39).contains(&vk).then(|| (vk - 0x31) as usize)
}

/// What Super+N does to its app.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum HotkeyAction {
    Focus(isize),
    Minimize(isize),
    Launch(PathBuf),
}

/// Decides Super+N for `app` (`None` when the dock has no app there),
/// taskbar style: an app not in front comes forward at its last-focused
/// window; one in front moves on to its next window, or minimizes if it
/// has only the one; one with no windows launches.
pub(crate) fn hotkey_action(app: Option<&DockApp>, foreground: Option<isize>, last: Option<isize>) -> Option<HotkeyAction> {
    let app = app?;
    if app.windows.is_empty() {
        return app.launch_path.clone().map(HotkeyAction::Launch);
    }
    match foreground.filter(|f| app.windows.contains(f)) {
        Some(f) if app.windows.len() == 1 => Some(HotkeyAction::Minimize(f)),
        Some(f) => next_window(&app.windows, Some(f)).map(HotkeyAction::Focus),
        None => {
            let back = last.filter(|l| app.windows.contains(l)).unwrap_or(app.windows[0]);
            Some(HotkeyAction::Focus(back))
        }
    }
}

/// Whether Super+N stays out of the way of the window in front: a
/// full-screen app (a game, a video) keeps its keys. The desktop and the
/// shell's own surfaces cover the screen too, and do not count.
pub(crate) fn hotkey_blocked(fullscreen: bool, class: &str) -> bool {
    fullscreen && !matches!(class, "Progman" | "WorkerW") && !class.starts_with("GroveShell")
}

/// Super+N for dock position `index`, from the dock as it stands now.
pub(crate) fn run_dock_hotkey(index: usize) {
    // SAFETY: plain queries.
    let foreground = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
    let mut screen = RECT::default();
    let mut info = windows::Win32::Graphics::Gdi::MONITORINFO {
        cbSize: std::mem::size_of::<windows::Win32::Graphics::Gdi::MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: plain queries into live locals.
    let fullscreen = unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetWindowRect(foreground, &mut screen).is_ok()
            && windows::Win32::Graphics::Gdi::GetMonitorInfoW(
                windows::Win32::Graphics::Gdi::MonitorFromWindow(
                    foreground,
                    windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST,
                ),
                &mut info,
            )
            .as_bool()
            && super::last_seen::is_fullscreen(screen, info.rcMonitor)
    };
    let mut class = [0u16; 64];
    // SAFETY: a plain query into a live local.
    let len = unsafe { windows::Win32::UI::WindowsAndMessaging::GetClassNameW(foreground, &mut class) } as usize;
    if hotkey_blocked(fullscreen, &String::from_utf16_lossy(&class[..len])) {
        return;
    }
    let live = super::workspaces::for_dock(groveshell_window_model::snapshot());
    let apps = build_dock_apps(&live);
    let app = apps.get(index);
    let last = app.and_then(|a| last_focused(&a.windows));
    let local = super::monitors::monitor_key_of_window(foreground) == super::monitors::monitor_under_cursor();
    let Some(action) = hotkey_action(app, local.then_some(foreground.0 as isize), last) else { return };
    // With Activities open, a window is reached through it, as from the dash.
    let dash = super::monitors::monitors_sorted_by_x()
        .into_iter()
        .find(|m| super::overview::progress(&m.device_name) > 0.0)
        .map(|m| m.device_name);
    match action {
        HotkeyAction::Focus(hwnd) => focus_window_from_dock(hwnd, dash.as_deref()),
        HotkeyAction::Minimize(hwnd) => super::genie::minimize_from_dock(hwnd),
        HotkeyAction::Launch(path) => {
            super::dock_bounce::start_launch(path.to_string_lossy().to_lowercase());
            launch_new_instance(&path);
            if let Some(monitor) = dash {
                super::overview::close_overview_for_launch(&monitor);
            }
        }
    }
}

thread_local! {
    static NAVIGATION: std::cell::Cell<Option<(HWND, std::time::Instant)>> = const { std::cell::Cell::new(None) };
}

/// Only draw the cue after the target is unparked, restored and uncovered.
pub(crate) fn finish_navigation(handle: HWND) {
    if let Some((target, started)) = NAVIGATION.with(|n| n.get()) {
        if target == handle {
            NAVIGATION.with(|n| n.set(None));
            if started.elapsed() < std::time::Duration::from_secs(3) {
                super::genie::ping(handle);
            }
        }
    }
}

const DOCK_SLIDE_MS: u32 = 240;

#[derive(Debug, PartialEq, Eq)]
enum Route { Direct, Switch, Slide, Overview }

fn navigation(page: usize, current: usize, remote: bool, overview_live: bool, animate: bool) -> (Route, bool) {
    let route = if overview_live {
        Route::Overview
    } else if page == current {
        Route::Direct
    } else if animate {
        Route::Slide
    } else {
        Route::Switch
    };
    (route, animate && (remote || page != current))
}

/// Focuses a window chosen from a dock. From the dash (`dash_monitor`
/// set) the overview switches to its workspace if need be and closes
/// onto it, as a search result does; from the desktop dock its
/// workspace comes into view and it is restored and brought forward.
pub(crate) fn focus_window_from_dock(hwnd: isize, dash_monitor: Option<&str>) {
    let handle = HWND(hwnd as *mut c_void);
    // SAFETY: a plain query on a handle that may have closed.
    if !unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(handle) }.as_bool() {
        return;
    }
    remember_focus(hwnd);
    NAVIGATION.with(|n| n.set(None));
    let source = dash_monitor.map(str::to_owned).or_else(super::monitors::monitor_under_cursor);
    let route = super::state::STATE.with(|s| {
        let state = s.borrow();
        let st = state.as_ref()?;
        let monitor = st.workspaces.monitor_of_window(hwnd)?;
        let tracker = st.workspaces.get(&monitor)?;
        let page = tracker.index_of(tracker.workspace_of(hwnd)?)?;
        let overview = st.overviews.get(&monitor);
        let live = overview.is_some_and(|ov| matches!(ov.mode, super::overview::OverviewMode::Live { .. }));
        let remote = source.as_deref().is_some_and(|m| m != monitor);
        let animate = overview.is_some() && super::design::motion::effective_ms(DOCK_SLIDE_MS) > 0;
        let (route, ping) = navigation(page, tracker.current_index(), remote, live, animate);
        Some((monitor, page, route, ping))
    });
    if let Some((monitor, page, route, ping)) = route {
        if ping {
            NAVIGATION.with(|n| n.set(Some((handle, std::time::Instant::now()))));
        }
        if let Some(origin) = dash_monitor.filter(|m| *m != monitor) {
            super::overview::close_overview_for_launch(origin);
        }
        match route {
            Route::Overview => {
                super::overview::focus_window_from_search(&monitor, handle);
                return;
            }
            Route::Slide => {
                super::overview::open_overview_at(&monitor, 0.0);
                super::overview::set_close_on_carousel_land(&monitor, true);
                super::overview::snap_carousel_over(&monitor, page, Some(handle), DOCK_SLIDE_MS);
                return;
            }
            Route::Switch => super::workspaces::commit_workspace_switch(&monitor, page),
            Route::Direct => {}
        }
    } else if let Some(monitor) = dash_monitor {
        super::overview::focus_window_from_search(monitor, handle);
        return;
    }
    let bring_forward = move || {
        super::util::raise_and_activate(handle);
        finish_navigation(handle);
    };
    // A minimized window comes out of its icon first.
    // SAFETY: a plain query.
    if unsafe { windows::Win32::UI::WindowsAndMessaging::IsIconic(handle) }.as_bool() {
        if let Err(now) = super::genie::restore_from_dock(hwnd, Box::new(bring_forward)) {
            now();
        }
    } else {
        bring_forward();
    }
}

/// How many windows the dash entry at `index` has.
fn dash_window_count(monitor: &str, index: usize) -> usize {
    super::state::STATE.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|st| st.overviews.get(monitor))
            .and_then(|ov| ov.dock_apps.get(index))
            .map_or(0, |app| app.windows.len())
    })
}

/// The screen rect of a window's client area, the work area of its
/// monitor, and its DPI.
pub(crate) fn screen_context(hwnd: HWND) -> (RECT, RECT, u32) {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
    let mut origin = windows::Win32::Foundation::POINT::default();
    let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: plain queries into live locals.
    let dpi = unsafe {
        let _ = windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut origin);
        let _ = GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info);
        windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd).max(96)
    };
    (RECT { left: origin.x, top: origin.y, right: origin.x, bottom: origin.y }, info.rcWork, dpi)
}

/// `rect` moved from window-local to screen coordinates.
pub(crate) fn to_screen(rect: D2D_RECT_F, origin: RECT) -> RECT {
    RECT {
        left: origin.left + rect.left.round() as i32,
        top: origin.top + rect.top.round() as i32,
        right: origin.left + rect.right.round() as i32,
        bottom: origin.top + rect.bottom.round() as i32,
    }
}

/// The dash entry at `index` on screen: its icon's rect, the work area,
/// and the DPI.
fn dash_anchor(monitor: &str, index: usize) -> Option<(RECT, RECT, u32)> {
    let (overview_hwnd, icon_rect) = super::state::STATE.with(|s| {
        let state = s.borrow();
        let ov = state.as_ref()?.overviews.get(monitor)?;
        let geo = dash_geometry(monitor, &ov.dock_apps, &ov.dock_wave);
        Some((ov.hwnd, *geo.icons.get(index)?))
    })?;
    let (origin, work, dpi) = screen_context(overview_hwnd);
    Some((to_screen(icon_rect, origin), work, super::monitors::overview_dpi(dpi)))
}

/// Opens the window picker above the dash entry at `index`.
pub(crate) fn open_dash_picker(monitor: &str, index: usize, by_hover: bool) {
    let found = super::state::STATE.with(|s| {
        let state = s.borrow();
        let app = state.as_ref()?.overviews.get(monitor)?.dock_apps.get(index)?;
        Some((app.windows.clone(), app.icon.clone()))
    });
    let Some((windows, icon)) = found else { return };
    let items = picker_items(&windows, icon);
    let Some((icon_rect, work, dpi)) = dash_anchor(monitor, index) else { return };
    if items.len() < 2 {
        return;
    }
    super::dock_popover::open(
        super::dock_popover::PopoverAnchor::Dash { monitor: monitor.to_string() },
        icon_rect,
        work,
        dpi,
        super::dock_popover::PopoverContent::Windows(items),
        by_hover,
    );
}

/// Opens File Explorer's folder stack above `icon` (screen coordinates).
pub(crate) fn open_explorer_stack(anchor: super::dock_popover::PopoverAnchor, icon: RECT, work: RECT, dpi: u32) {
    let items = super::quick_access::cached_folders();
    if items.is_empty() {
        return;
    }
    super::dock_popover::open(
        anchor,
        icon,
        work,
        dpi,
        super::dock_popover::PopoverContent::Stack { kind: super::dock_popover::StackKind::Explorer, items },
        false,
    );
}

/// A click on a dock icon that is File Explorer, with its stack switched
/// on. A click opens the stack at once, and another click on the icon
/// folds it away; `false` means the click was the second of a double
/// click, which folds the stack and leaves the caller to treat it as an
/// ordinary click on Explorer.
pub(crate) fn explorer_stack_click(
    anchor: super::dock_popover::PopoverAnchor,
    icon: RECT,
    work: RECT,
    dpi: u32,
) -> bool {
    let showing = super::dock_popover::is_showing_stack(&anchor, super::dock_popover::StackKind::Explorer);
    if super::quick_access::is_double_click() {
        if showing {
            super::dock_popover::close();
        }
        return false;
    }
    if showing {
        super::dock_popover::close();
    } else {
        open_explorer_stack(anchor, icon, work, dpi);
    }
    true
}

/// The window a scroll of `delta` over an app's icon moves to: the next
/// one for a scroll down, the previous for a scroll up, wrapping, from
/// `current` (the app's last-focused window). From a window not in the
/// list, the first.
pub(crate) fn wheel_target(windows: &[isize], current: Option<isize>, delta: i32) -> Option<isize> {
    if windows.is_empty() {
        return None;
    }
    let Some(i) = current.and_then(|c| windows.iter().position(|&w| w == c)) else {
        return Some(windows[0]);
    };
    let n = windows.len();
    Some(if delta < 0 { windows[(i + 1) % n] } else { windows[(i + n - 1) % n] })
}

/// Whole notches in `acc` after adding `delta`, signed, leaving the
/// remainder: a precision touchpad sends a notch in many small parts.
pub(crate) fn wheel_steps(acc: &mut i32, delta: i32) -> i32 {
    *acc += delta;
    let steps = *acc / 120;
    *acc -= steps * 120;
    steps
}

thread_local! {
    static WHEEL_ACC: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
}

/// A scroll of `delta` over an app with `windows`: moves to its next or
/// previous window, one per notch.
pub(crate) fn scroll_app(windows: &[isize], delta: i32, dash_monitor: Option<&str>) -> bool {
    if !super::state::dock_features().scroll_cycles_windows || windows.is_empty() {
        return false;
    }
    let steps = WHEEL_ACC.with(|a| {
        let mut acc = a.get();
        let steps = wheel_steps(&mut acc, delta);
        a.set(acc);
        steps
    });
    let key = focus_key(windows[0]);
    let mut current = LAST_FOCUSED.with(|m| m.borrow().get(&key).copied());
    for _ in 0..steps.unsigned_abs() {
        current = wheel_target(windows, current, steps.signum() * 120);
    }
    if let (Some(target), true) = (current, steps != 0) {
        focus_window_from_dock(target, dash_monitor);
    }
    true
}

/// A scroll of `delta` at window-local `(x, y)` in the overview: over a
/// dash icon, moves through that app's windows. Whether it was taken.
pub(crate) fn on_dash_wheel(monitor: &str, x: i32, y: i32, delta: i32) -> bool {
    let windows = super::state::STATE.with(|s| {
        let state = s.borrow();
        let ov = state.as_ref()?.overviews.get(monitor)?;
        let geo = dash_geometry(monitor, &ov.dock_apps, &ov.dock_wave);
        Some(ov.dock_apps.get(dash_hit(&geo, x, y)?)?.windows.clone())
    });
    windows.is_some_and(|w| scroll_app(&w, delta, Some(monitor)))
}

/// The pointer moved over the overview at `(x, y)`: resting on a dash
/// icon with several windows opens its picker, moving off forgets it.
pub(crate) fn on_dash_hover(monitor: &str, x: i32, y: i32) {
    let features = super::state::dock_features();
    let anchor = super::dock_popover::PopoverAnchor::Dash { monitor: monitor.to_string() };
    if !(features.window_picker && features.picker_on_hover) {
        return;
    }
    let hit = super::state::STATE.with(|s| {
        let state = s.borrow();
        let ov = state.as_ref()?.overviews.get(monitor)?;
        if !matches!(ov.mode, super::overview::OverviewMode::Live { .. }) {
            return None;
        }
        let geo = dash_geometry(monitor, &ov.dock_apps, &ov.dock_wave);
        let index = dash_hit(&geo, x, y)?;
        Some((index, ov.dock_apps.get(index)?.windows.len()))
    });
    match hit {
        Some((index, count)) if count >= 2 => {
            let monitor = monitor.to_string();
            super::dock_popover::schedule_hover(
                anchor,
                index,
                Box::new(move || open_dash_picker(&monitor, index, true)),
            );
        }
        _ => super::dock_popover::cancel_hover(&anchor),
    }
}

/// Activates the dock entry at `index`: focuses its next tracked
/// window (cycling past whichever one was last focused, if any —
/// switching that window's workspace into view first, same as clicking
/// a search result) if it has one, otherwise launches its pinned
/// shortcut. No-op if the index is stale (dock rebuilt or overview
/// closed between hover and click) or the entry somehow has neither.
pub(crate) fn activate_dock_app(monitor: &str, index: usize) {
    let explorer = super::state::dock_features().explorer_stack
        && super::state::STATE.with(|s| {
            s.borrow()
                .as_ref()
                .and_then(|st| st.overviews.get(monitor))
                .and_then(|ov| ov.dock_apps.get(index))
                .is_some_and(super::quick_access::is_explorer)
        });
    if explorer {
        if let Some((icon, work, dpi)) = dash_anchor(monitor, index) {
            let anchor = super::dock_popover::PopoverAnchor::Dash { monitor: monitor.to_string() };
            if explorer_stack_click(anchor, icon, work, dpi) {
                return;
            }
        }
    }
    if wants_picker(dash_window_count(monitor, index), super::state::dock_features().window_picker) {
        open_dash_picker(monitor, index, false);
        return;
    }
    let target = super::state::STATE.with(|s| {
        let state = s.borrow();
        let st = state.as_ref()?;
        let ov = st.overviews.get(monitor)?;
        let app = ov.dock_apps.get(index)?;
        if !app.windows.is_empty() {
            let exe_key = app
                .windows
                .first()
                .and_then(|&hwnd| groveshell_window_model::describe(hwnd))
                .and_then(|w| w.exe_name)
                .map(|e| e.to_lowercase())
                .unwrap_or_default();
            let last = LAST_FOCUSED.with(|m| m.borrow().get(&exe_key).copied());
            let hwnd = next_window(&app.windows, last).unwrap();
            LAST_FOCUSED.with(|m| {
                m.borrow_mut().insert(exe_key, hwnd);
            });
            Some(HotkeyAction::Focus(hwnd))
        } else {
            app.launch_path.clone().map(HotkeyAction::Launch)
        }
    });
    match target {
        Some(HotkeyAction::Focus(hwnd)) => focus_window_from_dock(hwnd, Some(monitor)),
        Some(HotkeyAction::Launch(path)) => {
            launch_new_instance(&path);
            super::overview::close_overview_for_launch(monitor);
        }
        _ => {}
    }
}

/// Starts another instance of the app pinned as `launch_path`, the way
/// "Open new window" and a middle-click do.
pub(crate) fn launch_new_instance(launch_path: &Path) {
    super::pending_launch::open(launch_path, None, false, super::pending_launch::cursor_target());
}

/// A middle-click at window-local `(x, y)` in the overview: over a pinned
/// dash icon, opens a new window of it and closes the overview.
pub(crate) fn on_dash_middle_click(monitor: &str, x: i32, y: i32) {
    if !super::state::dock_features().middle_click_new_window {
        return;
    }
    let path = super::state::STATE.with(|s| {
        let state = s.borrow();
        let ov = state.as_ref()?.overviews.get(monitor)?;
        let geo = dash_geometry(monitor, &ov.dock_apps, &ov.dock_wave);
        ov.dock_apps.get(dash_hit(&geo, x, y)?)?.launch_path.clone()
    });
    if let Some(path) = path {
        launch_new_instance(&path);
        super::overview::close_overview_for_launch(monitor);
    }
}

const MENU_ID_UNPIN: u32 = 1;
const MENU_ID_PIN: u32 = 2;
const MENU_ID_OPEN_NEW_WINDOW: u32 = 3;

/// Shows the right-click context menu for the dock entry at `index`
/// (already resolved by the caller via `dock_layout`'s slot hit-test),
/// then performs whichever action was chosen. A running-but-unpinned
/// entry (no `launch_path`) gets no menu at all — right-clicking it is
/// a no-op, matching today's behavior — since there's no shortcut to
/// pin or relaunch from a bare running-window entry.
pub(crate) fn show_context_menu(monitor: &str, overview_hwnd: HWND, index: usize) {
    let Some(app_launch_path) = super::state::STATE.with(|s| {
        let state = s.borrow();
        let ov = state.as_ref()?.overviews.get(monitor)?;
        ov.dock_apps.get(index)?.launch_path.clone()
    }) else {
        tracing::info!(index, "show_context_menu: entry has no launch_path (running-unpinned), no menu");
        return;
    };
    tracing::info!(path = ?app_launch_path, "show_context_menu: building menu");

    // SAFETY: every call here is a standard, synchronous Win32 popup-menu
    // sequence; `menu` is destroyed before returning on every path.
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let is_pinned = pinned_paths().contains(&app_launch_path);
        let pin_label = if is_pinned { w!("Unpin from dock") } else { w!("Pin to dock") };
        let pin_id = if is_pinned { MENU_ID_UNPIN } else { MENU_ID_PIN };
        let _ = AppendMenuW(menu, MF_STRING, pin_id as usize, pin_label);
        let _ = AppendMenuW(menu, MF_STRING, MENU_ID_OPEN_NEW_WINDOW as usize, w!("Open new window"));

        let mut point = windows::Win32::Foundation::POINT::default();
        let _ = GetCursorPos(&mut point);
        let _ = SetForegroundWindow(overview_hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN,
            point.x,
            point.y,
            0,
            overview_hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
        tracing::info!(cmd = cmd.0, "show_context_menu: TrackPopupMenu returned");

        match cmd.0 as u32 {
            MENU_ID_UNPIN => unpin_app(&app_launch_path),
            MENU_ID_PIN => pin_app(app_launch_path),
            MENU_ID_OPEN_NEW_WINDOW => launch_new_instance(&app_launch_path),
            _ => {}
        }
    }
    super::overview::rebuild_open_overview_pages(monitor);
}

/// An in-progress drag of a **pinned** dock icon — either reordering it
/// within the dock, or dragging it out onto a workspace card to open a
/// new instance there. Which of the two happens is decided purely by
/// where the pointer releases (see `on_dock_drag_end`), not by anything
/// decided at drag-start.
pub(crate) struct DockDrag {
    pub(crate) start_x: i32,
    pub(crate) start_y: i32,
    pub(crate) cur_x: i32,
    pub(crate) cur_y: i32,
    pub(crate) max_delta: i32,
    /// This pin's index among `pinned_paths()` at drag-start (stable for
    /// the duration of one drag — the pinned list isn't rebuilt mid-drag).
    pub(crate) from_index: usize,
    /// Ghost icon to draw at the cursor while dragging.
    pub(crate) icon: Option<std::rc::Rc<super::app_icons::AppIcon>>,
}

/// Ends a drag that moved past the click threshold (the caller already
/// handled the below-threshold "was actually just a click" case, same
/// as `WindowDrag`/`CarouselDrag`'s own end handlers do). Reorders if
/// dropped within the dock bar; launches assigned to a workspace if
/// dropped on a card; cancels (no-op) otherwise.
pub(crate) fn on_dock_drag_end(monitor: &str, drag: DockDrag, x: i32, y: i32) {
    let pins = pinned_paths();
    // `dock_layout` must be called with the *total* displayed entry
    // count (pinned + running-unpinned), exactly like every other
    // hit-test in this file (`on_overview_click`, `on_overview_hover`)
    // — using only `pins.len()` would compute a narrower bar than what's
    // actually on screen (running-unpinned entries widen it), shifting
    // every slot's x position and silently breaking this hit-test.
    let total_count = super::state::STATE.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|st| st.overviews.get(monitor))
            .map(|ov| ov.dock_apps.len())
    });
    let Some(total_count) = total_count else { return };
    let (bar_rect, slots, _divider) = dock_layout(monitor, pins.len(), total_count.max(1));
    if x >= bar_rect.left && x < bar_rect.right && y >= bar_rect.top && y < bar_rect.bottom {
        // Reorder: target index is whichever *pinned* slot's center is
        // closest to the drop point — only the first `pins.len()` slots
        // are pinned entries (`build_dock_apps` always places pinned
        // entries first), so running-unpinned slots (if any) are never
        // eligible reorder targets.
        let target = slots
            .iter()
            .take(pins.len())
            .enumerate()
            .min_by_key(|(_, r)| ((r.left + r.right) / 2 - x).abs())
            .map(|(i, _)| i)
            .unwrap_or(drag.from_index);
        let reordered = super::dock_pins::reorder(&pins, drag.from_index, target);
        PINNED_PATHS.with(|p| *p.borrow_mut() = reordered.clone());
        persist_pinned_paths(&reordered);
        super::overview::rebuild_open_overview_pages(monitor);
        return;
    }

    let (card_rect, pitch) = super::overview::card_layout(monitor);
    let carousel_offset = super::state::STATE.with(|s| {
        s.borrow().as_ref().and_then(|st| st.overviews.get(monitor)).map(|ov| ov.carousel.value())
    });
    let Some(carousel_offset) = carousel_offset else { return };
    if y < card_rect.top || y >= card_rect.bottom {
        return; // Released outside any card — cancel.
    }
    let card_center_x = (card_rect.left + card_rect.right) / 2;
    let approx_offset = carousel_offset + (x - card_center_x) as f64 / pitch as f64;
    let max_page = super::state::STATE
        .with(|s| {
            s.borrow()
                .as_ref()
                .and_then(|st| st.workspaces.get(monitor))
                .map(|t| t.workspace_ids().len())
        })
        .unwrap_or(0)
        .saturating_sub(1);
    let target_page = approx_offset.round().clamp(0.0, max_page as f64) as usize;
    if (approx_offset - target_page as f64).abs() > 0.5 {
        return; // Not confidently over any specific card — cancel.
    }

    let Some(launch_path) = pins.get(drag.from_index).cloned() else { return };
    super::pending_launch::open(&launch_path, None, false, Some((monitor.to_string(), target_page)));
    super::overview::close_overview_for_launch(monitor);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dock_routes_to_the_owning_display_and_only_pings_on_travel() {
        assert_eq!(navigation(1, 1, false, false, true), (Route::Direct, false));
        assert_eq!(navigation(1, 1, true, false, true), (Route::Direct, true));
        assert_eq!(navigation(2, 1, false, false, true), (Route::Slide, true));
        assert_eq!(navigation(2, 1, true, true, true), (Route::Overview, true));
        assert_eq!(navigation(2, 1, true, false, false), (Route::Switch, false));
    }

    #[test]
    fn next_window_with_no_last_focused_returns_the_first() {
        assert_eq!(next_window(&[10, 20, 30], None), Some(10));
    }

    #[test]
    fn next_window_advances_past_the_last_focused() {
        assert_eq!(next_window(&[10, 20, 30], Some(10)), Some(20));
    }

    #[test]
    fn next_window_wraps_around_after_the_last_entry() {
        assert_eq!(next_window(&[10, 20, 30], Some(30)), Some(10));
    }

    #[test]
    fn next_window_falls_back_to_first_if_last_focused_is_gone() {
        assert_eq!(next_window(&[10, 20, 30], Some(999)), Some(10));
    }

    #[test]
    fn next_window_with_no_windows_returns_none() {
        assert_eq!(next_window(&[], Some(10)), None);
    }

    #[test]
    fn running_dot_rects_returns_one_dot_centered_under_the_icon() {
        let slot = RECT { left: 0, top: 0, right: 20, bottom: 20 };
        let dots = running_dot_rects(slot, 1, 3, 4);
        assert_eq!(dots.len(), 1);
        assert_eq!((dots[0].left + dots[0].right) / 2, 10);
    }

    #[test]
    fn running_dot_rects_caps_at_the_max_even_with_more_windows() {
        let slot = RECT { left: 0, top: 0, right: 20, bottom: 20 };
        let dots = running_dot_rects(slot, 10, 3, 4);
        assert_eq!(dots.len(), DOCK_MAX_RUNNING_DOTS);
    }

    #[test]
    fn running_dot_rects_with_zero_windows_returns_empty() {
        let slot = RECT { left: 0, top: 0, right: 20, bottom: 20 };
        assert!(running_dot_rects(slot, 0, 3, 4).is_empty());
    }

    #[test]
    fn running_dot_rects_are_evenly_spaced_and_symmetric_around_the_icon_center() {
        let slot = RECT { left: 0, top: 0, right: 40, bottom: 20 };
        let dots = running_dot_rects(slot, 3, 3, 4);
        assert_eq!(dots.len(), 3);
        let icon_center = (slot.left + slot.right) / 2;
        let first_center = (dots[0].left + dots[0].right) / 2;
        let last_center = (dots[2].left + dots[2].right) / 2;
        assert_eq!(icon_center - first_center, last_center - icon_center);
    }

    /// Four 40px slots: 10px gaps, except a wider 30px one between the
    /// second and third, the way the pinned/running divider widens it.
    fn row() -> Vec<RECT> {
        vec![
            RECT { left: 0, top: 0, right: 40, bottom: 40 },
            RECT { left: 50, top: 0, right: 90, bottom: 40 },
            RECT { left: 120, top: 0, right: 160, bottom: 40 },
            RECT { left: 170, top: 0, right: 210, bottom: 40 },
        ]
    }

    fn width(r: &D2D_RECT_F) -> f32 {
        r.right - r.left
    }

    /// Every cursor position worth trying: off both ends, and every
    /// half pixel across the row.
    fn cursors() -> impl Iterator<Item = f32> {
        (-60..540).map(|i| i as f32 * 0.5)
    }

    #[test]
    fn magnify_row_at_zero_progress_is_the_resting_row() {
        let slots = row();
        let rects = magnify_row(&slots, Some(65.0), 0.0, 1.5);
        for (s, r) in slots.iter().zip(&rects) {
            assert_eq!((r.left, r.top, r.right, r.bottom), (s.left as f32, s.top as f32, s.right as f32, s.bottom as f32));
        }
    }

    #[test]
    fn magnify_row_with_no_cursor_is_the_resting_row() {
        let slots = row();
        let rects = magnify_row(&slots, None, 1.0, 1.5);
        for (s, r) in slots.iter().zip(&rects) {
            assert_eq!((r.left, r.right), (s.left as f32, s.right as f32));
        }
    }

    #[test]
    fn magnify_row_never_shrinks_an_icon_below_its_resting_size() {
        // The fixed-width wave took the hovered icon's growth out of its
        // neighbours, so they visibly shrank as the pointer approached.
        let slots = row();
        for cursor in cursors() {
            for r in magnify_row(&slots, Some(cursor), 1.0, 1.5) {
                assert!(width(&r) >= 40.0 - 1e-3, "icon shrank to {} at cursor {cursor}", width(&r));
            }
        }
    }

    #[test]
    fn magnify_row_keeps_every_gap_and_never_overlaps() {
        let slots = row();
        for cursor in cursors() {
            let rects = magnify_row(&slots, Some(cursor), 1.0, 1.5);
            for (i, pair) in rects.windows(2).enumerate() {
                let resting_gap = (slots[i + 1].left - slots[i].right) as f32;
                let gap = pair[1].left - pair[0].right;
                assert!((gap - resting_gap).abs() < 1e-3, "gap {i} became {gap} at cursor {cursor}");
            }
        }
    }

    #[test]
    fn magnify_row_grows_icons_upward_from_their_resting_bottom() {
        let slots = row();
        let rects = magnify_row(&slots, Some(20.0), 1.0, 1.5);
        for (s, r) in slots.iter().zip(&rects) {
            assert_eq!(r.bottom, s.bottom as f32);
            assert!((r.bottom - r.top - width(r)).abs() < 1e-3, "icons stay square");
        }
        assert!(rects[0].top < slots[0].top as f32);
    }

    #[test]
    fn magnify_row_makes_the_icon_under_the_pointer_the_largest() {
        let slots = row();
        for (i, s) in slots.iter().enumerate() {
            let cursor = (s.left + s.right) as f32 / 2.0;
            let rects = magnify_row(&slots, Some(cursor), 1.0, 1.5);
            let largest = (0..rects.len()).max_by(|&a, &b| width(&rects[a]).total_cmp(&width(&rects[b]))).unwrap();
            assert_eq!(largest, i);
            assert!((width(&rects[i]) - 60.0).abs() < 1e-3, "the crest reaches max_scale");
        }
    }

    #[test]
    fn magnify_row_keeps_the_point_under_the_pointer_under_it() {
        // Whatever part of an icon the pointer rests on stays under the
        // pointer as the row magnifies. Without this the drawn icons
        // slide out from under the pointer, and what is highlighted or
        // clicked is not what the pointer appears to be on.
        let slots = row();
        for s in &slots {
            for along in [0.0f32, 0.1, 0.5, 0.9, 0.999] {
                let cursor = s.left as f32 + along * 40.0;
                let i = slots.iter().position(|x| x.left == s.left).unwrap();
                let r = magnify_row(&slots, Some(cursor), 1.0, 1.5)[i];
                let drawn_along = (cursor - r.left) / width(&r);
                assert!((drawn_along - along).abs() < 1e-3, "slot {i} at {along}: drawn at {drawn_along}");
            }
        }
    }

    #[test]
    fn magnify_row_moves_smoothly_with_the_pointer() {
        // No jumps as the pointer crosses from one icon or gap into the
        // next: half a pixel of pointer travel moves no edge by more than
        // a couple of pixels.
        let slots = row();
        let mut previous = magnify_row(&slots, Some(-30.0), 1.0, 1.5);
        for cursor in cursors() {
            let rects = magnify_row(&slots, Some(cursor), 1.0, 1.5);
            for (a, b) in previous.iter().zip(&rects) {
                assert!((a.left - b.left).abs() < 2.0 && (a.right - b.right).abs() < 2.0, "jump at cursor {cursor}");
            }
            previous = rects;
        }
    }

    #[test]
    fn row_index_at_picks_the_icon_or_the_nearer_side_of_a_gap() {
        let rects: Vec<D2D_RECT_F> = row()
            .iter()
            .map(|s| D2D_RECT_F { left: s.left as f32, top: s.top as f32, right: s.right as f32, bottom: s.bottom as f32 })
            .collect();
        assert_eq!(row_index_at(&rects, 20.0), Some(0));
        assert_eq!(row_index_at(&rects, 44.0), Some(0), "left half of a gap belongs to the left icon");
        assert_eq!(row_index_at(&rects, 46.0), Some(1), "right half to the right one");
        assert_eq!(row_index_at(&rects, 104.0), Some(1));
        assert_eq!(row_index_at(&rects, 106.0), Some(2));
        assert_eq!(row_index_at(&rects, 209.0), Some(3));
        assert_eq!(row_index_at(&rects, -1.0), None);
        assert_eq!(row_index_at(&rects, 211.0), None);
        assert_eq!(row_index_at(&[], 5.0), None);
    }

    #[test]
    fn pinned_count_counts_only_entries_with_a_launch_path() {
        let apps = vec![
            DockApp { name: String::new(), icon: None, launch_path: Some(PathBuf::from("a")), windows: vec![] },
            DockApp { name: String::new(), icon: None, launch_path: Some(PathBuf::from("b")), windows: vec![] },
            DockApp { name: String::new(), icon: None, launch_path: None, windows: vec![1] },
        ];
        assert_eq!(pinned_count(&apps), 2);
    }

    #[test]
    fn anchor_x_center_centers_content_in_the_work_area() {
        // work area 0..200, content 40 wide -> left edge at 80
        assert_eq!(anchor_x(0, 200, 40, "center"), 80);
    }

    #[test]
    fn anchor_x_left_hugs_the_left_edge() {
        assert_eq!(anchor_x(0, 200, 40, "left"), 0);
    }

    #[test]
    fn anchor_x_right_hugs_the_right_edge() {
        assert_eq!(anchor_x(0, 200, 40, "right"), 160);
    }

    #[test]
    fn anchor_x_falls_back_to_center_for_an_unknown_alignment() {
        assert_eq!(anchor_x(0, 200, 40, "bogus"), 80);
    }

    #[test]
    fn picker_orders_current_workspace_first() {
        let info = |h: isize| Some(if h % 2 == 0 { (true, String::new()) } else { (false, format!("Workspace {h}")) });
        let order = picker_order(&[1, 2, 3, 4], info);
        assert_eq!(
            order,
            vec![(2, None), (4, None), (1, Some("Workspace 1".to_string())), (3, Some("Workspace 3".to_string()))]
        );
    }

    #[test]
    fn picker_items_drop_closed_windows() {
        let info = |h: isize| (h != 3).then(|| (true, String::new()));
        let order = picker_order(&[1, 2, 3], info);
        assert_eq!(order.iter().map(|(h, _)| *h).collect::<Vec<_>>(), vec![1, 2]);
    }

    #[test]
    fn wants_picker_needs_two_windows_and_the_switch() {
        assert!(!wants_picker(1, true));
        assert!(wants_picker(2, true));
        assert!(!wants_picker(2, false));
        assert!(!wants_picker(0, true));
    }

    #[test]
    fn wheel_down_goes_next_and_wraps() {
        assert_eq!(wheel_target(&[1, 2, 3], Some(2), -120), Some(3));
        assert_eq!(wheel_target(&[1, 2, 3], Some(3), -120), Some(1));
    }

    #[test]
    fn wheel_up_goes_previous_and_wraps() {
        assert_eq!(wheel_target(&[1, 2, 3], Some(2), 120), Some(1));
        assert_eq!(wheel_target(&[1, 2, 3], Some(1), 120), Some(3));
    }

    #[test]
    fn wheel_from_no_known_window_starts_at_the_first() {
        assert_eq!(wheel_target(&[1, 2, 3], None, -120), Some(1));
        assert_eq!(wheel_target(&[1, 2, 3], Some(9), 120), Some(1));
    }

    #[test]
    fn wheel_on_app_without_windows_is_none() {
        assert_eq!(wheel_target(&[], Some(1), -120), None);
    }

    #[test]
    fn wheel_steps_come_once_per_notch() {
        let mut acc = 0;
        assert_eq!(wheel_steps(&mut acc, 60), 0);
        assert_eq!(wheel_steps(&mut acc, 60), 1);
        assert_eq!(wheel_steps(&mut acc, -240), -2);
        assert_eq!(acc, 0);
    }

    #[test]
    fn click_on_focused_single_window_minimizes() {
        assert_eq!(click_action(&[5], Some(5), None, true, true), ClickAction::Minimize(5));
    }

    #[test]
    fn click_on_focused_with_switch_off_just_focuses() {
        assert_eq!(click_action(&[5], Some(5), None, true, false), ClickAction::Focus(5));
    }

    #[test]
    fn click_on_focused_multi_window_opens_picker() {
        assert_eq!(click_action(&[5, 6], Some(6), None, true, true), ClickAction::Picker);
    }

    #[test]
    fn click_on_focused_multi_window_without_picker_minimizes() {
        assert_eq!(click_action(&[5, 6], Some(6), None, false, true), ClickAction::Minimize(6));
    }

    #[test]
    fn click_with_no_windows_launches() {
        assert_eq!(click_action(&[], Some(1), None, true, true), ClickAction::Launch);
    }

    #[test]
    fn click_unfocused_single_focuses() {
        assert_eq!(click_action(&[5], Some(9), None, true, true), ClickAction::Focus(5));
    }

    #[test]
    fn click_multi_without_picker_cycles() {
        assert_eq!(click_action(&[5, 6, 7], Some(9), Some(6), false, true), ClickAction::Cycle(7));
        assert_eq!(click_action(&[5, 6], Some(6), Some(6), false, false), ClickAction::Cycle(5));
    }

    fn app(windows: Vec<isize>, launch: Option<&str>) -> DockApp {
        DockApp { name: String::new(), icon: None, launch_path: launch.map(PathBuf::from), windows }
    }

    #[test]
    fn hotkey_index_maps_digits() {
        assert_eq!(hotkey_index(0x31), Some(0));
        assert_eq!(hotkey_index(0x39), Some(8));
        assert_eq!(hotkey_index(0x30), None);
        assert_eq!(hotkey_index(0x41), None);
    }

    #[test]
    fn hotkey_index_out_of_range_does_nothing() {
        assert!(hotkey_action(None, Some(1), None).is_none());
        assert!(hotkey_action(Some(&app(vec![], None)), None, None).is_none());
    }

    #[test]
    fn hotkey_on_unfocused_app_focuses_last_window() {
        assert_eq!(hotkey_action(Some(&app(vec![1, 2], None)), Some(9), Some(2)), Some(HotkeyAction::Focus(2)));
        assert_eq!(hotkey_action(Some(&app(vec![1, 2], None)), Some(9), Some(7)), Some(HotkeyAction::Focus(1)));
    }

    #[test]
    fn hotkey_on_focused_multi_cycles() {
        assert_eq!(hotkey_action(Some(&app(vec![1, 2, 3], None)), Some(2), Some(1)), Some(HotkeyAction::Focus(3)));
    }

    #[test]
    fn hotkey_on_focused_single_minimizes() {
        assert_eq!(hotkey_action(Some(&app(vec![4], None)), Some(4), None), Some(HotkeyAction::Minimize(4)));
    }

    #[test]
    fn hotkey_on_app_without_windows_launches() {
        assert_eq!(
            hotkey_action(Some(&app(vec![], Some("C:/a.lnk"))), None, None),
            Some(HotkeyAction::Launch(PathBuf::from("C:/a.lnk")))
        );
    }

    #[test]
    fn only_a_full_screen_app_blocks_super_number() {
        assert!(hotkey_blocked(true, "UnityWndClass"));
        assert!(!hotkey_blocked(false, "Notepad"));
        // The desktop and the shell's own surfaces cover the screen too.
        for class in ["Progman", "WorkerW", "GroveShellOverview"] {
            assert!(!hotkey_blocked(true, class), "{class}");
        }
    }

    #[test]
    fn running_apps_keep_their_place_when_focused() {
        // Stacking order puts the app just focused first; the dock keeps
        // the order apps first appeared in, and adds new ones at the end.
        let order = stable_order(&["b", "a"], &["a", "c", "b"]);
        assert_eq!(order, vec!["b", "a", "c"]);
        // An app that has gone drops out.
        assert_eq!(stable_order(&["b", "a"], &["a"]), vec!["a"]);
        assert_eq!(stable_order::<&str>(&[], &["x", "y"]), vec!["x", "y"]);
    }
}
